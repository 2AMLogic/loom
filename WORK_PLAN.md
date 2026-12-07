# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-07T18:49:44Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills *(held: champion merge-risk hold: operator release says merge after #16543)*
- **#16477**: ci: gate on drift between the vendored guard and its pinned Repo Skills source *(held: blocked by 2AMLogic/loom#17177)*
- **#16717**: Champion: protected-merge safeguards; operator only for a grant widening *(held: champion merge-risk hold: human evidence gate)*
- **#16770**: fix(scripts): resolve BASH_SOURCE-spelled repo roots through _find_repo_root *(held: champion merge-risk hold)*
- **#16841**: fix: add a live-span rescan so heredoc prose cannot hide writes *(held: blocked by 2AMLogic/loom#17177)*
- **#16843**: fix: recognise {varname}> redirects in the write-target scan *(held: blocked by 2AMLogic/loom#17177)*
- **#16852**: fix(guard): judge cp/mv -t DIR as the write destination *(held: blocked by 2AMLogic/loom#17177)*
- **#16855**: fix(guard): rescan writes after a heredoc whose body leaks lexer state *(held: blocked by 2AMLogic/loom#17177)*
- **#16874**: fix(guard): judge cp/mv destinations after a backtick substitution *(held: blocked by 2AMLogic/loom#17177)*
- **#16879**: fix(guard): split a glued output redirect off the cp/mv destination *(held: blocked by 2AMLogic/loom#17177)*
- **#16880**: fix(guard): drop a glued fd number in the installed-file tokenizer *(held: champion merge-risk hold)*
- **#16881**: fix(guard): consume one shell word after a redirect operator *(held: blocked by 2AMLogic/loom#17177)*
- **#16885**: fix(guard): read ANSI-C $'...' in qsplit() and match_assignword() *(held: champion merge-risk hold)*
- **#16893**: fix(guard): probe and rescan a heredoc nested in an interpreter-fed body *(held: blocked by 2AMLogic/loom#17177)*
- **#16894**: fix(guard): judge every write and rm target instead of the first 20 *(held: blocked by 2AMLogic/loom#17177)*
- **#16896**: fix(guard): find the write idiom at the command word of its segment *(held: blocked by 2AMLogic/loom#17177)*
- **#16898**: fix(guard): stop taking a <(cmd) process substitution for a redirect *(held: blocked by 2AMLogic/loom#17177)*
- **#16902**: fix(guard): scan shell heredocs captured by assignments *(held: blocked by 2AMLogic/loom#17177)*
- **#16905**: fix(guard): keep a '#' inside a backtick substitution out of the comment strip *(held: blocked by 2AMLogic/loom#17177)*
- **#16914**: fix(guard): judge write targets after a process substitution *(held: blocked by 2AMLogic/loom#17177)*
- **#16927**: fix(guard): split a glued stdin/heredoc operator off the cp/mv destination *(held: blocked by 2AMLogic/loom#17177)*
- **#16932**: fix(guard): scan write idioms in unquoted and process substitutions *(held: blocked by 2AMLogic/loom#17177)*
- **#16934**: fix(guard): end an unquoted assignment value at a glued output redirect *(held: blocked by 2AMLogic/loom#17177)*
- **#16937**: fix(guard): stop masking a live '#'-led line after a line continuation *(held: blocked by 2AMLogic/loom#17177)*
- **#16944**: fix(guard): splice process substitution bodies into the write scan *(held: blocked by 2AMLogic/loom#17177)*
- **#16958**: fix(guard): read output redirects on a popd segment as writes in worktree confinement *(held: blocked by 2AMLogic/loom#17177)*
- **#16959**: fix(guard): skip a heredoc token's glued redirect in the cp/mv scan *(held: blocked by 2AMLogic/loom#17177)*
- **#16960**: fix(guard): scan a heredoc body eval re-parses from a quoted capture *(held: blocked by 2AMLogic/loom#17177)*
- **#16973**: fix(guard): judge the cp/mv destination before a trailing substitution *(held: blocked by 2AMLogic/loom#17177)*
- **#16976**: fix(guard): consume a glued tail operator's operand in the cp/mv scan *(held: blocked by 2AMLogic/loom#17177)*
- **#16983**: fix: preserve active Git hooks during resync *(held: champion merge-risk hold)*
- **#16997**: fix(guard): scan heredoc bodies a captured variable hands to eval *(held: blocked by 2AMLogic/loom#17177)*
- **#17017**: fix: fail closed when a cd, pushd or popd own redirection can fail *(held: champion merge-risk hold)*
- **#17020**: fix(guard): fail closed on a pushd/popd behind a prefix word *(held: blocked by 2AMLogic/loom#17177)*
- **#17025**: fix(guard): read an array assignment prefix as one word *(held: blocked by 2AMLogic/loom#17177)*
- **#17031**: fix(guard): end the cd/pushd argument at a glued redirection operator *(held: blocked by 2AMLogic/loom#17177)*
- **#17040**: fix(guard): read the pushd argument list in the write-confinement cwd tracker *(held: champion merge-risk hold)*
- **#17042**: fix(guard): judge writes after a shell-fed heredoc in the outer cwd *(held: champion merge-risk hold)*
- **#17053**: fix(guard): recognize scalar append assignments before commands *(held: blocked by 2AMLogic/loom#17177)*
- **#17070**: fix(guard): don't mask an unterminated unquoted heredoc's live body *(held: blocked by 2AMLogic/loom#17177)*
- **#17073**: fix(guard): join the post-delimiter consumer onto a heredoc opener whose pipe dangles *(held: blocked by 2AMLogic/loom#17177)*
- **#17095**: fix(guard): feed the heredoc span pass the unmasked command *(held: blocked by 2AMLogic/loom#17177)*
- **#17099**: feat(tokens): enable prompt-cache affinity for support roles *(held: champion merge-risk hold)*
- **#17104**: fix(guard): do not track a cd or pushd with a second operand *(held: blocked by 2AMLogic/loom#17177)*
- **#17115**: fix(guard): scan the heredoc span text in the ask tier *(held: champion merge-risk hold)*
- **#17122**: fix(guard): find a heredoc's interpreter through coproc and process substitution *(held: blocked by 2AMLogic/loom#17177)*
- **#17128**: fix(guard): keep live substitution spans on hash-led unquoted heredoc body lines *(held: blocked by 2AMLogic/loom#17177)*
- **#17131**: fix(guard): read no quotes in a trailing comment (catastrophic tier) *(held: blocked by 2AMLogic/loom#17177)*
- **#17136**: fix(guard): hand the segment parsers the spans of live command substitutions *(held: champion merge-risk hold)*
- **#17141**: fix: linked resync refuses a symlink off its recorded target *(held: champion merge-risk hold)*
- **#17142**: fix(guard): scan interpreter heredocs in case arms *(held: blocked by 2AMLogic/loom#17177)*
- **#17150**: fix(guard): follow the cd the shell runs in the primary-checkout guard *(held: blocked by 2AMLogic/loom#17177)*
- **#17165**: refactor: one shared .loom workspace-root walk in lib/repo-root.sh *(held: champion merge-risk hold)*
- **#17172**: feat(claude): default headless launches to 5m prompt-cache TTL and static system prompt *(held: champion merge-risk hold)*
- **#17184**: perf: skip release overlay base rebuilds once GHCR has the base *(held: champion critical-file hold)*
- **#17200**: fix: wire pinned hooks into the resync settings.json waiver proof *(held: champion merge-risk hold)*
- **#17210**: feat(sandbox): add loom-daemon sandbox exec Landlock launcher *(held: champion critical-file hold)*
- **#17235**: feat: park a held PR at N blocked heads via the Doctor-cycle cap *(held: champion merge-risk hold)*
- **#17240**: chore: remove the scheduled npm audit step from ci-daily *(held: champion critical-file hold)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon
- **#16859**: Ratification lane mints the same key several times on one head, and the EE verdict flips between mints *(held)*
- **#17252**: Correct the provisional REQUIRES_DAEMON floor for `merge-pr aged-holds`, and the VERSION+1 race that keeps consuming it

## Important

`loom:important`; taken before unlabelled work.

