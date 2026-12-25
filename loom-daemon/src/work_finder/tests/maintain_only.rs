//! A maintain-only workspace beside a normal one (#11186).

use super::*;
use crate::workspace_hold::set_maintain_only_for_test;
use crate::workspace_registry::{MaintainOnly, MaintainOnlySource};

/// The production fold, end to end: the per-root pre-filter reads the
/// maintain-only mark, and `causes_per_root` folds it into a hold with cause
/// `maintain_only` for that root alone. The step tick then never draws the
/// held workspace (`step_dispatch::tick::tests::
/// a_halted_workspace_is_never_drawn`), so nothing starts in it.
#[tokio::test]
async fn only_the_maintain_only_workspace_is_held() {
    let maintained = tempfile::tempdir().unwrap();
    let normal = tempfile::tempdir().unwrap();
    let roots = vec![maintained.path().to_path_buf(), normal.path().to_path_buf()];
    let pool = crate::workspace_pool::WorkspacePool::new(
        std::sync::Arc::new(crate::event_bus::EventBus::new()),
        tokio::runtime::Handle::current(),
    );
    let mark = MaintainOnly {
        by: MaintainOnlySource::FleetStore,
        since: chrono::Utc::now(),
    };
    set_maintain_only_for_test(maintained.path(), Some(mark));

    let (_, preflight_causes, _) =
        pool_preflight::preflight_held_causes_per_root(&pool, &roots, chrono::Utc::now());
    let causes = halt_cause::causes_per_root(
        &WorkspaceHealthStates::default(),
        &roots,
        false,
        &preflight_causes,
        false,
    );
    assert_eq!(causes[0], Some(halt_cause::HaltCause::MaintainOnly));
    assert_ne!(causes[1], Some(halt_cause::HaltCause::MaintainOnly));

    set_maintain_only_for_test(maintained.path(), None);
}
