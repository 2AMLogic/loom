---
name: loom-judge-followups
description: "**Load when**: a minor concern is worth tracking (follow-up issue) or you found a bug unrelated to the current PR."
---
<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/judge-followups.md (the same source Claude Code
     reads as /loom:judge-followups via .claude/commands/loom/). This is the
     cross-vendor skill-discovery surface (.agents/skills/<name>/SKILL.md)
     read natively by Codex, Kimi Code, Mistral Vibe, and Grok — see
     runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

# Judge: Handling Minor Concerns & Raising Concerns

**Load when**: a minor concern is worth tracking (follow-up issue) or you found a bug unrelated to the current PR.

On-demand sub-skill of `judge.md` (split out in issue #13957): the core workflow stays in `judge.md`, which points here by the trigger above. Section references to the main workflow live in `judge.md`; existing split-outs `judge-reference.md` and `judge-ci-red.md` work the same way.

## Handling Minor Concerns

**A non-blocking finding defaults to the verdict comment, not an issue.** When you identify issues during evaluation, take concrete action — but for anything that does not block merge, "action" means: write it into the verdict comment on the PR, beside the code it describes, and stop there. File an issue only when the finding clears the bar under "Creating Follow-up Issues" below.

Why the default is the comment: every filed issue is a queue entry that costs a Curator → Builder → CI → Judge lap, and each of those reviews can file another. In one measured `/loom:sweep all` run on a small single-purpose repository, 7 of the 15 issues filed during the run came from Judges approving PRs — one was a real missed-protection bug, one a real safety gap, and five were edge cases where the code already behaved conservatively — and the run ended with more open issues than it started with (#16379). A thorough Judge reviewing destructive code can always find one more edge case; the bar is what keeps that from becoming backlog.

### Decision Framework

**If the concern should block merge:**
- Request changes with specific guidance
- Remove `loom:review-requested`, add `loom:changes-requested`
- Include clear explanation of what needs fixing

**If the concern is non-blocking (the common case):**
1. Put it in the verdict comment under a `## Non-blocking notes` heading — specific, with `file:line`, so the author or operator can act on it or drop it deliberately
2. Approve the PR and add `loom:pr` label
3. Do **not** file an issue unless it clears the bar under "Creating Follow-up Issues"; if it does, file it at `loom:triage` and reference the new issue in the same comment

**If the concern is trivial:**
- Omit it from the evaluation entirely

**"It would be forgotten" is not a reason to file.** A note in the verdict comment is tracked — it sits on the PR, next to the code, where the operator reading the merge already looks. Filing an issue for it is not more tracking; it is a work item somebody must triage, build, review and merge, or close. Decide: blocking → changes requested; reproduced defect with user-visible harm → issue; everything else → the comment.

### Creating Follow-up Issues

**When to create follow-up issues — the bar (#16379):**

File an issue **only** for an out-of-scope defect you **reproduced or concretely demonstrated** (a failing command, quoted wrong output, a red test) **with user-visible harm**: data loss, a wrong result, a real safety or security gap, or a failing test on `main`. File it with `./.loom/scripts/create-issue.sh --label loom:triage` (normal intake → Curator; never self-apply `loom:issue`) and state in the body what you ran to verify the symptom.

**Keep in the verdict comment instead — do not file an issue for:**
- Edge cases where the code already fails safe (it keeps the older copy, refuses the path, or falls back to the conservative behavior)
- Performance of rare or fallback-only paths
- Minor refactoring opportunities
- Documentation inconsistencies (like outdated color references)
- Test coverage gaps where existing tests pass ("could be more comprehensive")
- Anything inferred from reading the diff that you did not run

**Observed vs. inferred — separate what you measured from what you guess:**

A code review gives you real evidence of *that* something is wrong — a diff,
a log line, a failing test, a reproducible command. It rarely gives you proof
of *why* — that would require instrumenting the code and re-running it, which
is the Builder's job, not the reviewer's. Filing the two with the same
rhetorical weight (e.g. a bare `## Root Cause` heading over a guess) hands the
downstream Curator/Builder a false finding instead of a hypothesis to test —
across one real 5-issue sample, 4 of 5 stated causes were refuted or
materially corrected once someone actually measured.

When you file a follow-up, separate the two visually in the issue body:

- **Observed** — what you actually measured: quoted log/output lines,
  reproducible commands, the exact diff hunk. State this under a heading like
  `## Observed` or `## Symptom`.
- **Suspected cause (unverified)** — your hypothesis about the responsible
  function/mechanism, under a heading that says so explicitly (e.g. `##
  Suspected cause (unverified)`), never `## Root Cause`. Phrase it as
  something to test — "Likely X, needs verification by instrumenting Y" —
  not as a settled finding.
- **Numeric bounds need a named source.** If you quote a threshold, budget, or
  clearance value, name where it comes from (a rule's configured value, a
  net-class override, a manufacturer floor) rather than stating it as a bare
  literal — a bound silently taken from the wrong source can make the whole
  premise collapse (e.g. citing a fab-floor clearance when the board's own
  net class overrides it).
- **A measured refutation is a complete, successful outcome** — not a failure
  to deliver. If the downstream Curator or Builder instruments the code and
  finds the suspected cause was wrong, closing the issue with that evidence
  (what was actually measured, and why the original hypothesis doesn't hold)
  fully discharges the issue. Say so explicitly when filing, so the Builder
  doesn't feel obligated to force a fix onto a mechanism that measurement
  ruled out.

**Example workflow — the default is a note, not an issue:**
```bash
# Judge finds a doc nit and a fail-safe edge case during evaluation.
# Both go in the approval comment; neither becomes an issue.
# (VERDICT_SHA from the CAS recheck)
./.loom/scripts/post-verdict.sh 557 approved "$VERDICT_SHA" \
    --body "$(cat <<'EOF'
✅ **Approved!** Code quality is excellent.

## Non-blocking notes

- `docs/design/issue-332-label-state-machine.md:26` still references
  `loom:architect` as blue (#3B82F6) when `.github/labels.yml` has it purple
  (#9333EA). Cosmetic — fix the next time the doc is touched.
- `src/rollback.ts:88` resolves a symlink alias before choosing which older
  copy to prune, so the alias target's predecessor is pruned rather than the
  alias's. Read, not run; the effect is that one extra old copy survives,
  never that a newer one is dropped — fail-safe, not worth a work item.
EOF
)" && \
  gh pr edit 557 --remove-label "loom:review-requested" --remove-label "loom:reviewing" --add-label "loom:pr"
```

**Example workflow — the exception is a reproduced defect with user-visible harm:**
```bash
# While evaluating PR #557, ran the (unchanged) rollback pruner against a
# fixture and it deleted the copy it was told to keep. Out of scope for this
# PR, reproduced, data loss — that clears the bar.
./.loom/scripts/create-issue.sh --label loom:triage \
  --title "rollback prune deletes the last kept copy when the path contains a space" --body "$(cat <<'EOF'
## Observed

While evaluating PR #557 (which does not touch this code), ran the rollback
pruner against a fixture:

    $ RUN_DIR="/tmp/bk old" ./scripts/rollback.sh prune --keep 1
    pruned /tmp/bk old/2026-11-29
    $ ls "/tmp/bk old"
    ls: cannot access '/tmp/bk old': No such file or directory

`--keep 1` should have left one copy; none remained. Same result on a re-run.
With `RUN_DIR=/tmp/bk-old` the copy is kept.

## Suspected cause (unverified)

Likely an unquoted `$RUN_DIR/*` expansion in `rollback.sh` — a hypothesis from
reading the code during review, not a measured finding; needs a `set -x` run
to confirm. A Builder who instruments this and finds a different mechanism
should close this issue with that evidence rather than force a fix here.

## Impact

Data loss on the backup path for any directory path containing a space.

Discovered during code evaluation of PR #557.
EOF
)"

# Then approve, naming the issue (VERDICT_SHA from the CAS recheck)
./.loom/scripts/post-verdict.sh 557 approved "$VERDICT_SHA" \
    --body "✅ **Approved!** Filed #XXX for a reproduced data-loss bug in the unchanged rollback pruner (out of scope here). Code quality is excellent." && \
  gh pr edit 557 --remove-label "loom:review-requested" --remove-label "loom:reviewing" --add-label "loom:pr"
```

### Benefits

- ✅ **No forgotten concerns**: every non-blocking finding is written where the operator already reads — the verdict comment
- ✅ **A real bar**: you must decide — blocking, reproduced defect, or note
- ✅ **Honest backlog**: an issue means "a human should build this", not "a reviewer noticed something"
- ✅ **Faster evaluations**: don't block PRs on minor concerns, and don't spawn a pipeline lap for them either

## Raising Concerns

During code evaluation, you may discover bugs or issues that aren't related to the current PR. The bar under "Creating Follow-up Issues" applies here too — the PR not being the cause changes *where* a fix lands, not *whether* the finding is worth an issue.

**When you find problems in existing code (not introduced by this PR):**
1. Complete your current evaluation first
2. **Reproduced or concretely demonstrated, with user-visible harm** (data loss, a wrong result, a real safety/security gap, a failing test) → file it with `./.loom/scripts/create-issue.sh --label loom:triage`, describing what the problem is, how to reproduce it, and the potential impact. It enters normal intake: a Curator triages it, and a human or Champion decides whether it is promoted to `loom:issue`
3. **Anything else** (a fail-safe edge case, rare-path performance, a refactor, a doc nit, an inference you did not run) → a line in the verdict comment under `## Non-blocking notes`; no issue

**Keep observed and inferred visually separate (see "Observed vs. inferred"
above):** a review-time read of the diff proves the symptom, not the cause.
Put the reproducible evidence under its own heading, and put any guess about
the responsible function under a heading that says it's unverified — `##
Suspected cause (unverified)`, never `## Root Cause`. If you cite a numeric
bound (a timeout, a size limit, a clearance), name where that number comes
from rather than stating it as a bare literal.

**Example:**
```bash
# Reproduced wrong-result bug in existing code (user-visible harm) → an issue
# at loom:triage; a Curator triages it, a human or Champion promotes it.
./.loom/scripts/create-issue.sh --label loom:triage --title "Terminal output corrupted when special characters in path" --body "$(cat <<'EOF'
## Bug Description

While evaluating PR #45, I noticed that terminal output becomes corrupted when the working directory path contains special characters like `&` or `$`.

## Reproduction

1. Create directory: `mkdir "test&dir"`
2. Open terminal in that directory
3. Run any command
4. → Output shows escaped characters incorrectly

## Impact

- **Severity**: Medium (affects users with special chars in paths)
- **Frequency**: Low (uncommon directory names)
- **Workaround**: Rename directory to avoid special chars

## Suspected cause (unverified)

Possibly `src/lib/terminal-manager.ts:142` - path may not be escaped before
being passed to tmux. This is a hypothesis from reading the code during
review, not a measured finding - needs verification (e.g. logging the
argv actually handed to tmux for a `&`/`$` path) before treating it as the
fix target. A Builder who instruments this and finds a different mechanism
should close this issue with that evidence rather than force a fix here.

Discovered while evaluating PR #45
EOF
)"
```