- **#10420**: loom-daemon on Linux: ~2.2 GB RSS baseline (Macs ~200 MB); ci_telemetry adds ~2.2 GB and its spans overflow the 2000-record export queue *(held)*
- **#12708**: Epic: loom-tools CLI for agents, shared Rust implementation with the daemon
- **#14396**: loom-tools Phase 3b: forge write and merge commands — epic #12708 *(held)*
- **#14398**: loom-tools Phase 3d: switch roles, skills and wrappers to loom-tools — epic #12708 *(held)*
- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher
- **#14462**: Expose issue lifecycle commands in loom-tools sessions *(held)*
- **#14463**: Run the sanctioned merge path in a tools-only session *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(held)*
- **#14465**: Serve hold diagnostics, curation labels and blocker notifications from loom-tools *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(held)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate
- **#16592**: Export current daemon process RSS in bytes for each host *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher
- **#14841**: Judge steps on Claude often run about 8 minutes and end with no outcome line; the ledger then classes them from a post-state probe that fails

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans — open PR #17226 (approved)
- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills — open PR #13997 (held)
- **#14560**: Work-finder completion gaps leave the Fleet queue stale — open PR #14612 (held)
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered) — open PR #17204 (approved)
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied — open PR #15446 (held)
- **#15652**: Retire unreferenced SweepRegistry::spawn_step / begin_step_spawn and wire check_role_command into spawn_step_unlocked_timed — open PR #15679 (unlabeled)
- **#15893**: Live check: ratification.* per-PR reads show as charged/304/failed in telemetry-query github-spend (deferred from #15877) — open PR #17232 (held)
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) — open PR #16954 (held)
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude — open PR #16311 (held)
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it — open PR #16400 (unlabeled)
- **#16420**: Linked install mode: script-location repo roots spelled from BASH_SOURCE (sibling of the SCRIPT_DIR set) — open PR #16770 (held)
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source — open PR #16477 (held)
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace — open PR #16516 (held)
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate — open PR #16543 (approved)
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA — open PR #16611 (held)
- **#16590**: Bind merge-queue authorization to the trusted status writer — open PR #16617 (approved)
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon — open PR #16767 (held)
- **#16597**: API-key selection: publish provider marks and honor peer observations before launch — open PR #17028 (held)
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals — open PR #16695 (held)
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure — open PR #16776 (held)
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases — open PR #16717 (held)
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs — open PR #16778 (held)
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost — open PR #16771 (held)
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity — open PR #16756 (held)
- **#16790**: Skip two local worker base rebuilds after the release image is published — open PR #17184 (held)
- **#16817**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1) — open PR #17209 (approved)
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement) — open PR #16841 (held)
- **#16827**: guard-destructive-generic.sh: command-word write idioms inside an UNQUOTED command substitution are not seen as writes (echo $(cp ... <main>/f)) — open PR #16932 (held)
- **#16829**: guard-destructive-generic.sh: a > or >> glued to the preceding word (cat src>MAIN/f) is not seen as a write (worktree confinement) — open PR #16853 (held)
- **#16832**: guard-destructive-generic.sh: an unterminated quote in an interpreter-fed heredoc body hides the write after the heredoc (worktree confinement) — open PR #16855 (held)
- **#16834**: guard-destructive-generic.sh: ANSI-C $'…' quoting leaves the write scan inside a quote (worktree confinement) — open PR #16857 (held)
- **#16835**: guard-destructive-generic.sh: a >| clobber redirect into the main checkout is not seen as a write (echo x >| MAIN/f allows) (worktree confinement) — open PR #16869 (held)
- **#16836**: guard-destructive-generic.sh: a {varname}> redirect into the main checkout is not seen as a write (cat x {o}> MAIN/f allows) (worktree confinement) — open PR #16843 (held)
- **#16837**: guard-destructive-generic.sh: cp/mv -t DIR puts the destination in an option argument the cp/mv scan never judges (cp -t MAIN/hooks src allows) (worktree confinement) — open PR #16852 (held)
- **#16838**: guard-destructive-generic.sh: a redirection operand that is one shell word but several whitespace tokens hides the cp/mv destination (cp src MAIN/f > /tmp/lo\ g.txt allows) (worktree confinement) — open PR #16881 (held)
- **#16842**: guard-destructive-generic.sh: a redirect operand whose backtick substitution contains ; or a newline is cut into segments, hiding the cp/mv destination after it (worktree confinement) — open PR #16874 (held)
- **#16844**: guard-destructive-generic.sh: match_assignword() and qsplit() do not know ANSI-C $'…' — assignment-prefixed and ;-joined writes bypass worktree confinement — open PR #16885 (held)
- **#16845**: guard-destructive-generic.sh: a backslash-escaped backtick inside single quotes in a backtick span desyncs mask_gt() from mask_ws() and hides a later '>' write (worktree confinement) — open PR #16864 (held)
- **#16846**: guard-destructive-generic.sh: the legacy combined redirect >&word into the main checkout is not seen as a write (cat src >& MAIN/f allows) (worktree confinement) — open PR #17059 (held)
- **#16847**: guard-destructive-generic.sh: a bare > or >> glued to the cp/mv destination still hides the destination (cp src MAIN/f> /dev/null allows) (worktree confinement) — open PR #16879 (held)
- **#16848**: guard-destructive-generic.sh: a cp/mv/sed -i/mkdir behind a non-literal command word (quoted, backslash-escaped, /bin/cp, command/env, or a reserved word such as then/do) is never scanned as a write (worktree confinement) — open PR #16896 (held)
- **#16850**: guard-destructive-generic.sh: a cd inside an interpreter-fed heredoc body moves the cwd the write scan resolves later relative targets against (worktree confinement) — open PR #17042 (held)
- **#16851**: guard-destructive-generic.sh: a heredoc nested inside an interpreter-fed heredoc body is not scanned as a heredoc, so an unterminated quote in the inner body hides the write after it (worktree confinement) — open PR #16893 (held)
- **#16854**: installed-file-guard.sh: loom_bash_write_targets() misses a cp/mv/install destination followed by 2>&1 or 2>/dev/null, and does not read a clustered -rt (loom:installed-file-write) — open PR #16880 (held)
- **#16861**: guard-destructive-generic.sh: an unquoted $( … ) whose body contains ; is cut into segments and displaces the cp/mv destination after it (cp src $(echo x; :) MAIN/dir/ allows) (worktree confinement) — open PR #16895 (held)
- **#16866**: match_assignword() takes \" inside a "…" value for its closer: X="a\"b" cat > MAIN/f and a prefixed git reset --hard are allowed — open PR #16933 (held)
- **#16876**: guard-destructive-generic.sh: a stdin / heredoc / herestring operator glued to the cp/mv destination hides the destination (cp /tmp/a MAIN/f< /dev/null allows) (worktree confinement) — open PR #16927 (held)
- **#16877**: guard-destructive-generic.sh: a process substitution whose body contains ; is cut into segments and displaces the write target after it (tee >(sed s/a/b/; cat) MAIN/x allows, cp src <(echo b; :) MAIN/d/ allows) (worktree confinement) — open PR #16914 (held)
- **#16878**: guard-destructive-generic.sh: the write-confinement loop judges only the first 20 write targets (head -20), so 20 harmless writes hide the 21st (cp into the main checkout allows) — open PR #16894 (held)
- **#16883**: guard-destructive-generic.sh: a single-token process substitution as the cp/mv source is excluded as a stdin redirect, dropping the copy under the two-operand gate (cp <(id) <main>/g allows) (worktree confinement) — open PR #16898 (held)
- **#16886**: guard-destructive-generic.sh: a lone ')' closing a subshell group after the operands is taken as the cp/mv destination (( cd <worktree> && cp src MAIN/f ) allows) (worktree confinement) — open PR #16920 (unlabeled)
- **#16887**: guard-destructive-generic.sh: match_assignword() does not end an unquoted assignment value at a redirection operator (X=a>MAIN/f cat allows) (worktree confinement) — open PR #16934 (held)
- **#16890**: guard-destructive-generic.sh: an assignment inside a script-fed heredoc body reaches the outer write scan's variable map (worktree confinement) — open PR #16929 (held)
- **#16891**: guard-destructive-generic.sh: an interpreter-fed heredoc behind an assignment prefix is masked as inert data, so a write inside it is never scanned (worktree confinement) — open PR #16902 (held)
- **#16892**: guard-destructive-generic.sh: a # after a backslash-escaped quote or space is stripped as an outer comment, hiding a live write (worktree confinement) — open PR #16925 (held)
- **#16901**: guard-destructive-generic.sh: a heredoc/herestring token with a glued output operator displaces the cp/mv destination (worktree confinement) — open PR #16959 (held)
- **#16909**: guard-destructive-generic.sh: a # line glued on by a backslash-newline continuation is masked as a whole-line comment for the catastrophic tier, so a live command on it is not blocked — open PR #16937 (held)
- **#16910**: guard-destructive-generic.sh: a quote inside a heredoc body flips mask_comment()'s quote state, so a # in a later quoted argument is stripped as a comment and hides the rest of the line (worktree confinement) — open PR #16991 (held)
- **#16911**: guard-destructive-generic.sh: match_assignword() ends an unquoted $(...) value at the space inside the substitution, hiding the write idiom after it (X=$(basename $F) tee MAIN/f allows) (worktree confinement) — open PR #16987 (held)
- **#16912**: guard-destructive-generic.sh: a cd behind a leading redirection is not tracked by the cwd trackers (> /dev/null cd MAIN && echo hi > f allows) (worktree confinement) — open PR #16992 (held)
- **#16913**: guard-destructive-generic.sh: command-word write idioms as the first command of a process substitution body are not seen as writes (echo <(cp ... <main>/f) allows) (worktree confinement) — open PR #16944 (held)
- **#16918**: guard-destructive-generic.sh: a trailing unquoted $( ... ) or backtick substitution that expands to nothing hides the cp/mv destination (cp /tmp/a MAIN/f $( true ) allows) (worktree confinement) — open PR #16973 (held)
- **#16922**: guard-destructive-generic.sh: a write inside a heredoc body that eval re-parses directly (eval "$(cat <<'EOF' ... EOF)") is never scanned (worktree confinement) — open PR #16960 (held)
- **#16923**: guard-destructive-generic.sh: assignments the outer shell does not keep (NAME=v cmd, subshell group, pipeline element, background job) resolve later $NAME write targets (worktree confinement) — open PR #17007 (held)
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) — open PR #17079 (held)
- **#16940**: guard-destructive-generic.sh: a cd with options is not tracked by the cwd trackers (cd -P MAIN && echo hi > f allows) (worktree confinement) — open PR #16966 (held)
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) — open PR #16977 (held)
- **#16942**: guard-destructive-generic.sh: pushd/popd behind a leading redirection is not tracked by the write-confinement cwd tracker (> /dev/null pushd MAIN && echo hi > f allows) (worktree confinement) — open PR #17015 (held)
- **#16943**: guard-destructive-generic.sh: a redirection on a popd segment is never judged as a write (popd > MAIN/f allows) (worktree confinement) — open PR #16958 (held)
- **#16951**: resync-waiver cannot prove settings.json for any release that changes the wired hook command: the landing daemon is always the one the resync updates — open PR #17005 (held)
- **#16952**: guard-destructive-generic.sh: a bare operator glued to an attached redirect token displaces the cp/mv destination (worktree confinement) — open PR #16976 (held)
- **#16955**: guard-destructive-generic.sh: popd -n is tracked as a directory change by the write-confinement cwd tracker (pushd MAIN >/dev/null; popd -n; echo hi > f allows) (worktree confinement) — open PR #16988 (held)
- **#16961**: guard-destructive-generic.sh: a write inside a heredoc body captured into a variable and then eval'd (R=$(cat <<'EOF' ... EOF); eval "$R") is masked out of the write-confinement scan — open PR #16997 (held)
- **#16962**: guard-destructive-generic.sh: a pushd / popd that is not the literal bare word is not tracked by the write-confinement cwd tracker ("pushd" MAIN && echo hi > f allows) (worktree confinement) — open PR #16995 (held)
- **#16964**: guard-destructive-generic.sh: a pushd / popd word on a quoted continuation line runs the write-confinement cwd tracker (worktree confinement) — open PR #17003 (held)
- **#16972**: resync migration moves hooks still referenced by core.hooksPath=.loom/hooks — open PR #16983 (held)
- **#16978**: guard-destructive-generic.sh: a popd behind sudo is tracked as the builtin by the write-confinement cwd tracker (pushd MAIN >/dev/null; sudo popd; echo hi > f allows) (worktree confinement) — open PR #17004 (held)
- **#16979**: guard-destructive-generic.sh: a cd / pushd / popd whose own redirection fails does not run, and the write-confinement cwd tracker applies it anyway (pushd MAIN >/dev/null; popd > /nonexistent/x; echo hi > f allows) (worktree confinement) — open PR #17017 (held)
- **#16982**: guard-destructive-generic.sh: on a non-interpreter heredoc the write scan's body boundary is wrong three ways (opener line ending inside a quote, tab-indented delimiter under a plain opener, a second heredoc on the line), so a quote in the body hides the write after it (worktree confinement) — open PR #17127 (held)
- **#16986**: guard-destructive-generic.sh: an array assignment prefix is cut at its first space, hiding the write idiom and the force op after it (X=(a b) tee MAIN/f allows) (worktree confinement) — open PR #17025 (held)
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) — open PR #17020 (held)
- **#16990**: guard-destructive-generic.sh: a cd with no directory word (bare cd to $HOME, cd - to $OLDPWD) leaves the cwd trackers on the worktree (cd && echo hi > x allows when the main checkout is under HOME) (worktree confinement) — open PR #17019 (held)
- **#16998**: guard-destructive-generic.sh: a cd behind sudo is tracked as the builtin by the write-confinement cwd tracker (cd MAIN; sudo cd /tmp; echo hi > f allows) (worktree confinement) — open PR #17009 (approved)
- **#17008**: guard-destructive-generic.sh: a cd behind sudo is tracked as the builtin by the stash-scope cwd tracker (cd MAIN; sudo cd <worktree>; git stash drop allows) (stash scope) — open PR #17050 (held)
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) — open PR #17066 (held)
- **#17012**: guard-destructive-generic.sh: a bare popd after an unknown-cwd command word restores the tracked directory stack, so the unknown cwd is lost (pushd MAIN; p${X}ushd /tmp; popd; echo hi > f allows) (worktree confinement) — open PR #17030 (held)
- **#17013**: guard-destructive-generic.sh: the directory argument of a pushd is read from the raw token after the word (pushd -- MAIN, pushd 2>&1 MAIN, pushd +1 allow) (worktree confinement) — open PR #17040 (held)
- **#17018**: guard-destructive-generic.sh: a redirection glued to the cd argument is threaded into the cwd as part of the path (cd MAIN>/dev/null; echo hi > f allows) (worktree confinement) — open PR #17031 (held)
- **#17021**: guard-destructive-generic.sh: a scalar append-assignment prefix (X+=a cmd) is not an assignment word to the assignment scans, hiding the write idiom and the force op after it (X+=a tee MAIN/f allows) (worktree confinement) — open PR #17053 (held)
- **#17023**: guard-destructive-generic.sh: the rm-scope scan and the command-word ask patterns do not step over an assignment prefix (X=a rm -rf /opt/vendor allows, X=a systemctl stop allows) (rm scope) — open PR #17063 (approved)
- **#17027**: guard-destructive-generic.sh: a case pattern's ')' inside a tracked subshell closes the subshell early, restoring the pre-group cwd ((cd MAIN; case $y in a) ;; esac; echo hi > f allows) (worktree confinement) — open PR #17078 (held)
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge — open PR #17051 (held)
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) — open PR #17049 (held)
- **#17056**: guard-destructive-generic.sh: pcm_seg() does not track a cd with options (cd -P PRIMARY && git commit allows) — primary-checkout mutation guard — open PR #17097 (approved)
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) — open PR #17075 (held)
- **#17060**: guard-destructive-generic.sh: a # that begins a word right after ; | or & is not read as a comment start, so an apostrophe in that comment hides the next write (worktree confinement) — open PR #17112 (in review)
- **#17061**: guard-destructive-generic.sh: a heredoc body is masked as inert when the shell that reads it is a pipeline element written after the delimiter line (cat <<'EOF' | ... EOF, then bash) (worktree confinement) — open PR #17073 (held)
- **#17062**: guard-destructive-generic.sh: an unterminated heredoc followed by a quoted one has its live body masked as the quoted heredoc's inert body (cat <<U <<'V') (worktree confinement) — open PR #17070 (held)
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) — open PR #17082 (held)
- **#17067**: guard-destructive-generic.sh: an interpreter-fed heredoc whose opener is glued to grouping punctuation (subshell, brace group, closing paren) is masked as inert data, so a write inside it is never scanned (worktree confinement) — open PR #17091 (held)
- **#17068**: guard-destructive-generic.sh: a quoted heredoc body is scanned as live code when its opener line starts with a bare assignment followed by an operator (a trailing-space empty token makes the opener unresolvable) — open PR #17096 (held)
- **#17071**: guard-destructive-generic.sh: an unterminated unquoted heredoc whose body opens a quoted heredoc on a LATER line has that live body masked as the inner heredoc's inert body (cat <<U, then cat <<'V' on the next line) (worktree confinement) — open PR #17095 (held)
- **#17076**: guard-destructive-generic.sh: an apostrophe in a trailing comment flips mask_catastrophic_comment_lines()'s quote state, so a later '#'-led line is masked although live (catastrophic tier) — open PR #17131 (held)
- **#17080**: guard-destructive-generic.sh: a cd / pushd with a second operand fails in bash (too many arguments) and the cwd trackers apply it anyway (cd /tmp/x y; echo hi > f allows) (worktree confinement) — open PR #17104 (held)
- **#17085**: Claude prompt caching: 100% cache_write_1h ($15.6k/wk list-equiv) with 0.0% cross-session full hits (4 of 47,942 runs) — open PR #17099 (held)
- **#17088**: guard-destructive-generic.sh: only the first heredoc opener on a line is examined, so a second one on the same line owns no body and its live body escapes the write-confinement scan (worktree confinement) — open PR #17137 (approved)
- **#17089**: guard-destructive-generic.sh: the ask tier reads the heredoc-masked scan buffer, so a live command substitution behind a quoted heredoc opened on a later line of an unterminated unquoted one runs with no prompt — open PR #17115 (held)
- **#17090**: guard-destructive-generic.sh: an interpreter-fed heredoc whose opener sits behind a reserved word, a negation, or a function-definition header is masked as inert data, so a write inside it is never scanned (worktree confinement) — open PR #17114 (held)
- **#17094**: guard-destructive-generic.sh: pcm_seg() does not follow cd forms the shell runs — disguised spelling (c''d PRIMARY), variable directory (cd "$PRIMARY"), cd $OPTS PRIMARY, cd - — all allow a primary-checkout mutation — open PR #17150 (held)
- **#17098**: guard-destructive-generic.sh: an interpreter-fed heredoc opened by `coproc` or consumed by a process substitution (`> >(bash)`) is masked as inert data, so a write inside it is never scanned (worktree confinement) — open PR #17122 (held)
- **#17103**: guard-destructive-generic.sh: a cd into a directory that does not exist fails in bash and the write-confinement cwd tracker applies it anyway (cd /nonexistent; echo pwned > README.md allows) (worktree confinement) — open PR #17116 (in review)
- **#17106**: guard-destructive-generic.sh: the segment-parsed sites (lifecycle, systemctl, printenv, ssh-cat) never see a command that is the first command of a top-level command substitution, so a lifecycle command inside one is not denied (ask and deny tiers) — open PR #17136 (held)
- **#17107**: guard-destructive-generic.sh: mask_comment strips a hash-led line inside an UNQUOTED heredoc body as a shell comment, so a live command substitution on that line is never scanned (ask and deny tiers) — open PR #17128 (held)
- **#17113**: guard-destructive-generic.sh: an interpreter-fed heredoc opened in a case branch is masked as inert data, so a write inside it is never scanned (worktree confinement) — open PR #17142 (held)
- **#17125**: Linked resync reads compact or escaped install metadata incorrectly — open PR #17192 (approved)
- **#17126**: Linked resync accepts a directory symlink to the wrong target in the same channel — open PR #17141 (held)
- **#17130**: guard-destructive-generic.sh: a lifecycle command behind sudo with flags (sudo -n halt), a bare assignment (X=1 halt) or a prefix word (command halt) is not denied, and the same words hide the systemctl / ssh-cat / printenv asks (lifecycle) — open PR #17207 (held)
- **#17135**: guard-destructive-generic.sh: systemctl_ask_reason reads the comment-stripped buffer, not the heredoc-masked one, so inert prose that starts with systemctl restart|stop|disable asks (the #5216 false positive, left on this one site) (systemctl ask) — open PR #17146 (held)
- **#17139**: guard-destructive-generic.sh: qsplit() cuts at the & of a dup redirection (2>&1), so a second cd / pushd operand after it is invisible to the cwd trackers (cd T 2>&1 extra; echo hi > f allows) (worktree confinement) — open PR #17158 (held)
- **#17149**: guard-destructive-generic.sh: the primary-checkout mutation guard still allows a commit into the primary checkout through git -C "$DIR", a cd behind a redirection, pushd, and a launcher operand it cannot place (found while building #17094) — open PR #17163 (approved)
- **#17153**: Remove 11 private find_repo_root() copies in the shipped scripts: one shared walk in lib/repo-root.sh — open PR #17165 (held)
- **#17161**: guard-destructive-generic.sh: the git / gh command word and the git subcommand are compared by their bytes in the primary-checkout mutation guard (g''it commit -m z, "git" commit -m z, git "commit" -m z allow in a primary checkout) — open PR #17190 (approved)
- **#17166**: seat-reclaim: an older in-container verb that rejects the --clone-* flags skips every seat forever; fall back to the base flags — open PR #17201 (unlabeled)
- **#17185**: feat(sandbox): loom-daemon sandbox exec Landlock launcher (#17182 phase 1) — open PR #17210 (held)
- **#17223**: ci-daily: remove the scheduled npm audit step (advisory scanning is Dependabot) — open PR #17240 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#13521**: Builder: ~11% of fleet sweeps still end without an outcome line after #13447 (worker-3 29%, worker-4 0%)
- **#16833**: guard-destructive-generic.sh: a ')' that is not the substitution's closing paren hides a real write on a later heredoc-body line (worktree confinement)
- **#16917**: Installer contract: C3, C5, C9 and C10 gaps observed at a819d3f (v0.20.96)
- **#17140**: guard-destructive-generic.sh: a backslash-escaped separator displaces the cp/mv/mkdir/tee destination after it (cp /tmp/a \; MAIN/oos/ allows a real write) (worktree confinement)
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook
- **#17167**: Ratification PRs thrash between three reviewers: each head brings new blocking findings, 13 heads on gf180-current-adc#10
- **#17168**: guard-destructive-generic.sh: a leading redirection before the command word hides the write idiom and the force op in that segment (2>/dev/null tee MAIN/f allows) (worktree confinement)
- **#17170**: guard-destructive-generic.sh: the write scan reads an arithmetic shift '<< word' as a heredoc opener, so a later line equal to the operand hides the write after it (worktree confinement)
- **#17199**: Remove the captain ci_telemetry poller (superseded by github-events)
- **#17206**: guard-destructive-generic.sh: an interior $( … ) / backtick directory component with no separator in its body is not judged as unresolvable (cp src src/$(echo ../../../../defaults/hooks)/p.sh allows a real write) (worktree confinement)
- **#17225**: guard-destructive-generic.sh: interpreter_opener_kind()'s segment split is quote-blind, so a shell metacharacter inside a quoted redirect operand hides the interpreter and the heredoc body is masked (worktree confinement)
- **#17231**: Strict required-checks repos: BEHIND is unmergeable and no merge-path role updates the branch (judge.md's 'review as-is' premise fails)
- **#17236**: Guard corpus follow-ups: close validator gaps, promote fixed rows, re-harvest new suites
- **#17252**: Correct the provisional REQUIRES_DAEMON floor for `merge-pr aged-holds`, and the VERSION+1 race that keeps consuming it
- **#17261**: guard-destructive-generic.sh: sed in-place is recognised only as -i or a token starting with -i, so sed --in-place and sed -si on a main-checkout file allow (worktree confinement)
- **#17266**: hermit: add backlog-pruning mode when open issue count exceeds threshold

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#14612**: fix: launch eager reclaim detached so it cannot hold back a work-finder tick *(held)*
- **#16988**: fix(guard): only a bare popd changes the cwd in worktree confinement *(held)*
- **#17004**: fix(guard): a popd behind sudo is no popd in the worktree write scan *(held)*
- **#17007**: fix(guard): scope write-scan assignments to the shell that keeps them *(held)*
- **#17059**: fix(guard): treat >&word as a write, ending the operand where bash ends the word *(held)*
- **#17078**: fix(guard): keep tracked subshells open across case pattern closers *(held)*
- **#17082**: fix(guard): do not track a cd behind an escaped separator *(held)*
- **#17112**: fix(guard): read a # right after ; | or & as a comment start
- **#17116**: fix: follow a cd in write confinement only when bash can enter it
- **#17146**: fix(guard): read the systemctl ask from the heredoc-masked ask scan *(held)*
- **#17148**: fix(guard): judge write operands behind an escaped separator *(held)*
- **#17249**: fix(guard): close heredoc-body substitution spans past case patterns and nested heredocs
- **#17262**: fix(guard): skip a leading redirection before the command word
- **#17268**: fix: raise REQUIRES_DAEMON to 0.20.107 (v0.20.106 lacks merge-pr aged-holds)

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides).

