//! A shared role log identifies an OpenCode event's session, but not its launch.
//! Bind the runtime span to a fresh session at launch using OpenCode's --title.
//! Only the last event of that independently identified session can explain exit.
use super::{TraceContext, UNCLASSIFIED};
use crate::api_keys_pool::classify::{json_event_kind, EventKind};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;

fn session_title(run: &TraceContext) -> String {
    format!("Loom run {}-{}", run.trace_id.as_str(), run.span_id.as_str())
}

pub(crate) fn bind(command: &mut Command, run: &TraceContext) {
    if command.get_args().next().is_some_and(|arg| arg == "run") {
        command.arg("--title").arg(session_title(run));
    }
}

pub(super) fn terminal_class(run: &TraceContext, path: &Path) -> Option<&'static str> {
    // Bound work in the sweep reaper. Discard a partial first line rather than
    // interpreting a fragment of model or tool output as a top-level event.
    const LIMIT: u64 = 256 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let offset = file.metadata().ok()?.len().saturating_sub(LIMIT);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes).ok()?;
    let lines = std::str::from_utf8(if offset == 0 {
        &bytes
    } else {
        &bytes[bytes.iter().position(|&b| b == b'\n')? + 1..]
    })
    .ok()?;
    let mut last = BTreeMap::new();
    for line in lines.lines().rev() {
        if !line.trim_start().starts_with('{') {
            continue;
        }
        // A torn event or a native event without a session ID could be a
        // recovery by this very child. Only trust newer, intact evidence.
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            break;
        };
        let kind = match json_event_kind(&event) {
            Some(EventKind::Metadata) | None => continue,
            Some(kind) => kind,
        };
        let Some(id) = event["sessionID"].as_str().filter(|id| !id.is_empty()) else {
            break;
        };
        if last.contains_key(id) {
            continue;
        }
        // Any later model output, including a tool result quoting the error,
        // supersedes an earlier retry. Never search transcript payloads.
        let class = (kind == EventKind::Error).then(|| classify(&event["error"], line));
        last.insert(id.to_owned(), class);
    }
    if !last.values().any(Option::is_some) {
        return None;
    }
    let title = session_title(run);
    let ids = serde_json::to_string(&last.keys().collect::<Vec<_>>()).ok()?;
    let mut owned = None;
    // One indexed lookup of the candidate IDs per store. The title alone is
    // not indexed and looking up the newest row would race concurrent runs.
    const LOOKUP: &str =
        "SELECT id FROM session WHERE id IN (SELECT value FROM json_each(?1)) AND title = ?2";
    for path in crate::opencode_usage::discover_opencode_dbs(None) {
        let Ok(db) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            continue;
        };
        // No waiting behind a live writer in a terminal transition.
        if db.busy_timeout(std::time::Duration::ZERO).is_err() {
            continue;
        }
        let Ok(mut lookup) = db.prepare(LOOKUP) else {
            continue;
        };
        let Ok(rows) = lookup.query_map([&ids, &title], |row| row.get::<_, String>(0)) else {
            continue;
        };
        for id in rows {
            let id = id.ok()?;
            if owned.as_ref().is_some_and(|previous| previous != &id) {
                return None;
            }
            owned = Some(id);
        }
    }
    last.get(&owned?).copied().flatten()
}

fn classify(error: &Value, line: &str) -> &'static str {
    if diagnostic_matches(error, &|text| {
        [
            "database is locked",
            "database table is locked",
            "sqlite_busy",
            "sqlite_locked",
        ]
        .iter()
        .any(|needle| text.contains(needle))
    }) {
        "sqlite-lock"
    } else if diagnostic_matches(error, &|text| {
        text.contains("timeout") || text.contains("timed out")
    }) {
        "runtime-timeout"
    } else if error["name"] == "APIError"
        || error["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("provider."))
    {
        crate::api_keys_pool::classify::classify(line, 1).map_or("provider-error", |c| c.label())
    } else {
        UNCLASSIFIED
    }
}

// OpenCode errors can carry a structured cause or wrap it in data.message.
// Do not walk arbitrary headers, response bodies or tool/transcript fields.
fn diagnostic_matches(value: &Value, predicate: &impl Fn(&str) -> bool) -> bool {
    if let Some(text) = value.as_str() {
        return predicate(&text.to_ascii_lowercase());
    }
    ["name", "type", "code", "message", "cause", "data"]
        .iter()
        .filter_map(|key| value.get(key))
        .any(|field| diagnostic_matches(field, predicate))
}
