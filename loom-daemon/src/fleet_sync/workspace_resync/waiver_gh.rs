//! The `gh`-backed [`Source`] and [`Landing`] for the daemon's own resync
//! landing (#13487). Thin on purpose: the rules are in [`super::waiver`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;

use super::waiver::{self, Checks, File, Kind, Landing, Pr, ReadFailure, Source, Waived};
use crate::cmd_out::Unavailable;
use crate::forge_listing::parse_http_response;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::self_spawn_log::output_tracked;

/// Per-call deadline for one `gh` request.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// The `mode` the tree API gives a symlink.
const SYMLINK_MODE: &str = "120000";

const ACCEPT_RAW: &str = "Accept: application/vnd.github.raw";

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
}

#[derive(serde::Deserialize)]
struct MatchingRef {
    #[serde(rename = "ref")]
    name: String,
    // The API returns objects. Ignore their other fields and reject positional arrays.
    #[serde(flatten)]
    _metadata: serde::de::IgnoredAny,
}

/// One upstream tree at a tag: path -> (`mode`, blob SHA).
type Tree = Result<HashMap<String, (String, String)>, String>;

fn unavailable(error: Unavailable) -> ReadFailure {
    match error {
        Unavailable::Shed { .. } => ReadFailure::ReaderShed,
        Unavailable::TimedOut { .. } => ReadFailure::TimedOut,
        _ => ReadFailure::Unavailable,
    }
}

