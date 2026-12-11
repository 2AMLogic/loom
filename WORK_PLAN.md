# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-10T15:17:39Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

_None._

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16859**: Ratification lane mints the same key several times on one head, and the EE verdict flips between mints *(held)*

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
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
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost
- **#17177**: Epic: rewrite the destructive-command guard in Rust with a real shell parser that fails closed (retire guard-destructive-generic.sh)
- **#17273**: merge-pr: add audited --allow-missing-required <context> override for unreported/pending required checks *(held)*

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

_None._

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed — open PR #15679 (held)
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude — open PR #16311 (held)
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA — open PR #16611 (held)
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure — open PR #16776 (held)
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs — open PR #16778 (held)
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost — open PR #16771 (held)
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity — open PR #16756 (held)
- **#16890**: guard-destructive-generic.sh: an assignment inside a script-fed heredoc body reaches the outer write scan's variable map (worktree confinement) — open PR #16929 (held)
- **#16910**: guard-destructive-generic.sh: a quote inside a heredoc body flips mask_comment()'s quote state, so a # in a later quoted argument is stripped as a comment and hides the rest of the line (worktree confinement) — open PR #16991 (held)
- **#16923**: guard-destructive-generic.sh: assignments the outer shell does not keep (NAME=v cmd, subshell group, pipeline element, background job) resolve later $NAME write targets (worktree confinement) — open PR #17007 (held)
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) — open PR #17079 (held)
- **#16940**: guard-destructive-generic.sh: a cd with options is not tracked by the cwd trackers (cd -P MAIN && echo hi > f allows) (worktree confinement) — open PR #16966 (held)
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) — open PR #16977 (held)
- **#16942**: guard-destructive-generic.sh: pushd/popd behind a leading redirection is not tracked by the write-confinement cwd tracker (> /dev/null pushd MAIN && echo hi > f allows) (worktree confinement) — open PR #17015 (held)
- **#16962**: guard-destructive-generic.sh: a pushd / popd that is not the literal bare word is not tracked by the write-confinement cwd tracker ("pushd" MAIN && echo hi > f allows) (worktree confinement) — open PR #16995 (held)
- **#16964**: guard-destructive-generic.sh: a pushd / popd word on a quoted continuation line runs the write-confinement cwd tracker (worktree confinement) — open PR #17003 (held)
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) — open PR #17308 (approved)
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) — open PR #17066 (held)
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge — open PR #17051 (held)
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) — open PR #17049 (held)
- **#17056**: guard-destructive-generic.sh: pcm_seg() does not track a cd with options (cd -P PRIMARY && git commit allows) — primary-checkout mutation guard — open PR #17097 (approved)
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) — open PR #17075 (held)
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) — open PR #17082 (held)
- **#17140**: guard-destructive-generic.sh: a backslash-escaped separator displaces the cp/mv/mkdir/tee destination after it (cp /tmp/a \; MAIN/oos/ allows a real write) (worktree confinement) — open PR #17148 (held)
- **#17149**: guard-destructive-generic.sh: the primary-checkout mutation guard still allows a commit into the primary checkout through git -C "$DIR", a cd behind a redirection, pushd, and a launcher operand it cannot place (found while building #17094) — open PR #17163 (approved)
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook — open PR #17200 (held)
- **#17231**: Strict required-checks repos: BEHIND is unmergeable and no merge-path role updates the branch (judge.md's 'review as-is' premise fails) — open PR #17251 (unlabeled)
- **#17278**: refactor(skills): package sub-docs in references/, enforce <22KB cap, and add operator /loom-* skills — open PR #17291 (in review)
- **#17279**: wait-checks: a newer zero-job startup_failure run pins a head RED forever (vanished-run fold vs. created_at supersession) — open PR #17292 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span)
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals
- **#17303**: guard-destructive-generic.sh: a pushd / popd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) pushd MAIN >/dev/null; echo x > rel.txt;; esac allows) (worktree confinement)
- **#17315**: proc_exec: a refused reader thread panics its caller and leaks the child; preflight holds the registry lock across gate_root (remaining root of #17310)

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#16929**: fix(guard): scope write-scan varmap across child-fed heredoc bodies *(held)*
- **#16966**: fix(guard): track cd with options by its operand, not the word after cd *(held)*
- **#16991**: fix(guard): reset mask_comment() quote state after a heredoc body *(held)*
- **#16995**: fix: track non-literal pushd/popd spellings in the guard cwd tracker *(held)*
- **#17003**: fix(guard): ignore pushd/popd words on quoted continuation lines *(held)*
- **#17007**: fix(guard): scope write-scan assignments to the shell that keeps them *(held)*
- **#17015**: fix(guard): find pushd/popd past a leading redirect in the write scan *(held)*
- **#17049**: fix(guard): restore pushd stack depth when a subshell group closes *(held)*
- **#17066**: fix(guard): cwd trackers skip a cd in a pipeline or background job *(held)*
- **#17082**: fix(guard): do not track a cd behind an escaped separator *(held)*
- **#17148**: fix(guard): judge write operands behind an escaped separator *(held)*
- **#17291**: refactor(skills): package sub-docs in references and enforce <22KB cap

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#17097**: fix(guard): track cd with options in the primary-checkout guard
- **#17163**: fix(guard): follow -C, pushd and redirects in primary-checkout guard
- **#17308**: fix(guard): read a pushd / popd behind a case label as conditional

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
- **#11284**: Runtime readiness: per-repo, per-stage weighted model selection in fleet-gitops *(curated)* *(held)*
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(curated)* *(held)*
- **#11595**: Pause-and-roll budget path can still kill an in-flight merge-pr.sh (follow-up to #11263) *(curated)* *(held)*
- **#11703**: Config precedence: fleet-gitops values must override repo-committed .loom/config.json (general rule + enforcement) *(curated)* *(held)*
- **#11911**: Finish retiring daemon-spawned /loom:sweep and merge the two concurrency budgets *(curated)* *(held)*
- **#12029**: Telemetry: merge runs record PR number and observed result (merge-pr chokepoint) — Judge parts moved to #12362; held behind #12063 *(curated)* *(held)*
- **#12063**: Umbrella: refactor merge-pr to a minimal contract (deletion-first slices; merge queue after the 2AMLogic move) *(curated)*
- **#12094**: Retire the telemetry replay subsystem and the kinds left without a producer by #11301 *(curated)* *(held)*
- **#12248**: Retired hold labels: remove core registry/work_finder readers (1/3 of #11843) *(curated)* *(held)*
- **#12304**: Epic: fleet discovery from one mirror read per tick — zero forge reads for discovery; delete per-host listing paths *(curated)*
- **#12320**: Cleanup once every worker reads the worklist: delete the per-call `forge_mirror` discovery path, `maxStalenessSecs` and `per_call`; docs and ADR-0024; direct backend preserved *(curated)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13521**: Builder: ~11% of fleet sweeps still end without an outcome line after #13447 (worker-3 29%, worker-4 0%) *(curated)* *(held)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(curated)* *(held)*
- **#13720**: worktree.issue_state_rest reads spike every 4 h (synchronized cache expiry?) *(curated)* *(held)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14560**: Work-finder completion gaps leave the Fleet queue stale *(curated)*
- **#14765**: Live verification: session_reconcile creates an App-only private-clone seat after #14744 *(curated)* *(held)*
- **#14841**: Judge steps on Claude often run about 8 minutes and end with no outcome line; the ledger then classes them from a post-state probe that fails *(curated)* *(held)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#15070**: Gitea qualification: record the numbered Judge/Doctor gate outcomes (#14939 AC4) *(curated)* *(held)*
- **#15254**: Live-verify the fleet curation broker route on a real curation/notification event *(curated)* *(held)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15893**: Live check: ratification.* per-PR reads show as charged/304/failed in telemetry-query github-spend (deferred from #15877) *(curated)* *(held)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16182**: agy: measure --sandbox availability on the worker host class for the 1.5.18 pin *(curated)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16410**: Confirm #16307's fix on the fleet: Champion loom.runtime.usage rows with runtime=opencode + glm-* should be 0 over 7 days *(curated)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)* *(held)*
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA *(curated)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)* *(held)*
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals *(curated)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure *(curated)*
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create *(curated)* *(held)*
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs *(curated)*
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost *(curated)*
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity *(curated)*
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement) *(curated)* *(held)*
- **#16827**: guard-destructive-generic.sh: command-word write idioms inside an UNQUOTED command substitution are not seen as writes (echo $(cp ... <main>/f)) *(curated)* *(held)*
- **#16829**: guard-destructive-generic.sh: a > or >> glued to the preceding word (cat src>MAIN/f) is not seen as a write (worktree confinement) *(curated)* *(held)*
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
- **#16859**: Ratification lane mints the same key several times on one head, and the EE verdict flips between mints *(curated)* *(held)*
- **#16876**: guard-destructive-generic.sh: a stdin / heredoc / herestring operator glued to the cp/mv destination hides the destination (cp /tmp/a MAIN/f< /dev/null allows) (worktree confinement) *(curated)* *(held)*
- **#16886**: guard-destructive-generic.sh: a lone ')' closing a subshell group after the operands is taken as the cp/mv destination (( cd <worktree> && cp src MAIN/f ) allows) (worktree confinement) *(curated)* *(held)*
- **#16887**: guard-destructive-generic.sh: match_assignword() does not end an unquoted assignment value at a redirection operator (X=a>MAIN/f cat allows) (worktree confinement) *(curated)* *(held)*
- **#16890**: guard-destructive-generic.sh: an assignment inside a script-fed heredoc body reaches the outer write scan's variable map (worktree confinement) *(curated)*
- **#16891**: guard-destructive-generic.sh: an interpreter-fed heredoc behind an assignment prefix is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#16901**: guard-destructive-generic.sh: a heredoc/herestring token with a glued output operator displaces the cp/mv destination (worktree confinement) *(curated)* *(held)*
- **#16909**: guard-destructive-generic.sh: a # line glued on by a backslash-newline continuation is masked as a whole-line comment for the catastrophic tier, so a live command on it is not blocked *(curated)* *(held)*
- **#16910**: guard-destructive-generic.sh: a quote inside a heredoc body flips mask_comment()'s quote state, so a # in a later quoted argument is stripped as a comment and hides the rest of the line (worktree confinement) *(curated)*
- **#16913**: guard-destructive-generic.sh: command-word write idioms as the first command of a process substitution body are not seen as writes (echo <(cp ... <main>/f) allows) (worktree confinement) *(curated)* *(held)*
- **#16918**: guard-destructive-generic.sh: a trailing unquoted $( ... ) or backtick substitution that expands to nothing hides the cp/mv destination (cp /tmp/a MAIN/f $( true ) allows) (worktree confinement) *(curated)* *(held)*
- **#16923**: guard-destructive-generic.sh: assignments the outer shell does not keep (NAME=v cmd, subshell group, pipeline element, background job) resolve later $NAME write targets (worktree confinement) *(curated)*
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) *(curated)*
- **#16940**: guard-destructive-generic.sh: a cd with options is not tracked by the cwd trackers (cd -P MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) *(curated)*
- **#16942**: guard-destructive-generic.sh: pushd/popd behind a leading redirection is not tracked by the write-confinement cwd tracker (> /dev/null pushd MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16943**: guard-destructive-generic.sh: a redirection on a popd segment is never judged as a write (popd > MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16952**: guard-destructive-generic.sh: a bare operator glued to an attached redirect token displaces the cp/mv destination (worktree confinement) *(curated)* *(held)*
- **#16961**: guard-destructive-generic.sh: a write inside a heredoc body captured into a variable and then eval'd (R=$(cat <<'EOF' ... EOF); eval "$R") is masked out of the write-confinement scan *(curated)* *(held)*
- **#16962**: guard-destructive-generic.sh: a pushd / popd that is not the literal bare word is not tracked by the write-confinement cwd tracker ("pushd" MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16964**: guard-destructive-generic.sh: a pushd / popd word on a quoted continuation line runs the write-confinement cwd tracker (worktree confinement) *(curated)*
- **#16986**: guard-destructive-generic.sh: an array assignment prefix is cut at its first space, hiding the write idiom and the force op after it (X=(a b) tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) *(curated)*
- **#16998**: guard-destructive-generic.sh: a cd behind sudo is tracked as the builtin by the write-confinement cwd tracker (cd MAIN; sudo cd /tmp; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) *(curated)*
- **#17018**: guard-destructive-generic.sh: a redirection glued to the cd argument is threaded into the cwd as part of the path (cd MAIN>/dev/null; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17021**: guard-destructive-generic.sh: a scalar append-assignment prefix (X+=a cmd) is not an assignment word to the assignment scans, hiding the write idiom and the force op after it (X+=a tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge *(curated)*
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) *(curated)*
- **#17056**: guard-destructive-generic.sh: pcm_seg() does not track a cd with options (cd -P PRIMARY && git commit allows) — primary-checkout mutation guard *(curated)*
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) *(curated)*
- **#17060**: guard-destructive-generic.sh: a # that begins a word right after ; | or & is not read as a comment start, so an apostrophe in that comment hides the next write (worktree confinement) *(curated)* *(held)*
- **#17061**: guard-destructive-generic.sh: a heredoc body is masked as inert when the shell that reads it is a pipeline element written after the delimiter line (cat <<'EOF' | ... EOF, then bash) (worktree confinement) *(curated)* *(held)*
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) *(curated)*
- **#17068**: guard-destructive-generic.sh: a quoted heredoc body is scanned as live code when its opener line starts with a bare assignment followed by an operator (a trailing-space empty token makes the opener unresolvable) *(curated)* *(held)*
- **#17071**: guard-destructive-generic.sh: an unterminated unquoted heredoc whose body opens a quoted heredoc on a LATER line has that live body masked as the inner heredoc's inert body (cat <<U, then cat <<'V' on the next line) (worktree confinement) *(curated)* *(held)*
- **#17076**: guard-destructive-generic.sh: an apostrophe in a trailing comment flips mask_catastrophic_comment_lines()'s quote state, so a later '#'-led line is masked although live (catastrophic tier) *(curated)* *(held)*
- **#17080**: guard-destructive-generic.sh: a cd / pushd with a second operand fails in bash (too many arguments) and the cwd trackers apply it anyway (cd /tmp/x y; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17085**: Claude prompt caching: 100% cache_write_1h ($15.6k/wk list-equiv) with 0.0% cross-session full hits (4 of 47,942 runs) *(curated)* *(held)*
- **#17089**: guard-destructive-generic.sh: the ask tier reads the heredoc-masked scan buffer, so a live command substitution behind a quoted heredoc opened on a later line of an unterminated unquoted one runs with no prompt *(curated)* *(held)*
- **#17094**: guard-destructive-generic.sh: pcm_seg() does not follow cd forms the shell runs — disguised spelling (c''d PRIMARY), variable directory (cd "$PRIMARY"), cd $OPTS PRIMARY, cd - — all allow a primary-checkout mutation *(curated)* *(held)*
- **#17098**: guard-destructive-generic.sh: an interpreter-fed heredoc opened by `coproc` or consumed by a process substitution (`> >(bash)`) is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#17103**: guard-destructive-generic.sh: a cd into a directory that does not exist fails in bash and the write-confinement cwd tracker applies it anyway (cd /nonexistent; echo pwned > README.md allows) (worktree confinement) *(curated)* *(held)*
- **#17106**: guard-destructive-generic.sh: the segment-parsed sites (lifecycle, systemctl, printenv, ssh-cat) never see a command that is the first command of a top-level command substitution, so a lifecycle command inside one is not denied (ask and deny tiers) *(curated)* *(held)*
- **#17107**: guard-destructive-generic.sh: mask_comment strips a hash-led line inside an UNQUOTED heredoc body as a shell comment, so a live command substitution on that line is never scanned (ask and deny tiers) *(curated)* *(held)*
- **#17113**: guard-destructive-generic.sh: an interpreter-fed heredoc opened in a case branch is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)* *(held)*
- **#17130**: guard-destructive-generic.sh: a lifecycle command behind sudo with flags (sudo -n halt), a bare assignment (X=1 halt) or a prefix word (command halt) is not denied, and the same words hide the systemctl / ssh-cat / printenv asks (lifecycle) *(curated)* *(held)*
- **#17135**: guard-destructive-generic.sh: systemctl_ask_reason reads the comment-stripped buffer, not the heredoc-masked one, so inert prose that starts with systemctl restart|stop|disable asks (the #5216 false positive, left on this one site) (systemctl ask) *(curated)* *(held)*
- **#17140**: guard-destructive-generic.sh: a backslash-escaped separator displaces the cp/mv/mkdir/tee destination after it (cp /tmp/a \; MAIN/oos/ allows a real write) (worktree confinement) *(curated)*
- **#17149**: guard-destructive-generic.sh: the primary-checkout mutation guard still allows a commit into the primary checkout through git -C "$DIR", a cd behind a redirection, pushd, and a launcher operand it cannot place (found while building #17094) *(curated)*
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook *(curated)*
- **#17161**: guard-destructive-generic.sh: the git / gh command word and the git subcommand are compared by their bytes in the primary-checkout mutation guard (g''it commit -m z, "git" commit -m z, git "commit" -m z allow in a primary checkout) *(curated)* *(held)*
- **#17170**: guard-destructive-generic.sh: the write scan reads an arithmetic shift '<< word' as a heredoc opener, so a later line equal to the operand hides the write after it (worktree confinement) *(curated)* *(held)*
- **#17206**: guard-destructive-generic.sh: an interior $( … ) / backtick directory component with no separator in its body is not judged as unresolvable (cp src src/$(echo ../../../../defaults/hooks)/p.sh allows a real write) (worktree confinement) *(curated)* *(held)*
- **#17224**: session recover --publish fails 'workspace Git push failed' when run by the operator *(curated)* *(held)*
- **#17231**: Strict required-checks repos: BEHIND is unmergeable and no merge-path role updates the branch (judge.md's 'review as-is' premise fails) *(curated)*
- **#17261**: guard-destructive-generic.sh: sed in-place is recognised only as -i or a token starting with -i, so sed --in-place and sed -si on a main-checkout file allow (worktree confinement) *(curated)* *(held)*
- **#17273**: merge-pr: add audited --allow-missing-required <context> override for unreported/pending required checks *(curated)* *(held)*
- **#17279**: wait-checks: a newer zero-job startup_failure run pins a head RED forever (vanished-run fold vs. created_at supersession) *(curated)*
- **#17287**: guard-destructive-generic.sh: a cd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) cd MAIN; echo hi > f;; esac allows) (worktree confinement) *(curated)* *(held)*
- **#17300**: write confinement: a cp/mv inside a `case` pattern body is never judged *(curated)* *(held)*
- **#17302**: guard-destructive-generic.sh: a cd behind eval is not tracked by the cwd trackers (eval cd && echo hi > f allows, eval cd ~ too) (worktree confinement) *(curated)* *(held)*
- **#17303**: guard-destructive-generic.sh: a pushd / popd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) pushd MAIN >/dev/null; echo x > rel.txt;; esac allows) (worktree confinement) *(curated)*
- **#17305**: guard-destructive-generic.sh: a cd inside a sourced file or a same-command function body is not tracked by the cwd trackers (. ./s.sh && echo hi > f allows; f() { cd ~; }; f && echo hi > f too) (worktree confinement) *(curated)* *(held)*
- **#17315**: proc_exec: a refused reader thread panics its caller and leaks the child; preflight holds the registry lock across gate_root (remaining root of #17310) *(curated)*

