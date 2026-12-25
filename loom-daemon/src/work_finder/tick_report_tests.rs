//! The typed claim-lock refusal's text (Issue #8907). The admission-span
//! cases that shared this file went with the `loom:issue` scheduling tick
//! (#17747): a step spawn records its own span.

use std::path::PathBuf;

use crate::sweep_registry::ClaimLockDispatchError;

#[test]
fn the_claim_lock_error_keeps_its_text() {
    let e = ClaimLockDispatchError {
        issue: 9,
        lock: PathBuf::from("/l/issue-9"),
    };
    assert_eq!(
        e.to_string(),
        "lock collision: issue #9 is already claimed (lock at /l/issue-9)"
    );
}
