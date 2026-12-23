# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-23T10:21:47Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#16776**: feat(daemon): watch required main CI for protected merges and revert on red *(held: champion merge-risk hold)*
- **#17051**: fix(champion): record a reaped merge lease's own outcome; drop rm -f from the pin block *(held: champion merge-risk hold)*
- **#17533**: feat(merge-pr): port the review-signal guards to one Rust orchestrator *(held: champion merge-risk hold)*
- **#17567**: Finish retiring daemon-spawned /loom:sweep (#11911) *(held: champion merge-risk hold)*
- **#17676**: fix(guard): never leave a repository silently without a generic guard *(held: champion merge-risk hold)*
- **#17682**: fix(conflicts): leave one base-conflict notice per conflict across hosts *(held: champion merge-risk hold)*
- **#17683**: feat: free idle Cargo output in a seat checkout's own target/ *(held: champion merge-risk hold)*
- **#17700**: feat(merge): enforce the protected-file rule in merge-pr.sh and the merge queue *(held: champion merge-risk hold)*
- **#17701**: fix(private-workspace): clear inherited GIT_* before workspace Git calls *(held: champion merge-risk hold)*
- **#17705**: fix(guard): close the guards.genericGuard edge cases from the #17674 review *(held: champion merge-risk hold)*
- **#17706**: fix(seat-reclaim): keep checkouts Git resolves to another directory *(held: champion merge-risk hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(held)*

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(held)*
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#14396**: loom-tools Phase 3b: forge write and merge commands — epic #12708 *(held)*
- **#14398**: loom-tools Phase 3d: switch roles, skills and wrappers to loom-tools — epic #12708 *(held)*
- **#14462**: Expose issue lifecycle commands in loom-tools sessions *(held)*
- **#14463**: Run the sanctioned merge path in a tools-only session *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(held)*
- **#14465**: Serve hold diagnostics, curation labels and blocker notifications from loom-tools *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(held)*
- **#16592**: Export current daemon process RSS in bytes for each host *(held)*
- **#16708**: Champion: stop routing kept-set, ratification and critical-file merges through the operator (operator ruling 2026-12-03) *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement)
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge
- **#17177**: Epic: rewrite the destructive-command guard in Rust with a real shell parser that fails closed (retire guard-destructive-generic.sh)
- **#17441**: notify-cleared-blockers: unparking a pre-curation loom:triage issue adds loom:curated alongside loom:triage
- **#17445**: seat-reclaim: reclaim idle Cargo target/ caches in preserved worktrees and step/pytest scratch under /workspace/{cache,work}
- **#17548**: One shared host budget for step dispatch and the role runner *(held)*
- **#17556**: Captain-managed burst mode: a time-boxed config overlay switched at runtime, with a real expiry *(held)*
- **#17573**: Fleet-wide budget and backoff for GitHub content creation: a write burst blocked the writer App and stopped all dispatch *(held)*
- **#17651**: seat-reclaim: removing a merged worktree deletes Git repositories nested in ignored folders
- **#17657**: seat-reclaim: evicting an idle clone's working tree deletes Git repositories nested in ignored folders *(held)*
- **#17678**: Seat pass: free idle Cargo output in a checkout's own ignored target/
- **#17688**: Worktree reaper can delete tracked files in a submodule's build folder: it asks the outer repository
- **#17693**: Seat pass can delete edits in a clone whose core.worktree points elsewhere
- **#17695**: Champion on a Codex seat ignores fleet standing authorizations: PRs merge under replaced classes and held PRs are re-run

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

