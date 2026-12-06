# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-06T03:34:12Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills *(held: champion merge-risk hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate *(held: champion merge-risk hold)*
- **#16617**: fix(merge-queue): bind merge authorization to the daemon's writer App *(held: champion merge-risk hold)*
- **#16683**: feat: record forge outputs on closing loom.role_attempt spans *(held: champion critical-file hold)*
- **#16717**: Champion: protected-merge safeguards; operator only for a grant widening *(held: champion merge-risk hold: human evidence gate)*
- **#16735**: feat: add loom-daemon scratch dir for session-owned build dirs *(held: champion merge-risk hold)*
- **#16807**: fix: share one install-metadata reader between installer and verifier *(held: champion merge-risk hold)*
- **#16813**: fix(guard): pass the rm scan's builtin list to awk by environment *(held: champion merge-risk hold)*
- **#16816**: feat: add opt-in linked install mode with host version channels *(held: champion merge-risk hold)*
- **#16818**: fix(hooks): read a dangling .loom/hooks target with readlink -n *(held: champion merge-risk hold)*
- **#16824**: fix(guard): treat <> read-write redirection as a write target *(held: champion merge-risk hold)*
- **#16828**: fix(guard): scan write idioms inside double-quoted substitutions *(held: champion merge-risk hold)*
- **#16831**: fix(guard): read &> / &>> redirect targets as writes in worktree confinement *(held: champion merge-risk hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(held)*
- **#14396**: loom-tools Phase 3b: forge write and merge commands — epic #12708 *(held)*
- **#14398**: loom-tools Phase 3d: switch roles, skills and wrappers to loom-tools — epic #12708 *(held)*
- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher *(held)*
- **#14462**: Expose issue lifecycle commands in loom-tools sessions *(held)*
- **#14463**: Run the sanctioned merge path in a tools-only session *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(held)*
- **#14465**: Serve hold diagnostics, curation labels and blocker notifications from loom-tools *(held)*
- **#14530**: Live-verify the admitted loom-tools forge writes against a controlled repository *(held)*
- **#14553**: Live-verify the migrated merge-queue actions in tools-only session mode (#14520 AC3 remainder) *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(held)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(held)*
- **#16156**: agy runtime: a write-capable worker (worktree isolation, Loom control, role completion) so Antigravity can run Builder and Judge *(held)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16592**: Export current daemon process RSS in bytes for each host *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

_None._

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills — open PR #13997 (held)
- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#15033**: Remove 7 superseded pub functions (and GraphqlReading) in loom-daemon kept alive only by self-tests
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered)
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it
- **#16399**: Linked install mode: opt-in linked installer and host version layout
- **#16420**: Linked install mode: script-location repo roots spelled from BASH_SOURCE (sibling of the SCRIPT_DIR set)
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA
- **#16590**: Bind merge-queue authorization to the trusted status writer
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug
- **#16652**: Telemetry: record the runtime session id on each role attempt so archived transcripts can be joined and scored
- **#16653**: Telemetry: record what a role attempt produced on the forge (issues filed, PRs opened, labels, merges)
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity
- **#16787**: manifest.sh jq-less awk fallbacks truncate installed_links/installed_files on bracketed or quoted paths
- **#16811**: guard-destructive: extract_rm_targets fails with `awk: newline in string` on macOS awk and denies as masker-failed
- **#16817**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1)
- **#16821**: guard-destructive-generic.sh: <> read-write redirection into the main checkout is not seen as a write (worktree confinement)
- **#16823**: guard-destructive-generic.sh: a write idiom inside a double-quoted command substitution (echo "$(cat > <main>/f)") is not seen as a write (worktree confinement)
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement)
- **#16826**: guard-destructive-generic.sh: &> and &>> combined redirection into the main checkout is not seen as a write (worktree confinement)
- **#16829**: guard-destructive-generic.sh: a > or >> glued to the preceding word (cat src>MAIN/f) is not seen as a write (worktree confinement)
- **#16830**: guard-destructive-generic.sh: a trailing bare > / >> redirect hides the cp/mv destination (cp src MAIN/f > /dev/null allows) (worktree confinement)
- **#16832**: guard-destructive-generic.sh: an unterminated quote in an interpreter-fed heredoc body hides the write after the heredoc (worktree confinement)
- **#16833**: guard-destructive-generic.sh: a ')' that is not the substitution's closing paren hides a real write on a later heredoc-body line (worktree confinement)
- **#16834**: guard-destructive-generic.sh: ANSI-C $'…' quoting leaves the write scan inside a quote (worktree confinement)
- **#16835**: guard-destructive-generic.sh: a >| clobber redirect into the main checkout is not seen as a write (echo x >| MAIN/f allows) (worktree confinement)
- **#16836**: guard-destructive-generic.sh: a {varname}> redirect into the main checkout is not seen as a write (cat x {o}> MAIN/f allows) (worktree confinement)
- **#16837**: guard-destructive-generic.sh: cp/mv -t DIR puts the destination in an option argument the cp/mv scan never judges (cp -t MAIN/hooks src allows) (worktree confinement)
- **#16838**: guard-destructive-generic.sh: a redirection operand that is one shell word but several whitespace tokens hides the cp/mv destination (cp src MAIN/f > /tmp/lo\ g.txt allows) (worktree confinement)

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#12969**: feat: age-bound Codex rollout history in live profiles *(held)*
- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#15679**: fix: run role-command check on live step spawn; retire locked spawn *(held)*
- **#16770**: fix(scripts): resolve BASH_SOURCE-spelled repo roots through _find_repo_root *(held)*

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills — closes #13957 *(held: champion merge-risk hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate — closes #16539 *(held: champion merge-risk hold)*
- **#16617**: fix(merge-queue): bind merge authorization to the daemon's writer App — closes #16590 *(held: champion merge-risk hold)*
- **#16683**: feat: record forge outputs on closing loom.role_attempt spans — closes #16653 *(held: champion critical-file hold)*
- **#16717**: Champion: protected-merge safeguards; operator only for a grant widening — closes #16712 *(held: champion merge-risk hold: human evidence gate)*
- **#16735**: feat: add loom-daemon scratch dir for session-owned build dirs *(held: champion merge-risk hold)*
- **#16807**: fix: share one install-metadata reader between installer and verifier — closes #16787 *(held: champion merge-risk hold)*
- **#16813**: fix(guard): pass the rm scan's builtin list to awk by environment — closes #16811 *(held: champion merge-risk hold)*
- **#16816**: feat: add opt-in linked install mode with host version channels — closes #16399 *(held: champion merge-risk hold)*
- **#16818**: fix(hooks): read a dangling .loom/hooks target with readlink -n *(held: champion merge-risk hold)*
- **#16824**: fix(guard): treat <> read-write redirection as a write target — closes #16821 *(held: champion merge-risk hold)*
- **#16828**: fix(guard): scan write idioms inside double-quoted substitutions — closes #16823 *(held: champion merge-risk hold)*
- **#16831**: fix(guard): read &> / &>> redirect targets as writes in worktree confinement — closes #16826 *(held: champion merge-risk hold)*

