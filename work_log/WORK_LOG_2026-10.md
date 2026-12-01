# Work Log Archive — 2026-10

Sections moved byte-for-byte from [WORK_LOG.md](../WORK_LOG.md) by `loom-daemon work-docs archive`.

### 2026-10-01

- **PR #9918**: fix(role-runner): size PR-role width from last-known debt, not fresh-only (#9414)
- **PR #9917**: fix(loom-daemon): isolate building_heal tests from the real sweep journal
- **Issue #9907** (closed): Test isolation bug: building_heal.rs tests use real ~/.loom/sweeps.json instead of LOOM_SWEEPS_JOURNAL_PATH override
- **PR #9905**: fix(observability): NULL-guard ci-queries section 5 so a jobless failed run is not a logless job
- **PR #9894**: fix(overlap-replay): patch-preserving reconstruction, honest conflict labels, line-metric invariants (#9785)
- **PR #9892**: observability(signoz): execute eta-queries.sql against the pinned ClickHouse
- **PR #9891**: docs(sweep): pin the merge settle budget under the caller's timeout at both sweep callsites
- **PR #9890**: fix(guard): resolve bare $(pwd) capture without a same-command cd (#9885)
- **Issue #9885** (closed): Guard force-op:detached false-positive: $(pwd)-captured cwd treated as unresolved, blocks own-worktree resync (51 events)
- **PR #9883**: mail-send: send the raw paste as body; title and summary optional
- **PR #9880**: fix(forge): Gitea workflow-runs and close-targets fail closed (#9879)
- **Issue #9879** (closed): forge(gitea): fail-closed workflow-runs + fenced close-targets (9794/9796 slice)
- **PR #9875**: fix(observability): make the SigNoz self-telemetry remediation runnable as written
- **PR #9871**: feat(breaker): trip-time budget attribution — pool used vs this host's own spend (#9855)
- **PR #9869**: fix(guards): mask unquoted-delimiter cat-heredoc bodies in the catastrophic scan
- **PR #9863**: fix(dashboard): clear 5 high-severity npm advisories via sharp/undici overrides
- **Issue #9860** (closed): Guard: strip_literal_text()'s $(-floor false-denies the --body heredoc-capture idiom at the catastrophic tier
- **PR #9858**: prompts: the remaining role prompts route comment writes through post-comment.sh (batch 2, closes #9773)
- **PR #9857**: observability(signoz): execute the queue-starvation alert rule against the pinned ClickHouse
- **PR #9854**: prompts: builder/judge/standdown comment writes through post-comment.sh (batch 1 of #9773)
- **PR #9846**: fix(champion): drop bare .sql from CRITICAL_PATTERNS so reference query SQL stops arming the critical-file hold
- **PR #9844**: feat(observability): live session.output producer contract (#9764)
- **PR #9840**: chore: resync installed Loom surfaces
- **PR #9834**: shell: one comment entry + the dashboard footer at every shell chokepoint (#9774)
- **PR #9833**: observability(signoz): execute the queue/quota gauge SQL against the pinned ClickHouse
- **PR #9827**: test(pr_planning): feed the fallback guard trusted marker authors (fix main red since #9821)
- **PR #9826**: feat(overlap-replay): historical replay harness — frozen predictions vs eventual PR outcomes (#9785)
- **Issue #9824** (closed): main red: pr_planning real_fallback_guard_preserves_velocity_alerts_and_decisions fails since #9821
- **PR #9821**: security: trust-filter judge-fallback-guard.sh's suppression marker (#9548/#9716)
- **PR #9818**: forge: one comment chokepoint that always appends the dashboard link (#9772)
- **PR #9817**: feat(security): a real Gitea permission probe (#9699)
- **Issue #9785** (closed): Historical Augment replay: predict from old issues and code, then measure actual PR overlap
- **Issue #9774** (closed): shell: single comment entry post-comment.sh + dashboard footer at the shell transport and on created bodies
- **Issue #9773** (closed): role prompts: post comments via post-comment.sh so agent comments carry the dashboard link
- **Issue #9772** (closed): loom-daemon: one comment chokepoint (forge comment) that always appends the dashboard link
- **Issue #9764** (closed): observability: stream issue-scoped agent output to OTLP during active runs
- **Issue #9747** (closed): [ci-daily] Supply Chain
- **PR #9733**: docs(adr): combined-PR consolidation contract (#9687)
- **Issue #9699** (closed): write scope: a real Gitea permission probe (GiteaUnprobed answers WRITE today)
- **Issue #9687** (closed): Merge consolidation: specify eligibility, failure recovery and component ownership (9063 next-stage design)
- **Issue #9414** (closed): demand ledger: partially stale axis under-counts debt and can hold judge/doctor width below Phase 1 (#9392 follow-up)
- **Issue #9395** (closed): Sweep merge callsites share Champion's #9096 settle-wait/tool-timeout race
- **Issue #9380** (closed): dashboard: 4 high-severity npm advisories (sharp/libheif via miniflare+wrangler)
- **Issue #9375** (closed): sync-ruleset.sh: create a baseline branch ruleset when none exists (follow-up to #9287)
- **Issue #9357** (closed): Champion critical-file hold: bare .sql pattern false-positives on reference queries (defaults/observability/)
- **Issue #9177** (closed): merge-pr.sh: forge_merge_pr() ignores the resolved merge method, always squash-merges
- **Issue #8889** (closed): Confirm via SSH whether [operator host] (#8509) or [private host] (#8779) has a genuine safehouse mesh break
- **Issue #8834** (closed): Backlog sweep: judge pass + land the remaining open PRs (38 as of 2026-09-24)
- **Issue #8821** (closed): loom-daemon is DOWN on [private host] and watchdog recovery is exhausted
- **Issue #8646** (closed): peer-claim coordination is DEGRADED on [private host] (#6157 Layer 3)
- **PR #9775**: observability(signoz): execute cycle-time-extract.sql against the pinned ClickHouse
- **PR #9636**: fix(security): Loom writes only to repos it manages (#9548)
- **PR #9812**: ci: link Linux builds with lld (item 4 of #9065)
- **Issue #9364** (closed): CI: item 4 of #9065 — cheaper linking/compilation (mold or lld, CARGO_INCREMENTAL=0), measured before and after
- **PR #9810**: docs: state what Loom optimizes for — and when it is the wrong tool (hackathon fit note)
- **Issue #9362** (closed): docs: state what Loom optimizes for — and that it is the wrong tool under time pressure (hackathon fit note)
- **PR #9813**: docs(gitea-qualification): scaffold Gitea Cloud provisioning runbook + credential manifest
- **Issue #9768** (closed): chore(config): hyperparameters polish — lease TTL hot-apply, hyperparams validate, docs pointers
- **PR #9780**: feat(config): hot-apply the lease TTL, add hyperparams --validate, link the docs

