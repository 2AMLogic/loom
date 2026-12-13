use sha2::{Digest, Sha256};
use std::path::Path;

/// Package the standard selector, its source files and the Codex adapter in
/// their runtime layout. The test worker executable is supplied separately.
pub fn unpack(root: &Path) -> String {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    let mut archive = tar::Builder::new(Vec::new());
    for name in [
        "spawn-worker.sh",
        "spawn-codex.sh",
        "lib/locate-daemon-bin.sh",
        "lib/repo-root.sh",
    ] {
        archive
            .append_path_with_name(source.join(name), Path::new("scripts").join(name))
            .unwrap();
    }
    let bytes = archive.into_inner().unwrap();
    tar::Archive::new(bytes.as_slice()).unpack(root).unwrap();
    hex::encode(Sha256::digest(&bytes))
}
