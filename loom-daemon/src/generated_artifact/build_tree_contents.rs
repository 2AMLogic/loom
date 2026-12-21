//! Check the contents of Cargo namespaces before treating them as disposable.
//! Cargo and build scripts can write into existing directories that also
//! contain unrelated files. A format shared with user data is ambiguous.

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
    // ELF, Rust metadata, wasm and the 64-bit Mach-O magics. An ar archive
    // can contain arbitrary files, and Cargo has no content manifest for it.
    [
        b"\x7fELF".as_slice(),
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
