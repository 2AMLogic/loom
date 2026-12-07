# ADR-0028: The Rust Destructive-Command Guard — Parser, Unresolved Constructs, Hook Contract, Host and Budget

## Status

**Proposed** (2026-12-07). Slice 1 of epic #17177, for #17179. It decides; it
ships no guard code. Measurements were taken on `main` at `e40c00e3f`
(loom-daemon 0.20.104) on an Apple-silicon Mac (macOS, GNU bash 5.3.20) and
must be re-derived before a later slice relies on an exact figure.

The spike that produced the numbers is on the unmerged branch
[`spike/17177-parser`](https://github.com/2AMLogic/loom/tree/spike/17177-parser)
at `a48edfe54`
(`examples/guard-parser-spike/`, a standalone crate outside the workspace). It
is evidence for this record, not code to adopt; slice 3 writes the guard.

**Supersedes in part:** #17179 and the epic body ask for a "fail closed" policy
(unresolvable construct → `ask`, unlisted class → `ask`). The in-session
decision on #17177 (operator session, 2026-12-07) replaced that: Loom guards
resolve ambiguity toward **allow** and **log** what they could not resolve;
rules move to `ask` or `deny` only on evidence. §2 records that policy.

## Context

`defaults/hooks/guard-destructive-generic.sh` is 16,433 lines of bash and awk
that tokenizes shell by hand. Each review finds the next construct it misreads
(ANSI-C quoting, heredocs in case arms or captured by assignments, `env -C`, a
`cd` behind `sudo`, glued redirects, process substitution), which is why about
90 `fix(guard)` PRs and about 130 guard issues opened in a week (epic #17177).
The epic's answer is a real shell grammar in Rust, with a parity suite
(#17181) as the switch-over gate.

The guard also runs on **every** Bash call. Measured cost of today's hook
(`bash guard-destructive-generic.sh` fed a PreToolUse JSON, 30 runs each, cwd
outside a git repo): `ls -la` p50 39.9 ms, `git status` 36.5 ms,
`cat src > out.txt` 291 ms, `cd /tmp && echo x > a.txt; cp a b` 284 ms.

Four decisions are needed before slice 3 can start: the parser, what happens to
what the parser cannot resolve, the contract the replacement must keep, and
where it runs within what time.

## Decision

### 1. Parser: `brush-parser`

Use [`brush-parser`](https://crates.io/crates/brush-parser) (the parser of the
`brush` shell), pinned to an exact version, behind a small adapter module in
the guard (`ShellAst` → commands, argv, redirects, heredocs, assignments, cd
targets) so that a swap is contained to one file.

#### Measured comparison

Corpus: 3,076 distinct commands. 71 hand-checked **probes** (the "Observed"
repros of open `fix(guard)` PRs and guard issues #16825–#17159, plus control
cases), the rows of `tests/hooks/fixtures/guard-engine-compat-corpus.tsv` (15
not already present), and 2,990 distinct commands that the 23
`tests/hooks/test-guard-destructive-*.sh` suites and
`test-guard-worktree-edit-bash-parity.sh` hand the guard (captured by running
the suites with `LOOM_GUARD_OVERRIDE` pointed at a recorder; temp paths and the
home directory anonymized). Ground truth for "should this parse" is `bash -O extglob -n`, which
accepts 3,051 of 3,076. Each probe states the command names the shell would
run (including inside `$( )`, backticks, `<( )`/`>( )` and a heredoc body fed
to `bash`/`sh`/`source`), the write-redirect targets, the heredoc delimiters
with their quoted flag, and the `cd`/`pushd` operands: 282 scored cells.

| | brush-parser | tree-sitter + tree-sitter-bash | conch-parser | none: `lex.rs` seed |
|---|---|---|---|---|
| Version, licence | 0.5.0, MIT | 0.27.2 + 0.25.1, MIT | 0.1.1, MIT/Apache-2.0 | in tree |
| Last release / last commit | 2026-11-26 / 2026-12-04 | grammar 2025-12-02 / 2025-12-02 | 2019-05-15 / 2020-11-05, **repo archived** | n/a |
| `cargo deny` (repo `deny.toml`: licenses, advisories, sources) | ok | ok | ok | n/a |
| Accepts (of 3,076) | 3,039 | 3,010 | 2,954 | 3,076 (never fails) |
| Agrees with `bash -n` | **3,064** | 3,027 | 2,979 | 3,051 |
| Rejects what bash accepts | 12 | 45 | 97 | 0 |
| Accepts what bash rejects | 0 | 4 | 0 | 25 (all of them) |
| Probe cells right (of 282) | **280** | 268 | not checked (no extractor) | 110 |
| Probes with wrong facts and no error reported | **0** (its one miss, `$(case …)` in a heredoc, is reported as a nested parse error) | 2 | not checked | 71 (exposes no redirect or heredoc; names wrong on 29; cannot report an error) |
| Parse + extract, in process, p50 / p99 / max | **3.2 / 14.2 µs** / 3.2 ms | 5.5 / 34.6 µs / 2.7 ms | 5.0 / 23.4 µs / 1.0 ms (parse only) | 0.4 / 1.7 µs / 0.2 ms |
| One process per command (spawn + parse), p50 / p99, 300 spawns | 1.84 / 2.35 ms | 1.86 / 2.29 ms | 1.81 / 2.20 ms | 1.76 / 2.03 ms (same binary, no parse: 1.89 / 2.36) |
| Spike binary, stripped, vs no parser (547,016 B) | +491 KB | +1,490 KB | +283 KB | 0 |
| Clean release build of the spike, vs no parser (3.0 s) | +3.8 s | +1.1 s | +0.8 s | 0 |
| Crates new to `loom-daemon`'s `Cargo.lock` | 21 (incl. proc-macros `bon`, `darling`, `peg-macros`, `cached`) | 4 (`tree-sitter`, `-bash`, `-language`, `streaming-iterator`) | 2 (`conch-parser`, `void`) | 0 |
| loom-daemon release binary delta (stripped 63.6 MB at `ef8a3885a`) | **+421 KB** stripped (+521 KB unstripped) | +1,455 KB stripped (+1,476 KB) | not checked | 0 |
| loom-daemon incremental release rebuild after adding it | 181 s (main: 200 s cold) | 172 s | not checked | n/a |
| Builds for `x86_64-unknown-linux-gnu` (cross `cargo check` from macOS) | yes (pure Rust) | needs a C cross compiler (`parser.c`, `scanner.c`); native Linux builds already compile C for jemalloc | yes | yes |
| Native Linux build and latency | not checked | not checked | not checked | not checked |

Sources: crates.io API for versions, dates and licences; `gh api repos/<owner>/<repo>`
for commit dates and archive status; every other cell from
`guard-parser-spike corpus|cold` and `measure-size.sh` / `measure-daemon-delta.sh`
on the spike branch. Latency is per call over 20 passes of the whole corpus
(passes, not repeats, so brush's 64-entry tokenizer and word caches miss, as
they would in a fresh hook process).

#### The constructs the epic names

| Construct (probe) | brush | tree-sitter | conch | `lex.rs` |
|---|---|---|---|---|
| ANSI-C `$'a\'b'` before a write (p002–p004) | ok | ok | parse error | wrong |
| Heredoc fed to `bash` in a case arm (p005) | ok | ok | parses | wrong |
| Heredoc captured by `$( )` / backtick assignment (p007, p008) | ok | ok | parses | wrong |
| Heredoc into `>(bash)` (p009) | ok | ok | parse error | wrong |
| Two heredocs on one command (p015) | ok | **parse error** | parses | wrong |
| Unquoted heredoc whose body runs `$( … )` (p010) | ok | ok | parses | wrong |
| Same, the `$( )` holding an unparenthesized `case` (p011) | **nested parse error** (detected) | ok | parses | wrong |
| Heredoc whose opener ends in a dangling pipe (p069) | ok | **wrong command list, no error flag** | parses | wrong |
| `time ! LC_ALL=C bash <<EOF` (p050) | ok | **sees only `time`, no error flag** | parses | wrong |
| `env -C`, `sudo --chdir=`, `timeout 5 env -C` (p019–p021) | ok (argv exposed; launcher semantics are the guard's) | ok | parses | ok |
| `cd -L -P -- dir`, redirect before `cd`, `cd` in subshell/group (p022–p025) | ok | ok | parses | partly wrong |
| `pushd` / `popd > file` (p026, p027) | ok | ok | parses | wrong (no redirects) |
| Glued redirects `>&file`, `>\|`, `<>`, `&>`, `{fd}>`, `X=a>file cmd` (p028–p036) | ok | `3<>` parse error, rest ok | `>&`/`<<<` parse errors | wrong (no redirects) |
| Backticks, escaped and quoted separators, comments (p037–p044) | ok | ok | parses | partly wrong |
| Process substitution, extglob, `\|&` (p047, p048, p061, p063) | ok | extglob parse error | parse errors | wrong |

What the AST exposes, by guard need:

- **brush-parser**: command word and argv (`SimpleCommand`), assignments
  (`Assignment`, scalar or array), every redirect with its operator
  (`IoFileRedirectKind`: `>`, `>>`, `>|`, `<>`, `>&`, `<&`, plus `&>`/`&>>` and
  here-strings) and target (file, fd, duplicate or process substitution),
  heredocs with the body text and `requires_expansion` (false exactly when the
  delimiter was quoted), subshell / brace group / `case` / `if` / loops /
  functions / coprocesses. Words are raw text; `word::parse` splits one into
  pieces, and a command substitution piece is raw text parsed again. That is
  the shell's own two-level model, so nested commands come out with the same
  walker.
- **tree-sitter-bash**: the same facts in one concrete syntax tree, including
  the body of `$( )`. Syntax errors are `ERROR`/`MISSING` nodes inside a tree
  that always exists, so the guard must check `has_error()`, and the two
  misparses above carry no such node.
- **conch-parser**: a builder-generic AST; no extractor was written because the
  crate is archived and fails on ANSI-C quoting, process substitution, `>&`,
  `|&`, here-strings and arrays.
- **`lex.rs`** (`loom-daemon/src/cargo_target_guard/lex.rs`): splits simple
  commands into quote-removed words, keeps `$( )` and backtick spans as opaque
  words, and *drops* redirect targets and heredoc bodies by design. It cannot
  fail, so it can never say "I did not understand this". It is the right size
  for the cargo target-dir rule, and the wrong seed for the guard: growing it
  to report redirects, heredocs and nested commands is the bash guard's
  treadmill again, in Rust.

#### Why each other option is rejected

- **tree-sitter-bash**: it silently misreads two guard-relevant shapes (a
  heredoc before a dangling pipe; `time !` before an assignment and a shell),
  rejects 45 commands bash runs (two heredocs on one command, `3<>`, a quote
  inside backticks, `c$()d`, a heredoc body containing `\$(`), its grammar had
  no release in a year, and it adds C in the hook's process and 1.5 MB.
- **conch-parser**: archived upstream, last release 2019, 97 false rejections.
- **Own grammar / extend `lex.rs`**: never reports what it did not understand,
  scores 110 of 282 probe cells, and recreates the maintenance load the epic
  exists to end.

#### Known brush gaps (all loud: an error, never a wrong tree, in this corpus)

12 false rejections: `select` loops (3), a `{fd}>` redirect after a function
body (3), `&> >(…)` (1), and unterminated heredocs (5, which bash runs with a
warning). One nested error: an unparenthesized `case` pattern inside `$( )`.
These are upstream issues to file against `reubeno/brush`, and in the meantime
they fall under §2.

### 2. What the guard does with what it cannot resolve: log, then allow

Every decision carries a **parse status**: `understood`, or the class below.
For each class the guard records a verdict record (§5) and allows, unless a
rule has been promoted on evidence for that class. During shadow mode the Bash
guard stays the enforcer: a rule in the Rust guard, ported or new, records the
verdict it *would* have given on the facts the parser resolved, and enforces
nothing until it is promoted (§5).

| Class | Example | Tier: catastrophic | Write confinement | Primary-checkout mutation | rm / force-op / stash scope |
|---|---|---|---|---|---|
| Top-level parse error | `select` loop, unterminated quote | log, allow. Whether bash runs the input is a separate question: a true syntax error stops it, but valid bash that brush rejects (`select`, unterminated heredoc) may still run to the end. The guard does not rely on either | same | same | same |
| Nested parse error (`$( )`, backticks, heredoc fed to a shell) | `$(case a in a) …)` | log, allow; outer command judged normally | same | same | same |
| `eval` / `source` / `bash -c` of a computed string | `eval "$X"` | log, allow | log, allow | log, allow | log, allow |
| Unresolved variable or substitution in a target | `cat > "$OUT/f"` | log, allow | log, allow | log, allow | log, allow |
| Unknown launcher option that may change cwd | `foo --workdir x rm …` | log, allow | log, allow | log, allow | log, allow |
| Syntax the guard does not model | arithmetic side effects, `coproc` fd use | log, allow | log, allow | log, allow | log, allow |
| Anything unlisted | | log, allow | log, allow | log, allow | log, allow |

Promotion of a class or rule to `ask`/`deny` needs the evidence the addendum on
#17177 sets out (reviewed would-block samples), and is a change to the rule's
record, not to this table. `ask` stays rare: a headless run cannot answer it.

### 3. Hook contract to keep

From `defaults/hooks/guard-destructive-generic.sh` (line numbers here are at
`e40c00e3f` and drift; the `deny()`, `trap … ERR` and `_MASKER_FAILED`
markers do not) and `defaults/scripts/tests/test-guard-hook-schema.sh`:

- **Input**: one JSON object on stdin; the guard reads `.tool_input.command`
  and `.cwd` (and `.session_id`, as `guard-loom-workflow.sh` does for the
  cargo rule). Missing or empty command → allow.
- **Allow**: no output, exit 0.
- **Deny / ask**: exactly one JSON object on stdout,
  `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny"|"ask","permissionDecisionReason":"…"}}`,
  exit 0. `hookEventName` is required (#3550: without it Claude Code discards
  the decision). The reason carries the rule's toggle hint, as `toggle_hint_for_tag` adds today.
- **Never fail the call**: the bash guard has two internal-failure paths, and
  neither exits non-zero, because a non-zero exit becomes a "PreToolUse:Bash
  hook error" that the harness retries. An unexpected error trips the `ERR`
  trap (line 241), which logs and allows with exit 0. A failed analysis pass
  (an awk masker that exits without output) is recorded and, at the end of the
  hook, becomes a `masker-failed` **deny** with exit 0 (#16331, lines
  16419–16426). The Rust guard keeps the distinction: an internal analysis
  failure is not the same as valid syntax the parser does not support. The
  latter is a §2 class (log, allow); what the former does is decided in the
  slice that writes the guard.
- **Configuration**: the same `guards.*` keys in `.loom/config.json` and the
  same `LOOM_*` environment overrides, with the same precedence.
- **Tiers**: catastrophic (deny), write confinement, primary-checkout mutation,
  rm / force-op / stash scope, and ask. The decision log line
  (`guards.decisionLog`, `{ts, decision, pattern, tier, command(redacted)}`)
  keeps working until the verdict record replaces it.

### 4. Host and latency budget

- **Code** lives in its own repository,
  [`2AMLogic/loom-guard`](https://github.com/2AMLogic/loom-guard) (operator,
  2026-12-07: the home #8570's extraction design was waiting for). It is a
  pure library crate, with the parser behind the adapter from §1, plus a small
  `loom-guard` hook binary. Loom and Repo Skills each consume it as needed:
  `loom-daemon` pins the crate to a `loom-guard` tag and links it, and Repo
  Skills (no Loom) runs the standalone binary. The crate records nothing; the
  caller records the verdict (§5).
- **Entry point in Loom**: a `loom-daemon guard bash` subcommand that is
  dispatched **before** the tokio runtime starts, and that writes the
  `guard.verdict` span. `loom-tools` (#12708, landed under #12938) exists
  today, but as a second `[[bin]]` of the `loom-daemon` crate
  (`loom-daemon/src/bin/loom_tools.rs`), not as a separate crate. Its entry
  point is a plain `fn main()` with no tokio runtime and no jemalloc reader, so
  it has the property this section's latency analysis is built around. It is
  a tools-only install (`scripts/install/provision-tools.sh`), whereas
  `loom-daemon` is installed on every host, so `loom-daemon guard bash` stays
  the entry point. The guard links the same crate from either binary, so the
  host can change without touching the guard. Slice 3 should measure
  `loom-tools` under the same harness before deciding whether the
  `loom-guard` binary fallback below is needed on Loom hosts at all.
- **Budget**: hook wall time, fresh process with stdin JSON included, p99
  **≤ 5 ms on a Linux fleet host**, over the parity corpus (#17181), measured
  the way the spike's `cold` mode does it. Parsing is not the constraint: 14 µs
  p99 in process, and the spike's spawn-plus-parse is indistinguishable from
  its spawn alone. Process start is.
- **Measured risk**: on the Mac, today's installed `loom-daemon --version`
  (77 MB; `main` starts the tokio runtime and the jemalloc reader before any
  dispatch) takes 8.6 ms p50 and `loom-daemon cargo-target-dir guard` 8.4 ms,
  against 2.6 ms for `/usr/bin/true` in the same Python harness. A release
  loom-daemon with brush linked, parsing in `main` before `--version`: 7.5 ms
  p50 / 9.2 ms p99, against 3.2 / 3.7 ms for the spike binary doing the same
  parse. So the daemon binary costs about 4 to 5 ms before the guard does
  anything. If the pre-runtime dispatch still misses
  the budget on Linux, the fallback is the `loom-guard`
  repo's own small binary, which hooks run directly while `loom-daemon` records
  the verdict out of band. Either is an order of magnitude under the
  bash guard's 37–291 ms.

### 5. Verdict record and log-only mode

One record per decision, including allows that matched a rule in log-only mode
and allows with a non-`understood` parse status:

- `verdict` (`allow` | `ask` | `deny`), `enforced` (false in log-only),
  `tier`, `rule_id`, `parse_status` (`understood` or a §2 class),
  `construct_class` (the node kind that was not resolved), `harness`, `role`,
  `repo`, `step_id`, `command_sha256`, `parse_us`.
- **Never** the raw command, a path or an argument: commands can carry secrets.
- **Transport**: the hook appends the record through the trace journal API,
  `Journal::for_context(&file).append_completed(span)`, as `cargo_target_guard`
  does for `guard.cargo_target_dir.denied`. `LOOM_TRACE_CONTEXT_FILE` names a
  JSON context document, not the journal: the journal is the sibling `.jsonl`
  that `for_context` derives, and appending a verdict to the document itself
  would break later context reads. The daemon drains the journal to OTLP.
  Relaying it out of a session container is work for the transport slice;
  #17102 copies the pick journal specifically. No CLI emitter.
- **Every rule starts in shadow mode, ported rules included.** The Bash guard
  keeps enforcing. The Rust guard records what each rule would have decided
  (`enforced` false). A rule is enforced only after its recorded samples have
  been reviewed (slice 4 shows the would-block rate), per the evidence the
  addendum on #17177 requires.

Named here, specified later: the workaround signal (addendum item 2) and the
weekly per-rule review query (addendum item 4) are follow-up slices after
shadow mode. OS-level confinement (read-only mounts, Landlock) is the better
home for write confinement and is already its own track (#17182, #17185,
#17187); this guard does not design it.

## Consequences

### Positive

- A shell grammar replaces hand tokenizing: 280 of 282 probe cells right, and
  the two misses are reported as errors rather than as wrong facts.
- Unknown constructs become log records instead of PRs: the treadmill ends,
  and the records show which classes matter.
- Hook cost falls from tens or hundreds of milliseconds to a few.
- The parser is swappable at one adapter module.

### Negative

- brush-parser is a 0.x crate with one main author, and 0.5.0 shipped a
  migration guide: breaking releases are routine. Pin exactly; upgrade by PR
  with the parity corpus green.
- 21 crates new to `loom-daemon`, several of them proc-macros
  (`bon`, `darling`, `peg-macros`, `cached`): +3.8 s clean build in the spike
  and a larger supply-chain surface for `cargo deny` to watch.
- brush's own gaps (`select`, `{fd}>` after a function body, `case` inside
  `$( )`) become logged allows, not denies, until fixed upstream.
- The latency budget depends on a pre-runtime dispatch that is not measured
  yet.

## Alternatives Considered

- **tree-sitter-bash**: fewer new crates and error-tolerant trees, but silent
  misparses on guard-relevant shapes, more false rejections, a stale grammar
  and C in the hook. Kept as the fallback the adapter makes cheap.
- **conch-parser**: archived; rejected.
- **Own grammar module, seeded from `lex.rs`**: rejected; see §1.
- **Fail closed (`ask`) on every unresolved construct** (the epic's original
  requirement 2): rejected in session on #17177; an `ask` is unanswerable
  headless and every deny costs a step (116 `guard_refused` steps in 24 h).
- **Shell out to `bash -n`** or embed a real bash: checks syntax only and
  exposes no tree; rejected.

## References

- Epic #17177 and its 2026-12-07 comments (telemetry addendum; in-session
  log-and-allow decision); slice issues #17179, #17181
- #12708 (`loom-tools`), #17102 (pick-journal relay), #3550 (hook schema),
  #17182 / #17185 / #17187 (Landlock confinement)
- `loom-daemon/src/cargo_target_guard.rs`, `…/cargo_target_guard/lex.rs`
- Spike: branch `spike/17177-parser` at `a48edfe54`, `examples/guard-parser-spike/`
  (`guard-parser-spike corpus corpus/corpus.json 20` and `… cold … 300`)
- <https://github.com/reubeno/brush>, <https://github.com/tree-sitter/tree-sitter-bash>,
  <https://github.com/ipetkov/conch-parser>
