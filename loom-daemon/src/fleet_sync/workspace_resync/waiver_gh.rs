//! The `gh`-backed [`Source`] and [`Landing`] for the daemon's own resync
//! landing (#13487). Thin on purpose: the rules are in [`super::waiver`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;

use super::waiver::{self, Checks, File, Kind, Landing, MergeOutcome, Pr, Source, Waived};
use crate::cmd_out::CmdOutcome;
use crate::forge_cmd::{github_commit_sha, github_pr_base_tip};
use crate::forge_merge_queue::{gh_lifecycle::pr_state, mode::resolve_merge_mode, ops::PrState};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::self_spawn_log::output_tracked;

/// Per-call deadline for one `gh` request.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// The `mode` the tree API gives a symlink.
const SYMLINK_MODE: &str = "120000";

/// One upstream tree at a tag: path -> (`mode`, blob SHA).
type Tree = Result<HashMap<String, (String, String)>, String>;

/// `gh` reads and writes for one repo's resync PR.
pub struct Gh<'a> {
    pub root: &'a Path,
    pub nwo: &'a str,
    /// Each upstream tree by `(repo, tag)`, read once per proof.
    trees: RefCell<HashMap<(&'static str, String), Rc<Tree>>>,
}

impl<'a> Gh<'a> {
    pub fn new(root: &'a Path, nwo: &'a str) -> Self {
        Self {
            root,
            nwo,
            trees: RefCell::new(HashMap::new()),
        }
    }

    /// `kind.upstream()`'s whole tree at `tag`, read once. A tree the API
    /// truncates is `Err`: an entry missing from it could be a symlink.
    fn tree(&self, kind: Kind, tag: &str) -> Rc<Tree> {
        let key = (kind.upstream(), tag.to_string());
        if let Some(tree) = self.trees.borrow().get(&key) {
            return Rc::clone(tree);
        }
        let tree = Rc::new(
            self.json(
                "resync_waiver.upstream_tree",
                &format!("repos/{}/git/trees/{tag}?recursive=1", kind.upstream()),
            )
            .and_then(|v| {
                let entries = match (v["truncated"].as_bool(), v["tree"].as_array()) {
                    (Some(false), Some(entries)) => entries,
                    (Some(true), _) => {
                        return Err(format!("upstream tree at {tag} is truncated"));
                    }
                    _ => return Err(format!("upstream tree at {tag} is unreadable")),
                };
                entries
                    .iter()
                    .map(|e| {
                        let field = |k: &str| {
                            e[k].as_str()
                                .map(str::to_string)
                                .ok_or_else(|| format!("upstream tree at {tag}: entry without {k}"))
                        };
                        Ok((field("path")?, (field("mode")?, field("sha")?)))
                    })
                    .collect()
            }),
        );
        self.trees.borrow_mut().insert(key, Rc::clone(&tree));
        tree
    }
}

impl Gh<'_> {
    /// One `gh` call through the facade (counted, bounded, credentialed),
    /// accounted under `op`. A read is reader-only, as every daemon read is.
    fn gh(&self, op: &'static str, intent: AccessIntent, args: &[&str]) -> Result<String, String> {
        let inv = GhInvocation::new(Operation::new(op), intent, GhTarget::None, GH_TIMEOUT)
            .args(args)
            .current_dir(self.root);
        let inv = if intent == AccessIntent::Read {
            inv.reader_only()
        } else {
            inv
        };
        match inv.run() {
            CmdOutcome::Ran(out) if out.status.success() => {
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            CmdOutcome::Ran(out) => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
            CmdOutcome::Unavailable(u) => Err(format!("gh ({op}): {u}")),
        }
    }

    fn json(&self, op: &'static str, path: &str) -> Result<Value, String> {
        serde_json::from_str(&self.gh(op, AccessIntent::Read, &["api", path])?)
            .map_err(|e| e.to_string())
    }
}

/// Percent-encode each path segment, keeping the slashes.
fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            seg.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

