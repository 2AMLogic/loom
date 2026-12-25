//! Admission policy shared by the store reader and crew receiving a burst.
//! Validate the entire fragment before allowing either resolver to merge it.

use anyhow::{bail, ensure, Context as _, Result};
use serde_json::Value;

use crate::runtime_admission::canonical_role;
use crate::runtime_preference::role_draw::Candidate;

const MAX_CONCURRENT: u64 = 16;
const MAX_ATTEMPT: u64 = 32;
const MAX_CANDIDATES: usize = 32;

pub(crate) fn validate(value: &Value) -> Result<()> {
    check(&mut Vec::new(), value).context("invalid burst.overlay")
}

fn check<'a>(path: &mut Vec<&'a str>, value: &'a Value) -> Result<()> {
    match path.as_slice() {
        []
        | ["autonomous"]
        | ["autonomous", "roleRunner" | "modelFallback" | "workFinder"]
        | ["runtimes"]
        | ["runtimes", "roleDraw"]
        | ["autonomous", "roleRunner", "roleModels" | "roleEfforts" | "roleIntervalSecs" | "roleMaxConcurrent"] =>
        {
            let fields = value.as_object().context("expected an object")?;
            for (key, child) in fields {
                path.push(key);
                check(path, child).with_context(|| format!("at {key:?}"))?;
                path.pop();
            }
        }
        ["autonomous", "model"] | ["autonomous", "roleRunner", "model"] => model(value)?,
        ["autonomous", "roleRunner", "roleModels", role] if known_role(role) => model(value)?,
        ["autonomous", "roleRunner", "effort"] => effort(value)?,
        ["autonomous", "roleRunner", "roleEfforts", key] if effort_role(key) => effort(value)?,
        ["autonomous", "roleRunner", "intervalSecs"] => integer(value, 60, 86_400)?,
        ["autonomous", "roleRunner", "roleIntervalSecs", role] if known_role(role) => {
            integer(value, 60, 86_400)?
        }
        ["autonomous", "roleRunner" | "workFinder", "maxConcurrent"] => {
            integer(value, 1, MAX_CONCURRENT)?
        }
        ["autonomous", "roleRunner", "roleMaxConcurrent", role] if known_role(role) => {
            integer(value, 1, MAX_CONCURRENT)?
        }
        ["autonomous", "modelFallback", "enabled"] => {
            ensure!(value.is_boolean(), "expected a boolean")
        }
        ["autonomous", "modelFallback", "chain"] => {
            let models = value.as_array().context("expected a model list")?;
            ensure!(models.len() <= 16, "at most 16 fallback models");
            for item in models {
                model(item)?;
            }
        }
        ["runtimes", "roleDraw", role] if known_role(role) => draw(value)?,
        _ => bail!("setting is outside the burst allow-list"),
    }
    Ok(())
}

fn known_role(name: &str) -> bool {
    canonical_role(name) == Some(name)
}

fn effort_role(key: &str) -> bool {
    match key.split_once('@') {
        Some((role, runtime)) => known_role(role) && identifier(runtime),
        None => known_role(key),
    }
}

fn identifier(s: &str) -> bool {
    s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn model(value: &Value) -> Result<()> {
    ensure!(value.as_str().is_some_and(model_name), "expected a model identifier");
    Ok(())
}

fn model_name(s: &str) -> bool {
    s.len() <= 128 && s.split('/').all(identifier)
}

fn effort(value: &Value) -> Result<()> {
    ensure!(
        matches!(
            value.as_str(),
            Some("off" | "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
        ),
        "unsupported effort level"
    );
    Ok(())
}

fn integer(value: &Value, min: u64, max: u64) -> Result<()> {
    ensure!(
        value.as_u64().is_some_and(|n| (min..=max).contains(&n)),
        "expected an integer in {min}..={max}"
    );
    Ok(())
}

/// Both roleDraw spellings describe the same complete per-attempt tables.
fn draw(value: &Value) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    let mut row = |attempt: Option<u64>, table: &Value| -> Result<()> {
        let n = attempt
            .filter(|n| (1..=MAX_ATTEMPT).contains(n))
            .context("attempt must be in 1..=32")?;
        ensure!(seen.insert(n), "duplicate draw attempt {n}");
        let candidates = table.as_object().context("draw must be an object")?;
        ensure!(candidates.len() <= MAX_CANDIDATES, "at most {MAX_CANDIDATES} draw candidates");
        for (name, weight) in candidates {
            let c = Candidate::parse(name).map_err(anyhow::Error::msg)?;
            ensure!(
                name == &c.key
                    && identifier(&c.runtime)
                    && c.model_profile.as_deref().is_none_or(identifier)
                    && c.model.as_deref().is_none_or(model_name),
                "invalid draw candidate"
            );
            integer(weight, 0, 1000)?;
        }
        Ok(())
    };
    match value {
        Value::Object(attempts) => {
            for (key, table) in attempts {
                row(key.parse().ok(), table)?;
            }
        }
        Value::Array(attempts) => {
            for item in attempts {
                let obj = item.as_object().context("expected an attempt and draw")?;
                ensure!(obj.len() == 2, "draw row accepts only attempt and draw");
                row(item["attempt"].as_u64(), obj.get("draw").context("missing draw")?)?;
            }
        }
        _ => bail!("expected draw rows by attempt or a list of rows"),
    }
    Ok(())
}