- **#13997**: docs(judge): split judge.md into always-read core + on-demand judge-* sub-skills — closes #13957 *(held: champion merge-risk hold: operator release says merge after #16543)*
- **#16477**: ci: gate on drift between the vendored guard and its pinned Repo Skills source — closes #16457 *(held: blocked by 2AMLogic/loom#17177)*
- **#16543**: fix: follow OWNER/REPO#N issue links in the verdict stale-read gate — closes #16539
- **#16617**: fix(merge-queue): bind merge authorization to the daemon's writer App — closes #16590
- **#16717**: Champion: protected-merge safeguards; operator only for a grant widening — closes #16712 *(held: champion merge-risk hold: human evidence gate)*
- **#16770**: fix(scripts): resolve BASH_SOURCE-spelled repo roots through _find_repo_root — closes #16420 *(held: champion merge-risk hold)*
- **#16841**: fix: add a live-span rescan so heredoc prose cannot hide writes — closes #16825 *(held: blocked by 2AMLogic/loom#17177)*
- **#16843**: fix: recognise {varname}> redirects in the write-target scan — closes #16836 *(held: blocked by 2AMLogic/loom#17177)*
- **#16852**: fix(guard): judge cp/mv -t DIR as the write destination — closes #16837 *(held: blocked by 2AMLogic/loom#17177)*
- **#16855**: fix(guard): rescan writes after a heredoc whose body leaks lexer state — closes #16832 *(held: blocked by 2AMLogic/loom#17177)*
- **#16874**: fix(guard): judge cp/mv destinations after a backtick substitution — closes #16842 *(held: blocked by 2AMLogic/loom#17177)*
- **#16879**: fix(guard): split a glued output redirect off the cp/mv destination — closes #16847 *(held: blocked by 2AMLogic/loom#17177)*
- **#16880**: fix(guard): drop a glued fd number in the installed-file tokenizer *(held: champion merge-risk hold)*
- **#16881**: fix(guard): consume one shell word after a redirect operator — closes #16838 *(held: blocked by 2AMLogic/loom#17177)*
- **#16885**: fix(guard): read ANSI-C $'...' in qsplit() and match_assignword() *(held: champion merge-risk hold)*
- **#16893**: fix(guard): probe and rescan a heredoc nested in an interpreter-fed body — closes #16851 *(held: blocked by 2AMLogic/loom#17177)*
- **#16894**: fix(guard): judge every write and rm target instead of the first 20 — closes #16878 *(held: blocked by 2AMLogic/loom#17177)*
- **#16896**: fix(guard): find the write idiom at the command word of its segment — closes #16848 *(held: blocked by 2AMLogic/loom#17177)*
- **#16898**: fix(guard): stop taking a <(cmd) process substitution for a redirect — closes #16883 *(held: blocked by 2AMLogic/loom#17177)*
- **#16902**: fix(guard): scan shell heredocs captured by assignments — closes #16891 *(held: blocked by 2AMLogic/loom#17177)*
- **#16905**: fix(guard): keep a '#' inside a backtick substitution out of the comment strip *(held: blocked by 2AMLogic/loom#17177)*
- **#16914**: fix(guard): judge write targets after a process substitution — closes #16877 *(held: blocked by 2AMLogic/loom#17177)*
- **#16927**: fix(guard): split a glued stdin/heredoc operator off the cp/mv destination — closes #16876 *(held: blocked by 2AMLogic/loom#17177)*
- **#16932**: fix(guard): scan write idioms in unquoted and process substitutions — closes #16827 *(held: blocked by 2AMLogic/loom#17177)*
- **#16934**: fix(guard): end an unquoted assignment value at a glued output redirect — closes #16887 *(held: blocked by 2AMLogic/loom#17177)*
- **#16937**: fix(guard): stop masking a live '#'-led line after a line continuation — closes #16909 *(held: blocked by 2AMLogic/loom#17177)*
- **#16944**: fix(guard): splice process substitution bodies into the write scan — closes #16913 *(held: blocked by 2AMLogic/loom#17177)*
- **#16958**: fix(guard): read output redirects on a popd segment as writes in worktree confinement — closes #16943 *(held: blocked by 2AMLogic/loom#17177)*
- **#16959**: fix(guard): skip a heredoc token's glued redirect in the cp/mv scan — closes #16901 *(held: blocked by 2AMLogic/loom#17177)*
- **#16960**: fix(guard): scan a heredoc body eval re-parses from a quoted capture — closes #16922 *(held: blocked by 2AMLogic/loom#17177)*
- **#16973**: fix(guard): judge the cp/mv destination before a trailing substitution — closes #16918 *(held: blocked by 2AMLogic/loom#17177)*
- **#16976**: fix(guard): consume a glued tail operator's operand in the cp/mv scan — closes #16952 *(held: blocked by 2AMLogic/loom#17177)*
- **#16983**: fix: preserve active Git hooks during resync — closes #16972 *(held: champion merge-risk hold)*
- **#16997**: fix(guard): scan heredoc bodies a captured variable hands to eval — closes #16961 *(held: blocked by 2AMLogic/loom#17177)*
- **#17009**: fix(guard): a cd behind sudo is not the builtin in the worktree write scan — closes #16998
- **#17017**: fix: fail closed when a cd, pushd or popd own redirection can fail — closes #16979 *(held: champion merge-risk hold)*
- **#17020**: fix(guard): fail closed on a pushd/popd behind a prefix word — closes #16989 *(held: blocked by 2AMLogic/loom#17177)*
- **#17025**: fix(guard): read an array assignment prefix as one word — closes #16986 *(held: blocked by 2AMLogic/loom#17177)*
- **#17031**: fix(guard): end the cd/pushd argument at a glued redirection operator — closes #17018 *(held: blocked by 2AMLogic/loom#17177)*
- **#17040**: fix(guard): read the pushd argument list in the write-confinement cwd tracker — closes #17013 *(held: champion merge-risk hold)*
- **#17042**: fix(guard): judge writes after a shell-fed heredoc in the outer cwd — closes #16850 *(held: champion merge-risk hold)*
- **#17053**: fix(guard): recognize scalar append assignments before commands — closes #17021 *(held: blocked by 2AMLogic/loom#17177)*
- **#17063**: fix(guard): read the command word past an assignment prefix — closes #17023
- **#17070**: fix(guard): don't mask an unterminated unquoted heredoc's live body — closes #17062 *(held: blocked by 2AMLogic/loom#17177)*
- **#17073**: fix(guard): join the post-delimiter consumer onto a heredoc opener whose pipe dangles — closes #17061 *(held: blocked by 2AMLogic/loom#17177)*
- **#17095**: fix(guard): feed the heredoc span pass the unmasked command — closes #17071 *(held: blocked by 2AMLogic/loom#17177)*
- **#17097**: fix(guard): track cd with options in the primary-checkout guard
- **#17099**: feat(tokens): enable prompt-cache affinity for support roles — closes #17085 *(held: champion merge-risk hold)*
- **#17104**: fix(guard): do not track a cd or pushd with a second operand — closes #17080 *(held: blocked by 2AMLogic/loom#17177)*
- **#17115**: fix(guard): scan the heredoc span text in the ask tier — closes #17089 *(held: champion merge-risk hold)*
- **#17122**: fix(guard): find a heredoc's interpreter through coproc and process substitution — closes #17098 *(held: blocked by 2AMLogic/loom#17177)*
- **#17128**: fix(guard): keep live substitution spans on hash-led unquoted heredoc body lines — closes #17107 *(held: blocked by 2AMLogic/loom#17177)*
- **#17131**: fix(guard): read no quotes in a trailing comment (catastrophic tier) — closes #17076 *(held: blocked by 2AMLogic/loom#17177)*
- **#17136**: fix(guard): hand the segment parsers the spans of live command substitutions — closes #17106 *(held: champion merge-risk hold)*
- **#17137**: fix(guard): place every heredoc opener a line opens, in order — closes #17088
- **#17141**: fix: linked resync refuses a symlink off its recorded target — closes #17126 *(held: champion merge-risk hold)*
- **#17142**: fix(guard): scan interpreter heredocs in case arms — closes #17113 *(held: blocked by 2AMLogic/loom#17177)*
- **#17150**: fix(guard): follow the cd the shell runs in the primary-checkout guard — closes #17094 *(held: blocked by 2AMLogic/loom#17177)*
- **#17163**: fix(guard): follow -C, pushd and redirects in primary-checkout guard
- **#17165**: refactor: one shared .loom workspace-root walk in lib/repo-root.sh — closes #17153 *(held: champion merge-risk hold)*
- **#17172**: feat(claude): default headless launches to 5m prompt-cache TTL and static system prompt *(held: champion merge-risk hold)*
- **#17184**: perf: skip release overlay base rebuilds once GHCR has the base — closes #16790 *(held: champion critical-file hold)*
- **#17190**: fix: deny quoted git/gh spellings in primary-checkout guard — closes #17161
- **#17192**: fix: read linked-mode markers structurally in resync-installed.sh — closes #17125
- **#17200**: fix: wire pinned hooks into the resync settings.json waiver proof — closes #17157 *(held: champion merge-risk hold)*
- **#17204**: test: unpin the bare-host Docker fixture and cover both contained-draw refusals
- **#17209**: test: port linked-install suite fixtures to the macOS userland
- **#17210**: feat(sandbox): add loom-daemon sandbox exec Landlock launcher — closes #17185 *(held: champion critical-file hold)*
- **#17226**: test(telemetry): pin pick.decision chunking to the measured fleet tick
- **#17235**: feat: park a held PR at N blocked heads via the Doctor-cycle cap — closes #17167 *(held: champion merge-risk hold)*
- **#17239**: fix(install): warn when a reinstall discards a pinned edit — closes #16917
- **#17240**: chore: remove the scheduled npm audit step from ci-daily — closes #17223 *(held: champion critical-file hold)*
- **#17247**: build(deps): bump the github-actions group across 1 directory with 3 updates
- **#17253**: fix(guard-corpus): close validator gaps, promote fixed rows, reharvest — closes #17236
- **#17263**: fix(guard): split heredoc opener segments quote-aware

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
- **#12320**: Cleanup once every worker reads the worklist: delete the per-call `forge_mirror` discovery path, `maxStalenessSecs` and `per_call`; docs and ADR-0024; direct backend preserved *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#13521**: Builder: ~11% of fleet sweeps still end without an outcome line after #13447 (worker-3 29%, worker-4 0%) *(curated)*
- **#13538**: observability: OTLP queue overflow: bulk per-tick records (eta.*, pick.decision, invoke github) evict role outcome/usage spans *(curated)*
- **#13720**: worktree.issue_state_rest reads spike every 4 h (synchronized cache expiry?) *(curated)* *(held)*
- **#13957**: Shrink always-read core of judge.md (173 KB) into on-demand sub-skills *(curated)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14461**: Serve the remaining forge actions through the shared loom-tools dispatcher *(curated)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14560**: Work-finder completion gaps leave the Fleet queue stale *(curated)*
- **#14765**: Live verification: session_reconcile creates an App-only private-clone seat after #14744 *(curated)* *(held)*
- **#14841**: Judge steps on Claude often run about 8 minutes and end with no outcome line; the ledger then classes them from a post-state probe that fails *(curated)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#14947**: Live baseline: record one real off-tick seat-reclaim walk (per-seat elapsed and outcome) *(curated)* *(held)*
- **#15070**: Gitea qualification: record the numbered Judge/Doctor gate outcomes (#14939 AC4) *(curated)* *(held)*
- **#15254**: Live-verify the fleet curation broker route on a real curation/notification event *(curated)* *(held)*
- **#15356**: [ci-daily] Session and Private-Workspace Docker Fixtures (unfiltered) *(curated)*
- **#15417**: guard: quoted $(...)-tailed /tmp redirect target is resolved as a cwd-relative token and denied *(curated)*
- **#15486**: Live-verify the private seat image roll on a fleet host (#14112) *(curated)* *(held)*
- **#15893**: Live check: ratification.* per-PR reads show as charged/304/failed in telemetry-query github-spend (deferred from #15877) *(curated)*
- **#15911**: Telemetry: a role tick's span journal and its role_tick.outcome record fail independently (runs with no usage or outcome record; outcome records with no run span) *(curated)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16182**: agy: measure --sandbox availability on the worker host class for the 1.5.18 pin *(curated)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16272**: Run OpenCode, generic and host Codex role runs in a per-step loom-agents.slice scope like Claude *(curated)*
- **#16276**: OpenCode Builder processes grew to 17 and 26 GiB within minutes on loom-crew-1 (2026-12-01): find the cause; shared opencode.db is 10 to 21 GB *(curated)* *(held)*
- **#16295**: Live-verify the memory-ceiling failure class on a real OOM-killed step (#16273 follow-up) *(curated)* *(held)*
- **#16368**: Resync waiver holds on .loom/AGENTS.md: the strict proof has no upstream counterpart for it *(curated)*
- **#16410**: Confirm #16307's fix on the fleet: Champion loom.runtime.usage rows with runtime=opencode + glm-* should be 0 over 7 days *(curated)* *(held)*
- **#16420**: Linked install mode: script-location repo roots spelled from BASH_SOURCE (sibling of the SCRIPT_DIR set) *(curated)*
- **#16457**: Add a drift check between the vendored guard-destructive copy and its pinned source *(curated)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)*
- **#16539**: Resolve cross-repository linked issues in the verdict stale-read gate *(curated)*
- **#16556**: Prevent resync from opening another PR for a previously closed head SHA *(curated)*
- **#16590**: Bind merge-queue authorization to the trusted status writer *(curated)*
- **#16591**: Attribute and fix sustained anonymous memory growth in the Linux daemon *(curated)*
- **#16592**: Export current daemon process RSS in bytes for each host *(curated)* *(held)*
- **#16597**: API-key selection: publish provider marks and honor peer observations before launch *(curated)*
- **#16600**: Increase the local Z.ai key cooldown after consecutive transient refusals *(curated)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16710**: Watch required main CI for protected merges and automatically revert a confirmed failure *(curated)*
- **#16712**: Champion: apply protected merge safeguards and reserve human approval for permission increases *(curated)*
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create *(curated)* *(held)*
- **#16722**: Back off fleet PR steps when the last no-progress run saw the same inputs *(curated)*
- **#16734**: Builder failure spans: record exit code, model, failure category, artifact state and cost *(curated)*
- **#16738**: observability queue: every ack rewrites the whole journal file — heavy disk churn while the queue sits at capacity *(curated)*
- **#16755**: daemon reads 16-29 GB per 2-3 min in bursts, mostly codex rollout files reopened tens of thousands of times *(curated)*
- **#16790**: Skip two local worker base rebuilds after the release image is published *(curated)*
- **#16817**: [ci-daily] Flake Detection (shell suites, macos-latest, parallelism 1) *(curated)*
- **#16825**: guard-destructive-generic.sh: an apostrophe in a live unquoted heredoc-body line hides every later write in the command (worktree confinement) *(curated)*
- **#16827**: guard-destructive-generic.sh: command-word write idioms inside an UNQUOTED command substitution are not seen as writes (echo $(cp ... <main>/f)) *(curated)*
- **#16829**: guard-destructive-generic.sh: a > or >> glued to the preceding word (cat src>MAIN/f) is not seen as a write (worktree confinement) *(curated)*
- **#16832**: guard-destructive-generic.sh: an unterminated quote in an interpreter-fed heredoc body hides the write after the heredoc (worktree confinement) *(curated)*
- **#16833**: guard-destructive-generic.sh: a ')' that is not the substitution's closing paren hides a real write on a later heredoc-body line (worktree confinement) *(curated)*
- **#16834**: guard-destructive-generic.sh: ANSI-C $'…' quoting leaves the write scan inside a quote (worktree confinement) *(curated)*
- **#16835**: guard-destructive-generic.sh: a >| clobber redirect into the main checkout is not seen as a write (echo x >| MAIN/f allows) (worktree confinement) *(curated)*
- **#16836**: guard-destructive-generic.sh: a {varname}> redirect into the main checkout is not seen as a write (cat x {o}> MAIN/f allows) (worktree confinement) *(curated)*
- **#16837**: guard-destructive-generic.sh: cp/mv -t DIR puts the destination in an option argument the cp/mv scan never judges (cp -t MAIN/hooks src allows) (worktree confinement) *(curated)*
- **#16838**: guard-destructive-generic.sh: a redirection operand that is one shell word but several whitespace tokens hides the cp/mv destination (cp src MAIN/f > /tmp/lo\ g.txt allows) (worktree confinement) *(curated)*
- **#16842**: guard-destructive-generic.sh: a redirect operand whose backtick substitution contains ; or a newline is cut into segments, hiding the cp/mv destination after it (worktree confinement) *(curated)*
- **#16844**: guard-destructive-generic.sh: match_assignword() and qsplit() do not know ANSI-C $'…' — assignment-prefixed and ;-joined writes bypass worktree confinement *(curated)*
- **#16845**: guard-destructive-generic.sh: a backslash-escaped backtick inside single quotes in a backtick span desyncs mask_gt() from mask_ws() and hides a later '>' write (worktree confinement) *(curated)*
- **#16846**: guard-destructive-generic.sh: the legacy combined redirect >&word into the main checkout is not seen as a write (cat src >& MAIN/f allows) (worktree confinement) *(curated)*
- **#16847**: guard-destructive-generic.sh: a bare > or >> glued to the cp/mv destination still hides the destination (cp src MAIN/f> /dev/null allows) (worktree confinement) *(curated)*
- **#16848**: guard-destructive-generic.sh: a cp/mv/sed -i/mkdir behind a non-literal command word (quoted, backslash-escaped, /bin/cp, command/env, or a reserved word such as then/do) is never scanned as a write (worktree confinement) *(curated)*
- **#16850**: guard-destructive-generic.sh: a cd inside an interpreter-fed heredoc body moves the cwd the write scan resolves later relative targets against (worktree confinement) *(curated)*
- **#16851**: guard-destructive-generic.sh: a heredoc nested inside an interpreter-fed heredoc body is not scanned as a heredoc, so an unterminated quote in the inner body hides the write after it (worktree confinement) *(curated)*
- **#16854**: installed-file-guard.sh: loom_bash_write_targets() misses a cp/mv/install destination followed by 2>&1 or 2>/dev/null, and does not read a clustered -rt (loom:installed-file-write) *(curated)*
- **#16859**: Ratification lane mints the same key several times on one head, and the EE verdict flips between mints *(curated)* *(held)*
- **#16861**: guard-destructive-generic.sh: an unquoted $( … ) whose body contains ; is cut into segments and displaces the cp/mv destination after it (cp src $(echo x; :) MAIN/dir/ allows) (worktree confinement) *(curated)*
- **#16866**: match_assignword() takes \" inside a "…" value for its closer: X="a\"b" cat > MAIN/f and a prefixed git reset --hard are allowed *(curated)*
- **#16876**: guard-destructive-generic.sh: a stdin / heredoc / herestring operator glued to the cp/mv destination hides the destination (cp /tmp/a MAIN/f< /dev/null allows) (worktree confinement) *(curated)*
- **#16877**: guard-destructive-generic.sh: a process substitution whose body contains ; is cut into segments and displaces the write target after it (tee >(sed s/a/b/; cat) MAIN/x allows, cp src <(echo b; :) MAIN/d/ allows) (worktree confinement) *(curated)*
- **#16878**: guard-destructive-generic.sh: the write-confinement loop judges only the first 20 write targets (head -20), so 20 harmless writes hide the 21st (cp into the main checkout allows) *(curated)*
- **#16883**: guard-destructive-generic.sh: a single-token process substitution as the cp/mv source is excluded as a stdin redirect, dropping the copy under the two-operand gate (cp <(id) <main>/g allows) (worktree confinement) *(curated)*
- **#16886**: guard-destructive-generic.sh: a lone ')' closing a subshell group after the operands is taken as the cp/mv destination (( cd <worktree> && cp src MAIN/f ) allows) (worktree confinement) *(curated)*
- **#16887**: guard-destructive-generic.sh: match_assignword() does not end an unquoted assignment value at a redirection operator (X=a>MAIN/f cat allows) (worktree confinement) *(curated)*
- **#16890**: guard-destructive-generic.sh: an assignment inside a script-fed heredoc body reaches the outer write scan's variable map (worktree confinement) *(curated)*
- **#16891**: guard-destructive-generic.sh: an interpreter-fed heredoc behind an assignment prefix is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)*
- **#16892**: guard-destructive-generic.sh: a # after a backslash-escaped quote or space is stripped as an outer comment, hiding a live write (worktree confinement) *(curated)*
- **#16901**: guard-destructive-generic.sh: a heredoc/herestring token with a glued output operator displaces the cp/mv destination (worktree confinement) *(curated)*
- **#16909**: guard-destructive-generic.sh: a # line glued on by a backslash-newline continuation is masked as a whole-line comment for the catastrophic tier, so a live command on it is not blocked *(curated)*
- **#16910**: guard-destructive-generic.sh: a quote inside a heredoc body flips mask_comment()'s quote state, so a # in a later quoted argument is stripped as a comment and hides the rest of the line (worktree confinement) *(curated)*
- **#16911**: guard-destructive-generic.sh: match_assignword() ends an unquoted $(...) value at the space inside the substitution, hiding the write idiom after it (X=$(basename $F) tee MAIN/f allows) (worktree confinement) *(curated)*
- **#16912**: guard-destructive-generic.sh: a cd behind a leading redirection is not tracked by the cwd trackers (> /dev/null cd MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16913**: guard-destructive-generic.sh: command-word write idioms as the first command of a process substitution body are not seen as writes (echo <(cp ... <main>/f) allows) (worktree confinement) *(curated)*
- **#16917**: Installer contract: C3, C5, C9 and C10 gaps observed at a819d3f (v0.20.96) *(curated)*
- **#16918**: guard-destructive-generic.sh: a trailing unquoted $( ... ) or backtick substitution that expands to nothing hides the cp/mv destination (cp /tmp/a MAIN/f $( true ) allows) (worktree confinement) *(curated)*
- **#16922**: guard-destructive-generic.sh: a write inside a heredoc body that eval re-parses directly (eval "$(cat <<'EOF' ... EOF)") is never scanned (worktree confinement) *(curated)*
- **#16923**: guard-destructive-generic.sh: assignments the outer shell does not keep (NAME=v cmd, subshell group, pipeline element, background job) resolve later $NAME write targets (worktree confinement) *(curated)*
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) *(curated)*
- **#16940**: guard-destructive-generic.sh: a cd with options is not tracked by the cwd trackers (cd -P MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) *(curated)*
- **#16942**: guard-destructive-generic.sh: pushd/popd behind a leading redirection is not tracked by the write-confinement cwd tracker (> /dev/null pushd MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16943**: guard-destructive-generic.sh: a redirection on a popd segment is never judged as a write (popd > MAIN/f allows) (worktree confinement) *(curated)*
- **#16951**: resync-waiver cannot prove settings.json for any release that changes the wired hook command: the landing daemon is always the one the resync updates *(curated)*
- **#16952**: guard-destructive-generic.sh: a bare operator glued to an attached redirect token displaces the cp/mv destination (worktree confinement) *(curated)*
- **#16955**: guard-destructive-generic.sh: popd -n is tracked as a directory change by the write-confinement cwd tracker (pushd MAIN >/dev/null; popd -n; echo hi > f allows) (worktree confinement) *(curated)*
- **#16961**: guard-destructive-generic.sh: a write inside a heredoc body captured into a variable and then eval'd (R=$(cat <<'EOF' ... EOF); eval "$R") is masked out of the write-confinement scan *(curated)*
- **#16962**: guard-destructive-generic.sh: a pushd / popd that is not the literal bare word is not tracked by the write-confinement cwd tracker ("pushd" MAIN && echo hi > f allows) (worktree confinement) *(curated)*
- **#16964**: guard-destructive-generic.sh: a pushd / popd word on a quoted continuation line runs the write-confinement cwd tracker (worktree confinement) *(curated)*
- **#16972**: resync migration moves hooks still referenced by core.hooksPath=.loom/hooks *(curated)*
- **#16978**: guard-destructive-generic.sh: a popd behind sudo is tracked as the builtin by the write-confinement cwd tracker (pushd MAIN >/dev/null; sudo popd; echo hi > f allows) (worktree confinement) *(curated)*
- **#16979**: guard-destructive-generic.sh: a cd / pushd / popd whose own redirection fails does not run, and the write-confinement cwd tracker applies it anyway (pushd MAIN >/dev/null; popd > /nonexistent/x; echo hi > f allows) (worktree confinement) *(curated)*
- **#16982**: guard-destructive-generic.sh: on a non-interpreter heredoc the write scan's body boundary is wrong three ways (opener line ending inside a quote, tab-indented delimiter under a plain opener, a second heredoc on the line), so a quote in the body hides the write after it (worktree confinement) *(curated)*
- **#16986**: guard-destructive-generic.sh: an array assignment prefix is cut at its first space, hiding the write idiom and the force op after it (X=(a b) tee MAIN/f allows) (worktree confinement) *(curated)*
- **#16989**: guard-destructive-generic.sh: a pushd / popd behind a !, time or control-flow keyword prefix is not tracked by the write-confinement cwd tracker (! pushd MAIN; echo hi > f allows) (worktree confinement) *(curated)*
- **#16990**: guard-destructive-generic.sh: a cd with no directory word (bare cd to $HOME, cd - to $OLDPWD) leaves the cwd trackers on the worktree (cd && echo hi > x allows when the main checkout is under HOME) (worktree confinement) *(curated)*
- **#16998**: guard-destructive-generic.sh: a cd behind sudo is tracked as the builtin by the write-confinement cwd tracker (cd MAIN; sudo cd /tmp; echo hi > f allows) (worktree confinement) *(curated)*
- **#17008**: guard-destructive-generic.sh: a cd behind sudo is tracked as the builtin by the stash-scope cwd tracker (cd MAIN; sudo cd <worktree>; git stash drop allows) (stash scope) *(curated)*
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) *(curated)*
- **#17012**: guard-destructive-generic.sh: a bare popd after an unknown-cwd command word restores the tracked directory stack, so the unknown cwd is lost (pushd MAIN; p${X}ushd /tmp; popd; echo hi > f allows) (worktree confinement) *(curated)*
- **#17013**: guard-destructive-generic.sh: the directory argument of a pushd is read from the raw token after the word (pushd -- MAIN, pushd 2>&1 MAIN, pushd +1 allow) (worktree confinement) *(curated)*
- **#17018**: guard-destructive-generic.sh: a redirection glued to the cd argument is threaded into the cwd as part of the path (cd MAIN>/dev/null; echo hi > f allows) (worktree confinement) *(curated)*
- **#17021**: guard-destructive-generic.sh: a scalar append-assignment prefix (X+=a cmd) is not an assignment word to the assignment scans, hiding the write idiom and the force op after it (X+=a tee MAIN/f allows) (worktree confinement) *(curated)*
- **#17023**: guard-destructive-generic.sh: the rm-scope scan and the command-word ask patterns do not step over an assignment prefix (X=a rm -rf /opt/vendor allows, X=a systemctl stop allows) (rm scope) *(curated)*
- **#17027**: guard-destructive-generic.sh: a case pattern's ')' inside a tracked subshell closes the subshell early, restoring the pre-group cwd ((cd MAIN; case $y in a) ;; esac; echo hi > f allows) (worktree confinement) *(curated)*
- **#17032**: Ratification hold with an EE request-changes key is never routed to Doctor *(curated)* *(held)*
- **#17033**: Champion merge leases on approved, clean PRs are reaped with outcome=none and never merge *(curated)*
- **#17038**: guard-destructive-generic.sh: a pushd inside a subshell group stays on the tracked directory stack past its `)`, so a later popd restores the wrong directory (pushd /tmp/x; ( cd /tmp/x; pushd /tmp/x ); popd; echo hi > f allows from the main checkout) (worktree confinement) *(curated)*
- **#17056**: guard-destructive-generic.sh: pcm_seg() does not track a cd with options (cd -P PRIMARY && git commit allows) — primary-checkout mutation guard *(curated)*
- **#17058**: guard-destructive-generic.sh: mv without -t never judges a main-checkout SOURCE, so moving a protected file out of the main checkout removes it and allows (mv MAIN/g /tmp/f allows) (worktree confinement) *(curated)*
- **#17060**: guard-destructive-generic.sh: a # that begins a word right after ; | or & is not read as a comment start, so an apostrophe in that comment hides the next write (worktree confinement) *(curated)*
- **#17061**: guard-destructive-generic.sh: a heredoc body is masked as inert when the shell that reads it is a pipeline element written after the delimiter line (cat <<'EOF' | ... EOF, then bash) (worktree confinement) *(curated)*
- **#17062**: guard-destructive-generic.sh: an unterminated heredoc followed by a quoted one has its live body masked as the quoted heredoc's inert body (cat <<U <<'V') (worktree confinement) *(curated)*
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) *(curated)*
- **#17067**: guard-destructive-generic.sh: an interpreter-fed heredoc whose opener is glued to grouping punctuation (subshell, brace group, closing paren) is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)*
- **#17068**: guard-destructive-generic.sh: a quoted heredoc body is scanned as live code when its opener line starts with a bare assignment followed by an operator (a trailing-space empty token makes the opener unresolvable) *(curated)*
- **#17071**: guard-destructive-generic.sh: an unterminated unquoted heredoc whose body opens a quoted heredoc on a LATER line has that live body masked as the inner heredoc's inert body (cat <<U, then cat <<'V' on the next line) (worktree confinement) *(curated)*
- **#17076**: guard-destructive-generic.sh: an apostrophe in a trailing comment flips mask_catastrophic_comment_lines()'s quote state, so a later '#'-led line is masked although live (catastrophic tier) *(curated)*
- **#17080**: guard-destructive-generic.sh: a cd / pushd with a second operand fails in bash (too many arguments) and the cwd trackers apply it anyway (cd /tmp/x y; echo hi > f allows) (worktree confinement) *(curated)*
- **#17083**: Telemetry: Codex session containers drop 100% of judge_v1 pass.verdict records (LOOM_PICK_JOURNAL unreachable inside container) *(curated)* *(held)*
- **#17085**: Claude prompt caching: 100% cache_write_1h ($15.6k/wk list-equiv) with 0.0% cross-session full hits (4 of 47,942 runs) *(curated)*
- **#17088**: guard-destructive-generic.sh: only the first heredoc opener on a line is examined, so a second one on the same line owns no body and its live body escapes the write-confinement scan (worktree confinement) *(curated)*
- **#17089**: guard-destructive-generic.sh: the ask tier reads the heredoc-masked scan buffer, so a live command substitution behind a quoted heredoc opened on a later line of an unterminated unquoted one runs with no prompt *(curated)*
- **#17090**: guard-destructive-generic.sh: an interpreter-fed heredoc whose opener sits behind a reserved word, a negation, or a function-definition header is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)*
- **#17094**: guard-destructive-generic.sh: pcm_seg() does not follow cd forms the shell runs — disguised spelling (c''d PRIMARY), variable directory (cd "$PRIMARY"), cd $OPTS PRIMARY, cd - — all allow a primary-checkout mutation *(curated)*
- **#17098**: guard-destructive-generic.sh: an interpreter-fed heredoc opened by `coproc` or consumed by a process substitution (`> >(bash)`) is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)*
- **#17103**: guard-destructive-generic.sh: a cd into a directory that does not exist fails in bash and the write-confinement cwd tracker applies it anyway (cd /nonexistent; echo pwned > README.md allows) (worktree confinement) *(curated)*
- **#17106**: guard-destructive-generic.sh: the segment-parsed sites (lifecycle, systemctl, printenv, ssh-cat) never see a command that is the first command of a top-level command substitution, so a lifecycle command inside one is not denied (ask and deny tiers) *(curated)*
- **#17107**: guard-destructive-generic.sh: mask_comment strips a hash-led line inside an UNQUOTED heredoc body as a shell comment, so a live command substitution on that line is never scanned (ask and deny tiers) *(curated)*
- **#17113**: guard-destructive-generic.sh: an interpreter-fed heredoc opened in a case branch is masked as inert data, so a write inside it is never scanned (worktree confinement) *(curated)*
- **#17125**: Linked resync reads compact or escaped install metadata incorrectly *(curated)*
- **#17126**: Linked resync accepts a directory symlink to the wrong target in the same channel *(curated)*
- **#17130**: guard-destructive-generic.sh: a lifecycle command behind sudo with flags (sudo -n halt), a bare assignment (X=1 halt) or a prefix word (command halt) is not denied, and the same words hide the systemctl / ssh-cat / printenv asks (lifecycle) *(curated)*
- **#17135**: guard-destructive-generic.sh: systemctl_ask_reason reads the comment-stripped buffer, not the heredoc-masked one, so inert prose that starts with systemctl restart|stop|disable asks (the #5216 false positive, left on this one site) (systemctl ask) *(curated)*
- **#17139**: guard-destructive-generic.sh: qsplit() cuts at the & of a dup redirection (2>&1), so a second cd / pushd operand after it is invisible to the cwd trackers (cd T 2>&1 extra; echo hi > f allows) (worktree confinement) *(curated)*
- **#17140**: guard-destructive-generic.sh: a backslash-escaped separator displaces the cp/mv/mkdir/tee destination after it (cp /tmp/a \; MAIN/oos/ allows a real write) (worktree confinement) *(curated)*
- **#17149**: guard-destructive-generic.sh: the primary-checkout mutation guard still allows a commit into the primary checkout through git -C "$DIR", a cd behind a redirection, pushd, and a launcher operand it cannot place (found while building #17094) *(curated)*
- **#17157**: Resync waiver: .claude/settings.json proof cannot pass in any repo that pins a hook *(curated)*
- **#17161**: guard-destructive-generic.sh: the git / gh command word and the git subcommand are compared by their bytes in the primary-checkout mutation guard (g''it commit -m z, "git" commit -m z, git "commit" -m z allow in a primary checkout) *(curated)*
- **#17166**: seat-reclaim: an older in-container verb that rejects the --clone-* flags skips every seat forever; fall back to the base flags *(curated)*
- **#17167**: Ratification PRs thrash between three reviewers: each head brings new blocking findings, 13 heads on gf180-current-adc#10 *(curated)*
- **#17168**: guard-destructive-generic.sh: a leading redirection before the command word hides the write idiom and the force op in that segment (2>/dev/null tee MAIN/f allows) (worktree confinement) *(curated)*
- **#17170**: guard-destructive-generic.sh: the write scan reads an arithmetic shift '<< word' as a heredoc opener, so a later line equal to the operand hides the write after it (worktree confinement) *(curated)*
- **#17185**: feat(sandbox): loom-daemon sandbox exec Landlock launcher (#17182 phase 1) *(curated)*
- **#17199**: Remove the captain ci_telemetry poller (superseded by github-events) *(curated)*
- **#17206**: guard-destructive-generic.sh: an interior $( … ) / backtick directory component with no separator in its body is not judged as unresolvable (cp src src/$(echo ../../../../defaults/hooks)/p.sh allows a real write) (worktree confinement) *(curated)*
- **#17223**: ci-daily: remove the scheduled npm audit step (advisory scanning is Dependabot) *(curated)*
- **#17224**: session recover --publish fails 'workspace Git push failed' when run by the operator *(curated)* *(held)*
- **#17225**: guard-destructive-generic.sh: interpreter_opener_kind()'s segment split is quote-blind, so a shell metacharacter inside a quoted redirect operand hides the interpreter and the heredoc body is masked (worktree confinement) *(curated)*
- **#17231**: Strict required-checks repos: BEHIND is unmergeable and no merge-path role updates the branch (judge.md's 'review as-is' premise fails) *(curated)*
- **#17236**: Guard corpus follow-ups: close validator gaps, promote fixed rows, re-harvest new suites *(curated)*
- **#17252**: Correct the provisional REQUIRES_DAEMON floor for `merge-pr aged-holds`, and the VERSION+1 race that keeps consuming it *(curated)*
- **#17261**: guard-destructive-generic.sh: sed in-place is recognised only as -i or a token starting with -i, so sed --in-place and sed -si on a main-checkout file allow (worktree confinement) *(curated)*
- **#17266**: hermit: add backlog-pruning mode when open issue count exceeds threshold *(curated)*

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
| Operator merge-risk holds | 59 |
| Very important | 5 |
| Important | 18 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 2 |
| In Progress (`loom:building`) | 16 |
| Held, no other bucket | 32 |
| PRs awaiting review | 14 |
| Approved PRs awaiting merge | 75 |
| Curated | 190 |
| Architect / Hermit proposals | 0 |
| Active epics | 8 |
<!-- guide:plan-body:end -->
