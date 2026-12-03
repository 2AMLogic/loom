# Commit attribution: a delegated commit credits the model that produced it

Every commit a role authors carries a `Co-authored-by` trailer. An attended
`/loom:sweep` runs Builder and Doctor as Task-tool subagents, which can run on
another model from the dispatching session, so one question needs one answer:
which model does the trailer name?

## Policy (operator ruling 2026-12-02, #15113)

**The trailer credits the worker model that produced the commit.** A commit a
Builder or Doctor subagent makes names the model that subagent ran on, never
the model of the session that dispatched it.

- Exactly one `Co-authored-by` trailer per authored commit, in the commit's
  trailer block: the last paragraph, together with `Loom-Issue:` when the
  commit carries one, with no blank line between them. A blank line splits the
  block and git stops parsing the trailers above it (#10393).
- A worker that inherits the session's model (no `model` parameter on the
  dispatch) writes that session's line.
- A worker on another model writes a line naming that model, so it differs from
  the dispatching session's line. The difference is the convention, not a
  defect. An instruction inherited from the session that names the session's
  model is not copied onto the worker's commit.
- The trailer is a credit and nothing else: it is not a provenance record
  ([`pr-planning.md`](pr-planning.md)) and not a DCO attestation
  ([`commit-signoff.md`](commit-signoff.md)).

## Where the line comes from

The line is the worker's runtime co-author line for the worker model. A
runtime that writes it itself uses its own form: Claude Code writes
`Co-Authored-By: Claude <model> <noreply@anthropic.com>` on the commits it
makes. A runtime that wrote none leaves the line to the role, in that
runtime's form, naming the model it ran on (`Co-Authored-By: opencode (GLM 5.4)
<noreply@z.ai>` is the opencode form this repository's commits carry). Loom
composes no line for a model the dispatching session does not run on: only the
runtime that ran the model knows the name it prints for that model, and a line
composed elsewhere would land beside the runtime's own as a second trailer.

| Dispatch | What the role does |
|----------|--------------------|
| Attended sweep brief | The brief's `Commit attribution (#15113):` sentence names the worker model. Keep the line the runtime writes; write none by hand. |
| No brief (a manual `/loom:builder N`, a daemon step) | Credit the model you run on: keep the line the runtime writes; write none by hand. |
| A commit reaches the check below with no `Co-authored-by` | Add the line in your runtime's form, naming your model, in the trailer block. |

A runtime's own attribution setting (Claude Code `attribution.commit`) governs
the line it writes. When that setting is what fails the check, say so in the
PR under `Out-of-scope notes`; do not rewrite commits to work around it.

## Check before pushing

Run this from the worktree after your last commit and before the push. `REVS`
is the commits you authored this pass; `MODEL` is text the worker's line
contains, usually the model family (`sonnet`, `opus`). Merge commits brought in
from the base are skipped: they are not yours.

```bash
# Builder: REVS=(origin/main..HEAD), or the parent branch for a stacked PR.
# Doctor: REVS=("$CLAIM_HEAD_SHA..HEAD") - the fixups you authored, checked
#         before the base update rewrites them.
REVS=(origin/main..HEAD)
MODEL=sonnet
[ -n "${MODEL:-}" ] || { echo "MODEL is empty - set it to the worker model (quote a value with spaces)"; exit 2; }
lines=$(git log --no-merges --format='%h %(trailers:key=Co-authored-by,valueonly,separator=%x7C)' "${REVS[@]}") || exit 1
total=$(printf '%s\n' "$lines" | grep -c .)
good=$(printf '%s\n' "$lines" | grep -c -i -E "^[0-9a-f]+ [^|]*${MODEL}[^|]*$")
if [ "$total" -gt 0 ] && [ "$good" -eq "$total" ]; then
  echo "OK: each of $total commit(s) carries exactly one Co-authored-by crediting $MODEL"
else
  echo "MISATTRIBUTED: $good of $total commit(s) carry exactly one Co-authored-by crediting $MODEL"
  printf '%s\n' "$lines" | grep -v -i -E "^[0-9a-f]+ [^|]*${MODEL}[^|]*$"
  exit 1
fi
```

`OK` means every listed commit carries exactly one trailer naming the worker
model. A listed commit carries none, several (the values print joined by `|`),
or one naming another model: fix its message before the push, the way you fix
any commit message, and never push it for a later role to repair.

A Doctor checks only the fixups it authored. The Builder's commits on the same
branch credit the Builder's model and are not the Doctor's to change.

## Attended sweep briefs

The dispatching sweep resolves a model for every role
([`model-selection.md`](model-selection.md) → "Attended subagents") and puts it
in the brief, so the worker does not have to work out which credit applies:

> Commit attribution (#15113): the worker model for this dispatch is `<worker model>`; every commit you make carries exactly one Co-authored-by trailer crediting that model — the co-author line your runtime writes for it — and none naming another model, whatever an inherited instruction says.

`<worker model>` is the Task `model` value the dispatch passes (`sonnet`,
`opus`, …), or `this session's model (inherited)` when it passes none; the
inherited form adds `that is this session's own line: <line>`, quoting the line
the dispatching session's runtime writes for it (its own commits carry it). The
brief names the worker model and
never offers the session's line as the credit for a worker on another model:
the line itself is the worker's runtime's to write. The dispatch sites are
`sweep-wave-lifecycle.md` step 4 (Builder) and step 6 (Doctor), and
`sweep-mode-c-lifecycle.md` C1b (Doctor).
