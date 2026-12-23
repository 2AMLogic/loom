//! Where a protected merge can run (#16710, operator ruling 2026-12-23).
//!
//! Registering a watch needs the host daemon's control socket, and a
//! private-clone session deliberately has none. Private seats keep merging
//! ordinary PRs; only a protected merge needs a host checkout:
//!
//! 1. `main-ci-watch register` in a private seat that has no control socket
//!    refuses with [`refusal_line`] and [`REFUSED_EXIT`], never a bare error,
//!    and Champion ends the step `requeued reason=host_checkout_required`.
//! 2. The hold that step leaves (or already found) says `state=waiting` at
//!    the PR's head. While the live head is still that head, the dispatcher
//!    places the PR's Champion merge step on a host checkout
//!    (`StepSpawnRequest::host_checkout`), on whichever worker draws it. The
//!    marker is on the forge, so the placement survives a restart and does
//!    not depend on which host saw the refusal.
//! 3. A worker with no host-checkout runtime for the step refuses the spawn
//!    with the same reason.
//!
//! Like `broker_unavailable` (#16588), the reason is a placement miss: it
//! cools the pair briefly and is charged to nothing.

/// The typed reason a private seat's registration, the Champion step that
/// asked for it, and a spawn with no host-checkout runtime left all carry.
pub const HOST_CHECKOUT_REQUIRED_REASON: &str = "host_checkout_required";

/// `main-ci-watch register`'s exit code for that refusal: distinct from an
/// ordinary refusal (1) and clap's usage error (2).
pub const REFUSED_EXIT: i32 = 3;

/// The obligation a launch barred from private-clone containment carries in
/// its admission rejection, so the spawn can type its refusal.
pub const HOST_CHECKOUT_CONTAINMENT_NOTE: &str =
    "a protected merge registers its revert watch with the host daemon, which a private-clone \
     session cannot reach (#16710)";

/// The environment every private-clone session is launched with
/// (`tokens_pool::private_workspace::transport`).
const PRIVATE_SEAT_ENV: [&str; 2] = ["LOOM_PRIVATE_WORKSPACE", "LOOM_PRIVATE_CLONE"];

/// Whether `env` is a private-clone session's.
pub(crate) fn private_seat(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    PRIVATE_SEAT_ENV
        .iter()
        .any(|name| env(name).is_some_and(|value| !value.is_empty()))
}

/// The one stdout line of the typed refusal.
pub(crate) fn refusal_line(pr: u64, head: &str) -> String {
    format!("LOOM-MAIN-CI-WATCH REFUSED pr={pr} head={head} reason={HOST_CHECKOUT_REQUIRED_REASON}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_clone_session_is_a_private_seat() {
        let env = |set: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                set.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert!(private_seat(env(&[("LOOM_PRIVATE_WORKSPACE", "1")])));
        assert!(private_seat(env(&[("LOOM_PRIVATE_CLONE", "/workspace/repo")])));
        assert!(!private_seat(env(&[])));
        assert!(!private_seat(env(&[("LOOM_PRIVATE_CLONE", "")])));
        assert!(!private_seat(env(&[("LOOM_WORKSPACE", "/host/repo")])));
    }
}