fn invalid_json(error: serde_json::Error) -> ReadFailure {
    ReadFailure::InvalidJson {
        line: error.line(),
        column: error.column(),
    }
}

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
    fn output(
        &self,
        op: &'static str,
        intent: AccessIntent,
        args: &[&str],
    ) -> Result<Output, Unavailable> {
        let inv = GhInvocation::new(Operation::new(op), intent, GhTarget::None, GH_TIMEOUT)
            .args(args)
            .current_dir(self.root);
        let inv = if intent == AccessIntent::Read {
            inv.reader_only()
        } else {
            inv
        };
        inv.run().into_result()
    }

    fn gh(&self, op: &'static str, intent: AccessIntent, args: &[&str]) -> Result<String, String> {
        let out = self.output(op, intent, args).map_err(|e| {
            if intent == AccessIntent::Read {
                unavailable(e).to_string()
            } else {
                format!("gh ({op}): {e}")
            }
        })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else if intent == AccessIntent::Read {
            Err(ReadFailure::Unavailable.to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// A read whose bytes are used as committed: a pin file or a link target.
    /// Undecodable output is an error, never replaced (which would rename the
    /// path a link points at).
    fn gh_utf8(&self, op: &'static str, args: &[&str]) -> Result<String, String> {
        let out = self
            .output(op, AccessIntent::Read, args)
            .map_err(|e| unavailable(e).to_string())?;
        if !out.status.success() {
            return Err(ReadFailure::Unavailable.to_string());
        }
        String::from_utf8(out.stdout).map_err(|_| ReadFailure::InvalidUtf8.to_string())
    }

    /// Read one complete response using the HTTP status emitted by `gh api --include`.
    /// Only the forge's 404 establishes absence. Routing and decoding errors propagate.
    fn optional_get(
        &self,
        op: &'static str,
        path: &str,
        accept: &str,
    ) -> Result<Option<String>, ReadFailure> {
        let out = self
            .output(op, AccessIntent::Read, &["api", "--include", "-H", accept, path])
            .map_err(unavailable)?;
        let raw = std::str::from_utf8(&out.stdout).map_err(|_| ReadFailure::InvalidUtf8)?;
        let response = parse_http_response(raw)
            .filter(|_| raw.contains("\r\n\r\n") || raw.contains("\n\n"))
            .ok_or(ReadFailure::IncompleteResponse)?;
        if response.gateway.refusal.is_some() {
            return Err(ReadFailure::GatewayRefused(response.status));
        }
        match (out.status.code(), response.status) {
            (Some(1), 404) => Ok(None),
            (Some(0), 200) if response.next_page => Err(ReadFailure::MorePages),
            (Some(0), 200) => Ok(Some(response.body)),
            _ => Err(ReadFailure::Http(response.status)),
        }
    }

    fn optional_json<T: serde::de::DeserializeOwned>(
        &self,
        op: &'static str,
        path: &str,
    ) -> Result<Option<T>, ReadFailure> {
        self.optional_get(op, path, "Accept: application/vnd.github+json")?
            .map(|body| serde_json::from_str(&body))
            .transpose()
            .map_err(invalid_json)
    }

    fn json(&self, op: &'static str, path: &str) -> Result<Value, String> {
        serde_json::from_str(&self.gh(op, AccessIntent::Read, &["api", path])?)
            .map_err(|e| invalid_json(e).to_string())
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

impl Gh<'_> {
    fn read_tree(&self, tree: &str) -> Result<Value, String> {
        self.json("resync_waiver.repo_mode", &format!("repos/{}/git/trees/{tree}", self.nwo))
    }

    fn read_blob(&self, oid: &str) -> Result<String, String> {
        self.gh_utf8(
            "resync_waiver.resync_ignore",
            &[
                "api",
                "-H",
                "Accept: application/vnd.github.raw+json",
                &format!("repos/{}/git/blobs/{oid}", self.nwo),
            ],
        )
    }

    fn hook_entry(&self, path: &str, sha: &str) -> Result<Option<TreeEntry>, String> {
        linked_entry(sha, path, false, |tree| self.read_tree(tree), |oid| self.read_blob(oid))
    }
}

impl Source for Gh<'_> {
    fn pr(&self, number: u32) -> Result<Pr, String> {
        let v = self.json("resync_waiver.pr", &format!("repos/{}/pulls/{number}", self.nwo))?;
        Ok(Pr {
            title: v["title"].as_str().ok_or("no title")?.to_string(),
            head_sha: v["head"]["sha"].as_str().ok_or("no head")?.to_string(),
            base_sha: v["base"]["sha"].as_str().unwrap_or_default().to_string(),
            base_ref: v["base"]["ref"].as_str().unwrap_or_default().to_string(),
            changed_files: usize::try_from(v["changed_files"].as_u64().ok_or("no count")?)
                .map_err(|e| e.to_string())?,
        })
    }

    fn base_tip(&self, base_ref: &str) -> Result<String, String> {
        let path = format!("repos/{}/git/ref/heads/{}", self.nwo, encode_path(base_ref));
        let v = self.json("resync_waiver.base_tip", &path)?;
        v["object"]["sha"]
            .as_str()
            .filter(|sha| !sha.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "no branch tip".to_string())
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
            .map_err(|e| invalid_json(e).to_string())?;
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
                ACCEPT_RAW,
                &format!("repos/{}/contents/{}?ref={sha}", self.nwo, kind.meta_path()),
            ],
        )
    }

    /// A fresh reader can prove absence from a successful matching-refs list.
    /// An exact-ref 404 would require prior evidence that the reader can see
    /// the upstream git API. Both annotated and lightweight tags have a ref.
    fn tag_exists(&self, kind: Kind, tag: &str) -> Result<bool, ReadFailure> {
        let path = format!("repos/{}/git/matching-refs/tags/{tag}", kind.upstream());
        let refs: Vec<MatchingRef> = self
            .optional_json("resync_waiver.tag", &path)?
            .ok_or(ReadFailure::Http(404))?;
        let exact = format!("refs/tags/{tag}");
        let mut found = false;
        for MatchingRef { name, .. } in refs {
            if !name.starts_with(&exact) {
                return Err(ReadFailure::InvalidRef);
            }
            // Use Git's full ref syntax. The exact prefix check above
            // ensures the argument is a fully qualified refs/tags/ name.
            let checked = crate::git_utils::git_run(self.root, &["check-ref-format", &name])
                .map_err(|_| ReadFailure::RefValidationFailed)?;
            if !checked.status.success() {
                return Err(ReadFailure::InvalidRef);
            }
            found |= name == exact;
        }
        Ok(found)
    }

    /// The forge's 404 means no published release carries the tag. A reader
    /// the facade cannot take at its word on that 404 sheds the read, which
    /// is unresolved, as is a reply without the release's fields.
    fn release_published(&self, kind: Kind, tag: &str) -> Result<bool, ReadFailure> {
        let path = format!("repos/{}/releases/tags/{tag}", kind.upstream());
        let release: Option<Release> = self.optional_json("resync_waiver.release", &path)?;
        Ok(release.is_some_and(|r| r.tag_name == tag && !r.draft))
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
        let text = self.gh_utf8(
            "resync_waiver.upstream_link",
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
        self.optional_get(
            "resync_waiver.upstream_text",
            &format!("repos/{}/contents/{}?ref={tag}", kind.upstream(), encode_path(path)),
            ACCEPT_RAW,
        )
        .map_err(|e| e.to_string())
    }

    fn repo_text(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        if path == crate::resync_pin::IGNORE_FILE {
            return pin_blob(sha, |tree| self.read_tree(tree), |oid| self.read_blob(oid))?
                .map(|oid| self.read_blob(&oid))
                .transpose();
        }
        self.optional_get(
            "resync_waiver.repo_text",
            &format!("repos/{}/contents/{}?ref={sha}", self.nwo, encode_path(path)),
            ACCEPT_RAW,
        )
        .map_err(|e| e.to_string())
    }

    fn repo_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        let v: Option<Value> = self
            .optional_json(
                "resync_waiver.repo_blob",
                &format!("repos/{}/contents/{}?ref={sha}", self.nwo, encode_path(path)),
            )
            .map_err(|e| e.to_string())?;
        Ok(v.filter(|v| v["type"].as_str() == Some("file"))
            .and_then(|v| v["sha"].as_str().map(str::to_owned)))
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

    fn hook_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        Ok(self
            .hook_entry(path, sha)?
            .filter(|e| e.kind == "blob")
            .map(|e| e.sha))
    }

    fn hook_mode(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        Ok(self.hook_entry(path, sha)?.map(|e| e.mode))
    }
}

