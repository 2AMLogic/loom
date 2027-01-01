//! Claude command availability belongs to the candidate walk. Only a fresh
//! slash invocation needs a command in the filesystem the child will see.
use super::{with_model_fallback, StepSpawnRequest, SweepRegistry, SweepRegistryConfig};
use crate::runtime_admission::{ResolvedRuntime, RuntimeRejection};
use crate::runtime_preference::ContainmentPreparer;
use crate::sweep_registry::resume_handle::RollResumeLaunch;
use crate::tokens_pool::session_lifecycle::{ContainerRunner, ProcessContainerRunner};
use crate::tokens_pool::{claude_seat, private_workspace::containment::Preparer};
use crate::worker_spawn::claude_ephemeral;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const UNRESOLVED: &str = "command_unresolved";

#[derive(Debug, Default)]
pub(in crate::sweep_registry) struct ClaudeCommand {
    pub resume: Option<RollResumeLaunch>,
    pub account: Option<String>,
    pub container_id: Option<String>,
    pub skipped: bool,
}

pub(super) struct StepPreparer<'a> {
    pub seats: Preparer<'a>,
    pub config: &'a SweepRegistryConfig,
    pub request: &'a StepSpawnRequest,
    pub command: ClaudeCommand,
}

impl ContainmentPreparer for StepPreparer<'_> {
    fn contain(
        &mut self,
        role: &str,
        explicit: Option<&str>,
        model: Option<&str>,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        self.command.resume = None;
        if rejection.containment_eligible() && rejection.runtime == "codex" {
            let root = &self.config.workspace_root;
            if let Some(resume) =
                SweepRegistry::step_session_resume_for(root, self.request, Some("codex"))
            {
                if let Some(store) = resume.session_store.as_deref() {
                    match self.seats.contain_with_pin(
                        role,
                        explicit,
                        model,
                        rejection.clone(),
                        Some(Path::new(store)),
                    ) {
                        Ok(admitted) => {
                            self.command.resume = Some(resume);
                            return Ok(admitted);
                        }
                        Err(pinned_err) => {
                            log::info!(
                                "sweep_registry: {} step on #{} runs fresh on codex \
                                 (pinned seat unavailable: {})",
                                self.request.role,
                                self.request.item,
                                pinned_err.refusal_line()
                            );
                        }
                    }
                }
            }
        }
        self.seats.contain(role, explicit, model, rejection)
    }

    fn release(&mut self) {
        // The walk releases Codex reservations even when Claude wins. The
        // Claude launch still needs its selected account and resume handle.
        self.seats.release();
    }

    fn environment(&self, admitted: &ResolvedRuntime) -> crate::capability::LaunchEnvironment {
        if admitted.runtime != "claude" {
            return self.seats.environment(admitted);
        }
        // The account decides between a seat and containment or the host: a
        // resume's recorded one, else the one `reserve_seat` selected. None
        // recorded, or none selected yet, gets the fail-closed answer.
        let account = match &self.command.resume {
            Some(resume) => resume.account.as_deref(),
            None => self.command.account.as_deref(),
        };
        claude_seat::launch_environment(&self.config.workspace_root, &admitted.adapter, account)
    }

    fn reserve_seat(
        &mut self,
        admitted: &ResolvedRuntime,
        drawn: Option<&str>,
    ) -> Result<(), RuntimeRejection> {
        self.command.account = None;
        self.command.container_id = None;
        if admitted.runtime == "codex" {
            if admitted.execution.is_some() {
                return self.seats.reserve_seat(admitted, drawn);
            }
            self.command.resume = None;
            let root = &self.config.workspace_root;
            if let Some(resume) =
                SweepRegistry::step_session_resume_for(root, self.request, Some("codex"))
            {
                if let Some(store) = resume.session_store.as_deref() {
                    match self
                        .seats
                        .reserve_pinned_seat(admitted, drawn, Path::new(store))
                    {
                        Ok(()) => {
                            self.command.resume = Some(resume);
                            return Ok(());
                        }
                        Err(pinned_err) => {
                            log::info!(
                                "sweep_registry: {} step on #{} runs fresh on codex \
                                 (pinned seat unavailable: {})",
                                self.request.role,
                                self.request.item,
                                pinned_err.refusal_line()
                            );
                        }
                    }
                } else {
                    let result = self.seats.reserve_seat(admitted, drawn);
                    if result.is_ok() {
                        self.command.resume = Some(resume);
                    }
                    return result;
                }
            }
            return self.seats.reserve_seat(admitted, drawn);
        }
        if admitted.runtime != "claude" {
            self.command.resume = None;
            return self.seats.reserve_seat(admitted, drawn);
        }
        let root = &self.config.workspace_root;
        let role = self.request.role;
        self.command.resume =
            SweepRegistry::step_session_resume_for(root, self.request, Some("claude"));
        if self.command.resume.is_some() {
            return Ok(());
        }
        let model = self.seats.model_for_runtime("claude", drawn);
        let (model, _, _) = with_model_fallback(root, &self.request.kind(), role, model);
        let reject = |why: &str| RuntimeRejection {
            role: admitted.role.clone(),
            runtime: admitted.runtime.clone(),
            source: admitted.source.clone(),
            unmet_capabilities: Vec::new(),
            reason: why.into(),
            exhausted_summary_line: None,
        };
        // A seat's view is fixed when its container is created. Pin the draw
        // so admission checks the same seat that the adapter will enter.
        let inside = std::env::var_os("LOOM_SPAWN_CONTAINERIZED").is_some_and(|v| !v.is_empty());
        let seat_root =
            claude_seat::seat_root().filter(|dir| !inside && claude_seat::has_seats(dir));
        if seat_root.is_some() {
            self.command.account =
                crate::worker_spawn::step_claude_account(root, admitted, model.as_deref())
                    .map_err(|e| reject(&e.message))?;
        }
        let seat = seat_root
            .as_deref()
            .zip(self.command.account.as_deref())
            .filter(|(dir, name)| claude_seat::is_seat(dir, name))
            .map(|(_, name)| name);
        let project = self.config.role_command_path(role);
        let prompt = || {
            crate::worker_spawn::modified_adapter_prompt(
                root,
                "claude",
                &super::step_prompt(self.request.item, role, self.request.cycle_grant.as_ref()),
            )
        };
        let available = if let Some(name) = seat {
            self.command.container_id = crate::session_exec::verified_claude_container(name, root)
                .ok()
                .filter(|id| {
                    seat_has_command(id, root, &project, &prompt(), model.as_deref(), role)
                });
            self.command.container_id.is_some()
        } else {
            let ephemeral = !inside
                && crate::observability::agent_relay::containerized(
                    &std::process::Command::new(&admitted.adapter),
                    root,
                );
            let mounts = ephemeral.then(|| {
                let proxy = claude_ephemeral::credential_proxy_enabled(root);
                let worker_step = self
                    .config
                    .resolve_spawn_bin()
                    .is_ok_and(|path| self.config.is_standard_spawn_worker(&path))
                    .then_some((self.request.item, role));
                let binds = claude_ephemeral::Mounts::for_step(root, worker_step, proxy)
                    .binds
                    .into_iter()
                    .map(|bind| (bind.source, bind.destination))
                    .collect::<Vec<_>>();
                let masked = if proxy {
                    crate::worker_spawn::egress_proxy::exec::masked_pool_dirs(root, |name| {
                        std::env::var_os(name)
                    })
                } else {
                    Vec::new()
                };
                (binds, masked)
            });
            let backing = |path: &Path| {
                if let Some((binds, masked)) = &mounts {
                    resolve_in_mounts(path, binds, masked)
                } else {
                    path.is_file().then(|| path.to_path_buf())
                }
            };
            let visible =
                |path: &Path| backing(path).is_some_and(|host| std::fs::File::open(host).is_ok());
            let home = if ephemeral {
                Some(claude_ephemeral::config_home(root))
            } else {
                std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|v| !v.is_empty())
                    .map(|v| root.join(v))
                    .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
            };
            visible(&project)
                || home.is_some_and(|home| {
                    visible(
                        &home
                            .join("commands/loom")
                            .join(format!("{}.md", role.role_name())),
                    )
                })
                || adapter_inlines(
                    root,
                    role,
                    &prompt(),
                    model.as_deref(),
                    &admitted.adapter,
                    backing,
                )
        };
        if available {
            Ok(())
        } else {
            self.command.skipped = true;
            Err(reject(UNRESOLVED))
        }
    }
}

