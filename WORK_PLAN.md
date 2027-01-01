# Work Plan

Backlog snapshot from current GitHub label state, maintained by the Guide role. Direction lives in the hand-written roadmap: [docs/ROADMAP.md](docs/ROADMAP.md).

The body below is a snapshot of GitHub label state as of the last merged docs-maintenance PR — it may lag live labels until the next one merges. The `_Generated:` stamp at the top of the generated region dates the snapshot; `git log -1 -- WORK_PLAN.md` finds the merge that wrote it.

<!-- Maintained automatically by the Guide triage agent. Manual edits are fine but may be overwritten. -->

<!-- guide:plan-body:start -->
_Generated: 2026-12-31T23:35:12Z (snapshot; compare against live labels)_
## Operator Attention: Merge-Risk-Hold Pileup

Judge-approved PRs under a hold (`loom:blocked` or `loom:operator`) — a human merge decision, or the prerequisite shown, is missing.

- **#18072**: Enforce protected-file approval on direct merges *(held: champion merge-risk hold)* *(draft: not queued)*

## Very Important

`loom:very-important` (one counts per workspace); every stage takes these first.

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#16587**: loom-daemon main process leaks anonymous memory, about 2.5–3.5 GB/h on 0.20.69/0.20.70 *(held)*
- **#17242**: Guard switch-over: make the Rust guard authoritative after the shadow soak, then delete the bash guard (#17177) *(held)*
- **#17951**: champion: merge approved PRs in batches, tested once *(held)*
- **#18046**: Comments keep being sent during a content-creation block: the GraphQL fallback doubles them and background writers ignore the hold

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
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01)
- **#16708**: Champion: stop routing kept-set, ratification and critical-file merges through the operator (operator ruling 2026-12-03) *(held)*
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope)
- **#17177**: Epic: rewrite the destructive-command guard in Rust with a real shell parser that fails closed (retire guard-destructive-generic.sh)
- **#17182**: Confine agent writes with Landlock around the harness process instead of predicting them in the guard (#17177) *(held)*
- **#17556**: Captain-managed burst mode: a time-boxed config overlay switched at runtime, with a real expiry *(held)*
- **#17672**: Protected-file PRs merge with one approval: the kept-set check only runs after a PR is judged risky
- **#17858**: Ratification: let each reviewer post as its own GitHub App, and accept that review at the gate
- **#17954**: Publish one merge-batch CI candidate per repository
- **#17955**: Authorize and reconcile landing of a tested merge batch *(held)*
- **#17957**: Attribute combined CI failures to a merge-batch member *(held)*
- **#17958**: Cancel CI for retired batch candidates and queue groups *(held)*
- **#17959**: Keep active batch members out of build back-off and measure throughput *(held)*
- **#17984**: An agent killing its own orphan's parent stops the user manager and every job on the host
- **#17990**: merge-pr: standalone tree-checks path misses the broken-config-link and Gitea destination guards *(held)*
- **#18036**: Work finder: enforce pre-dispatch disk floor across /, worktree_root, and DockerRootDir with immediate reclaim
- **#18047**: Stop creating a GitHub comment for every claimed step: leases are over half of what the dispatch App posts
- **#18054**: forge comment: queue a held role comment on the host and post it once after the hold *(held)*
- **#18055**: Merging a PR that says "Refs #N, does not close it" closes issue N as delivered
- **#18059**: Guide's leftover .loom-work-plan-receipt makes Codex seats refuse the repo as seat_dirty (over half of all refusals)
- **#18062**: Seat reclaim keeps merged-PR worktrees whose head commit is missing, so seat volumes fill
- **#18065**: Let Curator and promotion claims run on the captain's record, without a lease comment *(held)*
- **#18066**: Tell the author when a PR has too many files to be ratified
- **#18080**: private-workspace: allow managed /workspace/cache directory on fresh seat volumes before identity.json exists
- **#18082**: Large seats never get a complete cleanup pass: busy for full walks, and short turns run out of time
- **#18095**: Self-heal a host the disk-floor hold cannot free: escalate reclaim and report a host stuck below the floor *(held)*
- **#18107**: Queue-mode repos: merge-pr.sh --release-hold cannot release a protected-file hold (release record waits on loom/merge-authorization)

