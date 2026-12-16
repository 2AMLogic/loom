//! Claude command availability belongs to the candidate walk. Only a fresh
//! slash invocation needs a command in the filesystem the child will see.
use super::{with_model_fallback, StepSpawnRequest, SweepRegistry, SweepRegistryConfig};
use crate::runtime_admission::{ResolvedRuntime, RuntimeRejection};
use crate::runtime_preference::ContainmentPreparer;
use crate::sweep_registry::resume_handle::RollResumeLaunch;
use crate::tokens_pool::{claude_seat, private_workspace::containment::Preparer};
use std::path::{Path, PathBuf};

pub(crate) const UNRESOLVED: &str = "command_unresolved";

#[derive(Debug, Default)]
pub(super) struct ClaudeCommand {
    pub resume: Option<RollResumeLaunch>,
    pub account: Option<String>,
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
        self.seats.contain(role, explicit, model, rejection)
    }

    fn release(&mut self) {
        // The walk releases Codex reservations even when Claude wins. The
        // Claude launch still needs its selected account and resume handle.
        self.seats.release();
    }

    fn reserve_seat(
        &mut self,
        admitted: &ResolvedRuntime,
        drawn: Option<&str>,
    ) -> Result<(), RuntimeRejection> {
        self.command.account = None;
        if admitted.runtime != "claude" {
            self.command.resume = None;
            return self.seats.reserve_seat(admitted, drawn);
        }
        let root = &self.config.workspace_root;
        let role = self.request.role;
        self.command.resume = SweepRegistry::step_session_resume(root, self.request);
        // A command in the parity-mounted workspace is visible on every route.
        // A symlink leaving that mount depends on the selected child's home.
        let project = self.config.role_command_path(role);
        if self.command.resume.is_some() || readable_under(&project, root) {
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
        // A seat mounts its private home at CLAUDE_CONFIG_DIR. When command
        // resolution depends on that home, bind the launch to the same draw.
        let inside = std::env::var_os("LOOM_SPAWN_CONTAINERIZED").is_some_and(|v| !v.is_empty());
        let seat_root = claude_seat::seat_root().filter(|dir| !inside && has_seats(dir));
        if seat_root.is_some() {
            self.command.account =
                crate::worker_spawn::step_claude_account(root, admitted, model.as_deref())
                    .map_err(|e| reject(&e.message))?;
        }
        let seat_home = seat_root
            .as_deref()
            .zip(self.command.account.as_deref())
            .filter(|(dir, name)| claude_seat::is_seat(dir, name))
            .map(|(dir, name)| claude_seat::home_dir(dir, name));
        let ephemeral = !inside
            && seat_home.is_none()
            && crate::observability::agent_relay::containerized(
                &std::process::Command::new(&admitted.adapter),
                root,
            );
        let visible = |path: &Path| {
            if let Some(seat) = &seat_home {
                readable_in_seat(path, seat, root)
            } else if ephemeral {
                readable_under(path, root)
            } else {
                readable(path)
            }
        };
        let home = seat_home.clone().or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(|v| root.join(v))
                .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
                // An outside host directory can link into a mount and still
                // be absent at the path Claude looks up in the container.
                .filter(|home| !ephemeral || home.starts_with(root))
        });
        if visible(&project)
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
                &crate::worker_spawn::modified_adapter_prompt(
                    root,
                    "claude",
                    &super::step_prompt(self.request.item, role, self.request.cycle_grant.as_ref()),
                ),
                model.as_deref(),
                &admitted.adapter,
                visible,
            )
        {
            return Ok(());
        }
        self.command.skipped = true;
        Err(reject(UNRESOLVED))
    }
}

fn has_seats(root: &Path) -> bool {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| crate::tokens_pool::session_lifecycle::is_session_managed(&entry.path()))
}

fn readable(path: &Path) -> bool {
    path.is_file() && std::fs::File::open(path).is_ok()
}