impl Source for Gh<'_> {
    fn pr(&self, number: u32) -> Result<Pr, String> {
        let v = self.json("resync_waiver.pr", &format!("repos/{}/pulls/{number}", self.nwo))?;
        Ok(Pr {
            state: pr_state(&v)?,
            title: v["title"].as_str().ok_or("no title")?.to_string(),
            head_sha: v["head"]["sha"].as_str().ok_or("no head")?.to_string(),
            base_sha: github_pr_base_tip(self.nwo, &v, |path| {
                self.json("resync_waiver.base_tip", path)
            })?,
            changed_files: usize::try_from(v["changed_files"].as_u64().ok_or("no count")?)
                .map_err(|e| e.to_string())?,
        })
    }

    fn files(&self, number: u32) -> Result<Vec<File>, String> {
        // `--jq '.[]'` instead of `--slurp`: the page walk carries `--jq`, not
        // `--slurp`, and one object per file is all the proof reads.
        let raw = self.gh(
            "resync_waiver.files",
            AccessIntent::Read,
            &[
                "api",
                "--paginate",
                "--jq",
                ".[]",
                &format!("repos/{}/pulls/{number}/files?per_page=100", self.nwo),
            ],
        )?;
        let files: Vec<Value> = serde_json::Deserializer::from_str(&raw)
            .into_iter::<Value>()
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        Ok(files
            .into_iter()
            .map(|f| File {
                filename: f["filename"].as_str().unwrap_or_default().to_string(),
                previous_filename: f["previous_filename"].as_str().map(str::to_string),
                sha: f["sha"].as_str().unwrap_or_default().to_string(),
                status: f["status"].as_str().unwrap_or_default().to_string(),
            })
            .collect())
    }

    fn metadata(&self, kind: Kind, sha: &str) -> Result<String, String> {
        self.gh(
            "resync_waiver.metadata",
            AccessIntent::Read,
            &[
                "api",
                "-H",
                "Accept: application/vnd.github.raw",
                &format!("repos/{}/contents/{}?ref={sha}", self.nwo, kind.meta_path()),
            ],
        )
    }

    fn tag_exists(&self, kind: Kind, tag: &str) -> Result<bool, String> {
        let v = self
            .json("resync_waiver.tag", &format!("repos/{}/git/ref/tags/{tag}", kind.upstream()))?;
        Ok(v["ref"].as_str() == Some(&format!("refs/tags/{tag}")))
    }

    fn release_published(&self, kind: Kind, tag: &str) -> Result<bool, String> {
        let v = self.json(
            "resync_waiver.release",
            &format!("repos/{}/releases/tags/{tag}", kind.upstream()),
        )?;
        Ok(v["tag_name"].as_str() == Some(tag) && v["draft"].as_bool() == Some(false))
    }

    fn upstream_blob(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String> {
        let v = self.json(
            "resync_waiver.upstream_blob",
            &format!("repos/{}/contents/{}?ref={tag}", kind.upstream(), encode_path(path)),
        )?;
        Ok((v["type"].as_str() == Some("file"))
            .then(|| v["sha"].as_str().map(str::to_string))
            .flatten())
    }

    fn upstream_exists(&self, kind: Kind, path: &str, tag: &str) -> Result<bool, String> {
        tree_mode(path, tag, |tree| {
            self.json(
                "resync_waiver.upstream_exists",
                &format!("repos/{}/git/trees/{tree}", kind.upstream()),
            )
        })
        .map(|mode| mode.is_some())
    }

    fn upstream_mode(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String> {
        tree_mode(path, tag, |tree| {
            self.json(
                "resync_waiver.upstream_mode",
                &format!("repos/{}/git/trees/{tree}", kind.upstream()),
            )
        })
    }

    fn upstream_children(&self, kind: Kind, dir: &str, tag: &str) -> Result<Vec<String>, String> {
        let tree = self.tree(kind, tag);
        let entries = match tree.as_ref() {
            Ok(entries) => entries,
            Err(e) => return Err(e.clone()),
        };
        let prefix = format!("{dir}/");
        let mut names: Vec<String> = entries
            .keys()
            .filter_map(|p| p.strip_prefix(&prefix))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_string)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// The tree is the only forge read that tells a symlink: the contents API
    /// presents one as a file carrying the link's own blob (#16338). The
    /// link's blob, read raw, is its target as committed.
    fn upstream_symlink(
        &self,
        kind: Kind,
        path: &str,
        tag: &str,
    ) -> Result<Option<String>, String> {
        let tree = self.tree(kind, tag);
        let entries = match tree.as_ref() {
            Ok(entries) => entries,
            Err(e) => return Err(e.clone()),
        };
        let Some((mode, sha)) = entries.get(path) else {
            return Ok(None);
        };
        if mode != SYMLINK_MODE {
            return Ok(None);
        }
        let text = self.gh(
            "resync_waiver.upstream_link",
            AccessIntent::Read,
            &[
                "api",
                "-H",
                "Accept: application/vnd.github.raw+json",
                &format!("repos/{}/git/blobs/{sha}", kind.upstream()),
            ],
        )?;
        Ok(Some(text))
    }

    fn upstream_text(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String> {
        let got = self.gh(
            "resync_waiver.upstream_text",
            AccessIntent::Read,
            &[
                "api",
                "-H",
                "Accept: application/vnd.github.raw",
                &format!("repos/{}/contents/{}?ref={tag}", kind.upstream(), encode_path(path)),
            ],
        );
        match got {
            Ok(raw) => Ok(Some(raw)),
            // Absent, as a tag that ships no such file; anything else is unreadable.
            Err(e) if e.contains("404") || e.contains("Not Found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn repo_text(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        let op = if path == crate::resync_pin::IGNORE_FILE {
            "resync_waiver.resync_ignore"
        } else {
            "resync_waiver.repo_text"
        };
        let got = self.gh(
            op,
            AccessIntent::Read,
            &[
                "api",
                "-H",
                "Accept: application/vnd.github.raw",
                &format!("repos/{}/contents/{}?ref={sha}", self.nwo, encode_path(path)),
            ],
        );
        match got {
            Ok(raw) => Ok(Some(raw)),
            // Absent, as a file the PR adds is at its base; anything else is unreadable.
            Err(e) if e.contains("404") || e.contains("Not Found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn repo_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        let got = self.json(
            "resync_waiver.repo_blob",
            &format!("repos/{}/contents/{}?ref={sha}", self.nwo, encode_path(path)),
        );
        match got {
            Ok(v) => Ok((v["type"].as_str() == Some("file"))
                .then(|| v["sha"].as_str().map(str::to_string))
                .flatten()),
            Err(e) if e.contains("404") || e.contains("Not Found") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Read from `git/trees`, never from `contents`: the latter follows a
    /// symlink and reports it as a `file` (`.loom/docs/*.md` in this very
    /// repo), which is the one case this read exists to tell apart. The
    /// commit's own tree is the root; each directory on the way down is one
    /// listing, so a removal costs `1 + depth` small reads.
    fn repo_mode(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        tree_mode(path, sha, |tree| {
            self.json("resync_waiver.repo_mode", &format!("repos/{}/git/trees/{tree}", self.nwo))
        })
    }
}

/// Follow the tagged or base tree one directory at a time. Only a complete
/// listing that omits the next path component proves absence. In particular,
/// an HTTP 404 for the tree itself tells us nothing about its entries.
fn tree_mode(
    path: &str,
    root: &str,
    mut read_tree: impl FnMut(&str) -> Result<Value, String>,
) -> Result<Option<String>, String> {
    #[derive(serde::Deserialize)]
    struct Listing {
        truncated: bool,
        tree: Vec<Entry>,
    }

    #[derive(serde::Deserialize)]
    struct Entry {
        path: String,
        mode: String,
        #[serde(rename = "type")]
        kind: String,
        sha: String,
    }

    let mut tree = root.to_string();
    let mut parts = path.split('/').peekable();
    while let Some(name) = parts.next() {
        if name.is_empty() {
            return Err("empty tree path component".into());
        }
        let listing: Listing =
            serde_json::from_value(read_tree(&tree)?).map_err(|e| e.to_string())?;
        if listing.truncated {
            return Err("incomplete git tree listing".into());
        }
        let Some(entry) = listing.tree.into_iter().find(|e| e.path == name) else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some(entry.mode));
        }
        if entry.kind != "tree" || entry.sha.is_empty() {
            return Err(format!("cannot traverse tree entry {name}"));
        }
        tree = entry.sha;
    }
    Err("empty tree path".into())
}

/// Only a successful snapshot for the requested commit can authorize a waiver.
fn wait_checks_verdict(head: &str, success: bool, stdout: &[u8]) -> Checks {
    let text = String::from_utf8_lossy(stdout);
    match text.trim() {
        "" => Checks::NotGreen("no verdict from wait-checks".into()),
        line if success && line.strip_prefix("LOOM-CHECKS-GREEN ") == Some(head) => Checks::Green,
        line => Checks::NotGreen(line.into()),
    }
}

impl Landing for Gh<'_> {
    fn supports_base_pin(&self) -> bool {
        // An installed helper accepting two flags cannot add a base
        // precondition to GitHub's head-only PR merge endpoint.
        false
    }

    fn checks(&self, _number: u32, head: &str) -> Checks {
        let Ok(exe) = std::env::current_exe() else {
            return Checks::NotGreen("cannot locate loom-daemon".to_string());
        };
        let mut cmd = Command::new(exe);
        cmd.args([
            "forge",
            "wait-checks",
            head,
            "--repo",
            self.nwo,
            "--timeout",
            "0",
        ])
        .current_dir(self.root);
        match output_tracked("workspace_resync_waiver_checks", &mut cmd) {
            Ok(out) => wait_checks_verdict(head, out.status.success(), &out.stdout),
            Err(e) => Checks::NotGreen(format!("wait-checks failed: {e}")),
        }
    }

    fn labels(&self, number: u32) -> Result<Vec<String>, String> {
        let v = self.json(
            "resync_waiver.labels",
            &format!("repos/{}/issues/{number}/labels?per_page=100", self.nwo),
        )?;
        Ok(v.as_array()
            .ok_or("labels: not a list")?
            .iter()
            .filter_map(|l| l["name"].as_str().map(str::to_string))
            .collect())
    }

    fn relabel(&self, number: u32, add: &[&str], remove: &[&str]) -> Result<(), String> {
        for label in add {
            self.gh(
                "resync_waiver.add_label",
                AccessIntent::Write,
                &[
                    "api",
                    "-X",
                    "POST",
                    &format!("repos/{}/issues/{number}/labels", self.nwo),
                    "-f",
                    &format!("labels[]={label}"),
                ],
            )?;
        }
        for label in remove {
            self.gh(
                "resync_waiver.remove_label",
                AccessIntent::Write,
                &[
                    "api",
                    "-X",
                    "DELETE",
                    &format!(
                        "repos/{}/issues/{number}/labels/{}",
                        self.nwo,
                        label.replace(':', "%3A")
                    ),
                ],
            )?;
        }
        Ok(())
    }

    fn comment(&self, number: u32, body: &str) -> Result<(), String> {
        self.gh(
            "resync_waiver.comment",
            AccessIntent::Write,
            &[
                "api",
                "-X",
                "POST",
                &format!("repos/{}/issues/{number}/comments", self.nwo),
                "-f",
                &format!("body={body}"),
            ],
        )
        .map(|_| ())
    }

    fn merge(
        &self,
        number: u32,
        head: &str,
        required_base: Option<&str>,
    ) -> Result<MergeOutcome, String> {
        if required_base.is_some() {
            return Err(crate::merge_pr::merge_exec::BASE_PIN_UNSUPPORTED.to_string());
        }
        merge_with_script(self.root, self.nwo, number, head, || {
            self.json("resync_waiver.landed_head", &format!("repos/{}/pulls/{number}", self.nwo))
        })
    }
}

fn merge_with_script(
    root: &Path,
    nwo: &str,
    number: u32,
    head: &str,
    read_pr: impl FnOnce() -> Result<Value, String>,
) -> Result<MergeOutcome, String> {
    let script = root.join(".loom/scripts/merge-pr.sh");
    if !script.is_file() {
        return Err("the repo has no .loom/scripts/merge-pr.sh".to_string());
    }
    let receipt = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let out = Command::new(script)
        .env("LOOM_MERGE_WRITE_RECEIPT", receipt.path())
        .args([&number.to_string(), "--expected-head", head])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    // Read the terminal state even on helper failure: cleanup can fail
    // after a merge, or another actor can win the race on the same head.
    let pr = read_pr()?;
    let ack = serde_json::from_reader(receipt.as_file()).unwrap_or(Value::Null);
    match confirm_landing(nwo, number, head, &pr, &ack)? {
        Some(outcome) => Ok(outcome),
        None if out.status.success() => Err("merge-pr.sh returned with the PR still open".into()),
        None => Err(String::from_utf8_lossy(&out.stderr)
            .lines()
            .last()
            .unwrap_or("non-zero exit")
            .into()),
    }
}

/// A successful pinned PUT and the resulting merge commit establish who
/// landed this head. Older helpers and concurrent merges have no such receipt.
fn confirm_landing(
    repo: &str,
    number: u32,
    head: &str,
    pr: &Value,
    ack: &Value,
) -> Result<Option<MergeOutcome>, String> {
    match pr_state(pr)? {
        PrState::Open => Ok(None),
        PrState::Closed => Ok(Some(MergeOutcome::Terminal("PR is closed".into()))),
        PrState::Merged => {
            let commit = github_commit_sha(&pr["merge_commit_sha"]);
            let applied = pr["head"]["sha"] == head
                && ack["repo"] == repo
                && ack["pr"] == number
                && ack["head"] == head
                && commit.is_some_and(|sha| ack["commit"] == sha);
            Ok(Some(if applied {
                MergeOutcome::Applied
            } else {
                MergeOutcome::Terminal(
                    "PR is merged without a matching waiver write receipt".into(),
                )
            }))
        }
    }
}

/// The production `waive` hook.
pub fn waive(root: &Path, nwo: &str, number: u32) -> Waived {
    let mode = match resolve_merge_mode(root) {
        Ok(mode) => mode.mode,
        Err(err) => return Waived::Lane(format!("merge mode unreadable: {err}")),
    };
    // The label, comment and merge below are daemon forge writes: scoped by
    // `write_scope` (#9548) here too, not only by the pass that calls this.
    if !crate::write_scope::gate_repo_with(
        root,
        nwo,
        &crate::write_scope::default_gh(),
        "resync waiver landing (#13487)",
    ) {
        return Waived::Held("the write scope does not allow this repo".to_string());
    }
    let gh = Gh::new(root, nwo);
    waiver::land(&gh, &gh, number, mode)
}

/// `loom-daemon forge resync-waiver <PR> [--repo OWNER/REPO]`: the proof for
/// Champion's `resync_waiver_eval` (#13487). Exit 0 prints
/// `RESYNC_WAIVER=ELIGIBLE`, the tag, the proven head and base SHAs, and one
/// `RESYNC_WAIVER_RECORD=<path>: <sha>` line per checked blob. A
/// newly mapped Repo Skills reference is content-only (exit 3,
/// `RESYNC_WAIVER=CONTENT_VERIFIED`, with the same evidence). A failed proof
/// exits 1 with `RESYNC_WAIVER=NOT_ELIGIBLE` and the reason on
/// stderr. Callers treat any non-zero exit as `NOT ELIGIBLE`. With `strict`
/// (#13668) it runs the daemon's landing proof instead, read-only: no label,
/// comment or merge is written. A removal the strict proof admits
/// (#16535) is printed as `RESYNC_WAIVER_REMOVED=<path>`, never as a record
/// line: it is byte-identical to nothing.
pub fn cli(pr: u32, repo: Option<&str>, strict: bool) -> i32 {
    let root = std::env::current_dir().unwrap_or_default();
    let nwo = match repo {
        Some(r) => r.to_string(),
        None => {
            let probe = Gh::new(&root, "");
            match probe.gh(
                "resync_waiver.repo_view",
                AccessIntent::Read,
                &[
                    "repo",
                    "view",
                    "--json",
                    "nameWithOwner",
                    "--jq",
                    ".nameWithOwner",
                ],
            ) {
                Ok(out) if out.trim().contains('/') => out.trim().to_string(),
                _ => {
                    println!("RESYNC_WAIVER=NOT_ELIGIBLE");
                    eprintln!("repo unreadable");
                    return 1;
                }
            }
        }
    };
    let gh = Gh::new(&root, &nwo);
    let verdict = if strict {
        waiver::evaluate_strict(&gh, pr)
    } else {
        waiver::evaluate(&gh, pr)
    };
    match verdict {
        waiver::Verdict::Eligible {
            tag,
            head,
            base,
            requires_base_pin,
            record,
            gate_paths_included,
            retired_removed,
            ..
        } => {
            if requires_base_pin {
                println!("RESYNC_WAIVER=CONTENT_VERIFIED");
            } else {
                println!("RESYNC_WAIVER=ELIGIBLE");
                println!("RESYNC_WAIVER_PIN=head");
            }
            println!("RESYNC_WAIVER_TAG={tag}");
            println!("RESYNC_WAIVER_HEAD={head}");
            println!("RESYNC_WAIVER_BASE={base}");
            println!("RESYNC_WAIVER_GATE_PATHS_INCLUDED={gate_paths_included}");
            for (path, sha) in record {
                println!("RESYNC_WAIVER_RECORD={path}: {sha}");
            }
            for path in retired_removed {
                println!("RESYNC_WAIVER_REMOVED={path}");
            }
            if requires_base_pin {
                eprintln!("{}", crate::merge_pr::merge_exec::BASE_PIN_UNSUPPORTED);
                3
            } else {
                0
            }
        }
        waiver::Verdict::NotEligible(why) => {
            println!("RESYNC_WAIVER=NOT_ELIGIBLE");
            eprintln!("{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tree_mode;
    use serde_json::json;

    #[test]
    fn waiver_accepts_only_a_successful_green_snapshot_for_the_proven_head() {
        use super::{wait_checks_verdict, Checks};
        let green = b"LOOM-CHECKS-GREEN aaaa\n";
        assert_eq!(wait_checks_verdict("aaaa", true, green), Checks::Green);
        for (success, out) in [
            (false, green.as_slice()),
            (true, b"LOOM-CHECKS-GREEN bbbb"),
            (true, b"LOOM-CHECKS-GREEN"),
            (true, b"LOOM-CHECKS-NONE aaaa"),
            (true, b""),
        ] {
            assert!(matches!(wait_checks_verdict("aaaa", success, out), Checks::NotGreen(_)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn github_delegates_only_head_pinned_releases_to_the_installed_helper() {
        use super::{Gh, Landing};
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let gh = Gh::new(root.path(), "owner/repo");
        let scripts = root.path().join(".loom/scripts");
        fs::create_dir_all(&scripts).unwrap();
        let helper = scripts.join("merge-pr.sh");
        // Execute the installed helper with an older merge loop. Its generic
        // success line can also follow a failed PUT and a concurrent merge.
        fs::write(
            &helper,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > args\necho 'PR #7 merged successfully'\n",
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let args = root.path().join("args");
        assert!(gh.merge(7, "evaluated", Some("base")).is_err());
        assert!(!args.exists());
        let merged =
            || Ok(json!({"merged": true, "head":{"sha":"evaluated"}, "merge_commit_sha":"merged"}));
        let outcome =
            super::merge_with_script(root.path(), "owner/repo", 7, "evaluated", merged).unwrap();
        assert!(matches!(outcome, super::MergeOutcome::Terminal(_)));
        assert_eq!(fs::read_to_string(args).unwrap(), "7\n--expected-head\nevaluated\n");
    }

    #[test]
    fn waiver_receipt_binds_the_write_to_the_pr_head_and_merge_commit() {
        let commit = "6dcb09b5b57875f334f61aebed695e2e4193db5e";
        let merged = json!({"merged":true,"head":{"sha":"evaluated"},"merge_commit_sha":commit});
        let ack = json!({"repo":"owner/repo","pr":7,"head":"evaluated","commit":commit});
        let check = |pr: &serde_json::Value, ack: &serde_json::Value| {
            super::confirm_landing("owner/repo", 7, "evaluated", pr, ack)
        };
        assert_eq!(check(&merged, &ack), Ok(Some(super::MergeOutcome::Applied)));
        for (field, other) in [
            ("repo", json!("another/repo")),
            ("pr", json!(8)),
            ("head", json!("other")),
            ("commit", json!("other")),
        ] {
            let mut wrong = ack.clone();
            wrong[field] = other;
            assert!(matches!(check(&merged, &wrong), Ok(Some(super::MergeOutcome::Terminal(_)))));
        }
        assert!(matches!(
            check(&json!({"merged":true,"head":{"sha":"other"},"merge_commit_sha":commit}), &ack),
            Ok(Some(super::MergeOutcome::Terminal(_)))
        ));
        assert_eq!(check(&json!({"state":"open","merged":false}), &ack), Ok(None));
        assert!(matches!(
            check(&json!({"state":"closed","merged":false}), &ack),
            Ok(Some(super::MergeOutcome::Terminal(_)))
        ));
        assert!(check(&json!({}), &ack).is_err());
    }

    #[test]
    fn release_tree_distinguishes_a_missing_path_from_any_present_entry() {
        let root = json!({"truncated": false, "tree": [
            {"path": "defaults", "type": "tree", "mode": "040000", "sha": "subtree"}
        ]});
        let payload = json!({"truncated": false, "tree": [
            {"path": "scripts", "type": "tree", "mode": "040000", "sha": "scripts-tree"},
            {"path": "file", "type": "blob", "mode": "100644", "sha": "blob"},
            {"path": "link", "type": "blob", "mode": "120000", "sha": "symlink"},
            {"path": "submodule", "type": "commit", "mode": "160000", "sha": "commit"}
        ]});
        for (path, expected) in [
            ("defaults/absent", None),
            ("missing/ancestor/leaf", None),
            ("defaults/scripts", Some("040000")),
            ("defaults/file", Some("100644")),
            ("defaults/link", Some("120000")),
            ("defaults/submodule", Some("160000")),
        ] {
            let mode = tree_mode(path, "v1.2.3", |tree| match tree {
                "v1.2.3" => Ok(root.clone()),
                "subtree" => Ok(payload.clone()),
                _ => Err(format!("unexpected tree {tree}")),
            })
            .unwrap();
            assert_eq!(mode.as_deref(), expected, "{path}");
        }
    }

    #[test]
    fn incomplete_malformed_and_failed_tree_reads_cannot_prove_absence() {
        for listing in [
            json!([]),
            json!({}),
            json!({"tree": []}),
            json!({"truncated": true, "tree": []}),
            json!({"truncated": false, "tree": [{"path": "old", "mode": "100644", "sha": "blob"}]}),
            json!({"truncated": false, "tree": [{"path": "old", "mode": "100644", "type": "blob"}]}),
        ] {
            assert!(tree_mode("old", "tag", |_| Ok(listing.clone())).is_err(), "{listing}");
        }
        assert!(tree_mode("old", "tag", |_| Err("HTTP 404".into())).is_err());
    }

    #[test]
    fn a_pin_list_below_a_directory_symlink_is_not_absent() {
        let root = json!({"truncated": false, "tree": [
            {"path": ".repo", "mode": "120000", "type": "blob", "sha": "link"}
        ]});
        let result = tree_mode(".repo/resync-ignore", "base", |_| Ok(root.clone()));
        assert_eq!(result, Err("cannot traverse tree entry .repo".into()));
    }
}