## Ready

Human-approved issues (`loom:issue`) ready for implementation — excluding held (`loom:blocked`/`loom:operator`/`loom:frozen`), `loom:building`, and issues with an open linked PR (native admission `OPEN_PR`; listed under Issues with Open PRs).

- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01)
- **#17954**: Publish one merge-batch CI candidate per repository
- **#18047**: Stop creating a GitHub comment for every claimed step: leases are over half of what the dispatch App posts
- **#18062**: Seat reclaim keeps merged-PR worktrees whose head commit is missing, so seat volumes fill
- **#18080**: private-workspace: allow managed /workspace/cache directory on fresh seat volumes before identity.json exists

## Issues with Open PRs (Not Dispatchable)

`loom:issue` issues an open linked PR already holds — native admission would refuse them (`OPEN_PR`); listed with the PR and its stage, not counted above.

- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) — open PR #16977 (held)
- **#17667**: Base-conflict pass posts the same changes-requested notice four times per conflict — open PR #17682 (held)

## In Progress

Issues currently being built (`loom:building`).

- **#8191**: Port merge-pr.sh to a daemon subcommand (1,458 lines; 48 fixes in 6 months, and the ratchet now blocks fixing it)
- **#17672**: Protected-file PRs merge with one approval: the kept-set check only runs after a PR is judged risky
- **#17691**: Champion re-runs every ~2 minutes on an approved PR it just rejected for a merge conflict
- **#17858**: Ratification: let each reviewer post as its own GitHub App, and accept that review at the gate
- **#17863**: Doctor cycle grant: do not spend it when a daemon roll interrupts the pass
- **#17878**: champion: shrink champion-common.md (5 of 19)
- **#17917**: guard-destructive-generic.sh: a write redirected through a directory symlink inside the pinned worktree lands in the main checkout and is allowed (printf x > escape-link/f allows) (worktree confinement)
- **#17950**: Merge guard recommends merge-pr.sh for repos where merge-pr.sh always refuses
- **#17984**: An agent killing its own orphan's parent stops the user manager and every job on the host
- **#17997**: Seat reclaim can remove the object store a bare repository under work/ borrows
- **#18005**: Review a pull request even when its linked issue is held for the operator; keep the merge held
- **#18013**: A released critical-file hold never leads to a merge in repositories without a merge queue
- **#18036**: Work finder: enforce pre-dispatch disk floor across /, worktree_root, and DockerRootDir with immediate reclaim
- **#18045**: telemetry: Codex role attempts never record loom.output.* (trace journal is not relayed out of session containers)
- **#18046**: Comments keep being sent during a content-creation block: the GraphQL fallback doubles them and background writers ignore the hold
- **#18055**: Merging a PR that says "Refs #N, does not close it" closes issue N as delivered
- **#18059**: Guide's leftover .loom-work-plan-receipt makes Codex seats refuse the repo as seat_dirty (over half of all refusals)
- **#18066**: Tell the author when a PR has too many files to be ratified
- **#18082**: Large seats never get a complete cleanup pass: busy for full walks, and short turns run out of time
- **#18087**: guard: no hook point for a repo-owned narrow deny rule that covers all runtimes
- **#18107**: Queue-mode repos: merge-pr.sh --release-hold cannot release a protected-file hold (release record waits on loom/merge-authorization)
- **#18111**: merge-pr: tree checks are not rerun when a moved base triggers a merge retry

## PRs Awaiting Review

PRs waiting on Judge (`loom:review-requested`).

- **#18061**: fix(merge-pr): treat `Refs #N` for the branch issue as a partial increment *(held)*

## Approved (Awaiting Merge)

PRs that passed review (`loom:pr`); unmarked PRs are queued for Champion auto-merge, PRs marked `*(held …)*` are not (the hold decides), and PRs marked `*(draft: not queued)*` are drafts the Champion queue skips.

