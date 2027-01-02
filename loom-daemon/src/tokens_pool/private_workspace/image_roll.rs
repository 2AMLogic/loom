//! Replace an idle seat under its account lease. The stopped original keeps
//! its filesystem and immutable ID until the new seat passes every check.
//!
//! Every outcome here is one `loom.codex_session.image_rolls` record
//! (#17720, [`crate::observability::ops::session_image_roll`]): what the
//! seat kept is read off the container it ends on — the verified replacement,
//! or its restored original — so a record never says `present` for something
//! that was not looked at.
use super::super::session_lifecycle::{mark_session_managed, same_image};
use super::{docker, lifecycle::reports_running, load, save, Config};
use crate::observability::ops::session_image_roll::{
    record, RollChecks, RollOutcome, RollReason, RollRecord,
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::path::Path;

/// The roll reached the stop boundary. A failure here consumes the image pair.
#[derive(Debug)]
pub(crate) struct RollAttempted;

impl std::fmt::Display for RollAttempted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private session replacement failed")
    }
}

/// The error's roll outcome was already recorded (#17720): a caller folding
/// the error into its own telemetry records nothing further for it.
#[derive(Debug)]
pub(crate) struct Recorded;

impl std::fmt::Display for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("image roll outcome recorded")
    }
}

/// What `state` keeps, with the credential check of `config`'s profile.
fn kept(config: &Config, state: &Value) -> RollChecks {
    docker::kept_checks(Some(config), Some(state)).with_credential(&config.profile)
}

/// The image version a container was created from, `unknown` when its
/// inspect does not say.
fn version(state: &Value) -> String {
    state["Config"]["Image"]
        .as_str()
        .map(crate::tokens_pool::session_image::image_version)
        .unwrap_or("unknown")
        .to_owned()
}

/// One record of a roll outcome on `config`'s seat. Image versions only:
/// never a repository, a path or a credential. `expected` is the image the
/// roll targeted, `None` when it is not known.
fn note(
    config: &Config,
    outcome: RollOutcome,
    reason: RollReason,
    version: String,
    expected: Option<&str>,
    checks: RollChecks,
) {
    record(RollRecord {
        account: config.account.clone(),
        container: config.container.clone(),
        outcome,
        reason,
        version,
        expected: expected
            .map(crate::tokens_pool::session_image::image_version)
            .unwrap_or("unknown")
            .to_owned(),
        checks,
    });
}

/// `target` when the caller knows it, else the image of the replacement left
/// under the session name, else `None`.
fn target_or_named<'a>(target: Option<&'a str>, named: Option<&'a Value>) -> Option<&'a str> {
    target.or_else(|| named.and_then(|named| named["Config"]["Image"].as_str()))
}

const JOURNAL: &str = "image-roll.json";

/// The immutable backup ID fences the plan. Never infer the intended bind
/// from live defaults or the replacement's own (unverified) inspection.
#[derive(serde::Serialize, serde::Deserialize)]
struct RollPlan {
    id: String,
    image: String,
    original: Config,
    replacement: Config,
}

impl RollPlan {
    fn read(dir: &Path, id: &str, recorded: &Config) -> Result<Option<Self>> {
        let path = dir.join(JOURNAL);
        if !path.try_exists()? {
            return Ok(None); // A roll started before journaling.
        }
        let mut plan: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        // How the image was chosen is not a roll's to decide, and marking a
        // seat as following the pin rewrites the record under the lease
        // without looking for an interrupted roll. Carry the recorded mark
        // into both sides, so a seat marked between a crash and its recovery
        // still recovers and keeps the mark.
        plan.original.image_choice = recorded.image_choice;
        plan.replacement.image_choice = recorded.image_choice;
        // Only the three settings an image roll refreshes can differ. In
        // particular, a journal can never redirect a profile or volume.
        let expected = Config {
            gh_gateway: plan.replacement.gh_gateway.clone(),
            seat_secret: plan.replacement.seat_secret.clone(),
            session_image: plan.replacement.session_image.clone(),
            ..plan.original.clone()
        };
        ensure!(
            plan.id == id
                && expected == plan.replacement
                && (*recorded == plan.original || *recorded == plan.replacement),
            "interrupted roll record differs from the backup or workspace"
        );
        Ok(Some(plan))
    }
}

fn clear_plan(dir: &Path) {
    // Once there is no backup the workspace record alone is authoritative.
    // A subsequent roll atomically replaces any leftover journal.
    if let Err(error) = std::fs::remove_file(dir.join(JOURNAL)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::warn!("could not clear completed image roll record: {error}");
        }
    }
}

fn commit(dir: &Path, recorded: &Config, replacement: &Config, id: &str) -> Result<()> {
    // Publish before removing the only rollback container. A crash on
    // either side of rm now leaves a record matching the named container.
    if recorded != replacement {
        save(&dir.join("workspace.json"), replacement)?;
    }
    if let Err(error) = docker::command(&["rm", id]) {
        if docker::inspect_id(id)?.is_some() {
            return Err(error);
        }
    }
    clear_plan(dir);
    Ok(())
}

