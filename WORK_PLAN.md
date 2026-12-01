# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-01T04:42:40Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#15101**: fix: refuse writer seat jobs before lease when no writer is published *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time *(held: champion merge-risk hold)*
- **#16133**: fix: admit double-quoted bare variables in the post-verdict.sh heredoc opener *(held: champion merge-risk hold)*
- **#16135**: refactor: consolidate git rev-parse --git-common-dir onto git_utils helpers *(held: champion merge-risk hold)*
- **#16169**: fix: match spaced parens and any separator-free name in rm-scope function headers *(held: champion merge-risk hold)*
- **#16181**: fix: record withheld-title closed issues as redacted WORK_LOG rows *(held: champion merge-risk hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#16140**: Stale .loom/.judge-N-started marker is not gitignored and makes check-main-clean exit 3 for every role on the host

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(held)*
- **#12993**: Shadow evaluation of the new Champion (2026-10-20): 1/95 holds cleared — ranked remaining causes + fixtures *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans
- **#14566**: Telemetry: about 40% of OpenCode (GLM) runs on 0.19.1316 emit no loom.runtime.usage row *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(held)*
- **#16127**: canonicalize_source_remote fails open to the clone's stale origin, re-introducing cross-host loom_source_remote churn
- **#16137**: Builder still draws tracker-marker issues: forge check-claim has no tracker leg and the finding-work listing is label-only (#13244 closed the daemon path only)
- **#16140**: Stale .loom/.judge-N-started marker is not gitignored and makes check-main-clean exit 3 for every role on the host
- **#16145**: Codex seat workspaces: evict private clones a seat has not used recently
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join
- **#16149**: Usage spans for Z.ai models carry no price or plan-credit estimate, and llm.billing is inconsistent for glm-5.4
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode
- **#16156**: agy runtime: a write-capable worker (worktree isolation, Loom control, role completion) so Antigravity can run Builder and Judge *(held)*
- **#16163**: A sandbox-unavailable Judge step still writes a no-verdict record, holding the PR for the seat's fault

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

