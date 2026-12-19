//! Dispatch preparation and polling outside the registry mutex.
use super::*;
use crate::tokens_pool::private_workspace::seat_reclaim::AdmissionWindow;

pub(super) async fn dispatch_sweep_nonblocking(
    sweep_registry: &Arc<Mutex<SweepRegistry>>,
    workspace_pool: &Arc<WorkspacePool>,
    event_bus: &Arc<EventBus>,
    kind: crate::types::SweepKind,
    idempotency_key: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    depends_on: Option<u32>,
    workspace_root: Option<String>,
    force: bool,
    origin: crate::sweep_registry::DispatchOrigin,
    notice: Option<&mut tokio::net::unix::OwnedWriteHalf>,
    maintenance_budget_secs: Option<u64>,
) -> Response {
    // GitHub rate-limit circuit breaker (#4429/#4440/#4666), then
    // dispatch-only resolution (Issue #4299) — unchanged, and shared with
    // `handle_request`'s synchronous fallback (#15850).
    let target = match resolve_dispatch_target_with_breaker(
        sweep_registry,
        workspace_pool,
        workspace_root.as_deref(),
        &kind,
        force,
    ) {
        Ok(target) => target,
        Err(response) => return response,
    };

    // A client either accepts the CLI notice or declares spare time in its
    // fixed deadline. Legacy clients with neither field skip the optional turn.
    let maintenance = if maintenance_budget_secs != Some(0)
        && (notice.is_some() || maintenance_budget_secs.is_some())
    {
        let config_target = Arc::clone(&target);
        let mut window = match tokio::task::spawn_blocking(move || {
            let root = config_target
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .config()
                .workspace_root
                .clone();
            AdmissionWindow::new(&root)
        })
        .await
        {
            Ok(window) => window,
            Err(error) => return dispatch_error_response(&kind, error.into()),
        };
        if let Some(seconds) = maintenance_budget_secs {
            window.limit_turn(seconds);
        }
        if let (Some(writer), Some(duration)) = (notice, window.duration()) {
            let frame = Response::DispatchMaintenanceWindow {
                seconds: duration.as_secs(),
            };
            let mut bytes = serde_json::to_vec(&frame).expect("serializable duration");
            bytes.push(b'\n');
            if let Err(error) = writer.write_all(&bytes).await {
                return dispatch_error_response(&kind, error.into());
            }
        }
        window
    } else {
        AdmissionWindow::settlement_only()
    };

    let prepare_target = target.clone();
    let prepare_kind = kind.clone();
    let prepare_model = model.clone();
    let prepare_key = idempotency_key.clone();
    let prepared_launch = match tokio::task::spawn_blocking(move || {
        crate::sweep_registry::private_dispatch::prepare(
            &prepare_target,
            &prepare_kind,
            prepare_key.as_deref(),
            crate::sweep_registry::DispatchModel::Request(prepare_model.as_deref()),
            maintenance.into(),
        )
    })
    .await
    {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return dispatch_error_response(&kind, error),
        Err(error) => return dispatch_error_response(&kind, error.into()),
    };
    // Phase 1: headroom advisory (unchanged, and the helper `handle_request`'s
    // synchronous fallback shares, #15850) under a short registry lock, then
    // `begin_issue_dispatch` — the guard chain, claim lock, label flip,
    // dispatch stagger and `Command::spawn()` — which takes the registry lock
    // only for its in-memory/local steps and releases it around every forge
    // `gh` call and sleep (#9573; lock-scope audit in
    // `sweep_registry::dispatch::registry_access`).
    {
        let mut sr = target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        record_dispatch_headroom_advisory(&mut sr, event_bus, &kind);
    }
    let begin_outcome = {
        let begin_target = target.clone();
        let begin_kind = kind.clone();
        let begin_model = model.clone();
        let begin_effort = effort.clone();
        match tokio::task::spawn_blocking(move || {
            crate::sweep_registry::SweepRegistry::begin_prepared_issue_dispatch_shared(
                &begin_target,
                &begin_kind,
                idempotency_key,
                crate::sweep_registry::DispatchModel::Request(begin_model.as_deref()),
                begin_effort.as_deref(),
                depends_on,
                prepared_launch,
                origin,
            )
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => return dispatch_error_response(&kind, error.into()),
        }
    };

    let prepared = match begin_outcome {
        Err(e) => return dispatch_error_response(&kind, e),
        Ok(BeginIssueDispatch::Done(result)) => {
            return dispatch_result_to_response(&kind, result);
        }
        Ok(BeginIssueDispatch::Spawned(prepared)) => prepared,
    };
    // Phase 2 (UNLOCKED): poll the child for its account-selection log line.
    // Run via `spawn_blocking` — `poll_and_classify_spawned_child` calls
    // `std::thread::sleep` internally (bounded by `TOKEN_NAME_CAPTURE_TIMEOUT`,
    // up to 5s) and must never run inline on a tokio async worker thread.
    let poll_result = tokio::task::spawn_blocking(move || {
        let mut prepared = prepared;
        let (token_name, runtime, immediate_preflight_death) = poll_and_classify_spawned_child(
            &mut prepared.child,
            &prepared.log_path,
            &prepared.header_anchor,
        );
        (prepared, token_name, runtime, immediate_preflight_death)
    })
    .await;
    let (prepared, token_name, runtime, immediate_preflight_death) = match poll_result {
        Ok(result) => result,
        Err(join_err) => {
            // Extremely unlikely (a panic inside the poll) — never silently
            // drop the ack. The spawned child is orphaned (no `self.children`
            // entry was ever recorded — `finish_issue_dispatch` never ran),
            // so the reaper's later journal/`/proc` scan is the recovery
            // path (Issue #3953), matching how a `spawn_child` panic would
            // have been handled pre-split.
            log::error!("dispatch_sweep: poll task for {kind:?} panicked: {join_err}");
            return Response::Error {
                message: format!(
                    "dispatch_sweep failed: account-selection poll panicked: {join_err}"
                ),
            };
        }
    };

    // Phase 3 (lock-scoped): record the outcome.
    let result = {
        let mut sr = target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sr.finish_issue_dispatch(*prepared, token_name, runtime, immediate_preflight_death)
    };
    dispatch_result_to_response(&kind, result)
}