/// The seat child's mount layout: its private home at the container path and
/// every registered workspace root at its own host path.
fn seat_mounts(seat_home: &Path, root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut mounts =
        vec![(seat_home.to_path_buf(), PathBuf::from(claude_seat::CONTAINER_CLAUDE_HOME))];
    let roots = crate::tokens_pool::session_mount_gate::create_roots(root)
        .unwrap_or_else(|_| vec![root.to_path_buf()]);
    mounts.extend(
        roots
            .into_iter()
            .chain([root.to_path_buf()])
            .map(|r| (r.clone(), r)),
    );
    mounts
}

/// Whether `path` — spelled either under the host seat home or as the child
/// sees it — resolves to a readable file inside the seat's mounts.
fn readable_in_seat(path: &Path, seat_home: &Path, root: &Path) -> bool {
    let mounts = seat_mounts(seat_home, root);
    let child = path.strip_prefix(seat_home).map_or_else(
        |_| path.to_path_buf(),
        |rest| Path::new(claude_seat::CONTAINER_CLAUDE_HOME).join(rest),
    );
    resolve_in_mounts(&child, &mounts).is_some_and(|host| readable(&host))
}

/// Follow `path` (a child-side path) one component at a time, translating each
/// step through `mounts` (host source, child destination) so absolute and
/// relative links resolve against the child's filesystem, not the host's.
/// Returns the host file backing the final target, if every hop is mounted.
fn resolve_in_mounts(path: &Path, mounts: &[(PathBuf, PathBuf)]) -> Option<PathBuf> {
    let to_host = |child: &Path| {
        mounts
            .iter()
            .filter(|(_, dest)| child.starts_with(dest))
            .max_by_key(|(_, dest)| dest.components().count())
            .map(|(src, dest)| src.join(child.strip_prefix(dest).unwrap_or(Path::new(""))))
    };
    let mut current = path.to_path_buf();
    for _ in 0..40 {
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
            let Some(host) = to_host(&walked) else {
                // An unmounted ancestor directory: only fine while walking to
                // a mount point, which `to_host` of a longer prefix covers.
                if mounts.iter().any(|(_, dest)| dest.starts_with(&walked)) {
                    continue;
                }
                return None;
            };
            if let Ok(target) = std::fs::read_link(&host) {
                let rest: PathBuf = comps[i + 1..].iter().collect();
                let base = if target.is_absolute() {
                    target
                } else {
                    walked.parent().unwrap_or(Path::new("/")).join(target)
                };
                current = base.join(rest);
                relinked = true;
                break;
            }
        }
        if !relinked {
            return to_host(&current).filter(|h| h.is_file());
        }
    }
    None
}

fn readable_under(path: &Path, mount: &Path) -> bool {
    let Ok(target) = path.canonicalize() else {
        return false;
    };
    mount
        .canonicalize()
        .is_ok_and(|root| target.starts_with(root))
        && readable(&target)
}

fn adapter_inlines(
    root: &Path,
    role: crate::step_role::StepRole,
    prompt: &str,
    model: Option<&str>,
    adapter: &Path,
    visible: impl Fn(&Path) -> bool,
) -> bool {
    use crate::expand_prompt_cli::{
        expand_adapter_role_prompt_with, resolve_effective_prompt_profile,
    };
    if !adapter
        .parent()
        .is_some_and(|dir| visible(&dir.join("lib/expand-role-prompt.sh")))
    {
        return false;
    }
    let configured = crate::worker_spawn::prompt::resolve_prompt_profile(
        &crate::config_resolver::resolve_effective_config(root),
        Some(role.role_name()),
        std::env::var("LOOM_PROMPT_PROFILE").ok().as_deref(),
    );
    let profile = resolve_effective_prompt_profile(&configured, "claude", model, Some(prompt));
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
        visible,
    );
    let limit = std::env::var("LOOM_CLAUDE_MAX_ARGV_PROMPT_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    expanded != prompt && expanded.len() <= limit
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
        assert!(resolve_in_mounts(&child, &mounts).is_some());
        // Without the second checkout mounted, the child cannot read it.
        assert!(resolve_in_mounts(&child, &mounts[..1]).is_none());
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
        assert!(resolve_in_mounts(&child, &mounts).is_none());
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
        assert!(resolve_in_mounts(&child, &mounts).is_some());
    }
}