#[derive(serde::Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

fn tree_entry(listing: Value, name: &str) -> Result<Option<TreeEntry>, String> {
    #[derive(serde::Deserialize)]
    struct Listing {
        truncated: bool,
        tree: Vec<TreeEntry>,
    }
    let listing: Listing =
        serde_json::from_value(listing).map_err(|e| invalid_json(e).to_string())?;
    if listing.truncated {
        return Err("incomplete git tree listing".into());
    }
    Ok(listing.tree.into_iter().find(|e| e.path == name))
}

/// Resolve `path` inside the given commit, like Git's
/// `cat-file --follow-symlinks`. A link among the parent directories is
/// always followed; the leaf only with `follow_leaf`.
fn linked_entry(
    root: &str,
    path: &str,
    follow_leaf: bool,
    mut read_tree: impl FnMut(&str) -> Result<Value, String>,
    mut read_link: impl FnMut(&str) -> Result<String, String>,
) -> Result<Option<TreeEntry>, String> {
    let mut dirs = vec![root.to_string()];
    // Only components introduced by a link must exist. Once a linked .loom
    // directory resolves, its listing can still omit the optional leaf.
    let mut pending: Vec<_> = path
        .rsplit('/')
        .map(|name| (name.to_owned(), false))
        .collect();
    let mut links = 0;
    while let Some((name, required)) = pending.pop() {
        match name.as_str() {
            "" | "." => continue,
            ".." => {
                if dirs.len() == 1 {
                    return Err(format!("{path}: symlink leaves the commit tree"));
                }
                dirs.pop();
                continue;
            }
            _ => {}
        }
        let tree = dirs.last().expect("root tree is always in the stack");
        let Some(entry) = tree_entry(read_tree(tree)?, &name)? else {
            return if required {
                Err(format!("{path}: symlink is dangling"))
            } else {
                Ok(None)
            };
        };
        if entry.sha.is_empty() {
            return Err(format!("git tree entry {name} lacks an object ID"));
        }
        if pending.is_empty() && !(follow_leaf && entry.mode == SYMLINK_MODE) {
            return Ok(Some(entry));
        }
        match (entry.kind.as_str(), entry.mode.as_str()) {
            ("tree", "040000") => dirs.push(entry.sha),
            ("blob", SYMLINK_MODE) => {
                links += 1;
                if links > 40 {
                    return Err(format!("{path}: too many symlinks"));
                }
                let target = read_link(&entry.sha)?;
                if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                    return Err(format!("{path}: symlink has an invalid target"));
                }
                pending.extend(target.rsplit('/').map(|name| (name.to_owned(), true)));
            }
            _ => return Err(format!("cannot traverse tree entry {name}")),
        }
    }
    Err(format!("{path}: does not resolve to a tree entry"))
}

