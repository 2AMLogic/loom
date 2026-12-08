//! The installer rules that turn a release's table and launcher data into settings.
//! The strict resync proof checks this file at the tag before using these rules
//! to interpret its declaration. Keep rendering, upgrade and insertion logic here.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use super::{Row, Wired, Wiring, BODY, DENY, FAIL_OPEN, HOOKS, PRIOR_GENERATIONS};

/// The command a project-level `.claude/settings.json` entry runs to execute
/// `name` on `event`.
///
/// Byte-identical to `_phook_project_cmd` in
/// `scripts/install/provision-hooks.sh`, which writes the same entries from the
/// installer; a test generates every table row through both and compares.
pub(super) fn project_command(event: &str, name: &str) -> String {
    command(BODY, DENY, event, name, FAIL_OPEN.contains(&name))
}

/// Every earlier launcher command [`project_command`] emitted that
/// [`Row::converge`] upgrades in place, in [`PRIOR_GENERATIONS`]'s order.
pub(super) fn prior_project_commands(event: &str, name: &str) -> [String; PRIOR_GENERATIONS.len()] {
    PRIOR_GENERATIONS
        .map(|(body, deny)| command(body, deny, event, name, FAIL_OPEN.contains(&name)))
}

/// The `bash -c '…'` command one generation's `body` and `deny` make for
/// `event` and `name`; `fail_open` prefixes the escape hatch.
fn command(body: &str, deny: &str, event: &str, name: &str, fail_open: bool) -> String {
    // The escape hatch is exported inside the hook's own shell, so only that
    // process sees it — hook-wiring.sh's one committed exception (#10830).
    let pre = if event == "PreToolUse" && fail_open {
        "export LOOM_GUARD_WIRING_FAILOPEN=1; "
    } else {
        ""
    };
    let deny = if event == "PreToolUse" {
        deny.replace("@EVENT@", event).replace("@NAME@", name)
    } else {
        String::new()
    };
    let body = body
        .replace("@DENY@", &deny)
        .replace("@EVENT@", event)
        .replace("@NAME@", name);
    format!("bash -c '{pre}{body}'")
}

/// The bare `${CLAUDE_PROJECT_DIR}` commands pre-#15741 Loom writers emitted
/// for `name`: quoted since #6544, unquoted before. Together with
/// [`project_command`]'s and [`prior_project_commands`]'s output, the only
/// commands that count as Loom-authored.
pub(super) fn bare_forms(name: &str) -> [String; 2] {
    [
        format!("\"${{CLAUDE_PROJECT_DIR}}/.loom/hooks/{name}\""),
        format!("${{CLAUDE_PROJECT_DIR}}/.loom/hooks/{name}"),
    ]
}

/// jq's `//` alternative operator treats `null` and `false` as absent.
fn is_jq_absent(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(false))
}

fn is_wired(entries: &[Value], name: &str) -> bool {
    let marker = format!(".loom/hooks/{name}");
    entries
        .iter()
        .filter_map(|e| e.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|h| h.get("command").and_then(Value::as_str))
        .any(|c| c.contains(&marker) && !c.contains("defaults/hooks/"))
}

impl Row {
    /// The row of a release that writes the launcher `current`, a
    /// `(body, deny)`, and upgrades the generations in `priors` in place.
    pub(super) fn declaring(
        (event, matcher, name, timeout): (String, String, String, Option<u64>),
        fail_open: bool,
        current: (&str, &str),
        priors: &[(String, String)],
    ) -> Self {
        let launcher = |(body, deny): (&str, &str)| command(body, deny, &event, &name, fail_open);
        Self {
            command: launcher(current),
            priors: priors
                .iter()
                .map(|(body, deny)| launcher((body.as_str(), deny.as_str())))
                .collect(),
            event,
            matcher,
            name,
            timeout,
        }
    }

    /// Bring the Loom-authored entries for this row up to date (#13959,
    /// #15741, #16394, #16679, #16817): a bare-form or prior-launcher command
    /// is rewritten to the launcher form, and a launcher-form entry of a
    /// timeout-bearing hook gets the table's `timeout`. Returns whether
    /// anything changed. Nothing else is touched: only the row's own command,
    /// its prior generations and the two [`bare_forms`] are Loom's, so a
    /// hand-written variant that merely references the same script is left
    /// alone.
    fn converge(&self, entries: &mut [Value]) -> bool {
        let bare = bare_forms(&self.name);
        let mut changed = false;
        for hook in entries
            .iter_mut()
            .filter_map(|e| e.get_mut("hooks").and_then(Value::as_array_mut))
            .flatten()
        {
            let command = hook.get("command").and_then(Value::as_str);
            let is_bare = bare.iter().any(|b| Some(b.as_str()) == command);
            let is_prior = self.priors.iter().any(|p| Some(p.as_str()) == command);
            if command != Some(self.command.as_str()) && !is_bare && !is_prior {
                continue;
            }
            let Some(obj) = hook.as_object_mut() else {
                continue;
            };
            if is_bare || is_prior {
                obj.insert("command".to_string(), Value::String(self.command.clone()));
                changed = true;
            }
            if let Some(t) = self.timeout {
                if obj.get("timeout").and_then(Value::as_u64) != Some(t) {
                    obj.insert("timeout".to_string(), json!(t));
                    changed = true;
                }
            }
        }
        changed
    }
}

