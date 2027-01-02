# Champion common utilities: why the rules read as they do

History for `champion-common.md` (under `.claude/commands/loom/`): the incidents, the rejected alternatives and the explanations behind its rules, moved out of the prompt in #17878 so that a Champion pass loads rules, commands and markers only. No role loads this file, and nothing here modifies a rule in the prompt: where the two differ, the prompt is right.

Each section quotes the prompt as it read before the cut, under the heading it came from. Where a paragraph mixed a rule with its history, the history left and the rule stayed in the prompt in shorter form, so a quotation shows the whole paragraph as it was, rule included. A comment block inside fenced code is quoted whole when any of its lines changed.

The original cut preserved the executable lines. During review, a native sub-issues timeout was found to look like an empty list, and a 404 error body could corrupt the counts. Discovery now discards the body of a first-page 404 and marks other failed or unreadable native responses incomplete. Step 2 requires complete containment discovery, zero open children and a positive closed count before releasing a dependent (#10935). The weak search contributes only to the full discovery check in Step 0.

A bare file name below (`champion-common.md`, `champion-epic.md`, `champion-pr-merge.md`, `champion-epic-standdown.md`) is relative to `defaults/.claude/commands/loom/` in the Loom repository. The source prompt is [champion-common.md](https://github.com/2AMLogic/loom/blob/main/defaults/.claude/commands/loom/champion-common.md).

The Completion Report, Safety Mechanisms, Autonomous Operation, Label Workflow Integration and Notes sections are not quoted: they are unchanged in this cut.

## Epic-Aware Blocker Check (#5211)

The two opening paragraphs are now one, before Step 1. The incident (example-org/downstream-repo#101 against example-org/tool-repo#202, the cycle of #5213) is kept only here; the rule stays in the prompt: any "Blocked by" / "Depends on" / "Requires" reference to an issue carrying `loom:epic` runs this check, never a bare `state == OPEN` read, in each of the three callers named.

> **Problem this section fixes**: every "Blocked by / Depends on / Requires #N" check elsewhere in Champion (`champion-issue-promo.md`'s Technical Feasibility criterion, `champion-epic.md`'s phase-creation gate, `champion-pr-merge.md`'s Step 5 unblock scan) reduces the referenced issue to one boolean: `state == OPEN` means still blocked. That is correct for an ordinary issue and silently wrong for an **epic** — an epic can sit `OPEN` for months after every one of its capability/implementation children has closed and the feature has shipped, simply because nobody ran `champion-epic.md`'s "Epic Completion" step to close it. A dependent that cites that epic as a blocker then reads as blocked forever. This happened to example-org/downstream-repo#101 against example-org/tool-repo#202 (14/15 children closed, epic still open) across two passes, compounding into a **cross-repo** deadlock (the cycle: #5213).
> 
> **Any Champion workflow that encounters a "Blocked by #N" / "Depends on #N" / "Requires #N" style reference to another issue must run this check** — not a bare `state == OPEN` read — whenever the referenced issue carries `loom:epic`. This works without `LOOM_EPIC_SUPERVISOR` being enabled anywhere (that daemon mechanism only reconciles epics inside its own registered workspace and cannot see across repos — see [`daemon-reference.md`'s "Epic supervisor"](https://github.com/2AMLogic/loom/blob/main/defaults/docs/daemon-reference.md#epic-supervisor-3842) section for how the two complement each other).

### Step 1 — parse the reference (cross-repo aware)

The comment above `parse_blocker_ref` is unchanged. The four comment paragraphs that stood before `extract_blocker_refs` are now two sentences of prose between the code blocks: stage 1 selects the whole line and stage 2 takes every reference on it; the `Part of` mask keys off the phrase, never the number; under-parsing is the highest-severity failure mode. The sibling parsers it was matched to (guide.md's `parse_dependencies`, sweep.md's `--auto-stack` detector, `warn-out-of-set-deps.sh`) and the Rust mirror (`loom-daemon/src/dep_classify/refs.rs`, `part_of_spans`) are recorded only here.

> Blocking references in this fleet are frequently cross-repo (the downstream-repo#101 → tool-repo#202 shape) — `owner/repo#N`, not just `#N` in the current repo. `gh issue view` does **not** accept the bare `owner/repo#N` positional form (`invalid issue format`) — it needs `-R owner/repo <N>` (or a full URL), so parsing must split the two:

Under *Step 1*, before `extract_blocker_refs() {`:

```bash
# Extraction from a body: generalizes champion-pr-merge.md Step 5's regex to
# ALSO capture an optional "owner/repo" prefix ahead of the "#N" (#5211) — the
# existing `grep -Eo "#[0-9]+" | grep -Eo "[0-9]+"` pipeline used elsewhere
# silently drops any repo prefix and misreads a cross-repo reference as
# same-repo, which is exactly wrong for the incident this section fixes.
#
# Two-stage shape (matches the sibling parsers guide.md's parse_dependencies,
# sweep.md's --auto-stack detector, and warn-out-of-set-deps.sh): stage 1
# selects the whole matching LINE (grep -E, no -o) containing the phrase;
# stage 2 extracts every ref (bare #N or owner/repo#N) found on that line.
# A single-stage `grep -Eo` anchored to the phrase AND its immediately
# following #N can only ever match one ref per phrase occurrence, silently
# dropping every other comma-separated ref on the same line (e.g.
# "Blocked by: #1 (x), #3 (y)" would yield only #1) — under-parsing here is
# the highest-severity failure mode (see champion-pr-merge.md Step 5's own
# comment on ALL_DEPS), so the two-stage shape is load-bearing, not stylistic.
#
# The sed stage between them is the #14732 parent-reference rule. A mixed
# line like "Part of #2. Depends on #4" passes the phrase gate via the real
# dependency, and the whole-line ref scan would yield BOTH numbers — reading
# the issue's PARENT as a blocker. That is how a phase child got walked into
# its parent's dependency cycle and routed to an operator for a loop it was
# not on. Masking the `Part of`-introduced reference before extraction keeps
# the rest of the line intact: the sed keys off the introducing phrase, never
# the number, so a parent genuinely declared again as a dependency
# ("Depends on #2 (parent). Part of #2") still counts — matching the Rust
# side (loom-daemon/src/dep_classify/refs.rs, part_of_spans).
#
# #14750 extends the mask to match that Rust side exactly: the phrase is
# matched case-insensitively (`PART OF #2` masks here too — the character
# classes spell it out because ERE sed has no (?i)), and the one bounded
# word `Epic` may sit between the phrase and the reference (`Part of Epic
# #2` is Loom's own generated vocabulary, written into every epic-phase
# issue by champion-epic.md / epic.md). No wider word run is admitted:
# "Part of issue #2" and "Part of the work tracked in #2" keep the
# established whole-line capture.
```

### Step 1.5 — discover an epic's children (marker-independent, #6516)

The opening paragraph, the two source notes and the two closing paragraphs are shorter. The strong row of the table is verbatim; the weak row keeps every rule (weak never affects Step 2, never closes an epic, and may only route Step 0 to an operator ask) in fewer words. What left is history: the marker-only form of the question, kicad-tools#5784, and the note that source (d)'s search is the same call that already returned prose references. The seven comment blocks inside `discover_epic_children` that changed are quoted below, whole, as they stood.

> The original form of Step 2 below asked one question — "which `loom:epic-phase` issues carry `<!-- loom:epic:N:phase:M -->` in their body?" — which sees **only** the children `champion-epic.md`'s Step 3 created itself. An epic decomposed any other way (the GitHub sub-issues UI, a hand-written task list, issues filed directly against the epic) has zero marker children and reads as `blocked-not-started` no matter how finished it is. That is the same class of blindness #5211 fixed one layer up, and it is what let a fully executed epic sit open for days (#6516).
> 
> | **Weak** (reference, not containment) | (d) issues whose title or body merely names `Epic #N` — including a `[Epic #N] Phase M`-titled child without the `loom:epic-phase` label, which the label listing of (a) can never return (#15861); `#N` cells in an epic-body table are deliberately **not** read at all (too loose to promote, #10935) | Never on its own — it may only route `champion-epic.md`'s Step 0 to an operator ask (a closed weak child makes a candidate low-confidence; any open one `WEAK_OPEN > 0` with `STRONG_OPEN == 0` routes Step 0 to that same ask, whether containment children are closed or absent), and it never affects Step 2 |
> 
> **Source (a) reads a title as well as a marker (#15856).** A phase issue filed directly — by the operator or another role — commonly carries the `loom:epic-phase` label and the title convention `[Epic #N] Phase M: …` but was never given the body marker. Marker-only discovery returned 0 closed children for kicad-tools#5784, whose four phase children carry the label and the title and no marker, so the finished epic read as `blocked-not-started`. The title match is **containment only because the label is required too**: source (a) lists `loom:epic-phase` issues, so a matching title without the label is never read *there*, and a title anyone can type never promotes itself. Such a child is not invisible, though: its title names `Epic #N`, so source (d) returns it as a **weak** reference (#15861), where an open one downgrades Step 0 to an operator ask and never lets the epic close. The match is anchored — the title must *start* with `[Epic #<full epic number>] Phase <digits>`, so `#12` never matches epic `#1`, a mid-title prose mention never matches, and `Phase 1A` / `Phase B` stay marker-only. Source (a) is reported as `phase-marker` in `EPIC_CHILD_SOURCES` whichever form matched; `champion-epic-standdown.md` carves on that token so "Phase Progression" keeps owning an epic whose phase children are identified by title.
> 
> **Source (d) searches titles as well as bodies (#15861).** `in:title,body` is a union, so it costs no extra read: the same `gh issue list --search` that already returned prose references now also returns a `[Epic #N] Phase M` child with no label. It is a phrase match on GitHub's own tokenizer, not the anchored rule of source (a) — a body's `**Epic**: #N` matches it too, and `Epic #12` does not match `Epic #123` — and its rows are not re-checked locally: a stray match can only add a weak child, never a strong one.

Under *Step 1.5*, source (a):

```bash
  # (a) phase children — the historical source (champion-epic.md Step 3):
  # `loom:epic-phase` issues carrying the phase marker OR an anchored
  # `[Epic #N] Phase M` title (#15856; the "Source (a) reads a title as well
  # as a marker" note above the function says why the label is required).
  # Every `gh issue list` below is fetched UNFILTERED and filtered locally with
  # jq: the truncation check must see the raw page, because a full page whose
  # marker matches are few would otherwise look short (#10935). Includes
  # loom:frozen children (discovery, not work).
```

Under *Step 1.5*, before the title test:

```bash
  # The title test rides the same page — no second API call. `^` anchors the
  # match to the start of the title and `\]` closes the parent number, so
  # `[Epic #12] …` never matches epic #1; `\b` ends the phase at a non-word
  # character, so `Phase 1A` is not a digits-only phase. A missing title key
  # reads as "" rather than aborting the filter (an aborted filter would drop
  # every marker child after it too). One issue is selected at most once, so a
  # child carrying both forms counts once.
```

Under *Step 1.5*, source (b):

```bash
  # (b) native sub-issues. 404s (→ `[]`) on forges/repos without the API, which
  # is a legitimate "no evidence", never "no children". Any OTHER failure (rate
  # limit, 5xx, network) is a failed read, not an empty list (#10935).
```

Under *Step 1.5*, source (c):

```bash
  # (c) same-repo task-list entries in the epic body ("- [ ] #123" / "- [x] #123").
  # Resolve each ref's state; cap the fan-out so a pathological body cannot burn
  # the API budget. The cap is never silent: refs beyond it mark discovery
  # incomplete (#10935).
```

Under *Step 1.5*, source (f):

```bash
  # (f) same-repo refs in the epic's own park record (park-record.md grammar:
  # `<!-- loom:park Blocked by: #N by=… -->`). Cross-repo refs are skipped here.
```

Under *Step 1.5*, source (e):

```bash
  # (e) `<!-- loom:parent #N -->` children. The search is a loose text match; the
  # jq select re-checks the exact marker so #12 never matches #123.
  # Search recall on an HTML comment is not guaranteed; `create-issue.sh --parent`
  # also files a native sub-issue link, so source (b) is the independent fallback.
```

Under *Step 1.5*, source (d):

```bash
  # (d) weak: references to this epic in a title or a body, no containment
  # claimed. `in:title,body` is a union (#15861): it also returns a
  # `[Epic #N] Phase M` child that carries no `loom:epic-phase` label, which
  # the label listing of source (a) can never see. The rows are not re-checked
  # locally — a stray match can only add a weak child.
```

> **An incomplete discovery is never evidence of completion (#10935).** Every source read ends in an explicit failure branch, never `|| echo '[]'`, so a failed read cannot masquerade as "no children". `EPIC_CHILD_DISCOVERY_COMPLETE=no` means the counts are a lower bound; `champion-epic.md` Step 0a then refuses a completion candidate. Source (c)'s `- [ ] #N` ref list is capped at 100 and a longer list sets the flag instead of truncating silently.
> 
> **A source finding nothing is never evidence of completion.** Every counter starts at 0, so "no children anywhere" is `STRONG_CLOSED == 0` and both callers must treat it as *undecomposed*, not *done* — the same reason `CLOSED_COUNT == 0` gates `blocked-not-started` below.

### Step 2 — classify the referenced blocker

Three comment blocks are shorter; the first (the `${GH_READ:-gh}` rationale) says the same thing in three lines. The two paragraphs after the code keep their rules: `CLOSED_COUNT == 0` gates `blocked-not-started`, and only `epic-complete-unpromoted` changes a caller's behavior. The clause about the acceptance criterion of #5211 ("must not weaken the correct common case") is only here.

Under *Step 2*, before `BLOCKER_JSON=`:

```bash
# BLOCKER_REPO / BLOCKER_NUM set by parse_blocker_ref above.
# Cached (${GH_READ:-gh}) — this classifies a dependency, it is not itself a
# merge/claim gate, so a cached read is fine. ${GH_READ:-gh} uses the caller's
# 30s-TTL cached reader when it has defined one (champion-pr-merge.md,
# champion-issue-promo.md) and falls back to plain `gh` otherwise — this file is
# shared, so it must not assume $GH_READ is always set.
```

Under *Step 2*, before `discover_epic_children`:

```bash
  # Walk EVERY phase's children, not just one — generalizes champion-epic.md's
  # "Detecting Phase Completion" (which deliberately scopes to a single PHASE
  # number for the "should I create phase N+1" question) to the "is this whole
  # epic's delivered capability done" question instead. Step 1.5's discovery is
  # also marker-independent, so an epic decomposed via sub-issues or a body task
  # list is classified on the same footing as one Champion decomposed itself
  # (#6516). Cached reads throughout (${GH_READ:-gh}) — a classification read,
  # same rationale as the BLOCKER_JSON read above.
```

Under *Step 2*, before `OPEN_COUNT=`:

```bash
  # STRONG (containment) counts only: a prose "Epic #N" mention must never be
  # able to make a blocker look delivered.
```

> `CLOSED_COUNT == 0` (not just `OPEN_COUNT == 0`) gates `blocked-not-started` — an epic that has never been decomposed has `OPEN_COUNT == 0` vacuously and must **not** be misread as complete. Widening discovery in Step 1.5 does not weaken that: a source that returns nothing contributes nothing, so an undecomposed epic still lands on `blocked-not-started` through every source at once.
> 
> **Only `epic-complete-unpromoted` changes any caller's behavior.** `blocked-not-started` and `blocked-in-progress` are the common, correct case — a caller keeps blocking on those exactly as it did before this check existed. This is what keeps AC "must not weaken the correct common case" true: this section adds a new outcome, it does not touch the existing ones.

### Step 3 — fingerprint the blocker's observed state (idempotency key)

The same rule in fewer words: key the marker to the blocker's own state, not the dependent's body.

> Key the marker to the **blocker's own state**, not the dependent's body — the dependent's text is typically unchanged for weeks while a cross-repo epic ships underneath it, so body-hash keying (as used elsewhere for unrevised-*proposal* detection, see `champion-issue-promo.md`'s "Concurrency Guard and Idempotency") would freeze on the wrong verdict forever if reused here: the thing that must change to unstick this check is the *blocker's* state, not the dependent's text (#5211).

### Step 4 — act on the classification (idempotent, bounded escalation)

The first paragraph now names `champion-pr-merge.md` Step 5 as a third caller, which the old text left implicit. Seven comment blocks are shorter, and the knob paragraph and the five invariants are reworded; each invariant keeps its rule, and the parenthetical about #4967's reason is only here.

> Only reached when `EPIC_BLOCK_STATE = "epic-complete-unpromoted"`. Run against the **dependent** issue/PR being evaluated in the current repo (`DEPENDENT_ISSUE`) — the caller (`champion-issue-promo.md` / `champion-epic.md`) sets this before invoking Step 4.

Under *Step 4*, before the `echo` in the first branch:

```bash
  # Stays unconditional HERE (#5664). champion-issue-promo.md's equivalent
  # short-circuit became conditional so a dependency-only escalation can
  # self-heal when its blocker closes; this one must not, because the escalation
  # it guards says "an epic looks complete but is still open" — that resolves
  # only by a human closing or promoting the epic, never on its own. An
  # un-escalation here would loop the same escalation forever.
```

Under *Step 4*, before `FLAG_COMMENT=`:

```bash
  # REST, not `gh issue view` — only the REST payload has the numeric comment
  # id the PATCH below needs (the `gh issue view --json comments` id is a
  # GraphQL node id and cannot be PATCHed). Same rationale as
  # champion-issue-promo.md's idempotency check.
```

Under *Step 4*, before `STREAK=`:

```bash
    # Same fingerprint seen before — read the streak this marker has already
    # recorded (the shape of the retired unrevised-skips counter, #4967).
```

Under *Step 4*, before the escalation `post-comment.sh` call:

```bash
      # Budget exhausted: this unchanged state has now been observed
      # LOOM_MAX_UNCHANGED_EPIC_BLOCK_EVALS times without the epic being
      # closed/promoted — escalate instead of tallying again.
```

Under *Step 4*, before the `if` that tallies in place:

```bash
      # Still within budget: tally the streak IN PLACE (PATCH, no new
      # comment/notification) and keep not-gating on this reference.
```

Under *Step 4*, before the first-flag `post-comment.sh` call:

```bash
    # First time seeing this exact fingerprint: flag it, but do not keep
    # gating on it — this is the mechanism AC #1/#2 (#5211) ask for.
```

Under *Step 4*, before `EPIC_FLAG_MARKER=`:

```bash
    # Best-effort: also flag the epic itself for close/promote review, once —
    # a separate marker (not the fingerprint one, which is scoped to THIS
    # dependent) so repeated dependents referencing the same epic don't each
    # re-flag it.
```

> `LOOM_MAX_UNCHANGED_EPIC_BLOCK_EVALS` (default **2**) — bounds how many times the *identical* blocker fingerprint can be silently re-observed before escalating, mirroring `LOOM_MAX_UNREVISED_EVALUATIONS`'s naming/default convention in `champion-issue-promo.md`. A **changed** fingerprint (the epic closed, gained an open child again, etc.) computes a different `EPIC_BLOCK_MARKER` entirely, so it is treated as new — the streak resets by construction rather than by an explicit reset step.
> 
> **Invariants a future edit must preserve** (the reason #4967 gave for the proposal path's since-retired silent-skip tally):
> 
> - Comment budget for a persistently-unresolved `epic-complete-unpromoted` state is bounded, not unbounded: one flag comment, then only silent in-place `PATCH` tallies (no new comment, no notification) until `LOOM_MAX_UNCHANGED_EPIC_BLOCK_EVALS` (default 2) is reached, then exactly one escalation comment — total **2 comments on the dependent at the default threshold**, plus at most 1 on the epic itself (shared across every dependent that references it) — never a fresh comment every pass.
> 
> - `blocked-not-started` / `blocked-in-progress` never enter this step at all — they are not new behavior, so they carry none of this section's comment or label overhead.
> 
> - `ALREADY_ROUTED=yes` short-circuits everything — a dependent already carrying `loom:operator` from this mechanism is never re-tallied or re-escalated.
> 
> - The escalation comment always carries the machine-readable `Blocked by $BLOCKER_REPO#$BLOCKER_NUM` line beside `loom:operator` (#5671, #11795): the human action waits on that epic closing or promoting, which is exactly the distinction #5664 needs from a genuine operator decision (no decision block). See `.loom/docs/label-state-machine.md` → "Routing to a human".
> 
> - This check must run **independently of** any body-hash-keyed idempotency skip a caller applies to itself (e.g. `champion-issue-promo.md`'s unrevised- proposal skip). A dependent's own text can stay byte-identical for weeks while the *blocker's* fingerprint changes underneath it (an epic finishing its remaining phase) — a caller that lets its own body-hash skip suppress this check entirely would silently freeze on a stale verdict even after the epic resolves. Run this check first, every pass, then let the caller's own idempotency govern only the parts of its evaluation this check did not already resolve.
