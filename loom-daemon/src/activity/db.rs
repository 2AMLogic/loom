//! Database operations for activity tracking.
//!
//! This module contains the `ActivityDb` struct and core methods for
//! recording and querying agent activity data.
//!
//! Domain-specific operations are delegated to submodules:
//! - [`super::claims`]: Issue claim registry
//! - [`super::usage_report`]: Token/cost usage report
//! - [`super::weekly_point_history`]: Daily weekly-limit-point samples

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use std::path::PathBuf;

use super::models::{AgentInput, ClaimResult, ClaimType, IssueClaim};
use super::schema::init_schema;
use super::{claims, usage_report, weekly_point_history};

/// Activity database for tracking agent inputs and results
pub struct ActivityDb {
    pub(super) conn: Connection,
}

impl ActivityDb {
    /// Create or open activity database at the given path
    pub fn new(db_path: PathBuf) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        let db = Self { conn };
        init_schema(&db.conn)?;
        Ok(db)
    }

    /// Record a new agent input
    pub fn record_input(&self, input: &AgentInput) -> Result<i64> {
        let context_json = serde_json::to_string(&input.context)?;

        self.conn.execute(
            r"
            INSERT INTO agent_inputs (terminal_id, timestamp, input_type, content, agent_role, context)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ",
            params![
                &input.terminal_id,
                input.timestamp.to_rfc3339(),
                input.input_type.as_str(),
                &input.content,
                &input.agent_role,
                &context_json,
            ],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Record a resource usage row
    ///
    /// Stores LLM resource consumption metrics including token counts, model,
    /// cost, duration, and provider information.
    pub fn record_resource_usage(
        &self,
        usage: &super::resource_usage::ResourceUsage,
    ) -> Result<i64> {
        self.conn.execute(
            r"
            INSERT INTO resource_usage (
                input_id, timestamp, model, tokens_input, tokens_output,
                tokens_cache_read, tokens_cache_write, cost_usd, duration_ms, provider
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ",
            params![
                usage.input_id,
                usage.timestamp.to_rfc3339(),
                &usage.model,
                usage.tokens_input,
                usage.tokens_output,
                usage.tokens_cache_read,
                usage.tokens_cache_write,
                usage.cost_usd,
                usage.duration_ms,
                &usage.provider,
            ],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Token/cost usage report (Issue #8062): every `resource_usage` row at
    /// or after `since`, grouped by `group_by`. See
    /// [`super::usage_report`] for the aggregation and why the cost column
    /// is summed rather than recomputed.
    pub fn get_usage_report(
        &self,
        since: DateTime<Utc>,
        group_by: usage_report::UsageReportGroupBy,
    ) -> Result<Vec<usage_report::UsageReportRow>> {
        usage_report::get_usage_report(&self.conn, since, group_by)
    }

    /// Record one UTC day's weekly-limit-point sample (Issue #8347), keeping
    /// the day's maximum on conflict. See
    /// [`super::weekly_point_history`] for what a point is and why the day's
    /// maximum — not its latest reading — is the stored summary.
    ///
    /// Callers that must not fail (the `tokens check` probe path) go through
    /// [`super::weekly_point_history::record_daily_sample_best_effort_in`],
    /// which wraps this.
    pub fn record_weekly_point_sample(
        &self,
        day: NaiveDate,
        points: f64,
        account_count: i64,
    ) -> Result<()> {
        weekly_point_history::record_weekly_point_sample(
            &self.conn,
            day,
            points,
            account_count,
            Utc::now(),
        )
    }

    /// The daily weekly-limit-point series from `since` (inclusive) onward,
    /// oldest day first (Issue #8347).
    pub fn get_weekly_point_series(
        &self,
        since: NaiveDate,
    ) -> Result<Vec<weekly_point_history::WeeklyPointSample>> {
        weekly_point_history::get_weekly_point_series(&self.conn, since)
    }

    // ========================================================================
    // Issue Claim Registry Methods (Issue #1159)
    // Delegated to claims module
    // ========================================================================

    /// Attempt to claim an issue or PR for a terminal.
    pub fn claim_issue(
        &self,
        number: i32,
        claim_type: ClaimType,
        terminal_id: &str,
        label: Option<&str>,
        agent_role: Option<&str>,
        stale_threshold_secs: Option<i64>,
    ) -> Result<ClaimResult> {
        claims::claim_issue(
            &self.conn,
            number,
            claim_type,
            terminal_id,
            label,
            agent_role,
            stale_threshold_secs,
        )
    }

    /// Release a claim on an issue or PR.
    pub fn release_claim(
        &self,
        number: i32,
        claim_type: ClaimType,
        terminal_id: Option<&str>,
    ) -> Result<bool> {
        claims::release_claim(&self.conn, number, claim_type, terminal_id)
    }

    /// Update the heartbeat for an active claim.
    pub fn heartbeat_claim(
        &self,
        number: i32,
        claim_type: ClaimType,
        terminal_id: &str,
    ) -> Result<bool> {
        claims::heartbeat_claim(&self.conn, number, claim_type, terminal_id)
    }

    /// Get a specific claim if it exists.
    pub fn get_claim(&self, number: i32, claim_type: ClaimType) -> Result<Option<IssueClaim>> {
        claims::get_claim(&self.conn, number, claim_type)
    }

    /// Get all active claims.
    pub fn get_all_claims(&self) -> Result<Vec<IssueClaim>> {
        claims::get_all_claims(&self.conn)
    }

    /// Get claims for a specific terminal.
    pub fn get_claims_by_terminal(&self, terminal_id: &str) -> Result<Vec<IssueClaim>> {
        claims::get_claims_by_terminal(&self.conn, terminal_id)
    }

    /// Release all stale claims and return the count of claims released.
    pub fn release_stale_claims(&self, stale_threshold_secs: i64) -> Result<usize> {
        claims::release_stale_claims(&self.conn, stale_threshold_secs)
    }

    /// Release all claims for a specific terminal.
    pub fn release_terminal_claims(&self, terminal_id: &str) -> Result<usize> {
        claims::release_terminal_claims(&self.conn, terminal_id)
    }

    /// Get a summary of all claims for visibility.
    pub fn get_claims_summary(
        &self,
        stale_threshold_secs: i64,
    ) -> Result<super::models::ClaimsSummary> {
        claims::get_claims_summary(&self.conn, stale_threshold_secs)
    }
}

// Implement StatsQueries trait for ActivityDb
use super::stats::{self, StatsQueries};
use chrono::NaiveDate;

impl StatsQueries for ActivityDb {
    fn get_summary_metrics(
        &self,
        role: Option<&str>,
        period: &str,
    ) -> rusqlite::Result<stats::SummaryMetrics> {
        stats::query_summary_metrics(&self.conn, role, period)
    }

    fn get_effectiveness_rows(
        &self,
        role: Option<&str>,
        period: &str,
        by_model: bool,
    ) -> rusqlite::Result<Vec<stats::EffectivenessRow>> {
        stats::query_effectiveness_rows(&self.conn, role, period, by_model)
    }

    fn get_cost_rows(
        &self,
        issue_number: Option<i32>,
        by_model: bool,
    ) -> rusqlite::Result<Vec<stats::CostRow>> {
        stats::query_cost_rows(&self.conn, issue_number, by_model)
    }

    fn get_velocity_rows(&self) -> rusqlite::Result<Vec<stats::VelocityRow>> {
        stats::query_velocity_rows(&self.conn)
    }
}

#[cfg(test)]
#[allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::redundant_closure_for_method_calls
)]
mod tests {
    use super::super::{InputContext, InputType};
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_record_resource_usage() -> Result<()> {
        use super::super::resource_usage::ResourceUsage;

        let temp_file = NamedTempFile::new()?;
        let db = ActivityDb::new(temp_file.path().to_path_buf())?;

        // First record an input to link to
        let input = AgentInput {
            id: None,
            terminal_id: "terminal-1".to_string(),
            timestamp: Utc::now(),
            input_type: InputType::Manual,
            content: "Build the feature".to_string(),
            agent_role: Some("builder".to_string()),
            context: InputContext::default(),
        };
        let input_id = db.record_input(&input)?;

        // Record resource usage
        let usage = ResourceUsage {
            input_id: Some(input_id),
            model: "claude-3-5-sonnet".to_string(),
            tokens_input: 1000,
            tokens_output: 500,
            tokens_cache_read: Some(200),
            tokens_cache_write: Some(50),
            cost_usd: 0.010_837_5,
            duration_ms: Some(1500),
            provider: "anthropic".to_string(),
            timestamp: Utc::now(),
        };

        let usage_id = db.record_resource_usage(&usage)?;
        assert!(usage_id > 0);

        // Retrieve and verify, querying the table directly
        // (the `get_resource_usage` accessor was removed as dead code, #7567)
        struct Row {
            model: String,
            tokens_input: i64,
            tokens_output: i64,
            tokens_cache_read: Option<i64>,
            tokens_cache_write: Option<i64>,
            cost_usd: f64,
            duration_ms: Option<i64>,
            provider: String,
        }
        let row = db.conn.query_row(
            "SELECT model, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, cost_usd, duration_ms, provider \
             FROM resource_usage WHERE input_id = ?1",
            params![input_id],
            |r| {
                Ok(Row {
                    model: r.get(0)?,
                    tokens_input: r.get(1)?,
                    tokens_output: r.get(2)?,
                    tokens_cache_read: r.get(3)?,
                    tokens_cache_write: r.get(4)?,
                    cost_usd: r.get(5)?,
                    duration_ms: r.get(6)?,
                    provider: r.get(7)?,
                })
            },
        )?;
        assert_eq!(row.model, "claude-3-5-sonnet");
        assert_eq!(row.tokens_input, 1000);
        assert_eq!(row.tokens_output, 500);
        assert_eq!(row.tokens_cache_read, Some(200));
        assert_eq!(row.tokens_cache_write, Some(50));
        assert!((row.cost_usd - 0.010_837_5).abs() < 0.0001);
        assert_eq!(row.duration_ms, Some(1500));
        assert_eq!(row.provider, "anthropic");

        Ok(())
    }

    // Issue Claim Registry tests: see claims.rs
}