- **#15828**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1)
- **#16032**: operator-decision resolve: a trusted client that shows a prepared slate and signs the attestation (#15384 slice 2)
- **#16140**: Stale .loom/.judge-N-started marker is not gitignored and makes check-main-clean exit 3 for every role on the host
- **#16145**: Codex seat workspaces: evict private clones a seat has not used recently

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills — open PR #13997 (approved)
- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans
- **#14376**: Refuse a peer-owned claim before handing a new worktree to a Builder
- **#14936**: Diagnose writer renewal and refuse private-seat write jobs before leasing when credentials are missing
- **#15033**: Remove 7 superseded pub functions (and GraphqlReading) in loom-daemon kept alive only by self-tests
- **#15246**: rm-scope guard: function-definition header still fails open for 'name ( )' spacing and non-allowlisted bash function names
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered)
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied
- **#15463**: rm-scope: brace-bodied function admits a relative rm operand that its top-level twin denies
- **#15490**: Docs: SANDBOX_UNAVAILABLE no longer leaves effective Codex account health untouched for sweep steps
- **#15583**: Consolidate duplicate gh argv and gh api parsers in gh_invocation onto route::split_with and api_request
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed
- **#15824**: Consolidate duplicated Codex provider-health feedback between sweep_registry and role_runner
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR
- **#16098**: Primary-checkout guard: the judge.md verdict spelling with "$REVIEW_STARTED" is still denied (follow-up to #15504)
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path
- **#16124**: Consolidate 13 duplicated git rev-parse --git-common-dir helpers in loom-daemon into git_utils
- **#16127**: canonicalize_source_remote fails open to the clone's stale origin, re-introducing cross-host loom_source_remote churn
- **#16129**: Three more role-log readers run past the next tick's header (failure detail, hook_denied, toolless_launch)
- **#16131**: Resync waiver: upstream_path map lacks the top-level .claude/.github/.loom single-file surfaces, so every resync touching .claude/README.md or .claude/settings.json is held
- **#16132**: resync: the #15745 installed_files extension writes manifest entries for paths on .loom-retired.list (8 phantom entries in one v0.20.59 resync)
- **#16137**: Builder still draws tracker-marker issues: forge check-claim has no tracker leg and the finding-work listing is label-only (#13244 closed the daemon path only)
- **#16138**: Guard: pcm_blank() is quadratic in a single-line substitution body (20KB+ adds seconds to the PreToolUse Bash hook)
- **#16139**: Resync opens a PR on a stale version branch after a non-fast-forward push
- **#16142**: Resync waiver: carve out installer-written .claude/settings.json hook-wiring diffs
- **#16143**: bug(ratification-lane): bound_verdict drops the review past MAX_VERDICT_CHARS (4000) — a long key review posts partial, with no split, no refusal and no stored copy
- **#16146**: defaults/scripts: three live ${var,,} expansions are bash-4-only, violating the bash 3.2 target (#7749)
- **#16147**: render_plan_body: PRs Awaiting Review is search-backed, so a PR missing from GitHub's search index silently vanishes from the plan and its count
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join
- **#16149**: Usage spans for Z.ai models carry no price or plan-credit estimate, and llm.billing is inconsistent for glm-5.4
- **#16151**: Guide: WORK_LOG drops the whole row when a closed issue's title is unsafe to publish, so the omission never terminates
- **#16155**: Share per-seat directory, mount-overlap, lifecycle, and pre-exec binding helpers between Claude and OpenCode seats
- **#16157**: agy: live-verify path-scoped writes, MCP enforcement and sandbox on the pinned build (verdict for the write-capable worker)
- **#16161**: fleet drain prints a 'repo:remote --down <ssh-host>' teardown command that no longer exists (/repo:remote removed in Repo Skills 0.27.0)
- **#16162**: Suppress or attribute loom:issue label writes onto tracker-marker issues (split from #16137)
- **#16163**: A sandbox-unavailable Judge step still writes a no-verdict record, holding the PR for the seat's fault
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate
- **#16167**: observability: pick.decision chunk count scales with the draw pool per role tick and invoke github is one span per forge call — bound the sustained OTLP queue load

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#12969**: feat: age-bound Codex rollout history in live profiles *(held)*
- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#15047**: refactor: drop superseded zero-caller pub helpers from loom-daemon *(held)*
- **#15679**: fix: run role-command check on live step spawn; retire locked spawn *(held)*
- **#16174**: fix: print provider-neutral teardown guidance in fleet drain
- **#16176**: fix: derive the Guide work plan's review list from the open-PR inventory, not a labelled query
- **#16178**: fix: post long ratification-lane reviews in parts instead of truncating
- **#16180**: fix: admit the single-file resync surfaces to the strict waiver proof
- **#16183**: docs(agy): record the 1.5.18 write-capable policy verdict
- **#16184**: fix(resync): preserve tracked loom_source_remote on no-answer lookup
- **#16185**: perf: make substitution blanking and trim linear in checkout guard
- **#16186**: fix: reap a sandbox-unavailable step's PR lease with its own reason, not exited
- **#16187**: fix(fleet-sync): open a resync PR for a retained branch only when it contains the current base

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills — closes #13957
- **#14384**: fix: require native ownership before handing a fresh worktree to a Builder — closes #14376
- **#15101**: fix: refuse writer seat jobs before lease when no writer is published — closes #14936 *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time — closes #16118 *(held: champion merge-risk hold)*
- **#16133**: fix: admit double-quoted bare variables in the post-verdict.sh heredoc opener — closes #16098 *(held: champion merge-risk hold)*
- **#16135**: refactor: consolidate git rev-parse --git-common-dir onto git_utils helpers — closes #16124 *(held: champion merge-risk hold)*
- **#16169**: fix: match spaced parens and any separator-free name in rm-scope function headers — closes #15246 *(held: champion merge-risk hold)*
- **#16175**: feat: name the launched model on role_attempt and dispatch_step spans — closes #16148
- **#16181**: fix: record withheld-title closed issues as redacted WORK_LOG rows — closes #16151 *(held: champion merge-risk hold)*

