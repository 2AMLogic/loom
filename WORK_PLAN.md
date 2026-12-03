# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-03T17:59:49Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#14384**: fix: require native ownership before handing a fresh worktree to a Builder *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time *(held: champion merge-risk hold)*
- **#16327**: ci: notify once per failure streak when version bump fails *(held: champion merge-risk hold)*
- **#16328**: ci: note why the release decode step is not a duplicate of ci.yml's otlp-collector job *(held: champion critical-file hold)*
- **#16342**: feat(ci): add workflow pruning superseded rust-cache generations *(held: champion merge-risk hold)*
- **#16344**: fix: prove labels.yml and .gitignore as the resync's own rewrites in the waiver *(held: champion merge-risk hold)*
- **#16356**: ci: run the OTLP collector test inside backend-tests and release-build *(held: champion critical-file hold)*
- **#16366**: fix(guard): carry rm-scope attribution across function-body statements and plain groups *(held: champion merge-risk hold)*
- **#16378**: fix(guard): rebind fn_tok on redefinition and record the enclosing body cd for a nested definition *(held: champion merge-risk hold)*
- **#16400**: fix: prove .loom dated guides as re-renders in the resync waiver *(held: champion merge-risk hold)*
- **#16416**: feat: rotate the per-host OpenCode session store into a verified archive *(held: champion merge-risk hold)*
- **#16418**: fix(champion): word-bound the workflow_run capability regex *(held: champion merge-risk hold)*
- **#16421**: fix: resolve the project root from LOOM_PROJECT_ROOT or the cwd, never from the script's location *(held: champion merge-risk hold)*
- **#16426**: refactor: drop install date and link rebase from .loom guides *(held: champion merge-risk hold)*
- **#16460**: fix(guard): forward-port peer-worktree and opaque-heredoc denies into the generic guard *(held: champion merge-risk hold)*
- **#16487**: fix(merge-pr): refuse --release-hold when required checks predate the base tip *(held: champion merge-risk hold)*
- **#16508**: fix: verify dispatcher identity before deferring merge cleanup *(held: champion merge-risk hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate *(held: champion merge-risk hold)*
- **#16544**: fix: admit retired-list removals in the strict resync-waiver proof *(held: champion merge-risk hold)*
- **#16571**: feat(merge-pr): port merge-retry loop and verify step to Rust *(held: champion merge-risk hold)*
- **#16595**: refactor: add WorkspaceRegistry load_effective_roots helpers *(held: champion merge-risk hold)*
- **#16617**: fix(merge-queue): bind merge authorization to the daemon's writer App *(held: champion merge-risk hold)*
- **#16634**: chore: remove daily cargo-audit and cargo-deny advisories scans *(held: champion critical-file hold)*
- **#16635**: refactor(loom-daemon): remove superseded Codex account-selection residue *(held: champion merge-risk hold)*
- **#16648**: fix: verify repository write access for decision history editors *(held: champion merge-risk hold)*
- **#16655**: fix: deny masker-failed when awk passes inside substitutions fail *(held: champion merge-risk hold)*
- **#16658**: feat(fleet-dispatch): exchange scoped API-key marks and recoveries through the captain *(held: champion merge-risk hold)*
- **#16666**: fix: bind workspaces registered at runtime to their owner's writer *(held: champion merge-risk hold)*
- **#16672**: perf: cache the origin URL and common dir per checkout *(held: champion merge-risk hold)*
- **#16680**: perf(guard): build awk scanner outputs in verbatim runs *(held: champion merge-risk hold)*
- **#16682**: feat(telemetry): authenticated telemetry-reader headers file and telemetry-query verb *(held: champion merge-risk hold)*
- **#16683**: feat: record forge outputs on closing loom.role_attempt spans *(held: champion merge-risk hold)*
- **#16685**: feat(daemon): restart through a supervised pause above a configured RSS threshold *(held: champion merge-risk hold)*
- **#16687**: perf(session_reconcile): converge each account's private-clone bindings in one leased batch *(held: champion merge-risk hold)*
- **#16689**: feat(agy): copy resolved model-alias line into Loom launch log *(held: champion merge-risk hold)*
- **#16691**: fix: harden linked-install verification and hook JSON escaping *(held: champion merge-risk hold)*
- **#16692**: fix: anchor generated project hook commands to CLAUDE_PROJECT_DIR *(held: champion merge-risk hold)*
- **#16693**: test(guard): configure gitReadTree deny and make #16267 check behavioural *(held: champion merge-risk hold)*
- **#16694**: feat(checkout_ff): park clean unpushed branches, repair origin URL *(held: champion merge-risk hold)*
- **#16699**: fix: gate Champion self-release on complete confidence record *(held: champion merge-risk hold)*
- **#16701**: fix(champion): paginate released-hold census via REST and trusted-comments *(held: champion merge-risk hold)*
- **#16702**: feat: expose daemon jemalloc stats and pair in allocator-probe *(held: champion critical-file hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*
- **#16593**: Allow an opt-in drained restart above a daemon RSS threshold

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
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode
- **#16156**: agy runtime: a write-capable worker (worktree isolation, Loom control, role completion) so Antigravity can run Builder and Judge *(held)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(held)*
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16592**: Export current daemon process RSS in bytes for each host *(held)*
- **#16638**: Cache the origin URL: `git remote get-url origin` is now the daemon's largest git spawn (~25/s)

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