/// The committed pin file's blob. Only a regular file supplies pin contents.
fn pin_blob(
    root: &str,
    read_tree: impl FnMut(&str) -> Result<Value, String>,
    read_link: impl FnMut(&str) -> Result<String, String>,
) -> Result<Option<String>, String> {
    match linked_entry(root, crate::resync_pin::IGNORE_FILE, true, read_tree, read_link)? {
        None => Ok(None),
        Some(e) if e.kind == "blob" && matches!(e.mode.as_str(), "100644" | "100755") => {
            Ok(Some(e.sha))
        }
        Some(_) => Err("pin file does not resolve to a regular file".into()),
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
    let mut tree = root.to_string();
    let mut parts = path.split('/').peekable();
    while let Some(name) = parts.next() {
        if name.is_empty() {
            return Err("empty tree path component".into());
        }
        let Some(entry) = tree_entry(read_tree(&tree)?, name)? else {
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

impl Landing for Gh<'_> {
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
        let out = output_tracked("workspace_resync_waiver_checks", &mut cmd);
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        match text.as_deref().map(str::trim) {
            Ok(t) if t.starts_with("LOOM-CHECKS-GREEN") => Checks::Green,
            Ok(t) if !t.is_empty() => Checks::NotGreen(t.to_string()),
            _ => Checks::NotGreen("no verdict from wait-checks".to_string()),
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
        let path = format!("repos/{}/issues/{number}/comments", self.nwo);
        let field = format!("body={body}");
        let op = Operation::new("resync_waiver.comment");
        let inv = GhInvocation::new(op, AccessIntent::Write, GhTarget::None, GH_TIMEOUT)
            .args(["api", "-X", "POST", &path, "-f", &field])
            .current_dir(self.root);
        // It records a merge already made: held, it is owed (#18046).
        let out = crate::gh_invocation::owed::run(inv)
            .into_result()
            .map_err(|e| format!("gh (resync_waiver.comment): {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn merge(&self, number: u32, head: &str) -> Result<(), String> {
        let script = self.root.join(".loom/scripts/merge-pr.sh");
        if !script.is_file() {
            return Err("the repo has no .loom/scripts/merge-pr.sh".to_string());
        }
        let out = Command::new(script)
            .args([&number.to_string(), "--expected-head", head])
            .current_dir(self.root)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(err.lines().last().unwrap_or("non-zero exit").to_string())
        }
    }
}

/// The production `waive` hook.
pub fn waive(root: &Path, nwo: &str, number: u32) -> Waived {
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
    waiver::land(&gh, &gh, number)
}

/// `loom-daemon forge resync-waiver <PR> [--repo OWNER/REPO]`: the proof for
/// Champion's `resync_waiver_eval` (#13487). Exit 0 prints
/// `RESYNC_WAIVER=ELIGIBLE`, `RESYNC_WAIVER_TAG=<tag>` and one
/// `RESYNC_WAIVER_RECORD=<path>: <sha>` line per kept-set file; any other
/// outcome exits 1 with `RESYNC_WAIVER=NOT_ELIGIBLE` and a public
/// `RESYNC_WAIVER_REASON=` line. The reason is also printed on stderr for
/// CLI users; comment writers consume only the explicit stdout field.
/// Callers treat any non-zero exit as `NOT ELIGIBLE`. With `strict`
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
                    println!("RESYNC_WAIVER_REASON=repo unreadable");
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
            record,
            gate_paths_included,
            retired_removed,
            ..
        } => {
            println!("RESYNC_WAIVER=ELIGIBLE");
            println!("RESYNC_WAIVER_TAG={tag}");
            println!("RESYNC_WAIVER_GATE_PATHS_INCLUDED={gate_paths_included}");
            for (path, sha) in record {
                println!("RESYNC_WAIVER_RECORD={path}: {sha}");
            }
            for path in retired_removed {
                println!("RESYNC_WAIVER_REMOVED={path}");
            }
            0
        }
        waiver::Verdict::NotEligible(why) => {
            println!("RESYNC_WAIVER=NOT_ELIGIBLE");
            // One line of proof evidence for the consumer hold comment.
            println!("RESYNC_WAIVER_REASON={}", why.lines().next().unwrap_or_default());
            eprintln!("{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{linked_entry, pin_blob, tree_mode, Gh, Source};
    use serde_json::json;
    use serial_test::serial;

    #[test]
    #[serial(loom_config_env)]
    fn an_undecodable_pin_file_or_link_target_holds() {
        use crate::gh_invocation::resolver::test_stub::GhBinGuard;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let gh = tmp.path().join("gh");
        // `.loom/resync-ignore` has the mode in `$dir/mode`; every blob read
        // answers with `$dir/blob`.
        let script = r#"#!/bin/sh
dir=$(dirname "$0")
for a in "$@"; do case "$a" in
  */git/trees/root) echo '{"truncated":false,"tree":[{"path":".loom","type":"tree","mode":"040000","sha":"loom"}]}'; exit 0 ;;
  */git/trees/loom) printf '{"truncated":false,"tree":[{"path":"resync-ignore","type":"blob","mode":"%s","sha":"pin"}]}' "$(cat "$dir/mode")"; exit 0 ;;
  */git/blobs/pin) cat "$dir/blob"; exit 0 ;;
esac; done
exit 1
"#;
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _guard = GhBinGuard::set(&gh);
        let read = |mode: &str, blob: &[u8]| {
            std::fs::write(tmp.path().join("mode"), mode).unwrap();
            std::fs::write(tmp.path().join("blob"), blob).unwrap();
            Gh::new(tmp.path(), "o/r").repo_text(crate::resync_pin::IGNORE_FILE, "root")
        };
        assert_eq!(read("100644", b"hooks/x.sh\n"), Ok(Some("hooks/x.sh\n".into())));
        for mode in ["100644", "120000"] {
            let why = read(mode, b"hooks/\xff.sh").unwrap_err();
            assert!(why.to_lowercase().contains("utf"), "{mode}: {why}");
        }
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
    fn linked_pin_directory_distinguishes_an_optional_file_from_a_dangling_link() {
        let resolve = |entries: serde_json::Value| {
            pin_blob(
                "head",
                |tree| match tree {
                    "head" => Ok(json!({"truncated": false, "tree": [
                        {"path": ".loom", "type": "blob", "mode": "120000", "sha": "dir-link"},
                        {"path": "managed", "type": "tree", "mode": "040000", "sha": "managed-tree"}
                    ]})),
                    "managed-tree" => Ok(json!({"truncated": false, "tree": entries})),
                    _ => Err(format!("unexpected tree {tree}")),
                },
                |oid| match oid {
                    "dir-link" => Ok("managed".into()),
                    "pin-link" => Ok("pins.txt".into()),
                    _ => Err(format!("unexpected link {oid}")),
                },
            )
        };
        assert_eq!(resolve(json!([])), Ok(None));
        let link =
            json!({"path": "resync-ignore", "type": "blob", "mode": "120000", "sha": "pin-link"});
        assert_eq!(resolve(json!([link])), Err(".loom/resync-ignore: symlink is dangling".into()));
        let file = json!({"path": "pins.txt", "type": "blob", "mode": "100644", "sha": "pin"});
        assert_eq!(resolve(json!([link, file])), Ok(Some("pin".into())));
    }

    #[test]
    fn committed_pin_link_requires_a_regular_target_inside_the_tree() {
        let read_tree = |tree: &str| match tree {
            "head" => Ok(json!({"truncated": false, "tree": [
                {"path": ".loom", "type": "tree", "mode": "040000", "sha": "loom-tree"},
                {"path": "config", "type": "tree", "mode": "040000", "sha": "config-tree"}
            ]})),
            "loom-tree" => Ok(json!({"truncated": false, "tree": [
                {"path": "resync-ignore", "type": "blob", "mode": "120000", "sha": "pin-link"}
            ]})),
            "config-tree" => Ok(json!({"truncated": false, "tree": [
                {"path": "pins.txt", "type": "blob", "mode": "100644", "sha": "pin-file"}
            ]})),
            _ => Err(format!("unexpected tree {tree}")),
        };
        let resolve = |target: &str| {
            pin_blob("head", read_tree, |oid| {
                assert_eq!(oid, "pin-link");
                Ok(target.into())
            })
        };
        assert_eq!(resolve("../config/pins.txt"), Ok(Some("pin-file".into())));
        for target in [
            "../config",
            "../config/missing",
            "/config/pins.txt",
            "../../config/pins.txt",
            "resync-ignore",
        ] {
            assert!(resolve(target).is_err(), "{target}");
        }
    }

    #[test]
    fn a_hook_under_a_linked_directory_resolves_but_its_own_link_does_not() {
        let entry = |path: &str| {
            linked_entry(
                "head",
                path,
                false,
                |tree| match tree {
                    "head" => Ok(json!({"truncated": false, "tree": [
                        {"path": ".loom", "type": "blob", "mode": "120000", "sha": "dir-link"},
                        {"path": "managed", "type": "tree", "mode": "040000", "sha": "managed"}
                    ]})),
                    "managed" => Ok(json!({"truncated": false, "tree": [
                        {"path": "hooks", "type": "tree", "mode": "040000", "sha": "hooks"}
                    ]})),
                    "hooks" => Ok(json!({"truncated": false, "tree": [
                        {"path": "a.sh", "type": "blob", "mode": "100755", "sha": "a"},
                        {"path": "l.sh", "type": "blob", "mode": "120000", "sha": "l"}
                    ]})),
                    _ => Err(format!("unexpected tree {tree}")),
                },
                |_| Ok("managed".into()),
            )
            .map(|e| e.map(|e| (e.mode, e.sha)))
        };
        let found = |mode: &str, sha: &str| Ok(Some((mode.to_string(), sha.to_string())));
        assert_eq!(entry(".loom/hooks/a.sh"), found("100755", "a"));
        assert_eq!(entry(".loom/hooks/l.sh"), found("120000", "l"));
        assert_eq!(entry(".loom/hooks/absent.sh"), Ok(None));
    }
}