## Proposed

Issues carrying `loom:curated`.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it) *(curated)*
- **#8525**: tracing: instrument sweep phases and role attempts, including Pi/OpenCode and repair cycles *(curated)* *(held)*
- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(curated)* *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(curated)* *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version *(curated)*
- **#10838**: merge_pr_reconcile_differential: claim-gate differential disagrees on case-variant duplicate label (loom:buildinG) *(curated)* *(held)*
- **#10941**: No-PR retry hold fires when the only remaining work is a live check or a cross-repo PR *(curated)* *(held)*
- **#11112**: Remove the safehouse (Matrix) integration from Loom: narration, ChatOps/Concierge, peer-claim channel (forge leases remain) *(curated)*
- **#11283**: OpenCode 2.x guarded launches: load the native-tools plugin via the 2.x default-export shape, live-verify, flip guard_verified *(curated)* *(held)*
- **#11284**: Runtime readiness: per-repo, per-stage weighted model selection in fleet-gitops *(curated)* *(held)*
- **#11286**: Z.ai api-keys pool fidelity: real exhaustion fixtures, reset-aligned cooldowns, per-account gauges, burn sampler misses guarded OpenCode stores *(curated)*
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
- **#12320**: Cleanup once every worker reads the worklist: delete the per-call `forge_mirror` discovery path, `maxStalenessSecs` and `per_call`; docs and ADR-0024; direct backend preserved *(curated)*
- **#12408**: Live-verify epic child discovery against sky130-sar-adc#23 (follow-up to #12388) *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12626**: docs: /repo:release Phase 1.5 CHANGELOG completeness gate has no seam for generated-notes policy *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12713**: Part-of merges re-queue the issue to Builders: landed-route marker is read as a Curator 'kept' decision *(curated)* *(held)*
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13317**: Audit Champion merge-risk self-releases two weeks after #12960 is live *(curated)* *(held)*
- **#13486**: Champion resync waiver: a byte-identical test under .loom/scripts/tests/ is not a merge-gate path — every release shipping test-champion-resync-waiver.sh holds all resync PRs *(curated)* *(held)*
- **#13521**: Builder: ~11% of fleet sweeps still end without an outcome line after #13447 (worker-3 29%, worker-4 0%) *(curated)* *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(curated)* *(held)*
- **#13590**: Observe convert_awaiting_revision_parks on a live Guide tick (#10936 follow-up) *(curated)* *(held)*
- **#13640**: ci_telemetry: owner-kind probe users/2amlogic hangs 120s every cycle in the daemon (0.3s by hand) and a timeout never fails over — 2AMLogic CI dropped 20+ days *(curated)* *(held)*
- **#13720**: worktree.issue_state_rest reads spike every 4 h (synchronized cache expiry?) *(curated)* *(held)*
- **#13933**: forge_auth forwards an expired token: a stale per-workspace gh-config-by-owner wins over the refreshed primary one *(curated)* *(held)*
- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills *(curated)*
- **#14218**: Verify the repaired publish paths actually fire after the org transfer (post-merge live check for #14158) *(curated)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher *(curated)* *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14530**: Live-verify the admitted loom-tools forge writes against a controlled repository *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14553**: Live-verify the migrated merge-queue actions in tools-only session mode (#14520 AC3 remainder) *(curated)* *(held)*
- **#14560**: Work-finder completion gaps leave the Fleet queue stale *(curated)*
- **#14583**: Keep quiet dispatch disposition rows inside the five-minute Fleet freshness target *(curated)* *(held)*
- **#14665**: Live verification: post-fix Codex usage-missing breakdown and the 17 unaccounted runs (#14664) *(curated)* *(held)*
- **#14685**: Live-verify Docker retention per-evaluation summaries on a containerd-store worker (#14679 follow-up) *(curated)* *(held)*
- **#14741**: pricing: gpt-6.2-astra is not on the pricing card; every Codex step is costed at the Sonnet fallback *(curated)* *(held)*
- **#14765**: Live verification: session_reconcile creates an App-only private-clone seat after #14744 *(curated)* *(held)*
- **#14810**: A parked PR whose blocker cleared but which now conflicts with main has no route back: the unblock check reports it Held and Doctor's hold exclusion hides it *(curated)* *(held)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#14935**: Fetch private-seat clones through the configured fleet Git read relay *(curated)* *(held)*
- **#14947**: Live baseline: record one real off-tick seat-reclaim walk (per-seat elapsed and outcome) *(curated)* *(held)*
- **#14952**: Per-ticket agent scratch roots on /Volumes/Stripe are never cleaned up (~300 new dirs/day, volume fills) *(curated)* *(held)*
- **#15054**: Live verification: private-seat /tmp stays flat with caches on /workspace/cache (AC from #14929) *(curated)* *(held)*
- **#15070**: Gitea qualification: record the numbered Judge/Doctor gate outcomes (#14939 AC4) *(curated)* *(held)*
- **#15329**: Ratification lane: decide whether a repeated PostFailed should count toward the attempt cap *(curated)* *(held)*
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered) *(curated)*
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied *(curated)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15729**: checkout_ff: emit a record per fast-forward it performs, so a managed checkout's mover is attributable from the store *(curated)* *(held)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)* *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(curated)* *(held)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(curated)* *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(curated)* *(held)*
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate *(curated)*
- **#16172**: ci-daily macOS leg: 4 shell suites fail on macos-latest only (keeps #15828 open) *(curated)* *(held)*
- **#16182**: agy: measure --sandbox availability on the worker host class for the 1.5.18 pin *(curated)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16220**: Verify glm-5.4 usage spans carry the plan-credit estimate and unpriced marker once #16149 deploys *(curated)* *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16295**: Live-verify the memory-ceiling failure class on a real OOM-killed step (#16273 follow-up) *(curated)* *(held)*
- **#16358**: ci: observe a path-only PR to a new backend paths-filter entry running Rust Unit Tests (#16340 live check) *(curated)* *(held)*
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it *(curated)*
- **#16399**: Linked install mode: opt-in linked installer and host version layout *(curated)*
- **#16410**: Confirm #16307's fix on the fleet: Champion loom.runtime.usage rows with runtime=opencode + glm-* should be 0 over 7 days *(curated)* *(held)*
- **#16420**: Linked install mode: script-location repo roots spelled from BASH_SOURCE (sibling of the SCRIPT_DIR set) *(curated)*
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source *(curated)*
- **#16466**: Port Loom's rm/force-op/stash scope fixes upstream to Repo Skills *(curated)* *(held)*
- **#16468**: Port Loom's write-confinement, retiering and category fixes upstream to Repo Skills *(curated)* *(held)*
- **#16469**: Port residual core fixes upstream and make source-coupled guard suites behavioural *(curated)* *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)*
- **#16495**: Carry rm operand and call-site directory scope into the Repo Skills guard *(curated)* *(held)*
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate *(curated)*
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo *(curated)*
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA *(curated)*
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip *(curated)* *(held)*
- **#16590**: Bind merge-queue authorization to the trusted status writer *(curated)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)* *(held)*
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain *(curated)*
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals *(curated)*
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug *(curated)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16623**: Rust test a_daemon_still_open_for_writing_is_waited_for_not_broken_or_unknown fails on macOS *(curated)* *(held)*
- **#16637**: operator-decision history recovery rejects repo admin editor from GraphQL userContentEdits *(curated)* *(held)*
- **#16651**: Gemini (OpenCode) polling roles skip the no-work early exit: Hermit runs 11-26 min where Claude/Codex exit in ~1 min *(curated)* *(held)*
- **#16652**: Telemetry: record the runtime session id on each role attempt so archived transcripts can be joined and scored *(curated)*
- **#16653**: Telemetry: record what a role attempt produced on the forge (issues filed, PRs opened, labels, merges) *(curated)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure *(curated)*
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases *(curated)*
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create *(curated)*
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs *(curated)*
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost *(curated)*
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity *(curated)*
- **#16755**: daemon reads 16-29 GB per 2-3 min in bursts, mostly codex rollout files reopened tens of thousands of times *(curated)* *(held)*
- **#16781**: Judge input fingerprints never reach the captain on 0.20.86: every claim stays time-only *(curated)* *(held)*
- **#16787**: manifest.sh jq-less awk fallbacks truncate installed_links/installed_files on bracketed or quoted paths *(curated)*
- **#16811**: guard-destructive: extract_rm_targets fails with `awk: newline in string` on macOS awk and denies as masker-failed *(curated)*
- **#16817**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1) *(curated)*
- **#16821**: guard-destructive-generic.sh: <> read-write redirection into the main checkout is not seen as a write (worktree confinement) *(curated)*
- **#16823**: guard-destructive-generic.sh: a write idiom inside a double-quoted command substitution (echo "$(cat > <main>/f)") is not seen as a write (worktree confinement) *(curated)*
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement) *(curated)*
- **#16826**: guard-destructive-generic.sh: &> and &>> combined redirection into the main checkout is not seen as a write (worktree confinement) *(curated)*
- **#16829**: guard-destructive-generic.sh: a > or >> glued to the preceding word (cat src>MAIN/f) is not seen as a write (worktree confinement) *(curated)*
- **#16830**: guard-destructive-generic.sh: a trailing bare > / >> redirect hides the cp/mv destination (cp src MAIN/f > /dev/null allows) (worktree confinement) *(curated)*
- **#16832**: guard-destructive-generic.sh: an unterminated quote in an interpreter-fed heredoc body hides the write after the heredoc (worktree confinement) *(curated)*
- **#16833**: guard-destructive-generic.sh: a ')' that is not the substitution's closing paren hides a real write on a later heredoc-body line (worktree confinement) *(curated)*
- **#16834**: guard-destructive-generic.sh: ANSI-C $'…' quoting leaves the write scan inside a quote (worktree confinement) *(curated)*
- **#16835**: guard-destructive-generic.sh: a >| clobber redirect into the main checkout is not seen as a write (echo x >| MAIN/f allows) (worktree confinement) *(curated)*
- **#16836**: guard-destructive-generic.sh: a {varname}> redirect into the main checkout is not seen as a write (cat x {o}> MAIN/f allows) (worktree confinement) *(curated)*
- **#16837**: guard-destructive-generic.sh: cp/mv -t DIR puts the destination in an option argument the cp/mv scan never judges (cp -t MAIN/hooks src allows) (worktree confinement) *(curated)*
- **#16838**: guard-destructive-generic.sh: a redirection operand that is one shell word but several whitespace tokens hides the cp/mv destination (cp src MAIN/f > /tmp/lo\ g.txt allows) (worktree confinement) *(curated)*

## Proposed (Architect / Hermit)

- **#16578**: Remove the last senderless terminal IPC request (CheckSessionHealth) and TerminalManager::has_tmux_session *(hermit)* *(held)*
- **#16585**: Remove uncalled fleet dispatch-plan merge (dispatch_plan_merge.rs and types/fleet_plan.rs, ~848 LOC) *(hermit)* *(held)*
- **#16643**: Remove senderless workspace-registry IPC requests (RegisterWorkspace, DeregisterWorkspace, ListWorkspaces) *(hermit)* *(held)*
- **#16670**: Retire the dead Terminal Probe Protocol and /loom:driver from role prompts *(hermit)* *(held)*
- **#16671**: Move the 42 reference docs out of the /loom:* slash-command tree *(hermit)* *(held)*
- **#16790**: Skip two local worker base rebuilds after the release image is published *(hermit)* *(held)*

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
| Operator merge-risk holds | 13 |
| Very important | 2 |
| Important | 28 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 43 |
| Held, no other bucket | 50 |
| PRs awaiting review | 4 |
| Approved PRs awaiting merge | 13 |
| Curated | 130 |
| Architect / Hermit proposals | 6 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