impl Wiring {
    /// The wiring compiled into this daemon: for every row of [`HOOKS`],
    /// [`project_command`]'s output and [`prior_project_commands`]'s.
    pub(crate) fn current() -> &'static Self {
        static CURRENT: OnceLock<Wiring> = OnceLock::new();
        CURRENT.get_or_init(|| Self {
            rows: HOOKS
                .iter()
                .map(|&(event, matcher, name, timeout)| Row {
                    event: event.to_string(),
                    matcher: matcher.to_string(),
                    name: name.to_string(),
                    timeout,
                    command: project_command(event, name),
                    priors: prior_project_commands(event, name).into_iter().collect(),
                })
                .collect(),
        })
    }

    /// Add the missing entries for every hook `present` reports to `text`.
    pub(crate) fn wire(&self, text: &str, present: impl Fn(&str) -> bool) -> Wired {
        let mut root: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return Wired::Unusable(format!("not valid JSON: {e}")),
        };
        let Some(obj) = root.as_object_mut() else {
            return Wired::Unusable("top level is not a JSON object".to_string());
        };
        let mut changed = false;
        for row in &self.rows {
            if !present(&row.name) {
                continue;
            }
            // jq's `// default` treats null and false as absent, so a null
            // container is initialised exactly as provision-hooks.sh does at
            // each of the three levels (`.hooks`, `.hooks[event]`, a slot's
            // `.hooks`); any other wrong type is an error there, so Unusable.
            let hooks = obj.entry("hooks").or_insert(Value::Null);
            if is_jq_absent(hooks) {
                *hooks = Value::Object(Map::new());
            }
            let Some(hooks) = hooks.as_object_mut() else {
                return Wired::Unusable("`hooks` is not an object".to_string());
            };
            let entries = hooks.entry(row.event.as_str()).or_insert(Value::Null);
            if is_jq_absent(entries) {
                *entries = Value::Array(Vec::new());
            }
            let Some(entries) = entries.as_array_mut() else {
                return Wired::Unusable(format!("`hooks.{}` is not an array", row.event));
            };
            // The release's matcher slot is selected first (by matcher alone,
            // whatever its hook list holds), and both the duplicate check and
            // the in-place upgrade are limited to it, as provision-hooks.sh's
            // `_phook_merge_one` does: a copy under another matcher neither
            // suppresses the insertion nor gets converged.
            let slot_idx = entries.iter().position(|e| {
                e.get("matcher")
                    .filter(|m| !is_jq_absent(m))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    == row.matcher
            });
            if let Some(i) = slot_idx {
                let slot = &mut entries[i];
                if let Some(o) = slot.as_object_mut() {
                    let list = o.entry("hooks").or_insert(Value::Null);
                    if is_jq_absent(list) {
                        *list = Value::Array(Vec::new());
                    }
                }
                let slot = std::slice::from_mut(slot);
                if is_wired(slot, &row.name) {
                    changed |= row.converge(slot);
                    continue;
                }
            }
            let new_hook = match row.timeout {
                Some(t) => json!({"type": "command", "command": row.command, "timeout": t}),
                None => json!({"type": "command", "command": row.command}),
            };
            let slot = slot_idx.map(|i| &mut entries[i]);
            match slot {
                Some(entry) => {
                    let list = entry
                        .as_object_mut()
                        .map(|o| o.entry("hooks").or_insert_with(|| Value::Array(Vec::new())))
                        .and_then(Value::as_array_mut);
                    match list {
                        Some(list) => list.push(new_hook),
                        None => {
                            return Wired::Unusable(format!(
                                "`hooks.{}` entry is malformed",
                                row.event
                            ));
                        }
                    }
                }
                None => entries.push(json!({"matcher": row.matcher, "hooks": [new_hook]})),
            }
            changed = true;
        }
        if !changed {
            return Wired::Unchanged;
        }
        match serde_json::to_string_pretty(&root) {
            Ok(mut s) => {
                s.push('\n');
                Wired::Changed(s)
            }
            Err(e) => Wired::Unusable(format!("cannot serialize: {e}")),
        }
    }
}

/// Add the missing entries of this daemon's wiring for every hook `present`
/// reports to `text`.
pub(crate) fn wire(text: &str, present: impl Fn(&str) -> bool) -> Wired {
    Wiring::current().wire(text, present)
}