## Proposed

Issues carrying `loom:curated`.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it) *(curated)* *(held)*
- **#8525**: tracing: instrument sweep phases and role attempts, including Pi/OpenCode and repair cycles *(curated)* *(held)*
- **#8698**: Live end-to-end verification of the credential egress proxy (AC5 of #8674) *(curated)* *(held)*
- **#9136**: main ruleset: bypass_actors 'RepositoryRole:always' makes pull_request and required_status_checks advisory *(curated)* *(held)*
- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(curated)* *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(curated)* *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version *(curated)*
- **#10838**: merge_pr_reconcile_differential: claim-gate differential disagrees on case-variant duplicate label (loom:buildinG) *(curated)* *(held)*
- **#10941**: No-PR retry hold fires when the only remaining work is a live check or a cross-repo PR *(curated)* *(held)*
- **#11112**: Remove the safehouse (Matrix) integration from Loom: narration, ChatOps/Concierge, peer-claim channel (forge leases remain) *(curated)*
- **#11283**: OpenCode 2.x guarded launches: load the native-tools plugin via the 2.x default-export shape, live-verify, flip guard_verified *(curated)* *(held)*
- **#11284**: Runtime readiness: per-repo, per-stage weighted model selection in fleet-gitops *(curated)* *(held)*
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(curated)* *(held)*
- **#11300**: Z.ai seat telemetry via the egress proxy in transparent observe mode: per-request tokens/latency/429s to SigNoz, OpenCode headers untouched *(curated)* *(held)*
- **#11595**: Pause-and-roll budget path can still kill an in-flight merge-pr.sh (follow-up to #11263) *(curated)* *(held)*
- **#11703**: Config precedence: fleet-gitops values must override repo-committed .loom/config.json (general rule + enforcement) *(curated)* *(held)*
- **#11911**: Finish retiring daemon-spawned /loom:sweep and merge the two concurrency budgets *(curated)* *(held)*
- **#12029**: Telemetry: merge runs record PR number and observed result (merge-pr chokepoint) — Judge parts moved to #12362; held behind #12063 *(curated)* *(held)*
- **#12063**: Umbrella: refactor merge-pr to a minimal contract (deletion-first slices; merge queue after the 2AMLogic move) *(curated)*
- **#12094**: Retire the telemetry replay subsystem and the kinds left without a producer by #11301 *(curated)* *(held)*
- **#12248**: Retired hold labels: remove core registry/work_finder readers (1/3 of #11843) *(curated)* *(held)*
- **#12304**: Epic: fleet discovery from one mirror read per tick — zero forge reads for discovery; delete per-host listing paths *(curated)*
- **#12320**: Cleanup once every worker reads the worklist: delete the per-call `forge_mirror` discovery path, `maxStalenessSecs` and `per_call`; docs and ADR-0024; direct backend preserved *(curated)* *(held)*
- **#12408**: Live-verify epic child discovery against sky130-sar-adc#23 (follow-up to #12388) *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12626**: docs: /repo:release Phase 1.5 CHANGELOG completeness gate has no seam for generated-notes policy *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12713**: Part-of merges re-queue the issue to Builders: landed-route marker is read as a Curator 'kept' decision *(curated)* *(held)*
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13317**: Audit Champion merge-risk self-releases two weeks after #12960 is live *(curated)* *(held)*
- **#13378**: Scope trust for github-actions[bot] to ci-daily tracker authorship instead of repo-wide trustedCommenters (alternative to #13340) *(curated)* *(held)*
- **#13486**: Champion resync waiver: a byte-identical test under .loom/scripts/tests/ is not a merge-gate path — every release shipping test-champion-resync-waiver.sh holds all resync PRs *(curated)* *(held)*
- **#13521**: Builder: ~11% of fleet sweeps still end without an outcome line after #13447 (worker-3 29%, worker-4 0%) *(curated)* *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(curated)*
- **#13590**: Observe convert_awaiting_revision_parks on a live Guide tick (#10936 follow-up) *(curated)* *(held)*
- **#13640**: ci_telemetry: owner-kind probe users/2amlogic hangs 120s every cycle in the daemon (0.3s by hand) and a timeout never fails over — 2AMLogic CI dropped 20+ days *(curated)* *(held)*
- **#13668**: Replay strict resync waiver on recent fasterhenry resync PRs (follow-up to #13665) *(curated)* *(held)*
- **#13720**: worktree.issue_state_rest reads spike every 4 h (synchronized cache expiry?) *(curated)* *(held)*
- **#13933**: forge_auth forwards an expired token: a stale per-workspace gh-config-by-owner wins over the refreshed primary one *(curated)* *(held)*
- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills *(curated)*
- **#13966**: Z.ai weekly-limit 429 is bad-marked for 60 s: exhausted keys are relaunched all day and the role never falls through to Claude *(curated)* *(held)*
- **#14218**: Verify the repaired publish paths actually fire after the org transfer (post-merge live check for #14158) *(curated)*
- **#14232**: Spike: does regenerating CODEX_HOME/config.toml with inline hooks per launch avoid the private-clone hook-trust prompt? *(curated)* *(held)*
- **#14292**: test flake: test-docs-guide-lock.sh Test 4 (#5573 race) fails on Shell Test Suites (hermetic, 2/2) — two concurrent acquires both win *(curated)* *(held)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14376**: Refuse a peer-owned claim before handing a new worktree to a Builder *(curated)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher *(curated)* *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14465**: Serve hold diagnostics, curation labels and blocker notifications from loom-tools *(curated)* *(held)*
- **#14530**: Live-verify the admitted loom-tools forge writes against a controlled repository *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14553**: Live-verify the migrated merge-queue actions in tools-only session mode (#14520 AC3 remainder) *(curated)* *(held)*
- **#14560**: Work-finder completion gaps leave the Fleet queue stale *(curated)*
- **#14566**: Telemetry: about 40% of OpenCode (GLM) runs on 0.19.1316 emit no loom.runtime.usage row *(curated)* *(held)*
- **#14583**: Keep quiet dispatch disposition rows inside the five-minute Fleet freshness target *(curated)* *(held)*
- **#14665**: Live verification: post-fix Codex usage-missing breakdown and the 17 unaccounted runs (#14664) *(curated)* *(held)*
- **#14685**: Live-verify Docker retention per-evaluation summaries on a containerd-store worker (#14679 follow-up) *(curated)* *(held)*
- **#14741**: pricing: gpt-6.2-astra is not on the pricing card; every Codex step is costed at the Sonnet fallback *(curated)* *(held)*
- **#14765**: Live verification: session_reconcile creates an App-only private-clone seat after #14744 *(curated)* *(held)*
- **#14808**: A PR that says "Part of #<operator-held tracker>" inherits the hold and is never drawn by Judge or Doctor, with no visible reason (three chip PRs stalled 6 to 27 days; a fourth held with no visible reason) *(curated)* *(held)*
- **#14810**: A parked PR whose blocker cleared but which now conflicts with main has no route back: the unblock check reports it Held and Doctor's hold exclusion hides it *(curated)* *(held)*
- **#14811**: Roll requeue of a Curator step uses the Builder restore: adds loom:issue, leaves loom:curating, and the issue is never drawn again *(curated)* *(held)*
- **#14859**: Live verification: stale loom:curating recovery after the #14816 reconciler rolls out (gf180-pll#753, klayout-tools#6731/#6845, fleet count) *(curated)* *(held)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#14935**: Fetch private-seat clones through the configured fleet Git read relay *(curated)* *(held)*
- **#14936**: Diagnose writer renewal and refuse private-seat write jobs before leasing when credentials are missing *(curated)*
- **#14947**: Live baseline: record one real off-tick seat-reclaim walk (per-seat elapsed and outcome) *(curated)* *(held)*
- **#14952**: Per-ticket agent scratch roots on /Volumes/Stripe are never cleaned up (~300 new dirs/day, volume fills) *(curated)* *(held)*
- **#15054**: Live verification: private-seat /tmp stays flat with caches on /workspace/cache (AC from #14929) *(curated)* *(held)*
- **#15070**: Gitea qualification: record the numbered Judge/Doctor gate outcomes (#14939 AC4) *(curated)* *(held)*
- **#15105**: lease pr check answers PR_LEASE_STATE=unknown for every PR/role on a host, silently blocking every Judge approval *(curated)* *(held)*
- **#15161**: Gitea reads use curl's %header{} write-out, which needs curl >= 7.84 *(curated)*
- **#15246**: rm-scope guard: function-definition header still fails open for 'name ( )' spacing and non-allowlisted bash function names *(curated)*
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered) *(curated)*
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied *(curated)*
- **#15463**: rm-scope: brace-bodied function admits a relative rm operand that its top-level twin denies *(curated)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15490**: Docs: SANDBOX_UNAVAILABLE no longer leaves effective Codex account health untouched for sweep steps *(curated)*
- **#15692**: Triage remaining hand-rolled Command::new("git") sites in test code after the test_git_helpers consolidation *(curated)* *(held)*
- **#15713**: resync: prune_stale_manifest_entries() cannot prune retired .claude/commands/loom/* entries (#14012 gap) *(curated)* *(held)*
- **#15729**: checkout_ff: emit a record per fast-forward it performs, so a managed checkout's mover is attributable from the store *(curated)* *(held)*
- **#15828**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1) *(curated)*
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR *(curated)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)* *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(curated)* *(held)*
- **#16032**: operator-decision resolve: a trusted client that shows a prepared slate and signs the attestation (#15384 slice 2) *(curated)*
- **#16084**: Live verification: a daemon Judge step settles a mid-run red on a slow-CI PR (#15946) *(curated)* *(held)*
- **#16098**: Primary-checkout guard: the judge.md verdict spelling with "$REVIEW_STARTED" is still denied (follow-up to #15504) *(curated)*
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path *(curated)*
- **#16127**: canonicalize_source_remote fails open to the clone's stale origin, re-introducing cross-host loom_source_remote churn *(curated)*
- **#16129**: Three more role-log readers run past the next tick's header (failure detail, hook_denied, toolless_launch) *(curated)*
- **#16131**: Resync waiver: upstream_path map lacks the top-level .claude/.github/.loom single-file surfaces, so every resync touching .claude/README.md or .claude/settings.json is held *(curated)*
- **#16132**: resync: the #15745 installed_files extension writes manifest entries for paths on .loom-retired.list (8 phantom entries in one v0.20.59 resync) *(curated)*
- **#16137**: Builder still draws tracker-marker issues: forge check-claim has no tracker leg and the finding-work listing is label-only (#13244 closed the daemon path only) *(curated)*
- **#16138**: Guard: pcm_blank() is quadratic in a single-line substitution body (20KB+ adds seconds to the PreToolUse Bash hook) *(curated)*
- **#16139**: Resync opens a PR on a stale version branch after a non-fast-forward push *(curated)*
- **#16140**: Stale .loom/.judge-N-started marker is not gitignored and makes check-main-clean exit 3 for every role on the host *(curated)*
- **#16142**: Resync waiver: carve out installer-written .claude/settings.json hook-wiring diffs *(curated)*
- **#16143**: bug(ratification-lane): bound_verdict drops the review past MAX_VERDICT_CHARS (4000) — a long key review posts partial, with no split, no refusal and no stored copy *(curated)*
- **#16145**: Codex seat workspaces: evict private clones a seat has not used recently *(curated)*
- **#16146**: defaults/scripts: three live ${var,,} expansions are bash-4-only, violating the bash 3.2 target (#7749) *(curated)*
- **#16147**: render_plan_body: PRs Awaiting Review is search-backed, so a PR missing from GitHub's search index silently vanishes from the plan and its count *(curated)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(curated)*
- **#16149**: Usage spans for Z.ai models carry no price or plan-credit estimate, and llm.billing is inconsistent for glm-5.4 *(curated)*
- **#16150**: Resync lane re-proposes a closed, conflicting head unchanged: branch is reused, never recut from the default branch *(curated)*
- **#16151**: Guide: WORK_LOG drops the whole row when a closed issue's title is unsafe to publish, so the omission never terminates *(curated)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)*
- **#16154**: resync-installed.sh records retired files in install-metadata.json installed_files *(curated)*
- **#16157**: agy: live-verify path-scoped writes, MCP enforcement and sandbox on the pinned build (verdict for the write-capable worker) *(curated)*
- **#16161**: fleet drain prints a 'repo:remote --down <ssh-host>' teardown command that no longer exists (/repo:remote removed in Repo Skills 0.27.0) *(curated)*
- **#16162**: Suppress or attribute loom:issue label writes onto tracker-marker issues (split from #16137) *(curated)*
- **#16163**: A sandbox-unavailable Judge step still writes a no-verdict record, holding the PR for the seat's fault *(curated)*
- **#16164**: pi_usage: is_launch_log_path refuses the step log a step-dispatched Pi launch writes, so its usage is always unattributable *(curated)*
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate *(curated)*
- **#16167**: observability: pick.decision chunk count scales with the draw pool per role tick and invoke github is one span per forge call — bound the sustained OTLP queue load *(curated)*
- **#16179**: Say why a Champion role tick ended in failure, in its pick.decision record *(curated)*