_None._

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills — open PR #13997 (approved)
- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#13306**: write-scope: NOT_IN_INSTALLATION still refused for new repos on 0.19.1227 despite #13153 (installation is on All repositories)
- **#14376**: Refuse a peer-owned claim before handing a new worktree to a Builder
- **#15033**: Remove 7 superseded pub functions (and GraphqlReading) in loom-daemon kept alive only by self-tests
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered)
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied
- **#15583**: Consolidate duplicate gh argv and gh api parsers in gh_invocation onto route::split_with and api_request
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path
- **#16144**: merge-pr.sh --release-hold merges a long-held PR on checks that predate main's movement: two consumer mains went red on 2026-11-30
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate
- **#16173**: Telemetry: add reference-by-name SigNoz read credential entry and authenticated telemetry-reader wiring
- **#16191**: rm-scope: multi-statement function bodies, `&>` after a body, and a plain brace group still admit a relative rm their top-level twin denies
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16315**: OTLP collector test does its own release-profile compile on every PR: reuse a build that already exists
- **#16318**: release.yml repeats 'Decode released binary telemetry' that the gating CI run already ran on the same commit
- **#16319**: Rust cache is over the 10 GB cap and about 60% stale generations
- **#16320**: Version Bump on Merge failed 47 times on 2026-11-30: find the cause
- **#16325**: Resync waiver fails closed on .github/labels.yml and .gitignore — files resync-installed.sh writes itself
- **#16365**: rm-scope: fn_tok replay misjudges a nested definition after a body cd (false allow) and a redefined function (false deny)
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it
- **#16376**: Rotate the per-host OpenCode database: 12.8 GB after three days, 88% is message.updated event snapshots, nothing prunes it
- **#16393**: guard-destructive-generic.sh: two uninstrumented awk passes still silently allow under a PARTIAL awk failure (#16331 follow-up)
- **#16396**: Linked install mode: move consumer files out of .loom/hooks and managed dirs
- **#16397**: Linked install mode: repo-root resolution independent of script location
- **#16398**: Linked install mode: make rendered .loom/CLAUDE.md and AGENTS.md install-independent
- **#16412**: Champion treats the read-only `.workflow_runs[]` API field as a privileged workflow trigger
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16488**: guard-destructive-generic.sh: BWK awk (macOS) per-byte string building costs seconds on ~100 KB commands
- **#16507**: merge-pr.sh: _daemon_follows_up trusts bare kill -0 PID liveness, so a reused PID skips post-merge bookkeeping and cleanup
- **#16535**: Resync-PR proofs all refuse a clean resync: retired-list removals (--strict), labels.yml (kept-set), .claude/settings.json (resync_pr_scope)
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16546**: Consolidate 26 duplicated WorkspaceRegistry::load_default + effective_roots chains in loom-daemon
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA
- **#16590**: Bind merge-queue authorization to the trusted status writer
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16593**: Allow an opt-in drained restart above a daemon RSS threshold
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals
- **#16604**: Remove superseded Codex/account selection residue (select_account, account_capacity, AccountBinding::ClaudeOauthToken, codex_guard::unready_profiles)
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug
- **#16629**: Remove the daily cargo-audit / cargo-deny advisories scan from ci-daily; fleet scanning moves to 2am
- **#16637**: operator-decision history recovery rejects repo admin editor from GraphQL userContentEdits
- **#16638**: Cache the origin URL: `git remote get-url origin` is now the daemon's largest git spawn (~25/s)
- **#16651**: Gemini (OpenCode) polling roles skip the no-work early exit: Hermit runs 11-26 min where Claude/Codex exit in ~1 min
- **#16652**: Telemetry: record the runtime session id on each role attempt so archived transcripts can be joined and scored
- **#16653**: Telemetry: record what a role attempt produced on the forge (issues filed, PRs opened, labels, merges)
- **#16677**: Linked installs misclassify directory drift and mishandle valid path characters in manifests and diagnostics
- **#16679**: Anchor generated project hook commands to CLAUDE_PROJECT_DIR
- **#16697**: Champion can merge with a self-release marker that records no numerical confidence
- **#16698**: Champion released-hold census returns HTTP 502 on a 152-PR queue
- **#16709**: Judge: collect and verify two runtime-attributed approvals for one protected PR head
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases
- **#16715**: Ratification hold: show both key verdicts in Champion's hold comment, and give the ee request-changes to Doctor routing an automatic trigger

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#12969**: feat: age-bound Codex rollout history in live profiles *(held)*
- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#15679**: fix: run role-command check on live step spawn; retire locked spawn *(held)*
- **#16676**: feat: gate champion and guide role ticks on empty work queues
- **#16690**: feat: record runtime session id and store on attempt spans

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills — closes #13957
- **#14384**: fix: require native ownership before handing a fresh worktree to a Builder — closes #14376 *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time — closes #16118 *(held: champion merge-risk hold)*
- **#16327**: ci: notify once per failure streak when version bump fails — closes #16320 *(held: champion merge-risk hold)*
- **#16328**: ci: note why the release decode step is not a duplicate of ci.yml's otlp-collector job — closes #16318 *(held: champion critical-file hold)*
- **#16342**: feat(ci): add workflow pruning superseded rust-cache generations — closes #16319 *(held: champion merge-risk hold)*
- **#16344**: fix: prove labels.yml and .gitignore as the resync's own rewrites in the waiver — closes #16325 *(held: champion merge-risk hold)*
- **#16356**: ci: run the OTLP collector test inside backend-tests and release-build — closes #16315 *(held: champion critical-file hold)*
- **#16366**: fix(guard): carry rm-scope attribution across function-body statements and plain groups — closes #16191 *(held: champion merge-risk hold)*
- **#16378**: fix(guard): rebind fn_tok on redefinition and record the enclosing body cd for a nested definition — closes #16365 *(held: champion merge-risk hold)*
- **#16400**: fix: prove .loom dated guides as re-renders in the resync waiver — closes #16368 *(held: champion merge-risk hold)*
- **#16416**: feat: rotate the per-host OpenCode session store into a verified archive — closes #16376 *(held: champion merge-risk hold)*
- **#16418**: fix(champion): word-bound the workflow_run capability regex — closes #16412 *(held: champion merge-risk hold)*
- **#16421**: fix: resolve the project root from LOOM_PROJECT_ROOT or the cwd, never from the script's location — closes #16397 *(held: champion merge-risk hold)*
- **#16426**: refactor: drop install date and link rebase from .loom guides — closes #16398 *(held: champion merge-risk hold)*
- **#16460**: fix(guard): forward-port peer-worktree and opaque-heredoc denies into the generic guard *(held: champion merge-risk hold)*
- **#16487**: fix(merge-pr): refuse --release-hold when required checks predate the base tip — closes #16144 *(held: champion merge-risk hold)*
- **#16508**: fix: verify dispatcher identity before deferring merge cleanup — closes #16507 *(held: champion merge-risk hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate — closes #16539 *(held: champion merge-risk hold)*
- **#16544**: fix: admit retired-list removals in the strict resync-waiver proof — closes #16535 *(held: champion merge-risk hold)*
- **#16571**: feat(merge-pr): port merge-retry loop and verify step to Rust *(held: champion merge-risk hold)*
- **#16595**: refactor: add WorkspaceRegistry load_effective_roots helpers — closes #16546 *(held: champion merge-risk hold)*
- **#16617**: fix(merge-queue): bind merge authorization to the daemon's writer App — closes #16590 *(held: champion merge-risk hold)*
- **#16634**: chore: remove daily cargo-audit and cargo-deny advisories scans — closes #16629 *(held: champion critical-file hold)*
- **#16635**: refactor(loom-daemon): remove superseded Codex account-selection residue — closes #16604 *(held: champion merge-risk hold)*
- **#16648**: fix: verify repository write access for decision history editors — closes #16637 *(held: champion merge-risk hold)*
- **#16655**: fix: deny masker-failed when awk passes inside substitutions fail — closes #16393 *(held: champion merge-risk hold)*
- **#16658**: feat(fleet-dispatch): exchange scoped API-key marks and recoveries through the captain — closes #16596 *(held: champion merge-risk hold)*
- **#16666**: fix: bind workspaces registered at runtime to their owner's writer — closes #13306 *(held: champion merge-risk hold)*
- **#16672**: perf: cache the origin URL and common dir per checkout — closes #16638 *(held: champion merge-risk hold)*
- **#16680**: perf(guard): build awk scanner outputs in verbatim runs — closes #16488 *(held: champion merge-risk hold)*
- **#16682**: feat(telemetry): authenticated telemetry-reader headers file and telemetry-query verb — closes #16173 *(held: champion merge-risk hold)*
- **#16683**: feat: record forge outputs on closing loom.role_attempt spans — closes #16653 *(held: champion merge-risk hold)*
- **#16685**: feat(daemon): restart through a supervised pause above a configured RSS threshold — closes #16593 *(held: champion merge-risk hold)*
- **#16687**: perf(session_reconcile): converge each account's private-clone bindings in one leased batch — closes #16550 *(held: champion merge-risk hold)*
- **#16689**: feat(agy): copy resolved model-alias line into Loom launch log *(held: champion merge-risk hold)*
- **#16691**: fix: harden linked-install verification and hook JSON escaping — closes #16677 *(held: champion merge-risk hold)*
- **#16692**: fix: anchor generated project hook commands to CLAUDE_PROJECT_DIR — closes #16679 *(held: champion merge-risk hold)*
- **#16693**: test(guard): configure gitReadTree deny and make #16267 check behavioural *(held: champion merge-risk hold)*
- **#16694**: feat(checkout_ff): park clean unpushed branches, repair origin URL — closes #16000 *(held: champion merge-risk hold)*
- **#16699**: fix: gate Champion self-release on complete confidence record — closes #16697 *(held: champion merge-risk hold)*
- **#16701**: fix(champion): paginate released-hold census via REST and trusted-comments — closes #16698 *(held: champion merge-risk hold)*
- **#16702**: feat: expose daemon jemalloc stats and pair in allocator-probe *(held: champion critical-file hold)*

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
- **#12320**: Cleanup once every worker reads the worklist: delete the per-call `forge_mirror` discovery path, `maxStalenessSecs` and `per_call`; docs and ADR-0024; direct backend preserved *(curated)* *(held)*
- **#12408**: Live-verify epic child discovery against sky130-sar-adc#23 (follow-up to #12388) *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12626**: docs: /repo:release Phase 1.5 CHANGELOG completeness gate has no seam for generated-notes policy *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12713**: Part-of merges re-queue the issue to Builders: landed-route marker is read as a Curator 'kept' decision *(curated)* *(held)*
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13306**: write-scope: NOT_IN_INSTALLATION still refused for new repos on 0.19.1227 despite #13153 (installation is on All repositories) *(curated)*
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
- **#14376**: Refuse a peer-owned claim before handing a new worktree to a Builder *(curated)*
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
- **#14811**: Roll requeue of a Curator step uses the Builder restore: adds loom:issue, leaves loom:curating, and the issue is never drawn again *(curated)* *(held)*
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
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR *(curated)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)* *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(curated)*
- **#16084**: Live verification: a daemon Judge step settles a mid-run red on a slow-CI PR (#15946) *(curated)* *(held)*
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path *(curated)*
- **#16144**: merge-pr.sh --release-hold merges a long-held PR on checks that predate main's movement: two consumer mains went red on 2026-11-30 *(curated)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(curated)* *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(curated)* *(held)*
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate *(curated)*
- **#16172**: ci-daily macOS leg: 4 shell suites fail on macos-latest only (keeps #15828 open) *(curated)* *(held)*
- **#16173**: Telemetry: add reference-by-name SigNoz read credential entry and authenticated telemetry-reader wiring *(curated)*
- **#16182**: agy: measure --sandbox availability on the worker host class for the 1.5.18 pin *(curated)*
- **#16191**: rm-scope: multi-statement function bodies, `&>` after a body, and a plain brace group still admit a relative rm their top-level twin denies *(curated)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16220**: Verify glm-5.4 usage spans carry the plan-credit estimate and unpriced marker once #16149 deploys *(curated)* *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16295**: Live-verify the memory-ceiling failure class on a real OOM-killed step (#16273 follow-up) *(curated)* *(held)*
- **#16315**: OTLP collector test does its own release-profile compile on every PR: reuse a build that already exists *(curated)*
- **#16318**: release.yml repeats 'Decode released binary telemetry' that the gating CI run already ran on the same commit *(curated)*
- **#16319**: Rust cache is over the 10 GB cap and about 60% stale generations *(curated)*
- **#16320**: Version Bump on Merge failed 47 times on 2026-11-30: find the cause *(curated)*
- **#16325**: Resync waiver fails closed on .github/labels.yml and .gitignore — files resync-installed.sh writes itself *(curated)*
- **#16358**: ci: observe a path-only PR to a new backend paths-filter entry running Rust Unit Tests (#16340 live check) *(curated)* *(held)*
- **#16365**: rm-scope: fn_tok replay misjudges a nested definition after a body cd (false allow) and a redefined function (false deny) *(curated)*
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it *(curated)*
- **#16376**: Rotate the per-host OpenCode database: 12.8 GB after three days, 88% is message.updated event snapshots, nothing prunes it *(curated)*
- **#16393**: guard-destructive-generic.sh: two uninstrumented awk passes still silently allow under a PARTIAL awk failure (#16331 follow-up) *(curated)*
- **#16396**: Linked install mode: move consumer files out of .loom/hooks and managed dirs *(curated)*
- **#16397**: Linked install mode: repo-root resolution independent of script location *(curated)*
- **#16398**: Linked install mode: make rendered .loom/CLAUDE.md and AGENTS.md install-independent *(curated)*
- **#16410**: Confirm #16307's fix on the fleet: Champion loom.runtime.usage rows with runtime=opencode + glm-* should be 0 over 7 days *(curated)* *(held)*
- **#16412**: Champion treats the read-only `.workflow_runs[]` API field as a privileged workflow trigger *(curated)*
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to *(curated)*
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source *(curated)*
- **#16466**: Port Loom's rm/force-op/stash scope fixes upstream to Repo Skills *(curated)* *(held)*
- **#16467**: Port Loom's masking and --body @path evasion fixes upstream to Repo Skills *(curated)* *(held)*
- **#16468**: Port Loom's write-confinement, retiering and category fixes upstream to Repo Skills *(curated)* *(held)*
- **#16469**: Port residual core fixes upstream and make source-coupled guard suites behavioural *(curated)* *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)*
- **#16473**: [ci-daily] Supply Chain *(curated)* *(held)*
- **#16488**: guard-destructive-generic.sh: BWK awk (macOS) per-byte string building costs seconds on ~100 KB commands *(curated)*
- **#16495**: Carry rm operand and call-site directory scope into the Repo Skills guard *(curated)* *(held)*
- **#16496**: Resolve proven worktree paths in Repo Skills force-operation checks *(curated)* *(held)*
- **#16497**: Explain safe stash recovery in main and linked worktrees *(curated)* *(held)*
- **#16507**: merge-pr.sh: _daemon_follows_up trusts bare kill -0 PID liveness, so a reused PID skips post-merge bookkeeping and cleanup *(curated)*
- **#16535**: Resync-PR proofs all refuse a clean resync: retired-list removals (--strict), labels.yml (kept-set), .claude/settings.json (resync_pr_scope) *(curated)*
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate *(curated)*
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo *(curated)*
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA *(curated)*
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip *(curated)* *(held)*
- **#16590**: Bind merge-queue authorization to the trusted status writer *(curated)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)* *(held)*
- **#16593**: Allow an opt-in drained restart above a daemon RSS threshold *(curated)*
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain *(curated)*
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals *(curated)*
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug *(curated)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16623**: Rust test a_daemon_still_open_for_writing_is_waited_for_not_broken_or_unknown fails on macOS *(curated)* *(held)*
- **#16629**: Remove the daily cargo-audit / cargo-deny advisories scan from ci-daily; fleet scanning moves to 2am *(curated)*
- **#16637**: operator-decision history recovery rejects repo admin editor from GraphQL userContentEdits *(curated)*
- **#16638**: Cache the origin URL: `git remote get-url origin` is now the daemon's largest git spawn (~25/s) *(curated)*
- **#16651**: Gemini (OpenCode) polling roles skip the no-work early exit: Hermit runs 11-26 min where Claude/Codex exit in ~1 min *(curated)*
- **#16652**: Telemetry: record the runtime session id on each role attempt so archived transcripts can be joined and scored *(curated)*
- **#16653**: Telemetry: record what a role attempt produced on the forge (issues filed, PRs opened, labels, merges) *(curated)*
- **#16677**: Linked installs misclassify directory drift and mishandle valid path characters in manifests and diagnostics *(curated)*
- **#16679**: Anchor generated project hook commands to CLAUDE_PROJECT_DIR *(curated)*
- **#16697**: Champion can merge with a self-release marker that records no numerical confidence *(curated)*
- **#16698**: Champion released-hold census returns HTTP 502 on a 152-PR queue *(curated)*
- **#16709**: Judge: collect and verify two runtime-attributed approvals for one protected PR head *(curated)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure *(curated)*
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases *(curated)*
- **#16715**: Ratification hold: show both key verdicts in Champion's hold comment, and give the ee request-changes to Doctor routing an automatic trigger *(curated)*

## Proposed (Architect / Hermit)

- **#16578**: Remove the last senderless terminal IPC request (CheckSessionHealth) and TerminalManager::has_tmux_session *(hermit)* *(held)*
- **#16585**: Remove uncalled fleet dispatch-plan merge (dispatch_plan_merge.rs and types/fleet_plan.rs, ~848 LOC) *(hermit)* *(held)*
- **#16643**: Remove senderless workspace-registry IPC requests (RegisterWorkspace, DeregisterWorkspace, ListWorkspaces) *(hermit)* *(held)*
- **#16670**: Retire the dead Terminal Probe Protocol and /loom:driver from role prompts *(hermit)* *(held)*
- **#16671**: Move the 42 reference docs out of the /loom:* slash-command tree *(hermit)* *(held)*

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
| Operator merge-risk holds | 42 |
| Very important | 3 |
| Important | 28 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 61 |
| Held, no other bucket | 58 |
| PRs awaiting review | 5 |
| Approved PRs awaiting merge | 43 |
| Curated | 144 |
| Architect / Hermit proposals | 5 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