pub(super) fn replace(
    workspace: &Path,
    dir: &Path,
    original_config: &Config,
    target_config: &Config,
    original: &Value,
    image: &str,
) -> Result<RollChecks> {
    let id = original["Id"]
        .as_str()
        .context("original container ID unavailable")?;
    let image_id = original["Image"]
        .as_str()
        .context("original image ID unavailable")?;
    let backup = format!("{}-previous-{id}", original_config.container);

    save(
        &dir.join(JOURNAL),
        &RollPlan {
            id: id.into(),
            image: image.into(),
            original: original_config.clone(),
            replacement: target_config.clone(),
        },
    )?;
    let result = (|| {
        docker::command(&["stop", "--time", "15", id])?;
        let stopped = docker::inspect_id(id)?.context("original container disappeared")?;
        ensure!(stopped["State"]["Running"] == false, "container stop not confirmed");
        docker::command(&["rename", id, &backup])?;
        docker::provision_controls(target_config, image)?;
        docker::create_replacing(target_config, image, Some(id))?;
        let candidate =
            docker::inspect(&target_config.container)?.context("replacement disappeared")?;
        ensure!(
            candidate["Config"]["Labels"][docker::REPLACES_LABEL] == id
                && candidate["Config"]["Image"]
                    .as_str()
                    .is_some_and(|created| same_image(created, image)),
            "unexpected replacement identity or image"
        );
        verify_running(target_config, &candidate, Some(id))?;
        mark_session_managed(&target_config.profile, &target_config.container)?;
        commit(dir, original_config, target_config, id)?;
        Ok(candidate)
    })();
    match result {
        Ok(candidate) => Ok(kept(target_config, &candidate)),
        Err(error) => {
            // The record of a failed replacement is written where its two
            // endings are told apart: the original restored and verified, or
            // the rollback itself failed (which verifies nothing).
            let checks = match restore(workspace, dir, original_config, id, image_id) {
                Ok(checks) => checks,
                Err(rollback) => {
                    note(
                        original_config,
                        RollOutcome::Failed,
                        RollReason::RollbackFailed,
                        version(original),
                        Some(image),
                        RollChecks::UNKNOWN,
                    );
                    return Err(error
                        .context(format!(
                            "rollback failed for original container {id}: {rollback:#}"
                        ))
                        .context(RollAttempted));
                }
            };
            note(
                original_config,
                RollOutcome::Failed,
                RollReason::ReplacementRestored,
                version(original),
                Some(image),
                checks,
            );
            Err(error.context(RollAttempted))
        }
    }
}

