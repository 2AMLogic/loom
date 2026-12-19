//! Check the contents of Cargo namespaces before treating them as disposable.
//! In particular, rustdoc, Cargo subcommands and build scripts can all write
//! into existing directories that also contain unrelated files.

use std::fs;
use std::io::Read;
use std::path::Path;

/// Reject links, special files, unreadable entries and unrecognized payloads.
/// The stack avoids recursing on a directory structure we do not control.
pub(super) fn files_match(root: &Path, accepts: impl Fn(&Path, &[u8]) -> bool) -> bool {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let Ok(ty) = entry.file_type() else {
                return false;
            };
            let path = entry.path();
            if ty.is_dir() {
                if !crate::fs_util::git_metadata_absent(&path) {
                    return false;
                }
                dirs.push(path);
            } else if !ty.is_file() || !file_matches(root, &path, &accepts) {
                return false;
            }
        }
    }
    true
}

fn file_matches(root: &Path, file: &Path, accepts: &impl Fn(&Path, &[u8]) -> bool) -> bool {
    let mut header = Vec::new();
    let Ok(reader) = fs::File::open(file) else {
        return false;
    };
    reader.take(1024).read_to_end(&mut header).is_ok()
        && file
            .strip_prefix(root)
            .is_ok_and(|rel| accepts(rel, &header))
}

fn hex_digits(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn compiler_output(bytes: &[u8]) -> bool {
    // ELF, ar archives, Rust metadata, wasm and the 64-bit Mach-O magics.
    [
        b"\x7fELF".as_slice(),
        b"!<arch>\n",
        b"rust\0",
        b"\0asm",
        b"\xcf\xfa\xed\xfe",
        b"\xfe\xed\xfa\xcf",
    ]
    .iter()
    .any(|magic| bytes.starts_with(magic))
}

fn dep_info(rel: &Path, header: &[u8]) -> bool {
    // rustc names the .d file itself on the first line. Cargo's uplifted .d
    // file names the corresponding binary or library instead.
    let Some(stem) = rel.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let line = header.split(|&b| b == b'\n').next().unwrap_or_default();
    let Some(colon) = line.windows(2).position(|b| b == b": ") else {
        return false;
    };
    let Ok(target) = std::str::from_utf8(&line[..colon]) else {
        return false;
    };
    let target = Path::new(target);
    target.file_stem().is_some_and(|name| name == stem)
        || target.file_name().is_some_and(|name| name == stem)
}

fn fingerprint(name: &str, header: &[u8]) -> bool {
    if name == "invoked.timestamp" {
        return header == b"This file has an mtime of when this was started.";
    }
    let unit = name
        .strip_prefix("dep-")
        .unwrap_or(name)
        .trim_end_matches(".json");
    if ![
        "lib-",
        "bin-",
        "test-",
        "build-script-",
        "run-build-script-",
        "doc-",
        "example-",
        "bench-",
    ]
    .iter()
    .any(|prefix| unit.starts_with(prefix))
    {
        return false;
    }
    if name.starts_with("dep-") {
        return header.starts_with(b"\x01\0\0\0\xff");
    }
    if name.ends_with(".json") {
        return header.starts_with(br#"{"rustc":"#);
    }
    std::str::from_utf8(header).is_ok_and(|text| hex_digits(text, 16))
}

pub(super) fn profile_file(rel: &Path, header: &[u8]) -> bool {
    let Some(path) = rel.to_str() else {
        return false;
    };
    let Some(name) = rel.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let ext = rel.extension().and_then(|s| s.to_str());
    if let Some(inner) = path.strip_prefix(".fingerprint/") {
        return inner.split_once('/').is_some_and(|(unit, file)| {
            !file.contains('/')
                && unit
                    .rsplit_once('-')
                    .is_some_and(|(_, id)| hex_digits(id, 16))
                && fingerprint(file, header)
        });
    }
    if path.starts_with("incremental/") {
        return (name.ends_with(".o") && compiler_output(header))
            || (["dep-graph.bin", "query-cache.bin", "work-products.bin"].contains(&name)
                && header.starts_with(b"RSIC"))
            || (name.ends_with(".lock") && header.is_empty());
    }
    if path.starts_with("build/") {
        // OUT_DIR can contain arbitrary source and documents. A build script's
        // mere ability to write them does not prove that it did.
        return !path.contains("/out/")
            && name.starts_with("build-script-")
            && compiler_output(header);
    }
    if let Some((dir, file)) = path.split_once('/') {
        if !matches!(dir, "deps" | "examples") || file.contains('/') {
            return false;
        }
    } else if super::PROFILE_FILES.contains(&name) {
        return header.is_empty();
    }
    if ext == Some("d") {
        return dep_info(rel, header);
    }
    (ext.is_none() || ext.is_some_and(|ext| super::PROFILE_FILE_EXTS.contains(&ext)))
        && compiler_output(header)
}

pub(super) fn rustdoc_dir(root: &Path) -> bool {
    if !known_rustdoc_assets(&root.join("static.files")) {
        return false;
    }
    let index = root.join("crates.js");
    if !index
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
    {
        return fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_none());
    }
    let Ok(index) = fs::read_to_string(index) else {
        return false;
    };
    let crates = index
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("window.ALL_CRATES = "))
        .and_then(|list| list.strip_suffix(';'))
        .and_then(|list| serde_json::from_str::<Vec<String>>(list).ok());
    crates.is_some_and(|crates| files_match(root, |rel, header| rustdoc_file(rel, header, &crates)))
}

