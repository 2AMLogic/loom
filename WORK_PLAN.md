# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-03T02:54:40Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#14384**: fix: require native ownership before handing a fresh worktree to a Builder *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time *(held: champion merge-risk hold)*
- **#16192**: fix: replace bash-4-only ${var,,} in sync-labels and staleness guard *(held: champion merge-risk hold)*
- **#16294**: feat(telemetry): launcher-drawn Claude seat on the preflight span *(held: champion merge-risk hold)*
- **#16297**: fix: make the guard's awk and the shell suites macOS-portable *(held: champion merge-risk hold)*
- **#16310**: fix(guard): walk command text by split() arrays and fail closed on a silent masker awk *(held: champion merge-risk hold)*
- **#16327**: ci: notify once per failure streak when version bump fails *(held: champion merge-risk hold)*
- **#16328**: ci: note why the release decode step is not a duplicate of ci.yml's otlp-collector job *(held: champion critical-file hold)*
- **#16342**: feat(ci): add workflow pruning superseded rust-cache generations *(held: champion merge-risk hold)*
- **#16344**: fix: prove labels.yml and .gitignore as the resync's own rewrites in the waiver *(held: champion merge-risk hold)*
- **#16349**: ci: partition Rust Unit Tests three ways instead of five *(held: champion critical-file hold)*
- **#16355**: ci: gate lint, macOS check and OTLP on a rust-only path group *(held: champion merge-risk hold)*
- **#16356**: ci: run the OTLP collector test inside backend-tests and release-build *(held: champion critical-file hold)*
- **#16361**: ci: add .cargo/config.toml and six test-only include_str! targets to the backend paths-filter *(held: champion critical-file hold)*
- **#16366**: fix(guard): carry rm-scope attribution across function-body statements and plain groups *(held: champion merge-risk hold)*
- **#16367**: fix: break an aged unreadable worktree-add lock only under the break guard *(held: champion merge-risk hold)*
- **#16369**: fix: read a symlinked upstream entry through to its target in the resync waiver proof *(held: champion merge-risk hold)*
- **#16378**: fix(guard): rebind fn_tok on redefinition and record the enclosing body cd for a nested definition *(held: champion merge-risk hold)*
- **#16380**: fix(guard): deny masker-failed when a generic-guard awk pass fails *(held: champion merge-risk hold)*
- **#16386**: fix: extend jq reserved-word guard to YAML and rename ci-daily's $label *(held: champion critical-file hold)*
- **#16388**: fix: gate the primary-checkout mutation guard on LOOM_WORKSPACE so role-runner steps are covered *(held: champion merge-risk hold)*
- **#16400**: fix: prove .loom dated guides as re-renders in the resync waiver *(held: champion merge-risk hold)*
- **#16411**: fix(install): never delete through symlinked managed directories *(held: champion merge-risk hold)*
- **#16416**: feat: rotate the per-host OpenCode session store into a verified archive *(held: champion merge-risk hold)*
- **#16417**: fix: never write through symlinked managed dirs in init or resync *(held: champion merge-risk hold)*
- **#16418**: fix(champion): word-bound the workflow_run capability regex *(held: champion merge-risk hold)*
- **#16419**: fix: deny on a dangling .loom/hooks link and move hook logs to the consumer root *(held: champion merge-risk hold)*
- **#16421**: fix: resolve the project root from LOOM_PROJECT_ROOT or the cwd, never from the script's location *(held: champion merge-risk hold)*
- **#16426**: refactor: drop install date and link rebase from .loom guides *(held: champion merge-risk hold)*
- **#16435**: docs: document the out-of-band:none whole-item AC exemption *(held: champion merge-risk hold)*
- **#16460**: fix(guard): forward-port peer-worktree and opaque-heredoc denies into the generic guard *(held: champion merge-risk hold)*
- **#16465**: refactor: drop unused TrustPolicy::sources_consulted and admins_state *(held: champion merge-risk hold)*
- **#16471**: fix(tokens_pool): name the host-sandbox-blocked Codex seat in the no-healthy error *(held: champion merge-risk hold)*
- **#16479**: fix: override ws to ^8.23.0 in webapp quickstart to clear npm audit *(held: champion critical-file hold)*
- **#16487**: fix(merge-pr): refuse --release-hold when required checks predate the base tip *(held: champion merge-risk hold)*
- **#16489**: fix: port the primary-checkout guard and four suites to BSD userland *(held: champion merge-risk hold)*
- **#16492**: fix: pin gh stubs per call in merge_pr tests, drop LOOM_GH_BIN writes *(held: champion merge-risk hold)*
- **#16500**: fix(merge-pr): refuse --release-hold when the operator login is not a plausible login *(held: champion merge-risk hold)*
- **#16508**: fix: verify dispatcher identity before deferring merge cleanup *(held: champion merge-risk hold)*
- **#16536**: chore: move rusqlite functions/limits features to dev-dependencies *(held: champion critical-file hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate *(held: champion merge-risk hold)*
- **#16548**: chore: drop unused Tauri dialog/fs JS clients from desktop starter *(held: champion critical-file hold)*
- **#16571**: feat(merge-pr): port merge-retry loop and verify step to Rust *(held: champion merge-risk hold)*
- **#16607**: chore: drop unused autoprefixer devDependency from desktop quickstart *(held: champion critical-file hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#12909**: ci_telemetry: 2amlogic owner discovery times out every cycle since Oct 17 (no loom-ui CI facts; 478 consecutive failures) *(held)*
- **#12993**: Shadow evaluation of the new Champion (2026-10-20): 1/95 holds cleared — ranked remaining causes + fixtures *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(held)*
- **#14398**: loom-tools Phase 3d: switch roles, skills and wrappers to loom-tools — epic #12708 *(held)*
- **#14463**: Run the sanctioned merge path in a tools-only session *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(held)*
- **#14530**: Live-verify the admitted loom-tools forge writes against a controlled repository *(held)*
- **#14553**: Live-verify the migrated merge-queue actions in tools-only session mode (#14520 AC3 remainder) *(held)*
- **#14566**: Telemetry: about 40% of OpenCode (GLM) runs on 0.19.1316 emit no loom.runtime.usage row *(held)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(held)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(held)*
- **#16156**: agy runtime: a write-capable worker (worktree isolation, Loom control, role completion) so Antigravity can run Builder and Judge *(held)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(held)*
- **#16371**: A review-style role step runs git checkout in the workspace's primary checkout and strands it on a PR branch
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16592**: Export current daemon process RSS in bytes for each host
- **#16593**: Allow an opt-in drained restart above a daemon RSS threshold *(held)*
- **#16614**: Stale loom:curating claims are never released when their only trusted Curator lease record predates the claim's labeled event (13 fleet items, incl. 2AMLogic/gf180-pll#753)

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills — open PR #13997 (in review)
- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#14376**: Refuse a peer-owned claim before handing a new worktree to a Builder
- **#15033**: Remove 7 superseded pub functions (and GraphqlReading) in loom-daemon kept alive only by self-tests
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered)
- **#15364**: Remove unused Autoprefixer from the desktop quickstart
- **#15410**: Remove the senderless SQLite issue_claims registry and its nine IPC requests (~1,200 LOC)
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied
- **#15458**: scratch-root reaper: Linux process gate is inconclusive for any PID the daemon user cannot readlink, so the pass previews nothing on a Linux worker
- **#15568**: Remove three remaining senderless terminal IPC requests (GetTerminalOutput, GetTerminalActivity, GetCurrentCommit) and their unreachable output-scraping chain (~2,800 LOC)
- **#15583**: Consolidate duplicate gh argv and gh api parsers in gh_invocation onto route::split_with and api_request
- **#15601**: Reuse the reaper’s send_group_signal in role timeouts
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR
- **#15975**: Telemetry: llm.account on loom.runtime.preflight for an unpinned Claude launch
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path
- **#16144**: merge-pr.sh --release-hold merges a long-held PR on checks that predate main's movement: two consumer mains went red on 2026-11-30
- **#16146**: defaults/scripts: three live ${var,,} expansions are bash-4-only, violating the bash 3.2 target (#7749)
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate
- **#16172**: ci-daily macOS leg: 4 shell suites fail on macos-latest only (keeps #15828 open)
- **#16191**: rm-scope: multi-statement function bodies, `&>` after a body, and a plain brace group still admit a relative rm their top-level twin denies
- **#16249**: Remove TrustPolicy::sources_consulted: no production caller
- **#16267**: awk forward-compat: guard-loom-workflow.sh answers nothing for 52 cases, and the 100 KB pcm row is quadratic, under the one-true-awk 20261106 (green on Apple's awk today)
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16312**: worktree-add lock: unreadable-owner recovery skips break guard (two-waiter read-then-remove race, #15836/#15838 follow-up)
- **#16314**: CI compiles the Rust test binaries five times per run: build once and share, or reduce the legs
- **#16315**: OTLP collector test does its own release-profile compile on every PR: reuse a build that already exists
- **#16316**: 38% of full PR runs touch no Rust but run clippy, the macOS check and the OTLP job: split the backend path group
- **#16318**: release.yml repeats 'Decode released binary telemetry' that the gating CI run already ran on the same commit
- **#16319**: Rust cache is over the 10 GB cap and about 60% stale generations
- **#16320**: Version Bump on Merge failed 47 times on 2026-11-30: find the cause
- **#16325**: Resync waiver fails closed on .github/labels.yml and .gitignore — files resync-installed.sh writes itself
- **#16331**: Guard hooks: the shared ERR trap still exits 0 with no decision on any non-awk internal error
- **#16338**: Resync waiver holds on every changed symlinked role: it compares the installed file to the symlink blob, not the symlink's target
- **#16340**: ci: .cargo/config.toml is in no PR path group, and six test-only include_str! targets sit outside backend
- **#16365**: rm-scope: fn_tok replay misjudges a nested definition after a body cd (false allow) and a redefined function (false deny)
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it
- **#16371**: A review-style role step runs git checkout in the workspace's primary checkout and strands it on a PR branch
- **#16376**: Rotate the per-host OpenCode database: 12.8 GB after three days, 88% is message.updated event snapshots, nothing prunes it
- **#16382**: jq reserved-word --arg guard only scans *.sh, missing inline jq in workflow YAML
- **#16390**: Linked install mode: init and resync must not write through directory symlinks
- **#16391**: Linked install mode: uninstall, stale sweep and verify-install must not delete through symlinks
- **#16394**: Linked install mode: hook logs outside the install and fail-closed on dangling hooks link
- **#16396**: Linked install mode: move consumer files out of .loom/hooks and managed dirs
- **#16397**: Linked install mode: repo-root resolution independent of script location
- **#16398**: Linked install mode: make rendered .loom/CLAUDE.md and AGENTS.md install-independent
- **#16404**: Document the whole-item `out-of-band: none` exemption in champion-pr-merge.md Step 4
- **#16412**: Champion treats the read-only `.workflow_runs[]` API field as a privileged workflow trigger
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source
- **#16458**: accounts_cli: two tokens-select tests fail on a host with codex on PATH
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16473**: [ci-daily] Supply Chain
- **#16475**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1)
- **#16482**: libtest parallel runs flake on the process-global LOOM_GH_BIN mutated by StubGh::install (merge_pr::consolidate, post_merge_bookkeeping)
- **#16486**: merge-pr.sh --release-hold accepts a gh error body as the releasing operator's login (audit comment names the 403, not the operator)
- **#16507**: merge-pr.sh: _daemon_follows_up trusts bare kill -0 PID liveness, so a reused PID skips post-merge bookkeeping and cleanup
- **#16513**: Drop unused Tauri dialog and filesystem JS clients from the desktop starter
- **#16533**: Scope rusqlite functions and limits to loom-daemon tests
- **#16535**: Resync-PR proofs all refuse a clean resync: retired-list removals (--strict), labels.yml (kept-set), .claude/settings.json (resync_pr_scope)
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16546**: Consolidate 26 duplicated WorkspaceRegistry::load_default + effective_roots chains in loom-daemon
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo
- **#16551**: Curator enrichment stales a recorded operator resolution while the decision block is still in the body
- **#16554**: Consolidate duplicate weekly-point calibration engine (activity/weekly_point_calibration.rs) onto limit_calibration
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA
- **#16590**: Bind merge-queue authorization to the trusted status writer
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16592**: Export current daemon process RSS in bytes for each host
- **#16594**: Report the failure class on OpenCode runtime spans
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain
- **#16598**: Role telemetry: record the selected API pool account label on each role attempt
- **#16599**: Carry terminal OpenCode request limits through step completion and release
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals
- **#16604**: Remove superseded Codex/account selection residue (select_account, account_capacity, AccountBinding::ClaudeOauthToken, codex_guard::unready_profiles)
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug
- **#16608**: test flake: test_create_terminal fails on Rust Unit Tests (3/5)
- **#16614**: Stale loom:curating claims are never released when their only trusted Curator lease record predates the claim's labeled event (13 fleet items, incl. 2AMLogic/gf180-pll#753)
- **#16616**: docs: repoint three guide.md references to guide-documents.md after #16569

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#12969**: feat: age-bound Codex rollout history in live profiles *(held)*
- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills
- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#15047**: refactor: drop superseded zero-caller pub helpers from loom-daemon *(held)*
- **#15679**: fix: run role-command check on live step spawn; retire locked spawn *(held)*
- **#16615**: feat: log glibc allocator counters, pin mmap/trim thresholds, add allocator-probe
- **#16618**: refactor: remove unused SQLite issue_claims registry and IPC requests
- **#16619**: refactor: retire three senderless terminal IPC requests
- **#16625**: docs: repoint three guide.md references to guide-documents.md
- **#16627**: refactor: consolidate the weekly-point calibration engine onto limit_calibration
- **#16628**: fix(daemon): carry a terminal OpenCode rate limit to step completion

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#14384**: fix: require native ownership before handing a fresh worktree to a Builder — closes #14376 *(held: champion merge-risk hold)*
- **#16121**: fix: stamp loom_source_remote in canonical form at install time — closes #16118 *(held: champion merge-risk hold)*
- **#16192**: fix: replace bash-4-only ${var,,} in sync-labels and staleness guard — closes #16146 *(held: champion merge-risk hold)*
- **#16294**: feat(telemetry): launcher-drawn Claude seat on the preflight span — closes #15975 *(held: champion merge-risk hold)*
- **#16297**: fix: make the guard's awk and the shell suites macOS-portable — closes #16172 *(held: champion merge-risk hold)*
- **#16310**: fix(guard): walk command text by split() arrays and fail closed on a silent masker awk — closes #16267 *(held: champion merge-risk hold)*
- **#16327**: ci: notify once per failure streak when version bump fails — closes #16320 *(held: champion merge-risk hold)*
- **#16328**: ci: note why the release decode step is not a duplicate of ci.yml's otlp-collector job — closes #16318 *(held: champion critical-file hold)*
- **#16342**: feat(ci): add workflow pruning superseded rust-cache generations — closes #16319 *(held: champion merge-risk hold)*
- **#16344**: fix: prove labels.yml and .gitignore as the resync's own rewrites in the waiver — closes #16325 *(held: champion merge-risk hold)*
- **#16349**: ci: partition Rust Unit Tests three ways instead of five — closes #16314 *(held: champion critical-file hold)*
- **#16355**: ci: gate lint, macOS check and OTLP on a rust-only path group — closes #16316 *(held: champion merge-risk hold)*
- **#16356**: ci: run the OTLP collector test inside backend-tests and release-build — closes #16315 *(held: champion critical-file hold)*
- **#16361**: ci: add .cargo/config.toml and six test-only include_str! targets to the backend paths-filter — closes #16340 *(held: champion critical-file hold)*
- **#16366**: fix(guard): carry rm-scope attribution across function-body statements and plain groups — closes #16191 *(held: champion merge-risk hold)*
- **#16367**: fix: break an aged unreadable worktree-add lock only under the break guard — closes #16312 *(held: champion merge-risk hold)*
- **#16369**: fix: read a symlinked upstream entry through to its target in the resync waiver proof — closes #16338 *(held: champion merge-risk hold)*
- **#16378**: fix(guard): rebind fn_tok on redefinition and record the enclosing body cd for a nested definition — closes #16365 *(held: champion merge-risk hold)*
- **#16380**: fix(guard): deny masker-failed when a generic-guard awk pass fails — closes #16331 *(held: champion merge-risk hold)*
- **#16386**: fix: extend jq reserved-word guard to YAML and rename ci-daily's $label — closes #16382 *(held: champion critical-file hold)*
- **#16388**: fix: gate the primary-checkout mutation guard on LOOM_WORKSPACE so role-runner steps are covered — closes #16371 *(held: champion merge-risk hold)*
- **#16400**: fix: prove .loom dated guides as re-renders in the resync waiver — closes #16368 *(held: champion merge-risk hold)*
- **#16411**: fix(install): never delete through symlinked managed directories — closes #16391 *(held: champion merge-risk hold)*
- **#16416**: feat: rotate the per-host OpenCode session store into a verified archive — closes #16376 *(held: champion merge-risk hold)*
- **#16417**: fix: never write through symlinked managed dirs in init or resync — closes #16390 *(held: champion merge-risk hold)*
- **#16418**: fix(champion): word-bound the workflow_run capability regex — closes #16412 *(held: champion merge-risk hold)*
- **#16419**: fix: deny on a dangling .loom/hooks link and move hook logs to the consumer root — closes #16394 *(held: champion merge-risk hold)*
- **#16421**: fix: resolve the project root from LOOM_PROJECT_ROOT or the cwd, never from the script's location — closes #16397 *(held: champion merge-risk hold)*
- **#16426**: refactor: drop install date and link rebase from .loom guides — closes #16398 *(held: champion merge-risk hold)*
- **#16435**: docs: document the out-of-band:none whole-item AC exemption — closes #16404 *(held: champion merge-risk hold)*
- **#16460**: fix(guard): forward-port peer-worktree and opaque-heredoc denies into the generic guard *(held: champion merge-risk hold)*
- **#16465**: refactor: drop unused TrustPolicy::sources_consulted and admins_state — closes #16249 *(held: champion merge-risk hold)*
- **#16471**: fix(tokens_pool): name the host-sandbox-blocked Codex seat in the no-healthy error — closes #16458 *(held: champion merge-risk hold)*
- **#16479**: fix: override ws to ^8.23.0 in webapp quickstart to clear npm audit — closes #16473 *(held: champion critical-file hold)*
- **#16487**: fix(merge-pr): refuse --release-hold when required checks predate the base tip — closes #16144 *(held: champion merge-risk hold)*
- **#16489**: fix: port the primary-checkout guard and four suites to BSD userland *(held: champion merge-risk hold)*
- **#16492**: fix: pin gh stubs per call in merge_pr tests, drop LOOM_GH_BIN writes — closes #16482 *(held: champion merge-risk hold)*
- **#16500**: fix(merge-pr): refuse --release-hold when the operator login is not a plausible login — closes #16486 *(held: champion merge-risk hold)*
- **#16508**: fix: verify dispatcher identity before deferring merge cleanup — closes #16507 *(held: champion merge-risk hold)*
- **#16536**: chore: move rusqlite functions/limits features to dev-dependencies — closes #16533 *(held: champion critical-file hold)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate — closes #16539 *(held: champion merge-risk hold)*
- **#16544**: fix: admit retired-list removals in the strict resync-waiver proof — closes #16535
- **#16548**: chore: drop unused Tauri dialog/fs JS clients from desktop starter — closes #16513 *(held: champion critical-file hold)*
- **#16571**: feat(merge-pr): port merge-retry loop and verify step to Rust *(held: champion merge-risk hold)*
- **#16584**: fix: stop the install-scope tests when fixture allocation fails — closes #16568
- **#16607**: chore: drop unused autoprefixer devDependency from desktop quickstart — closes #15364 *(held: champion critical-file hold)*
- **#16610**: feat(observability): export loom.daemon.rss_bytes per host from the status tick — closes #16592
- **#16613**: refactor: reuse reaper send_group_signal for role_runner timeouts — closes #15601

## Proposed

Issues carrying `loom:curated`.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it) *(curated)*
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
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(curated)* *(held)*
- **#13590**: Observe convert_awaiting_revision_parks on a live Guide tick (#10936 follow-up) *(curated)* *(held)*
- **#13640**: ci_telemetry: owner-kind probe users/2amlogic hangs 120s every cycle in the daemon (0.3s by hand) and a timeout never fails over — 2AMLogic CI dropped 20+ days *(curated)* *(held)*
- **#13668**: Replay strict resync waiver on recent fasterhenry resync PRs (follow-up to #13665) *(curated)* *(held)*
- **#13720**: worktree.issue_state_rest reads spike every 4 h (synchronized cache expiry?) *(curated)* *(held)*
- **#13933**: forge_auth forwards an expired token: a stale per-workspace gh-config-by-owner wins over the refreshed primary one *(curated)* *(held)*
- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills *(curated)*
- **#14218**: Verify the repaired publish paths actually fire after the org transfer (post-merge live check for #14158) *(curated)*
- **#14232**: Spike: does regenerating CODEX_HOME/config.toml with inline hooks per launch avoid the private-clone hook-trust prompt? *(curated)* *(held)*
- **#14292**: test flake: test-docs-guide-lock.sh Test 4 (#5573 race) fails on Shell Test Suites (hermetic, 2/2) — two concurrent acquires both win *(curated)* *(held)*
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
- **#14566**: Telemetry: about 40% of OpenCode (GLM) runs on 0.19.1316 emit no loom.runtime.usage row *(curated)* *(held)*
- **#14583**: Keep quiet dispatch disposition rows inside the five-minute Fleet freshness target *(curated)* *(held)*
- **#14665**: Live verification: post-fix Codex usage-missing breakdown and the 17 unaccounted runs (#14664) *(curated)* *(held)*
- **#14685**: Live-verify Docker retention per-evaluation summaries on a containerd-store worker (#14679 follow-up) *(curated)* *(held)*
- **#14741**: pricing: gpt-6.2-astra is not on the pricing card; every Codex step is costed at the Sonnet fallback *(curated)* *(held)*
- **#14765**: Live verification: session_reconcile creates an App-only private-clone seat after #14744 *(curated)* *(held)*
- **#14808**: A PR that says "Part of #<operator-held tracker>" inherits the hold and is never drawn by Judge or Doctor, with no visible reason (three chip PRs stalled 6 to 27 days; a fourth held with no visible reason) *(curated)* *(held)*
- **#14810**: A parked PR whose blocker cleared but which now conflicts with main has no route back: the unblock check reports it Held and Doctor's hold exclusion hides it *(curated)* *(held)*
- **#14811**: Roll requeue of a Curator step uses the Builder restore: adds loom:issue, leaves loom:curating, and the issue is never drawn again *(curated)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#14935**: Fetch private-seat clones through the configured fleet Git read relay *(curated)* *(held)*
- **#14936**: Diagnose writer renewal and refuse private-seat write jobs before leasing when credentials are missing *(curated)* *(held)*
- **#14947**: Live baseline: record one real off-tick seat-reclaim walk (per-seat elapsed and outcome) *(curated)* *(held)*
- **#14952**: Per-ticket agent scratch roots on /Volumes/Stripe are never cleaned up (~300 new dirs/day, volume fills) *(curated)* *(held)*
- **#15054**: Live verification: private-seat /tmp stays flat with caches on /workspace/cache (AC from #14929) *(curated)* *(held)*
- **#15070**: Gitea qualification: record the numbered Judge/Doctor gate outcomes (#14939 AC4) *(curated)* *(held)*
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered) *(curated)*
- **#15364**: Remove unused Autoprefixer from the desktop quickstart *(curated)*
- **#15410**: Remove the senderless SQLite issue_claims registry and its nine IPC requests (~1,200 LOC) *(curated)*
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied *(curated)*
- **#15458**: scratch-root reaper: Linux process gate is inconclusive for any PID the daemon user cannot readlink, so the pass previews nothing on a Linux worker *(curated)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15568**: Remove three remaining senderless terminal IPC requests (GetTerminalOutput, GetTerminalActivity, GetCurrentCommit) and their unreachable output-scraping chain (~2,800 LOC) *(curated)*
- **#15601**: Reuse the reaper’s send_group_signal in role timeouts *(curated)*
- **#15713**: resync: prune_stale_manifest_entries() cannot prune retired .claude/commands/loom/* entries (#14012 gap) *(curated)* *(held)*
- **#15729**: checkout_ff: emit a record per fast-forward it performs, so a managed checkout's mover is attributable from the store *(curated)* *(held)*
- **#15851**: Guide docs tick on the Codex runtime never runs Step 5's create_docs_pr(): the commit and PR body are hand-written, so the WORK_PLAN check receipt and template footer never reach the PR *(curated)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)* *(held)*
- **#15975**: Telemetry: llm.account on loom.runtime.preflight for an unpinned Claude launch *(curated)*
- **#16000**: checkout_ff: stranded primary checkouts still need hand repair (wrong branch, dirty main, stale index.lock): repair and surface them *(curated)* *(held)*
- **#16084**: Live verification: a daemon Judge step settles a mid-run red on a slow-CI PR (#15946) *(curated)* *(held)*
- **#16118**: resync: loom_source_remote still churns per host (scp form + stale owner) on the native resync path *(curated)*
- **#16144**: merge-pr.sh --release-hold merges a long-held PR on checks that predate main's movement: two consumer mains went red on 2026-11-30 *(curated)*
- **#16146**: defaults/scripts: three live ${var,,} expansions are bash-4-only, violating the bash 3.2 target (#7749) *(curated)*
- **#16148**: Telemetry: role_attempt and dispatch.step carry no model for OpenCode (and most Claude) runs, so outcomes cannot be split by model without a join *(curated)* *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16159**: agy: role completion, live Builder/Judge verification, then lift the roleDraw restriction *(curated)* *(held)*
- **#16165**: pricing card: agy effort-variant model ids (gemini-4-neon-medium) are unpriced, so a usage row carrying the variant gets no USD estimate *(curated)*
- **#16172**: ci-daily macOS leg: 4 shell suites fail on macos-latest only (keeps #15828 open) *(curated)*
- **#16173**: Telemetry: live-verify #16148's 24 h model table after deploy (opencode rows carry a model; usage_missing split) *(curated)* *(held)*
- **#16182**: agy: measure --sandbox availability on the worker host class for the 1.5.18 pin *(curated)* *(held)*
- **#16191**: rm-scope: multi-statement function bodies, `&>` after a body, and a plain brace group still admit a relative rm their top-level twin denies *(curated)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16220**: Verify glm-5.4 usage spans carry the plan-credit estimate and unpriced marker once #16149 deploys *(curated)* *(held)*
- **#16267**: awk forward-compat: guard-loom-workflow.sh answers nothing for 52 cases, and the 100 KB pcm row is quadratic, under the one-true-awk 20261106 (green on Apple's awk today) *(curated)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16295**: Live-verify the memory-ceiling failure class on a real OOM-killed step (#16273 follow-up) *(curated)* *(held)*
- **#16312**: worktree-add lock: unreadable-owner recovery skips break guard (two-waiter read-then-remove race, #15836/#15838 follow-up) *(curated)*
- **#16314**: CI compiles the Rust test binaries five times per run: build once and share, or reduce the legs *(curated)*
- **#16315**: OTLP collector test does its own release-profile compile on every PR: reuse a build that already exists *(curated)*
- **#16316**: 38% of full PR runs touch no Rust but run clippy, the macOS check and the OTLP job: split the backend path group *(curated)*
- **#16318**: release.yml repeats 'Decode released binary telemetry' that the gating CI run already ran on the same commit *(curated)*
- **#16319**: Rust cache is over the 10 GB cap and about 60% stale generations *(curated)*
- **#16320**: Version Bump on Merge failed 47 times on 2026-11-30: find the cause *(curated)*
- **#16325**: Resync waiver fails closed on .github/labels.yml and .gitignore — files resync-installed.sh writes itself *(curated)*
- **#16331**: Guard hooks: the shared ERR trap still exits 0 with no decision on any non-awk internal error *(curated)*
- **#16338**: Resync waiver holds on every changed symlinked role: it compares the installed file to the symlink blob, not the symlink's target *(curated)*
- **#16340**: ci: .cargo/config.toml is in no PR path group, and six test-only include_str! targets sit outside backend *(curated)*
- **#16365**: rm-scope: fn_tok replay misjudges a nested definition after a body cd (false allow) and a redefined function (false deny) *(curated)*
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it *(curated)*
- **#16371**: A review-style role step runs git checkout in the workspace's primary checkout and strands it on a PR branch *(curated)*
- **#16376**: Rotate the per-host OpenCode database: 12.8 GB after three days, 88% is message.updated event snapshots, nothing prunes it *(curated)*
- **#16382**: jq reserved-word --arg guard only scans *.sh, missing inline jq in workflow YAML *(curated)*
- **#16385**: Champion reopens completed issues when a criterion explicitly says all verification runs in CI *(curated)* *(held)*
- **#16390**: Linked install mode: init and resync must not write through directory symlinks *(curated)*
- **#16391**: Linked install mode: uninstall, stale sweep and verify-install must not delete through symlinks *(curated)*
- **#16394**: Linked install mode: hook logs outside the install and fail-closed on dangling hooks link *(curated)*
- **#16396**: Linked install mode: move consumer files out of .loom/hooks and managed dirs *(curated)*
- **#16397**: Linked install mode: repo-root resolution independent of script location *(curated)*
- **#16398**: Linked install mode: make rendered .loom/CLAUDE.md and AGENTS.md install-independent *(curated)*
- **#16404**: Document the whole-item `out-of-band: none` exemption in champion-pr-merge.md Step 4 *(curated)*
- **#16410**: Confirm #16307's fix on the fleet: Champion loom.runtime.usage rows with runtime=opencode + glm-* should be 0 over 7 days *(curated)* *(held)*
- **#16412**: Champion treats the read-only `.workflow_runs[]` API field as a privileged workflow trigger *(curated)*
- **#16442**: guard-destructive-generic.sh lacks the peer-worktree and opaque-heredoc denies consumers now fall back to *(curated)*
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source *(curated)*
- **#16458**: accounts_cli: two tokens-select tests fail on a host with codex on PATH *(curated)*
- **#16466**: Port Loom's rm/force-op/stash scope fixes upstream to Repo Skills *(curated)* *(held)*
- **#16467**: Port Loom's masking and --body @path evasion fixes upstream to Repo Skills *(curated)* *(held)*
- **#16468**: Port Loom's write-confinement, retiering and category fixes upstream to Repo Skills *(curated)* *(held)*
- **#16469**: Port residual core fixes upstream and make source-coupled guard suites behavioural *(curated)* *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)*
- **#16473**: [ci-daily] Supply Chain *(curated)*
- **#16475**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1) *(curated)*
- **#16482**: libtest parallel runs flake on the process-global LOOM_GH_BIN mutated by StubGh::install (merge_pr::consolidate, post_merge_bookkeeping) *(curated)*
- **#16486**: merge-pr.sh --release-hold accepts a gh error body as the releasing operator's login (audit comment names the 403, not the operator) *(curated)*
- **#16495**: Carry rm operand and call-site directory scope into the Repo Skills guard *(curated)* *(held)*
- **#16496**: Resolve proven worktree paths in Repo Skills force-operation checks *(curated)* *(held)*
- **#16497**: Explain safe stash recovery in main and linked worktrees *(curated)* *(held)*
- **#16507**: merge-pr.sh: _daemon_follows_up trusts bare kill -0 PID liveness, so a reused PID skips post-merge bookkeeping and cleanup *(curated)*
- **#16513**: Drop unused Tauri dialog and filesystem JS clients from the desktop starter *(curated)*
- **#16535**: Resync-PR proofs all refuse a clean resync: retired-list removals (--strict), labels.yml (kept-set), .claude/settings.json (resync_pr_scope) *(curated)*
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate *(curated)*
- **#16550**: session_reconcile registers private clones one at a time (~40 s each), so a new host's seats take ~19 h to serve every repo *(curated)*
- **#16551**: Curator enrichment stales a recorded operator resolution while the decision block is still in the body *(curated)*
- **#16554**: Consolidate duplicate weekly-point calibration engine (activity/weekly_point_calibration.rs) onto limit_calibration *(curated)*
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA *(curated)*
- **#16588**: Champion retries can reach a session without the required queue status broker and report an unspecified skip *(curated)*
- **#16590**: Bind merge-queue authorization to the trusted status writer *(curated)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)*
- **#16594**: Report the failure class on OpenCode runtime spans *(curated)*
- **#16596**: Fleet dispatch: exchange scoped API-key marks and recoveries through the captain *(curated)*
- **#16598**: Role telemetry: record the selected API pool account label on each role attempt *(curated)*
- **#16599**: Carry terminal OpenCode request limits through step completion and release *(curated)*
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals *(curated)*
- **#16605**: Consolidate 4 divergent owner/repo slug validators and 3 strict GitHub remote-URL parsers onto forge_slug *(curated)*
- **#16608**: test flake: test_create_terminal fails on Rust Unit Tests (3/5) *(curated)*
- **#16614**: Stale loom:curating claims are never released when their only trusted Curator lease record predates the claim's labeled event (13 fleet items, incl. 2AMLogic/gf180-pll#753) *(curated)*
- **#16616**: docs: repoint three guide.md references to guide-documents.md after #16569 *(curated)*

## Proposed (Architect / Hermit)

- **#13071**: Peer claims: move machine coordination off rendered room messages (custom event type / state events) *(architect)* *(held)*
- **#16578**: Remove the last senderless terminal IPC request (CheckSessionHealth) and TerminalManager::has_tmux_session *(hermit)* *(held)*
- **#16585**: Remove uncalled fleet dispatch-plan merge (dispatch_plan_merge.rs and types/fleet_plan.rs, ~848 LOC) *(hermit)* *(held)*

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
| Operator merge-risk holds | 44 |
| Very important | 2 |
| Important | 28 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 1 |
| In Progress (`loom:building`) | 78 |
| Held, no other bucket | 87 |
| PRs awaiting review | 11 |
| Approved PRs awaiting merge | 48 |
| Curated | 165 |
| Architect / Hermit proposals | 3 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