/// The immutable 64-hex container ID `name` carries when it is the stopped
/// original an interrupted roll left under `<container>-previous-<id>`, the
/// one thing such a roll leaves behind (#14112, #16053).
pub(crate) fn backup_id<'a>(name: &'a str, container: &str) -> Option<&'a str> {
    name.strip_prefix(container)?
        .strip_prefix("-previous-")
        .filter(|id| id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The name of the stopped original an interrupted roll left behind for
/// `container`, if any. A caller that would rewrite the seat's record asks
/// first: recovery accepts only the record the roll planned from or the one
/// it planned, so a record recomputed in between would strand the backup.
pub(super) fn pending_backup(container: &str) -> Result<Option<String>> {
    let names = docker::command(&["container", "ls", "-a", "--format", "{{.Names}}"])?;
    Ok(names
        .lines()
        .find(|name| backup_id(name, container).is_some())
        .map(str::to_owned))
}

/// Finish or undo a roll whose process died (#14112). Call under the account
/// lease, before any validation of the seat: an interrupted roll leaves the
/// stopped original under `<name>-previous-<id>`, which the ownership check
/// rightly refuses as a peer. Identified by the immutable 64-hex ID in the
/// backup name; the original must still be this account's stopped seat. Then:
/// - the session name is free, or holds a replacement that does not verify:
///   restore the original (the same rollback a live roll runs);
/// - the name holds a running replacement labelled as replacing exactly this
///   original and it verifies: commit it by removing the original;
/// - the name belongs to anything else: change nothing and refuse.
///
/// Each ending is one roll record (#17720); `target` is the image the
/// interrupted roll was moving to when the caller knows it, else the
/// replacement's own image, else unknown.
pub(super) fn recover_interrupted(
    workspace: &Path,
    dir: &Path,
    config: &Config,
    held: &dyn Fn() -> Result<()>,
    target: Option<&str>,
) -> Result<Option<Config>> {
    let prefix = format!("{}-previous-", config.container);
    let names = docker::command(&["container", "ls", "-a", "--format", "{{.Names}}"])?;
    let mut backups = names
        .lines()
        .filter_map(|name| backup_id(name, &config.container));
    let Some(id) = backups.next() else {
        return Ok(None);
    };
    ensure!(
        backups.next().is_none(),
        "more than one interrupted-roll backup exists; preserve them for operator recovery"
    );
    let original = docker::inspect_id(id)?.context("interrupted roll's original disappeared")?;
    ensure!(
        original["Name"] == format!("/{prefix}{id}"),
        "interrupted roll backup identity changed"
    );
    ensure!(
        original["State"]["Running"] == false,
        "interrupted roll's original is running under its backup name"
    );
    let plan = RollPlan::read(dir, id, config)?;
    let before = plan.as_ref().map_or(config, |plan| &plan.original);
    let after = plan.as_ref().map_or(config, |plan| &plan.replacement);
    docker::validate_settings(before, &original)?;
    let image_id = original["Image"]
        .as_str()
        .context("original image ID unavailable")?;
    let from = version(&original);
    held()?;
    // Finishing a verified replacement can remove the backup just as
    // restoring the backup can remove the replacement. Gate both outcomes.
    super::lifecycle::check_mounts(workspace, before)?;
    let named = docker::inspect(&config.container)?;
    let expected = plan
        .as_ref()
        .map(|plan| plan.image.as_str())
        .or_else(|| target_or_named(target, named.as_ref()));
    if let Some(named) = named
        .as_ref()
        .filter(|named| named["Config"]["Labels"][docker::REPLACES_LABEL] == id)
    {
        let verified = reports_running(Some(named))
            && plan.as_ref().is_none_or(|plan| {
                named["Config"]["Image"]
                    .as_str()
                    .is_some_and(|image| same_image(image, &plan.image))
            })
            && super::lifecycle::check_mounts(workspace, after).is_ok()
            && verify_running(after, named, Some(id)).is_ok()
            && mark_session_managed(&after.profile, &after.container).is_ok();
        if verified {
            commit(dir, config, after, id)?;
            log::warn!(
                "private session {}: finished an interrupted image roll; removed original {id}",
                config.account
            );
            note(
                config,
                RollOutcome::Rolled,
                RollReason::InterruptedFinished,
                from,
                expected,
                kept(after, named),
            );
            return Ok(Some(after.clone()));
        }
    } else if named.is_some() {
        anyhow::bail!(
            "session name belongs to a container that is not this roll's replacement; \
             leaving the interrupted roll's original {id} untouched"
        );
    }
    let restored = match restore(workspace, dir, before, id, image_id) {
        Ok(checks) => checks,
        Err(error) => {
            note(
                config,
                RollOutcome::Failed,
                RollReason::InterruptedRestoreFailed,
                from,
                expected,
                RollChecks::UNKNOWN,
            );
            return Err(error.context(Recorded));
        }
    };
    log::warn!(
        "private session {}: restored original {id} after an interrupted image roll",
        config.account
    );
    note(
        config,
        RollOutcome::Failed,
        RollReason::InterruptedRestored,
        from,
        expected,
        restored,
    );
    Ok(Some(before.clone()))
}

fn restore(
    workspace: &Path,
    dir: &Path,
    config: &Config,
    id: &str,
    image_id: &str,
) -> Result<RollChecks> {
    super::lifecycle::check_mounts(workspace, config)?;
    // Never touch a name's new occupant unless it was created to replace this
    // exact original. A failed docker run can leave a named, stopped container.
    let original = docker::inspect_id(id)?.context("original container unavailable")?;
    let named = docker::inspect(&config.container)?;
    if let Some(named) = &named {
        ensure!(
            named["Id"] == id || named["Config"]["Labels"][docker::REPLACES_LABEL] == id,
            "session name now belongs to another container"
        );
    }
    // A failed rm or a directory sync failure can leave the new record
    // published. Restore the old one before the backup loses its name.
    if load(dir)? != *config {
        save(&dir.join("workspace.json"), config)?;
    }
    if let Some(named) = named {
        if named["Id"] != id {
            let replacement = named["Id"].as_str().context("replacement ID unavailable")?;
            docker::command(&["rm", "-f", replacement])?;
        }
    }
    if original["Name"] != format!("/{}", config.container) {
        docker::command(&["rename", id, &config.container])?;
    }
    docker::validate(config, &original)?;
    if original["State"]["Running"] == false {
        // A stock tag (especially :latest) may no longer name the original
        // image. Restore its profile controls using the immutable image ID.
        docker::provision_controls(config, image_id)?;
        docker::start(config, id)?;
    }
    let restored = docker::inspect(&config.container)?.context("restored container disappeared")?;
    ensure!(restored["Id"] == id, "restored container identity changed");
    verify_running(config, &restored, None)?;
    clear_plan(dir);
    Ok(kept(config, &restored))
}

fn verify_running(config: &Config, state: &Value, retained: Option<&str>) -> Result<()> {
    docker::validate_replacing(config, state, retained)?;
    ensure!(reports_running(Some(state)), "private session is not running");
    let id = state["Id"].as_str().context("container ID unavailable")?;
    docker::setup(config)?;
    docker::control(config, id)?;
    let current = docker::inspect(&config.container)?.context("verified session disappeared")?;
    ensure!(
        current["Id"] == id && reports_running(Some(&current)),
        "session changed during verification"
    );
    Ok(())
}
