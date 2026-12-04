#![allow(clippy::unwrap_used)]
use super::*;

/// The pin is the CLI's own version for a plain 1.x release, and the image pin
/// for everything else: the only line the image pin tracks, the only major with
/// a guarded receipt, and never a version a binding could not resolve.
#[test]
fn plugin_version_follows_a_plain_1x_cli_and_otherwise_keeps_the_image_pin() {
    for cli in ["1.18.31", "1.0.0", "1.19.6"] {
        assert_eq!(plugin_version(Some(cli)), cli, "{cli}");
    }
    for cli in [
        "2.0.10",
        "1.19.0-beta.1",
        "1.19",
        "1.19.6.1",
        "v1.18.31",
        "opencode 1.18.31",
        "1.18.31\n",
        "",
        "garbage",
    ] {
        assert_eq!(
            plugin_version(Some(cli)),
            OPENCODE_PLUGIN_VERSION,
            "{cli:?} must fall back to the image pin"
        );
    }
    assert_eq!(plugin_version(None), OPENCODE_PLUGIN_VERSION);
}

/// The constant and the builder are the same bytes for the image pin, so a
/// launch that fell back to it writes exactly what the readiness measurement
/// keyed its package cache on.
#[test]
fn plugin_manifest_of_the_image_pin_is_the_constant_manifest() {
    assert_eq!(plugin_manifest(OPENCODE_PLUGIN_VERSION), OPENCODE_PLUGIN_MANIFEST);
    assert_eq!(
        crate::native_readiness::measure::plugin_pin(OPENCODE_PLUGIN_MANIFEST.as_bytes()),
        format!("@opencode-ai/plugin@{OPENCODE_PLUGIN_VERSION}")
    );
    assert_ne!(
        plugin_manifest("1.18.31"),
        plugin_manifest(OPENCODE_PLUGIN_VERSION),
        "the fixture below needs a pin that differs from the image's"
    );
}

/// `harness-pins.yml` rewrites and verifies the pin through this exact macro
/// shape; a refactor of it would silently break the lockstep. Both patterns
/// below are the workflow's own.
#[test]
fn the_image_pin_keeps_the_shape_harness_pins_rewrites() {
    let source = include_str!("../provision.rs");
    let rewrite = regex::Regex::new(
        r#"(?s)(macro_rules! opencode_plugin_version \{\s*\(\) => \{\s*")[0-9.]+(")"#,
    )
    .unwrap();
    let groups = rewrite
        .captures(source)
        .unwrap_or_else(|| panic!("the pin macro is gone:\n{source}"));
    assert_eq!(
        groups.get(0).unwrap().as_str(),
        format!(
            "macro_rules! opencode_plugin_version {{\n    () => {{\n        \"{OPENCODE_PLUGIN_VERSION}\""
        )
    );
    let verify = regex::Regex::new(&format!(
        r#"(?s)opencode_plugin_version \{{\s*\(\) => \{{\s*"{}""#,
        regex::escape(OPENCODE_PLUGIN_VERSION)
    ))
    .unwrap();
    assert!(verify.is_match(source));
}