## Proposed (Architect / Hermit)

_None._

## Epics

- **#4489**: [Epic #4167 Phase 4] Routinely deploy Codex through loom-daemon with provider-aware account management *(held)*
- **#10332**: Epic: cut GitHub API usage ~10x — per-consumer quotas, fix chatty loops, then push-not-poll via a loom-ui read mirror (baseline 105k gh calls/day) *(held)*
- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#10698**: Fleet version floor: the daemon enforces `loom_min_version` from the fleet store, rolls itself forward, and brings each repo's installed Loom up to its own version
- **#11287**: Umbrella: Z.ai GLM-5.3-Flash seats landing code in the fleet via OpenCode *(held)*
- **#12304**: Epic: fleet discovery from one mirror read per tick — zero forge reads for discovery; delete per-host listing paths
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#17177**: Epic: rewrite the destructive-command guard in Rust with a real shell parser that fails closed (retire guard-destructive-generic.sh)

## Backlog Balance

| Bucket | Count |
|------|-------|
| Operator merge-risk holds | 0 |
| Very important | 4 |
| Important | 18 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 0 |
| In Progress (`loom:building`) | 5 |
| Held, no other bucket | 31 |
| PRs awaiting review | 13 |
| Approved PRs awaiting merge | 3 |
| Curated | 138 |
| Architect / Hermit proposals | 0 |
| Active epics | 8 |
<!-- guide:plan-body:end -->
