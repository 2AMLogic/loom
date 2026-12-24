//! Status checks required by rulesets and classic protection, including each
//! context's publisher. Name-only projections cannot authenticate a check.

use super::reads::{GhReads, ReadError};
use crate::forge_call_stats::{ops, ForgeOp};
use crate::forge_merge_config::BranchRule;
use anyhow::{anyhow, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::collections::BTreeSet;

pub(crate) fn unreadable(error: ReadError) -> anyhow::Error {
    anyhow!("{}", error.reason())
}

pub(crate) fn get<T: DeserializeOwned>(reads: &mut GhReads, path: &str, op: ForgeOp) -> Result<T> {
    let repo = reads.repo().context("missing repository")?;
    let url = format!("repos/{repo}/{path}");
    let body = reads
        .read(&url, op)
        .map_err(unreadable)
        .with_context(|| format!("reading {path}"))?;
    serde_json::from_str(&body).with_context(|| format!("invalid response for {path}"))
}

pub(crate) fn page<T: DeserializeOwned>(
    reads: &mut GhReads,
    path: &str,
    number: usize,
    op: ForgeOp,
) -> Result<Vec<T>> {
    get(reads, &format!("{path}?per_page=100&page={number}"), op)
}

#[derive(Debug, Clone, serde::Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequiredCheck {
    pub context: String,
    #[serde(alias = "integration_id")]
    pub app_id: Option<i64>,
}

impl RequiredCheck {
    pub fn accepts_publisher(&self, app_id: Option<i64>) -> bool {
        match self.app_id {
            None | Some(-1) => true,
            Some(id) => app_id == Some(id),
        }
    }
}

#[derive(Deserialize)]
struct Branch {
    protected: bool,
    protection: Option<Protection>,
}

#[derive(Deserialize)]
struct Protection {
    required_status_checks: ClassicChecks,
}

#[derive(Deserialize)]
struct ClassicChecks {
    checks: Vec<RequiredCheck>,
    contexts: Vec<String>,
}

pub(crate) fn read(reads: &mut GhReads, base: &str) -> Result<BTreeSet<RequiredCheck>> {
    let op = ops::PROTECTION_READ_EFFECTIVE_RULES;
    let mut required = BTreeSet::new();
    for index in 1.. {
        let rules: Vec<BranchRule> = page(reads, &format!("rules/branches/{base}"), index, op)?;
        let more = rules.len() == 100;
        for rule in rules
            .into_iter()
            .filter(|r| r.kind == "required_status_checks")
        {
            let checks = rule
                .parameters
                .and_then(|mut params| params.get_mut("required_status_checks").map(Value::take))
                .context("required_status_checks rule is missing its checks")?;
            required.extend(serde_json::from_value::<Vec<RequiredCheck>>(checks)?);
        }
        if !more {
            break;
        }
    }
    // This branch summary exposes classic checks to a read-only GitHub App.
    let branch: Branch = get(reads, &format!("branches/{base}"), op)?;
    if let Some(protection) = branch.protection {
        let classic = protection.required_status_checks;
        // Legacy contexts mirror checks[].context. Adding one again without
        // its app ID would allow a different publisher to satisfy the check.
        for context in classic.contexts {
            if !classic.checks.iter().any(|check| check.context == context) {
                required.insert(RequiredCheck {
                    context,
                    app_id: None,
                });
            }
        }
        required.extend(classic.checks);
    } else {
        ensure!(
            !branch.protected,
            "protected branch {base} withheld its classic protection summary"
        );
    }
    Ok(required)
}