fn rustdoc_file(rel: &Path, header: &[u8], crates: &[String]) -> bool {
    let Some(path) = rel.to_str() else {
        return false;
    };
    let text = String::from_utf8_lossy(header);
    if path.ends_with(".html") {
        let in_crate = path
            .strip_prefix("src/")
            .unwrap_or(path)
            .split_once('/')
            .is_some_and(|(name, _)| crates.iter().any(|c| c == name));
        return (matches!(path, "help.html" | "settings.html") || in_crate)
            && text.starts_with("<!DOCTYPE html>")
            && text.contains(r#"<meta name="generator" content="rustdoc">"#);
    }
    if path.starts_with("static.files/") {
        // rustdoc_dir already verified the entire distributed bundle.
        return true;
    }
    if let Some(index) = path.strip_prefix("search.index/") {
        if index == "root.js" {
            return text.starts_with("rr_('");
        }
        return index
            .split_once('/')
            .and_then(|(_, file)| file.strip_suffix(".js"))
            .is_some_and(|id| hex_digits(id, 10))
            && text.starts_with("rd_(");
    }
    match path {
        ".lock" => header.is_empty(),
        "crates.js" => text.starts_with("window.ALL_CRATES = ["),
        "src-files.js" => text.starts_with("createSrcSidebar("),
        _ => path.ends_with("/sidebar-items.js") && text.starts_with("window.SIDEBAR_ITEMS = {"),
    }
}

/// Rustdoc ships fonts, licenses, minified scripts and styles as a single
/// immutable bundle. Verify it as a unit: neither a familiar filename nor
/// an extension distinguishes an installed resource from a user's edit.
/// Hash each sorted filename, NUL, and the SHA-256 of its complete contents.
fn known_rustdoc_assets(dir: &Path) -> bool {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    match dir.symlink_metadata() {
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) if !meta.is_dir() => return false,
        Ok(_) => {}
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut files = BTreeMap::new();
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let Ok(meta) = entry.path().symlink_metadata() else {
            return false;
        };
        if !meta.is_file() || meta.len() > 4 * 1024 * 1024 || files.len() >= 128 {
            return false;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            return false;
        };
        files.insert(entry.file_name(), Sha256::digest(bytes));
    }
    let mut hash = Sha256::new();
    for (name, digest) in files {
        hash.update(name.as_encoded_bytes());
        hash.update([0]);
        hash.update(digest);
    }
    // Untouched static.files produced by cargo doc --no-deps on the seat
    // toolchains. New or modified bundles are retained until recognized.
    matches!(
        hex::encode(hash.finalize()).as_str(),
        "2779148b0cbae60c6338a918acae8febab364937c82ca91d6cfcec6c5417ac28" // rustdoc 1.98.1
        | "bfa446e2b3a94ab6a0b1da704157f8e9e003caade0dfa97d46d3b0d2c09b40b0" // rustdoc 1.99.0
    )
}