- **#18072**: Enforce protected-file approval on direct merges — closes #17672 *(held: champion merge-risk hold)* *(draft: not queued)*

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
- **#12029**: Telemetry: merge runs record PR number and observed result (merge-pr chokepoint) — Judge parts moved to #12362; held behind #12063 *(curated)* *(held)*
- **#12063**: Umbrella: refactor merge-pr to a minimal contract (deletion-first slices; merge queue after the 2AMLogic move) *(curated)*
- **#12248**: Retired hold labels: remove core registry/work_finder readers (1/3 of #11843) *(curated)* *(held)*
- **#12418**: Verify epic #10698 acceptance: completed-vs-not-planned dispositions and live fleet receipts *(curated)* *(held)*
- **#12703**: Add a per-repo setting to turn off Champion's out-of-band acceptance-criteria hold (#6883) *(curated)* *(held)*
- **#12966**: Bound Codex session/thread history inside live profiles (the real codex-profiles growth) + uv cache *(curated)* *(held)*
- **#12978**: Measure production Codex step startup, admission refusals, fallback and seat selection *(curated)* *(held)*
- **#14370**: Per-seat session container for OpenCode steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14371**: Per-seat session container for Claude steps: launch in the configured session image, one login per container *(curated)* *(held)*
- **#14433**: accounts session recover --publish cannot authenticate: the seat's credential helper has no token outside a job *(curated)* *(held)*
- **#14464**: Expose park records and operator decisions through loom-tools *(curated)* *(held)*
- **#14534**: recover --publish: CLI discovers the daemon's workspace root without an exported variable (AC1 of #14433) *(curated)* *(held)*
- **#14884**: Session-only mode: publish the gateway relay profiles so attended hosts keep Worker access *(curated)* *(held)*
- **#16152**: agy runtime: emit usage records (model, tokens, cost, effort variant) so Antigravity runs can be compared with OpenCode *(curated)* *(held)*
- **#16216**: Live verification: whole-clone removal in the seat pass removes one 30d-idle tree-evicted clone (#16145) *(curated)* *(held)*
- **#16270**: Contain every role run in a per-step scope with a memory ceiling: an uncontained OpenCode process froze two hosts (2026-12-01) *(curated)*
- **#16472**: Codex: an early provider reset is invisible while accounts are held, and the manual release is per workspace *(curated)* *(held)*
- **#16622**: Verify the Curator deferral hand-back (#16566) against a live daemon dispatch *(curated)* *(held)*
- **#16708**: Champion: stop routing kept-set, ratification and critical-file merges through the operator (operator ruling 2026-12-03) *(curated)* *(held)*
- **#16718**: Guard: make session-owned scratch the default for out-of-repo build dirs (helper + role prompts) so agents can remove what they create *(curated)* *(held)*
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
- **#16928**: guard-destructive-generic.sh: an escaped quote ends a quoted span early in mask_catastrophic_comment_lines(), so a '#'-led line after a continuation is masked although live (catastrophic tier) *(curated)* *(held)*
- **#16941**: guard-destructive-generic.sh: a force op that is the first command of a substitution in assignment position, or follows a cd inside one, is never seen (X=$(git -C MAIN reset --hard HEAD) allows where the bare form asks) (force-op scope) *(curated)*
- **#16943**: guard-destructive-generic.sh: a redirection on a popd segment is never judged as a write (popd > MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#16952**: guard-destructive-generic.sh: a bare operator glued to an attached redirect token displaces the cp/mv destination (worktree confinement) *(curated)* *(held)*
- **#16961**: guard-destructive-generic.sh: a write inside a heredoc body captured into a variable and then eval'd (R=$(cat <<'EOF' ... EOF); eval "$R") is masked out of the write-confinement scan *(curated)* *(held)*
- **#16986**: guard-destructive-generic.sh: an array assignment prefix is cut at its first space, hiding the write idiom and the force op after it (X=(a b) tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#17011**: guard-destructive-generic.sh: a cd / pushd in a pipeline element or a background job is tracked although it changes no cwd in the parent shell (cd /tmp | cat; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17018**: guard-destructive-generic.sh: a redirection glued to the cd argument is threaded into the cwd as part of the path (cd MAIN>/dev/null; echo hi > f allows) (worktree confinement) *(curated)* *(held)*
- **#17021**: guard-destructive-generic.sh: a scalar append-assignment prefix (X+=a cmd) is not an assignment word to the assignment scans, hiding the write idiom and the force op after it (X+=a tee MAIN/f allows) (worktree confinement) *(curated)* *(held)*
- **#17061**: guard-destructive-generic.sh: a heredoc body is masked as inert when the shell that reads it is a pipeline element written after the delimiter line (cat <<'EOF' | ... EOF, then bash) (worktree confinement) *(curated)* *(held)*
- **#17064**: guard-destructive-generic.sh: a cd behind an escaped separator (\;, \&, \|) is tracked although no cd runs (worktree confinement) *(curated)* *(held)*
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
- **#17161**: guard-destructive-generic.sh: the git / gh command word and the git subcommand are compared by their bytes in the primary-checkout mutation guard (g''it commit -m z, "git" commit -m z, git "commit" -m z allow in a primary checkout) *(curated)* *(held)*
- **#17242**: Guard switch-over: make the Rust guard authoritative after the shadow soak, then delete the bash guard (#17177) *(curated)* *(held)*
- **#17261**: guard-destructive-generic.sh: sed in-place is recognised only as -i or a token starting with -i, so sed --in-place and sed -si on a main-checkout file allow (worktree confinement) *(curated)* *(held)*
- **#17287**: guard-destructive-generic.sh: a cd in a `case` arm is not tracked by the write-confinement cwd tracker (case a in a) cd MAIN; echo hi > f;; esac allows) (worktree confinement) *(curated)* *(held)*
- **#17300**: write confinement: a cp/mv inside a `case` pattern body is never judged *(curated)* *(held)*
- **#17302**: guard-destructive-generic.sh: a cd behind eval is not tracked by the cwd trackers (eval cd && echo hi > f allows, eval cd ~ too) (worktree confinement) *(curated)* *(held)*
- **#17305**: guard-destructive-generic.sh: a cd inside a sourced file or a same-command function body is not tracked by the cwd trackers (. ./s.sh && echo hi > f allows; f() { cd ~; }; f && echo hi > f too) (worktree confinement) *(curated)* *(held)*
- **#17469**: Vendored guard-destructive-generic.sh lacks the tmpfs-scratch-dir category the canonical guard has, so Repo Skills' deferral heal silently drops it *(curated)* *(held)*
- **#17497**: Workspace volume sampler keeps the disk busy and makes disk_io_busy read as saturated *(curated)* *(held)*
- **#17556**: Captain-managed burst mode: a time-boxed config overlay switched at runtime, with a real expiry *(curated)* *(held)*
- **#17627**: Port the sweep-lease renew/publish/fence scripts to one loom-daemon lease family *(curated)* *(held)*
- **#17667**: Base-conflict pass posts the same changes-requested notice four times per conflict *(curated)*
- **#17672**: Protected-file PRs merge with one approval: the kept-set check only runs after a PR is judged risky *(curated)*
- **#17673**: seat-reclaim: prune the uv cache on idle seats (split from #17446) *(curated)* *(held)*
- **#17691**: Champion re-runs every ~2 minutes on an approved PR it just rejected for a merge conflict *(curated)*
- **#17786**: Role-prompt benchmark: after the Codex weekly reset, resume the full batch once to measure its 97 void trials *(curated)* *(held)*
- **#17837**: Judge: 37 Claude steps in 24 h still exit cleanly without an outcome line *(curated)* *(held)*
- **#17842**: Post-deploy reading: length-capped share of OpenCode Builder steps after the output cap raise (#17836) *(curated)* *(held)*
- **#17858**: Ratification: let each reviewer post as its own GitHub App, and accept that review at the gate *(curated)*
- **#17863**: Doctor cycle grant: do not spend it when a daemon roll interrupts the pass *(curated)*
- **#17878**: champion: shrink champion-common.md (5 of 19) *(curated)*
- **#17880**: sweep: shrink sweep-wave-lifecycle.md (7 of 19) *(curated)* *(held)*
- **#17917**: guard-destructive-generic.sh: a write redirected through a directory symlink inside the pinned worktree lands in the main checkout and is allowed (printf x > escape-link/f allows) (worktree confinement) *(curated)*
- **#17922**: guard-destructive-generic.sh: a symlink staged in the SAME command as the write is not seen (ln -s ../../.. esc && printf x > esc/f allows) (follow-up to #17917) *(curated)* *(held)*
- **#17923**: Two hosts can post duplicate base-conflict flags when ref creation is denied *(curated)* *(held)*
- **#17950**: Merge guard recommends merge-pr.sh for repos where merge-pr.sh always refuses *(curated)*
- **#17954**: Publish one merge-batch CI candidate per repository *(curated)*
- **#17973**: guard: fallback merge grep misses a repo flag placed before the pr subcommand *(curated)* *(held)*
- **#17984**: An agent killing its own orphan's parent stops the user manager and every job on the host *(curated)*
- **#17989**: Isolate the OpenCode observer test from the invoking worker’s forge gateway *(curated)* *(held)*
- **#17994**: Conflict pass: recheck the PR before a retried write *(curated)* *(held)*
- **#17997**: Seat reclaim can remove the object store a bare repository under work/ borrows *(curated)*
- **#18005**: Review a pull request even when its linked issue is held for the operator; keep the merge held *(curated)*
- **#18013**: A released critical-file hold never leads to a merge in repositories without a merge queue *(curated)*
- **#18036**: Work finder: enforce pre-dispatch disk floor across /, worktree_root, and DockerRootDir with immediate reclaim *(curated)*
- **#18045**: telemetry: Codex role attempts never record loom.output.* (trace journal is not relayed out of session containers) *(curated)*
- **#18046**: Comments keep being sent during a content-creation block: the GraphQL fallback doubles them and background writers ignore the hold *(curated)*
- **#18047**: Stop creating a GitHub comment for every claimed step: leases are over half of what the dispatch App posts *(curated)*
- **#18051**: Conflict-rejection hold: two rare failed-write cases left over from PR #17707 *(curated)* *(held)*
- **#18054**: forge comment: queue a held role comment on the host and post it once after the hold *(curated)* *(held)*
- **#18055**: Merging a PR that says "Refs #N, does not close it" closes issue N as delivered *(curated)*
- **#18059**: Guide's leftover .loom-work-plan-receipt makes Codex seats refuse the repo as seat_dirty (over half of all refusals) *(curated)*
- **#18062**: Seat reclaim keeps merged-PR worktrees whose head commit is missing, so seat volumes fill *(curated)*
- **#18065**: Let Curator and promotion claims run on the captain's record, without a lease comment *(curated)* *(held)*
- **#18066**: Tell the author when a PR has too many files to be ratified *(curated)*
- **#18080**: private-workspace: allow managed /workspace/cache directory on fresh seat volumes before identity.json exists *(curated)*
- **#18082**: Large seats never get a complete cleanup pass: busy for full walks, and short turns run out of time *(curated)*
- **#18087**: guard: no hook point for a repo-owned narrow deny rule that covers all runtimes *(curated)*
- **#18107**: Queue-mode repos: merge-pr.sh --release-hold cannot release a protected-file hold (release record waits on loom/merge-authorization) *(curated)*
- **#18111**: merge-pr: tree checks are not rerun when a moved base triggers a merge retry *(curated)*

## Proposed (Architect / Hermit)

_None._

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
| Operator merge-risk holds | 1 |
| Very important | 5 |
| Important | 38 |
| Ready (`loom:issue`, net of holds/building/open-linked-PRs) | 5 |
| In Progress (`loom:building`) | 22 |
| Held, no other bucket | 35 |
| PRs awaiting review | 1 |
| Approved PRs awaiting merge | 1 |
| Curated | 127 |
| Architect / Hermit proposals | 0 |
| Active epics | 7 |
<!-- guide:plan-body:end -->