- **#17576**: Dispatch merges/reviews/fixes during a content-creation hold (lease comment contract)
- **#17692**: A merge to the base branch restarts Champion on held PRs whose hold does not depend on it

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it) — open PR #17533 (held)
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude — open PR #16311 (held)
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure — open PR #16776 (held)
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) — open PR #17079 (held)
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) — open PR #16977 (held)
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) — open PR #17308 (held)
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) — open PR #17066 (held)
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge — open PR #17051 (held)
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) — open PR #17049 (held)
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) — open PR #17075 (held)
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) — open PR #17082 (held)
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook — open PR #17200 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#11911**: Finish retiring daemon-spawned /loom:sweep and merge the two concurrency budgets
- **#17303**: guard-destructive-generic.sh: a pushd / popd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) pushd MAIN >/dev/null; echo x > rel.txt;; esac allows) (worktree confinement)
- **#17441**: notify-cleared-blockers: unparking a pre-curation loom:triage issue adds loom:curated alongside loom:triage
- **#17445**: seat-reclaim: reclaim idle Cargo target/ caches in preserved worktrees and step/pytest scratch under /workspace/{cache,work}
- **#17469**: Vendored guard-destructive-generic.sh lacks the tmpfs-scratch-dir category the canonical guard has, so Repo Skills' deferral heal silently drops it
- **#17470**: Champion waiver proof reports an existing upstream release tag as 'not found', parking clean rollout PRs
- **#17568**: Guard shadow: record the evaluated-call population so the #17242 parse-rate and latency gates can be measured
- **#17616**: Champion capped-PR pass never re-routes a held PR that is capped again after a spent Doctor grant
- **#17626**: Fix early-exit grep pipelines under pipefail and enable strict mode where safe in nine scripts
- **#17651**: seat-reclaim: removing a merged worktree deletes Git repositories nested in ignored folders
- **#17667**: Base-conflict pass posts the same changes-requested notice four times per conflict
- **#17668**: guard dispatcher: a linked Repo Skills guard can leave a repository with no generic guard, silently allowing everything
- **#17672**: Protected-file PRs merge with one approval: the kept-set check only runs after a PR is judged risky
- **#17678**: Seat pass: free idle Cargo output in a checkout's own ignored target/
- **#17680**: guards.genericGuard: remaining edge cases from the second review of #17674
- **#17688**: Worktree reaper can delete tracked files in a submodule's build folder: it asks the outer repository
- **#17691**: Champion re-runs every ~2 minutes on an approved PR it just rejected for a merge conflict
- **#17693**: Seat pass can delete edits in a clone whose core.worktree points elsewhere
- **#17694**: Seat Git calls inherit GIT_* settings that can point them at another repository
- **#17695**: Champion on a Codex seat ignores fleet standing authorizations: PRs merge under replaced classes and held PRs are re-run
- **#17697**: A second operator release at the same head is refused until the captain's hold timer ends

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#17075**: fix(guard): judge each mv source as a write target in confinement *(held)*

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#16776**: feat(daemon): watch required main CI for protected merges and revert on red — closes #16710 *(held: champion merge-risk hold)*
- **#17051**: fix(champion): record a reaped merge lease's own outcome; drop rm -f from the pin block — closes #17033 *(held: champion merge-risk hold)*
- **#17533**: feat(merge-pr): port the review-signal guards to one Rust orchestrator *(held: champion merge-risk hold)*
- **#17567**: Finish retiring daemon-spawned /loom:sweep (#11911) — closes #11911 *(held: champion merge-risk hold)*
- **#17676**: fix(guard): never leave a repository silently without a generic guard — closes #17668 *(held: champion merge-risk hold)*
- **#17682**: fix(conflicts): leave one base-conflict notice per conflict across hosts — closes #17667 *(held: champion merge-risk hold)*
- **#17683**: feat: free idle Cargo output in a seat checkout's own target/ — closes #17678 *(held: champion merge-risk hold)*
- **#17700**: feat(merge): enforce the protected-file rule in merge-pr.sh and the merge queue — closes #17672 *(held: champion merge-risk hold)*
- **#17701**: fix(private-workspace): clear inherited GIT_* before workspace Git calls — closes #17694 *(held: champion merge-risk hold)*
- **#17705**: fix(guard): close the guards.genericGuard edge cases from the #17674 review — closes #17680 *(held: champion merge-risk hold)*
- **#17706**: fix(seat-reclaim): keep checkouts Git resolves to another directory — closes #17693 *(held: champion merge-risk hold)*

## Proposed

Issues carrying `loom:curated`.

- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(curated)* *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(curated)* *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version *(curated)*
- **#10941**: No-PR retry hold fires when the only remaining work is a live check or a cross-repo PR *(curated)*
- **#11284**: Runtime readiness: per-repo, per-stage weighted model selection in fleet-gitops *(curated)* *(held)*
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(curated)* *(held)*
- **#11595**: Pause-and-roll budget path can still kill an in-flight merge-pr.sh (follow-up to #11263) *(curated)* *(held)*
- **#11703**: Config precedence: fleet-gitops values must override repo-committed .loom/config.json (general rule + enforcement) *(curated)* *(held)*
- **#11911**: Finish retiring daemon-spawned /loom:sweep and merge the two concurrency budgets *(curated)*
- **#12029**: Telemetry: merge runs record PR number and observed result (merge-pr chokepoint) — Judge parts moved to #12362; held behind #12063 *(curated)* *(held)*
- **#12063**: Umbrella: refactor merge-pr to a minimal contract (deletion-first slices; merge queue after the 2AMLogic move) *(curated)*
- **#12094**: Retire the telemetry replay subsystem and the kinds left without a producer by #11301 *(curated)*
- **#12248**: Retired hold labels: remove core registry/work_finder readers (1/3 of #11843) *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13521**: Builder: reduce OpenCode steps that exit cleanly without an outcome line *(curated)* *(held)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14560**: Work-finder completion gaps leave the Fleet queue stale *(curated)* *(held)*
- **#14841**: Judge steps on Claude often run about 8 minutes and end with no outcome line; the ledger then classes them from a post-state probe that fails *(curated)* *(held)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#15254**: Live-verify the fleet curation broker route on a real curation/notification event *(curated)* *(held)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)* *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)* *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)* *(held)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)* *(held)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure *(curated)*
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create *(curated)* *(held)*
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity *(curated)* *(held)*
- **#16779**: Verify Linux worker RSS outside jemalloc after the glibc startup pin *(curated)* *(held)*
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement) *(curated)* *(held)*
- **#16827**: guard-destructive-generic.sh: command-word write idioms inside an UNQUOTED command substitution are not seen as writes (echo $(cp ... <main>/f)) *(curated)* *(held)*
- **#16832**: guard-destructive-generic.sh: an unterminated quote in an interpreter-fed heredoc body hides the write after the heredoc (worktree confinement) *(curated)* *(held)*
- **#16833**: guard-destructive-generic.sh: a ')' that is not the substitution's closing paren hides a real write on a later heredoc-body line (worktree confinement) *(curated)* *(held)*
- **#16834**: guard-destructive-generic.sh: ANSI-C $'…' quoting leaves the write scan inside a quote (worktree confinement) *(curated)* *(held)*
- **#16836**: guard-destructive-generic.sh: a {varname}> redirect into the main checkout is not seen as a write (cat x {o}> MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16838**: guard-destructive-generic.sh: a redirection operand that is one shell word but several whitespace tokens hides the cp/mv destination (cp src MAIN/f > /tmp/lo\ g.txt allows) (worktree confinement) *(curated)* *(held)*
- **#16842**: guard-destructive-generic.sh: a redirect operand whose backtick substitution contains ; or a newline is cut into segments, hiding the cp/mv destination after it (worktree confinement) *(curated)* *(held)*
- **#16844**: guard-destructive-generic.sh: match_assignword() and qsplit() do not know ANSI-C $'…' — assignment-prefixed and ;-joined writes bypass worktree confinement *(curated)* *(held)*
- **#16846**: guard-destructive-generic.sh: the legacy combined redirect >&word into the main checkout is not seen as a write (cat src >& MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16847**: guard-destructive-generic.sh: a bare > or >> glued to the cp/mv destination still hides the destination (cp src MAIN/f> /dev/null allows) (worktree confinement) *(curated)* *(held)*
- **#16848**: guard-destructive-generic.sh: a cp/mv/sed -i/mkdir behind a non-literal command word (quoted, backslash-escaped, /bin/cp, command/env, or a reserved word such as then/do) is never scanned as a write (worktree confinement) *(curated)* *(held)*
- **#16850**: guard-destructive-generic.sh: a cd inside an interpreter-fed heredoc body moves the cwd the write scan resolves later relative targets against (worktree confinement) *(curated)* *(held)*
- **#16851**: guard-destructive-generic.sh: a heredoc nested inside an interpreter-fed heredoc body is not scanned as a heredoc, so an unterminated quote in the inner body hides the write after it (worktree confinement) *(curated)* *(held)*
- **#16854**: installed-file-guard.sh: loom_bash_write_targets() misses a cp/mv/install destination followed by 2>&1 or 2>/dev/null, and does not read a clustered -rt (loom:installed-file-write) *(curated)* *(held)*
- **#16876**: guard-destructive-generic.sh: a stdin / heredoc / herestring operator glued to the cp/mv destination hides the destination (cp /tmp/a MAIN/f< /dev/null allows) (worktree confinement) *(curated)* *(held)*
- **#16886**: guard-destructive-generic.sh: a lone ')' closing a subshell group after the operands is taken as the cp/mv destination (( cd <worktree> && cp src MAIN/f ) allows) (worktree confinement) *(curated)* *(held)*
- **#16887**: guard-destructive-generic.sh: match_assignword() does not end an unquoted assignment value at a redirection operator (X=a>MAIN/f cat allows) (worktree confinement) *(curated)* *(held)*
- **#16891**: guard-destructive-generic.sh: an interpreter-fed heredoc behind an assignment prefix is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#16901**: guard-destructive-generic.sh: a heredoc/herestring token with a glued output operator displaces the cp/mv destination (worktree confinement) *(curated)* *(held)*
- **#16909**: guard-destructive-generic.sh: a # line glued on by a backslash-newline continuation is masked as a whole-line comment for the catastrophic tier, so a live command on it is not blocked *(curated)* *(held)*
- **#16913**: guard-destructive-generic.sh: command-word write idioms as the first command of a process substitution body are not seen as writes (echo <(cp ... <main>/f) allows) (worktree confinement) *(curated)* *(held)*
- **#16918**: guard-destructive-generic.sh: a trailing unquoted $( ... ) or backtick substitution that expands to nothing hides the cp/mv destination (cp /tmp/a MAIN/f $( true ) allows) (worktree confinement) *(curated)* *(held)*
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) *(curated)*
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) *(curated)*
- **#16943**: guard-destructive-generic.sh: a redirection on a popd segment is never judged as a write (popd > MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16952**: guard-destructive-generic.sh: a bare operator glued to an attached redirect token displaces the cp/mv destination (worktree confinement) *(curated)* *(held)*
- **#16961**: guard-destructive-generic.sh: a write inside a heredoc body captured into a variable and then eval'd (R=$(cat <<'EOF' ... EOF); eval "$R") is masked out of the write-confinement scan *(curated)* *(held)*
- **#16986**: guard-destructive-generic.sh: an array assignment prefix is cut at its first space, hiding the write idiom and the force op after it (X=(a b) tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) *(curated)*
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) *(curated)*
- **#17018**: guard-destructive-generic.sh: a redirection glued to the cd argument is threaded into the cwd as part of the path (cd MAIN>/dev/null; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17021**: guard-destructive-generic.sh: a scalar append-assignment prefix (X+=a cmd) is not an assignment word to the assignment scans, hiding the write idiom and the force op after it (X+=a tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge *(curated)*
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) *(curated)*
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) *(curated)*
- **#17061**: guard-destructive-generic.sh: a heredoc body is masked as inert when the shell that reads it is a pipeline element written after the delimiter line (cat <<'EOF' | ... EOF, then bash) (worktree confinement) *(curated)* *(held)*
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) *(curated)*
- **#17068**: guard-destructive-generic.sh: a quoted heredoc body is scanned as live code when its opener line starts with a bare assignment followed by an operator (a trailing-space empty token makes the opener unresolvable) *(curated)* *(held)*
- **#17071**: guard-destructive-generic.sh: an unterminated unquoted heredoc whose body opens a quoted heredoc on a LATER line has that live body masked as the inner heredoc's inert body (cat <<U, then cat <<'V' on the next line) (worktree confinement) *(curated)* *(held)*
- **#17076**: guard-destructive-generic.sh: an apostrophe in a trailing comment flips mask_catastrophic_comment_lines()'s quote state, so a later '#'-led line is masked although live (catastrophic tier) *(curated)* *(held)*
- **#17080**: guard-destructive-generic.sh: a cd / pushd with a second operand fails in bash (too many arguments) and the cwd trackers apply it anyway (cd /tmp/x y; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17084**: Multi-host duplication on legacy role_ticks (champion, guide, hermit) burns 2,182 agent-hours/week (25.5% of fleet time, $27.1k/wk list-equiv) *(curated)* *(held)*
- **#17089**: guard-destructive-generic.sh: the ask tier reads the heredoc-masked scan buffer, so a live command substitution behind a quoted heredoc opened on a later line of an unterminated unquoted one runs with no prompt *(curated)* *(held)*
- **#17094**: guard-destructive-generic.sh: pcm_seg() does not follow cd forms the shell runs — disguised spelling (c''d PRIMARY), variable directory (cd "$PRIMARY"), cd $OPTS PRIMARY, cd - — all allow a primary-checkout mutation *(curated)* *(held)*
- **#17098**: guard-destructive-generic.sh: an interpreter-fed heredoc opened by `coproc` or consumed by a process substitution (`> >(bash)`) is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#17106**: guard-destructive-generic.sh: the segment-parsed sites (lifecycle, systemctl, printenv, ssh-cat) never see a command that is the first command of a top-level command substitution, so a lifecycle command inside one is not denied (ask and deny tiers) *(curated)* *(held)*
- **#17107**: guard-destructive-generic.sh: mask_comment strips a hash-led line inside an UNQUOTED heredoc body as a shell comment, so a live command substitution on that line is never scanned (ask and deny tiers) *(curated)* *(held)*
- **#17113**: guard-destructive-generic.sh: an interpreter-fed heredoc opened in a case branch is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#17130**: guard-destructive-generic.sh: a lifecycle command behind sudo with flags (sudo -n halt), a bare assignment (X=1 halt) or a prefix word (command halt) is not denied, and the same words hide the systemctl / ssh-cat / printenv asks (lifecycle) *(curated)* *(held)*
- **#17135**: guard-destructive-generic.sh: systemctl_ask_reason reads the comment-stripped buffer, not the heredoc-masked one, so inert prose that starts with systemctl restart|stop|disable asks (the #5216 false positive, left on this one site) (systemctl ask) *(curated)* *(held)*
- **#17149**: guard-destructive-generic.sh: the primary-checkout mutation guard still allows a commit into the primary checkout through git -C "$DIR", a cd behind a redirection, pushd, and a launcher operand it cannot place (found while building #17094) *(curated)* *(held)*
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook *(curated)*
- **#17161**: guard-destructive-generic.sh: the git / gh command word and the git subcommand are compared by their bytes in the primary-checkout mutation guard (g''it commit -m z, "git" commit -m z, git "commit" -m z allow in a primary checkout) *(curated)* *(held)*
- **#17170**: guard-destructive-generic.sh: the write scan reads an arithmetic shift '<< word' as a heredoc opener, so a later line equal to the operand hides the write after it (worktree confinement) *(curated)* *(held)*
- **#17224**: session recover --publish fails 'workspace Git push failed' when run by the operator *(curated)* *(held)*
- **#17261**: guard-destructive-generic.sh: sed in-place is recognised only as -i or a token starting with -i, so sed --in-place and sed -si on a main-checkout file allow (worktree confinement) *(curated)* *(held)*
- **#17287**: guard-destructive-generic.sh: a cd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) cd MAIN; echo hi > f;; esac allows) (worktree confinement) *(curated)* *(held)*
- **#17300**: write confinement: a cp/mv inside a `case` pattern body is never judged *(curated)* *(held)*
- **#17302**: guard-destructive-generic.sh: a cd behind eval is not tracked by the cwd trackers (eval cd && echo hi > f allows, eval cd ~ too) (worktree confinement) *(curated)* *(held)*
- **#17303**: guard-destructive-generic.sh: a pushd / popd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) pushd MAIN >/dev/null; echo x > rel.txt;; esac allows) (worktree confinement) *(curated)*
- **#17305**: guard-destructive-generic.sh: a cd inside a sourced file or a same-command function body is not tracked by the cwd trackers (. ./s.sh && echo hi > f allows; f() { cd ~; }; f && echo hi > f too) (worktree confinement) *(curated)* *(held)*
- **#17441**: notify-cleared-blockers: unparking a pre-curation loom:triage issue adds loom:curated alongside loom:triage *(curated)*
- **#17445**: seat-reclaim: reclaim idle Cargo target/ caches in preserved worktrees and step/pytest scratch under /workspace/{cache,work} *(curated)*
- **#17469**: Vendored guard-destructive-generic.sh lacks the tmpfs-scratch-dir category the canonical guard has, so Repo Skills' deferral heal silently drops it *(curated)*
- **#17470**: Champion waiver proof reports an existing upstream release tag as 'not found', parking clean rollout PRs *(curated)*
- **#17497**: Workspace volume sampler keeps the disk busy and makes disk_io_busy read as saturated *(curated)* *(held)*
- **#17548**: One shared host budget for step dispatch and the role runner *(curated)* *(held)*
- **#17556**: Captain-managed burst mode: a time-boxed config overlay switched at runtime, with a real expiry *(curated)* *(held)*
- **#17568**: Guard shadow: record the evaluated-call population so the #17242 parse-rate and latency gates can be measured *(curated)*
- **#17573**: Fleet-wide budget and backoff for GitHub content creation: a write burst blocked the writer App and stopped all dispatch *(curated)* *(held)*
- **#17576**: Dispatch merges/reviews/fixes during a content-creation hold (lease comment contract) *(curated)*
- **#17577**: Route role agents' plain-gh reads off the writer credential *(curated)* *(held)*
- **#17616**: Champion capped-PR pass never re-routes a held PR that is capped again after a spent Doctor grant *(curated)*
- **#17626**: Fix early-exit grep pipelines under pipefail and enable strict mode where safe in nine scripts *(curated)*
- **#17651**: seat-reclaim: removing a merged worktree deletes Git repositories nested in ignored folders *(curated)*
- **#17667**: Base-conflict pass posts the same changes-requested notice four times per conflict *(curated)*
- **#17668**: guard dispatcher: a linked Repo Skills guard can leave a repository with no generic guard, silently allowing everything *(curated)*
- **#17672**: Protected-file PRs merge with one approval: the kept-set check only runs after a PR is judged risky *(curated)*
- **#17673**: seat-reclaim: prune the uv cache on idle seats (split from #17446) *(curated)* *(held)*
- **#17678**: Seat pass: free idle Cargo output in a checkout's own ignored target/ *(curated)*
- **#17680**: guards.genericGuard: remaining edge cases from the second review of #17674 *(curated)*
- **#17687**: Ratification lane: 65% of sessions end verdict_invalid and post nothing (from #16859) *(curated)* *(held)*
- **#17688**: Worktree reaper can delete tracked files in a submodule's build folder: it asks the outer repository *(curated)*
- **#17691**: Champion re-runs every ~2 minutes on an approved PR it just rejected for a merge conflict *(curated)*
- **#17692**: A merge to the base branch restarts Champion on held PRs whose hold does not depend on it *(curated)*
- **#17693**: Seat pass can delete edits in a clone whose core.worktree points elsewhere *(curated)*
- **#17694**: Seat Git calls inherit GIT_* settings that can point them at another repository *(curated)*
- **#17695**: Champion on a Codex seat ignores fleet standing authorizations: PRs merge under replaced classes and held PRs are re-run *(curated)*
- **#17697**: A second operator release at the same head is refused until the captain's hold timer ends *(curated)*

## Proposed (Architect / Hermit)

- **#17568**: Guard shadow: record the evaluated-call population so the #17242 parse-rate and latency gates can be measured *(architect)*

## Epics

- **#4489**: [Epic #4167 Phase 4] Routinely deploy Codex through loom-daemon with provider-aware account management *(held)*
- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(held)*
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#17177**: Epic: rewrite the destructive-command guard in Rust with a real shell parser that fails closed (retire guard-destructive-generic.sh)

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 11 |
| Very important | 3 |
| Important | 31 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 2 |
| In Progress (`loom:building`) | 21 |
| Held, no other bucket | 31 |
| PRs awaiting review | 1 |
| Approved PRs awaiting merge | 11 |
| Curated | 131 |
| Architect / Hermit proposals | 1 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