/// Use the running seat's account and namespace, including the image layers.
/// Only the exit status crosses the boundary. In particular, a role body
/// used for an inline prompt stays in the seat.
const SEAT_COMMAND_PROBE: &str = r#"
exec >/dev/null 2>&1
root=$1 project=$2 prompt=$3 model=$4
cd -- "$root" || exit 1
readable() { [[ -f "$1" && -r "$1" ]] && { : < "$1"; }; }
if readable "$project" ||
   readable "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/commands/loom/${project##*/}"; then
    exit 0
fi
helper="$root/.loom/scripts/lib/expand-role-prompt.sh"
[[ -f "$helper" ]] || exit 1
source "$helper" || exit 1
configured=$(loom_read_configured_prompt_profile "$root" "$LOOM_ROLE") || exit 1
profile=$(loom_resolve_effective_prompt_profile "$configured" claude "$model" "$prompt" "$root") || exit 1
case "$profile" in slim-tools|minimal|freehand) ;; *) exit 1 ;; esac
expanded=$(loom_expand_role_prompt "$prompt" "$root" "$profile") || exit 1
limit=${LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES:-100000}
[[ $limit =~ ^[0-9]+$ ]] || limit=100000
LC_ALL=C
[[ "$expanded" != "$prompt" ]] && (( ${#expanded} <= limit ))
"#;

fn seat_has_command(
    container_id: &str,
    root: &Path,
    project: &Path,
    prompt: &str,
    model: Option<&str>,
    role: crate::step_role::StepRole,
) -> bool {
    let (Some(workspace), Some(project)) = (root.to_str(), project.to_str()) else {
        return false;
    };
    // The real budget header uses two fixed-width UTC timestamps.
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let timeout = super::step_timeout(root, role).as_secs();
    let mut env = vec![
        format!("LOOM_WORKSPACE={workspace}"),
        format!("LOOM_ROLE={}", role.role_name()),
        format!("LOOM_STEP_STARTED_UTC={now}"),
        format!("LOOM_STEP_DEADLINE_UTC={now}"),
        format!("LOOM_STEP_TIMEOUT_SECS={timeout}"),
    ];
    // spawn-worker forwards the host's configured non-stock profile, and
    // otherwise lets the seat's adapter resolve its own default (#17713).
    let profile_override = std::env::var("LOOM_PROMPT_PROFILE").ok();
    let configured = configured_profile(root, role, profile_override.as_deref());
    if profile_override.is_some() {
        env.push(format!(
            "LOOM_PROMPT_PROFILE={}",
            configured
                .unwrap_or_else(|| crate::worker_spawn::prompt::DEFAULT_PROMPT_PROFILE.to_string())
        ));
    } else if let Some(profile) = configured.filter(|profile| profile != "stock") {
        env.push(format!("LOOM_PROMPT_PROFILE={profile}"));
    }
    if let Ok(limit) = std::env::var("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES") {
        env.push(format!("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES={limit}"));
    }
    let mut argv = vec!["env"];
    argv.extend(env.iter().map(String::as_str));
    argv.extend([
        "/bin/bash",
        "-c",
        SEAT_COMMAND_PROBE,
        "loom-role-probe",
        workspace,
        project,
        prompt,
        model.unwrap_or(""),
    ]);
    ProcessContainerRunner
        .exec_capture(container_id, &argv, Duration::from_secs(15))
        .is_ok_and(|result| result.success)
}

/// Follow `path` (a child-side path) one component at a time, translating each
/// step through `mounts` (host source, child destination) so absolute and
/// relative links resolve against the child's filesystem, not the host's.
/// Returns the host file backing the final target, if every hop is mounted.
fn resolve_in_mounts(
    path: &Path,
    mounts: &[(PathBuf, PathBuf)],
    masked: &[PathBuf],
) -> Option<PathBuf> {
    let to_host = |child: &Path| {
        mounts
            .iter()
            .filter(|(_, dest)| child.starts_with(dest))
            .max_by_key(|(_, dest)| dest.components().count())
            .and_then(|(src, dest)| {
                let rest = child.strip_prefix(dest).ok()?;
                Some(if rest.as_os_str().is_empty() {
                    src.clone()
                } else {
                    src.join(rest)
                })
            })
    };
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        let spelling = current.as_os_str().as_encoded_bytes();
        if spelling.ends_with(b"/") || spelling.ends_with(b"/.") {
            return None; // The final target must be a directory.
        }
        let mut walked = PathBuf::new();
        let mut relinked = false;
        let comps: Vec<_> = current.components().collect();
        for (i, comp) in comps.iter().enumerate() {
            match comp {
                std::path::Component::ParentDir => {
                    walked.pop();
                    continue;
                }
                std::path::Component::CurDir => continue,
                _ => walked.push(comp),
            }
            if matches!(comp, std::path::Component::RootDir) {
                continue;
            }
            if masked.iter().any(|mount| walked.starts_with(mount)) {
                return None; // An empty tmpfs hides the host directory.
            }
            let Some(host) = to_host(&walked) else {
                // An unmounted ancestor directory: only fine while walking to
                // a mount point, which `to_host` of a longer prefix covers.
                if mounts.iter().any(|(_, dest)| dest.starts_with(&walked)) {
                    continue;
                }
                return None;
            };
            // A mount point is bound at its destination whatever its host
            // source links to. Other links are interpreted in the child.
            let target = if mounts.iter().any(|(_, dest)| *dest == walked) {
                None
            } else {
                std::fs::read_link(&host).ok()
            };
            if let Some(target) = target {
                let mut next = if target.is_absolute() {
                    target
                } else {
                    walked.parent().unwrap_or(Path::new("/")).join(target)
                };
                next.extend(&comps[i + 1..]);
                current = next;
                relinked = true;
                break;
            }
            // A subsequent component, including `..`, requires a directory.
            if i + 1 < comps.len() && !host.is_dir() {
                return None;
            }
        }
        if !relinked {
            return to_host(&walked).filter(|h| h.is_file());
        }
    }
    None
}

fn adapter_inlines(
    root: &Path,
    role: crate::step_role::StepRole,
    prompt: &str,
    model: Option<&str>,
    adapter: &Path,
    backing: impl Fn(&Path) -> Option<PathBuf>,
) -> bool {
    use crate::expand_prompt_cli::{
        expand_adapter_role_prompt_with, resolve_effective_prompt_profile,
    };
    use crate::worker_spawn::prompt::DEFAULT_PROMPT_PROFILE;
    if !adapter
        .parent()
        .is_some_and(|dir| backing(&dir.join("lib/expand-role-prompt.sh")).is_some())
    {
        return false;
    }
    let configured =
        configured_profile(root, role, std::env::var("LOOM_PROMPT_PROFILE").ok().as_deref())
            .unwrap_or_else(|| DEFAULT_PROMPT_PROFILE.to_string());
    let profile =
        resolve_effective_prompt_profile(&configured, "claude", model, Some(prompt), root);
    if profile == "stock" {
        return false;
    }
    // Match the byte budget in spawn-claude.sh, including its two fixed-width
    // UTC stamps. Oversize prompts are passed through as slash invocations.
    let timeout = super::step_timeout(root, role).as_secs().to_string();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let stamp = Some(now.as_str());
    let expanded = expand_adapter_role_prompt_with(
        root,
        prompt,
        profile,
        stamp,
        Some(&timeout),
        stamp,
        backing,
    );
    let limit = std::env::var("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    expanded != prompt && expanded.len() <= limit
}

/// The profile the environment or config names for `role`; `None` when
/// neither does, leaving the adapter's own default in force.
fn configured_profile(
    root: &Path,
    role: crate::step_role::StepRole,
    env: Option<&str>,
) -> Option<String> {
    crate::worker_spawn::prompt::configured_prompt_profile(
        &crate::config_resolver::resolve_effective_config(root),
        Some(role.role_name()),
        env,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_seat_link_into_a_second_mounted_checkout_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("seat-home");
        let other = tmp.path().join("other-checkout");
        std::fs::create_dir_all(home.join("commands")).unwrap();
        std::fs::create_dir_all(other.join("cmds")).unwrap();
        std::fs::write(other.join("cmds/builder.md"), "x").unwrap();
        symlink(other.join("cmds"), home.join("commands/loom")).unwrap();
        let mounts = vec![
            (home.clone(), PathBuf::from(claude_seat::CONTAINER_CLAUDE_HOME)),
            (other.clone(), other.clone()),
        ];
        let child = Path::new(claude_seat::CONTAINER_CLAUDE_HOME).join("commands/loom/builder.md");
        assert!(resolve_in_mounts(&child, &mounts, &[]).is_some());
        // Without the second checkout mounted, the child cannot read it.
        assert!(resolve_in_mounts(&child, &mounts[..1], &[]).is_none());
    }

    #[test]
    fn an_absolute_link_spelled_with_the_host_home_does_not_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("seat-home");
        std::fs::create_dir_all(home.join("store")).unwrap();
        std::fs::write(home.join("store/builder.md"), "x").unwrap();
        std::fs::create_dir_all(home.join("commands")).unwrap();
        symlink(home.join("store"), home.join("commands/loom")).unwrap();
        let mounts = vec![(home.clone(), PathBuf::from(claude_seat::CONTAINER_CLAUDE_HOME))];
        let child = Path::new(claude_seat::CONTAINER_CLAUDE_HOME).join("commands/loom/builder.md");
        assert!(resolve_in_mounts(&child, &mounts, &[]).is_none());
    }

    #[test]
    fn an_absolute_link_in_the_child_spelling_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("seat-home");
        std::fs::create_dir_all(home.join("store")).unwrap();
        std::fs::write(home.join("store/builder.md"), "x").unwrap();
        std::fs::create_dir_all(home.join("commands")).unwrap();
        let inside = Path::new(claude_seat::CONTAINER_CLAUDE_HOME).join("store");
        symlink(inside, home.join("commands/loom")).unwrap();
        let mounts = vec![(home.clone(), PathBuf::from(claude_seat::CONTAINER_CLAUDE_HOME))];
        let child = Path::new(claude_seat::CONTAINER_CLAUDE_HOME).join("commands/loom/builder.md");
        assert!(resolve_in_mounts(&child, &mounts, &[]).is_some());
    }

    #[test]
    fn a_host_only_alias_hop_to_a_workspace_file_does_not_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let alias = tmp.path().join("alias");
        std::fs::create_dir_all(ws.join("cmds")).unwrap();
        std::fs::create_dir_all(&alias).unwrap();
        std::fs::write(ws.join("cmds/builder.md"), "x").unwrap();
        // alias/builder.md -> ws/cmds/builder.md; `alias` is not mounted.
        symlink(ws.join("cmds/builder.md"), alias.join("builder.md")).unwrap();
        symlink(alias.join("builder.md"), ws.join("builder.md")).unwrap();
        let mounts = [(ws.clone(), ws.clone())];
        assert!(resolve_in_mounts(&ws.join("builder.md"), &mounts, &[]).is_none());
        assert!(resolve_in_mounts(&ws.join("cmds/builder.md"), &mounts, &[]).is_some());
    }

    #[test]
    fn a_symlinked_mount_point_still_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("builder.md"), "x").unwrap();
        symlink(&real, &ws).unwrap();
        let mounts = [(ws.clone(), ws.clone())];
        assert!(resolve_in_mounts(&ws.join("builder.md"), &mounts, &[]).is_some());
    }

    #[test]
    fn a_bind_can_supply_the_command_file_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("builder.md");
        std::fs::write(&source, "role").unwrap();
        let dest = Path::new("/opt/roles/builder.md");
        let mounts = [(source.clone(), dest.to_path_buf())];
        assert_eq!(resolve_in_mounts(dest, &mounts, &[]), Some(source));
    }

    #[test]
    fn a_parent_component_requires_a_traversable_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let dest = Path::new("/opt/roles");
        std::fs::create_dir(ws.join("dir")).unwrap();
        std::fs::write(ws.join("builder.md"), "role").unwrap();
        symlink("builder.md/", ws.join("directory-link.md")).unwrap();
        let mounts = [(ws.to_path_buf(), dest.to_path_buf())];
        assert_eq!(
            resolve_in_mounts(&dest.join("dir/../builder.md"), &mounts, &[]),
            Some(ws.join("builder.md")),
        );
        assert!(resolve_in_mounts(&dest.join("missing/../builder.md"), &mounts, &[]).is_none());
        assert!(resolve_in_mounts(&dest.join("builder.md/../builder.md"), &mounts, &[]).is_none());
        assert!(resolve_in_mounts(&dest.join("directory-link.md"), &mounts, &[]).is_none());
    }

    #[test]
    fn the_adapter_lookup_selects_an_unreadable_body_and_passes_through() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join(".loom/roles/minimal")).unwrap();
        std::fs::create_dir_all(ws.join(".loom/roles")).unwrap();
        std::fs::write(ws.join(".loom/roles/minimal/builder.md"), [0xff]).unwrap();
        std::fs::write(ws.join(".loom/roles/builder.md"), "fallback").unwrap();
        let mounts = [(ws.to_path_buf(), ws.to_path_buf())];
        // The preferred body exists but cannot be read: the adapter selects
        // it by existence, so the result is the unchanged invocation.
        let out = crate::expand_prompt_cli::expand_adapter_role_prompt_with(
            ws,
            "/loom:builder 1",
            "minimal",
            None,
            None,
            None,
            |p| resolve_in_mounts(p, &mounts, &[]),
        );
        assert_eq!(out, "/loom:builder 1");
    }

    /// A roll resume is placed by the same transport rule as a fresh launch
    /// (#17963): under containment, no recorded account and an unadopted one
    /// both run in a container, which holds nothing of the host's.
    #[test]
    #[serial_test::serial]
    fn a_resume_under_containment_is_not_credited_with_the_host() {
        use crate::capability::LaunchEnvironment;
        use crate::env_test_support::EnvGuard;
        use crate::step_role::StepRole;
        use crate::tokens_pool::private_workspace::JobKind;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _inside = EnvGuard::clear(&["LOOM_SPAWN_CONTAINERIZED"]);
        let _seats = EnvGuard::set("LOOM_CLAUDE_SEAT_ROOT", root.join("seats"));
        let config = SweepRegistryConfig::new(root.to_path_buf());
        let request = StepSpawnRequest::new(9_100, StepRole::Builder);
        let admitted = ResolvedRuntime {
            role: "builder".into(),
            runtime: "claude".into(),
            source: crate::runtime_admission::RuntimeSource::Explicit,
            adapter: root.join("spawn-claude.sh"),
            role_manifest: PathBuf::new(),
            runtime_manifest: PathBuf::new(),
            suggested_worker_type: None,
            preference: None,
            execution: None,
        };
        let resumed_on = |account: Option<&str>| {
            let preparer = StepPreparer {
                seats: Preparer::new(
                    root,
                    JobKind::Sweep,
                    Some(9_100),
                    "test".into(),
                    Box::new(|_, _| None),
                ),
                config: &config,
                request: &request,
                command: ClaudeCommand {
                    resume: Some(RollResumeLaunch {
                        runtime: "claude".into(),
                        session_id: "session".into(),
                        prompt: "resume".into(),
                        resume_of: "step-ledger:9100:builder".into(),
                        resume_count: 1,
                        agent_started_at: None,
                        session_store: None,
                        account: account.map(Into::into),
                        container: None,
                        sandbox: None,
                        inherit_codex_sandbox: true,
                        lease_sweep_id: None,
                    }),
                    ..Default::default()
                },
            };
            preparer.environment(&admitted)
        };
        for (containment, unadopted) in [
            ("1", LaunchEnvironment::Seat),
            ("0", LaunchEnvironment::Host),
        ] {
            let _containment = EnvGuard::set("LOOM_SWEEP_CONTAINERIZED", containment);
            assert_eq!(resumed_on(Some("unadopted")), unadopted, "{containment}");
        }
        let _containment = EnvGuard::set("LOOM_SWEEP_CONTAINERIZED", "1");
        assert_eq!(resumed_on(None), LaunchEnvironment::Seat);
    }
}
