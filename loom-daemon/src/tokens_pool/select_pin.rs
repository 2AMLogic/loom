//! Account-pinned selection (issue #14981, follow-up to #14371 / PR #14596).
//!
//! A Claude step run inside a persistent seat writes its transcript into that
//! seat's `CLAUDE_CONFIG_DIR`, so a later `--resume` only works when the launch
//! lands in the **same account**. [`select_pinned_token`] is the selector's
//! answer for that launch: it never draws, it either hands out the named
//! account or refuses.
//!
//! A fresh launch also pins its draw when admission checks that account's
//! command store. Both launches must use the exact account.
//!
//! Fail closed: an account that is missing, empty, not a Claude account,
//! bad-marked (for the model class, when one is given) or ranked
//! `exhausted`/`blocked` is an error. It is never replaced by another account,
//! because another account cannot read the transcript.
//!
//! A child module of [`super`] (declared there with `#[path]`) so it reuses
//! the selector's private eligibility helpers instead of copying them.

use super::{
    blocking_entry_in_dir_with_snapshot, is_non_claude, list_token_files, read_manifest_index,
    read_token_file, resolve_tokens_dir, stem, upstream_id_for, EmptyTokenPoolError,
    RankingSnapshot, SelectedToken,
};
use std::path::Path;

/// Select exactly the account `pin`, or fail.
///
/// `model_class` narrows the `.bad_tokens` check the same way it does for
/// [`super::select_token_for_class`]: an account bad-marked only for
/// another model class is still eligible.
///
/// # Errors
/// [`EmptyTokenPoolError`] naming why `pin` cannot be honoured.
pub fn select_pinned_token(
    workspace: &Path,
    pin: &str,
    model_class: Option<&str>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    let refuse = |why: String| {
        EmptyTokenPoolError(format!(
            "Pinned account '{pin}' cannot be used: {why}. Refusing to select a different account."
        ))
    };
    if crate::tokens_pool::account_registry::validate_name(pin).is_err() {
        return Err(refuse("it is not a valid account name".to_string()));
    }
    let tokens_dir = resolve_tokens_dir(workspace);
    let Some(file) = list_token_files(&tokens_dir)
        .into_iter()
        .find(|p| stem(p) == pin)
    else {
        return Err(refuse(format!("no {pin}.token in {}", tokens_dir.display())));
    };
    let manifest = read_manifest_index(&tokens_dir);
    if is_non_claude(&manifest, pin) {
        return Err(refuse("it is not a Claude account".to_string()));
    }
    let ranking = RankingSnapshot::read(&tokens_dir.join(".ranking"));
    if blocking_entry_in_dir_with_snapshot(&tokens_dir, pin, model_class, &ranking).is_some() {
        return Err(refuse("it is marked bad".to_string()));
    }
    if let Some(status) = ranking.hard_exclusions(&tokens_dir).get(pin) {
        return Err(refuse(format!("the ranking reports it {status}")));
    }
    let key = read_token_file(&file)
        .map_err(|e| refuse(format!("its token file is unreadable ({e})")))?;
    if key.is_empty() {
        return Err(refuse("its token file is empty".to_string()));
    }
    Ok(SelectedToken {
        name: pin.to_string(),
        file,
        key,
        mode: "pinned",
        upstream_id: upstream_id_for(&manifest, pin),
    })
}

#[cfg(test)]
#[path = "select_pin_tests.rs"]
mod tests;