## Proposed (Architect / Hermit)

- **#13071**: Peer claims: move machine coordination off rendered room messages (custom event type / state events) *(architect)* *(held)*
- **#14186**: Decide whether to retire the sweep warning for out-of-set dependencies *(hermit)* *(held)*
- **#15212**: Remove superseded parse_queue_ref and members_for from group_authz.rs *(hermit)* *(held)*
- **#15364**: Remove unused Autoprefixer from the desktop quickstart *(hermit)* *(held)*
- **#15410**: Remove the senderless SQLite issue_claims registry and its nine IPC requests (~1,200 LOC) *(hermit)* *(held)*
- **#15568**: Remove three remaining senderless terminal IPC requests (GetTerminalOutput, GetTerminalActivity, GetCurrentCommit) and their unreachable output-scraping chain (~2,800 LOC) *(hermit)* *(held)*
- **#15601**: Reuse the reaper’s send_group_signal in role timeouts *(hermit)* *(held)*
- **#16113**: Remove unused forge_gh_repo_safe wrong-repo escalation ladder and test-repo-mismatch-fallback.sh (~495 LOC) *(hermit)* *(held)*

## Epics

- **#4489**: [Epic #4167 Phase 4] Routinely deploy Codex through loom-daemon with provider-aware account management *(held)*
- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(held)*
- **#12304**: Epic: fleet discovery from one mirror read per tick — zero forge reads for discovery; delete per-host listing paths
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 6 |
| Very important | 1 |
| Important | 15 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 4 |
| In Progress (`loom:building`) | 37 |
| Held, no other bucket | 67 |
| PRs awaiting review | 13 |
| Approved PRs awaiting merge | 9 |
| Curated | 120 |
| Architect / Hermit proposals | 8 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
