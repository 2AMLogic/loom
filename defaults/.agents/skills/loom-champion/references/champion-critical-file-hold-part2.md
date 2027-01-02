<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/champion-critical-file-hold.md for skill loom-champion.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 2 of 2** of [`champion-critical-file-hold.md`](./champion-critical-file-hold.md).

## The tick

With the check-loop's verdict in `$CRITICAL_FILES_RESULT`:

```bash
PR_NUMBER=<number>
HOLD_MARKER="<!-- champion:critical-file-hold -->"
CLEARED_MARKER="<!-- champion:critical-file-hold-cleared -->"
RELEASED_MARKER="<!-- champion:critical-file-release-respected -->"

# Plain `gh` (a cached label set misses a human's decision). TRUSTED markers
# only (#9548); unfiltered, the raw read may hold but never release (#10875).
CF_JSON=$(gh pr view "$PR_NUMBER" --json comments,labels,headRefOid)
CF_TRUST=raw; T=$(loom-daemon forge trusted-comments --fetch "$PR_NUMBER" --gh-shape) && CF_JSON=$(jq --argjson c "$T" '.comments = $c' <<<"$CF_JSON") && CF_TRUST=ok
HEAD_SHA=$(jq -r '.headRefOid' <<<"$CF_JSON")
HOLD_LABEL_NOW=$(jq -r '[.labels[].name] | any(. == "loom:blocked")' <<<"$CF_JSON")
# Digest of the effective standing authorizations, for the hold marker (#12933). A
# private-clone seat knows the set only if its dispatching host passed it (#17695); otherwise its
# own daemon would digest the committed set, so the hold is marked unresolved instead and the
# daemon re-reads it until a run that knows the set records a digest.
hold_auth_read() {
  local tier
  HOLD_AUTH=""; HOLD_AUTH_FIELD=""; HOLD_AUTH_UNRESOLVED=""
  tier=$(loom-daemon config get champion.standingAuthorizations --json 2>/dev/null | jq -r '.tier // ""' 2>/dev/null)
  if [ "$tier" = unresolved ] || { [ "${LOOM_PRIVATE_WORKSPACE:-}" = 1 ] && [ "$tier" != dispatcher ]; }; then
    echo "Standing authorizations unresolved in this seat (#17695): no auth= digest recorded"
    HOLD_AUTH_UNRESOLVED="
<!-- champion:standing-auth state=unresolved -->"
    return 0
  fi
  HOLD_AUTH=$(loom-daemon config get champion.standingAuthorizations --digest 2>/dev/null)
  [ -z "$HOLD_AUTH" ] || HOLD_AUTH_FIELD=" auth=$HOLD_AUTH"
}
cf_park() {
  LOOM_HOLD_EQUIVALENCE="${CF_EQUIV_CAUSE:-}" loom-daemon park-record apply --pr "$PR_NUMBER" --reason "champion critical-file hold" --by champion >/dev/null 2>&1 || true
  # #10937: an OPEN issue/PR the hold waits on, if the notice names one; inert (Guide skips a standing Champion hold)
  for N in ${CF_BLOCKER_NUMBERS:-}; do loom-daemon park-record apply --pr "$PR_NUMBER" --blocked-by "$N" \
    --reason "champion critical-file hold: human evidence gate" --by champion >/dev/null 2>&1 || true; done
}

# #18013: the label is off but the release is not a person's decision. Its own first
# line, NOT the release marker: the daemon's queue clear gate reads that one as a clear.
WAITING_MARKER="<!-- champion:critical-file-release-waiting -->"
LAST_STATE=$(jq -r --arg h "$HOLD_MARKER" --arg c "$CLEARED_MARKER" --arg r "$RELEASED_MARKER" --arg w "$WAITING_MARKER" \
  '[.comments[] | select((.body | startswith($h)) or (.body | startswith($c)) or (.body | startswith($r)) or (.body | startswith($w)))] | last | .body // ""' <<<"$CF_JSON")
case "$LAST_STATE" in
  "$RELEASED_MARKER"*|"$WAITING_MARKER"*) CF_STATE=released ;;
  "$HOLD_MARKER"*)     CF_STATE=held ;;
  *)                   CF_STATE=none ;;   # cleared, or never held
esac

# Head the state was recorded against; empty (legacy hold) => re-arm.
STATE_HEAD=$(printf '%s' "$LAST_STATE" \
  | sed -n 's/.*champion:hold-state head=\([0-9a-f]*\).*/\1/p' | head -1)

# The operator's `release-scope: <path> [<path>...]` line (#13114): the paths the
# Doctor was asked to change. Only an OPERATOR's (`isOperator`), non-Champion comment posted
# AFTER the latest hold/release record counts; a marker is never evidence.
CF_SCOPE=$(jq -r --arg h "$HOLD_MARKER" --arg r "$RELEASED_MARKER" --arg w "$WAITING_MARKER" '
  .comments as $c
  | ([range(0; $c | length) | select(($c[.].body | startswith($h)) or ($c[.].body | startswith($r)) or ($c[.].body | startswith($w)))] | last // -1) as $i
  | [$c[($i + 1):][]
     | select(.isOperator == true and (.author.login | test("\\[bot\\]$") | not) and (.body | test("^<!-- champion:|Automated by [A-Za-z]+ role") | not))
     | .body | split("\n")[] | capture("^release-scope:[ \\t]+(?<p>.+)$").p][-1] // ""
  | split(" ")[] | select(test("^[A-Za-z0-9._/@+-]+$"))' <<<"$CF_JSON" 2>/dev/null | head -50 | paste -sd' ' -)   # explicit `-`: BSD paste (macOS) has no implicit stdin

# The release's stated basis (#18013): the latest release instruction posted AFTER
# the latest hold notice. The author cannot tell: a `/fleet:decide` round posts under a
# person's account. No instruction (a bare label removal) is `unconfirmed`: an automated
# release may remove the label before, or without, saying why, so no timer turns
# silence into a decision. The two definitions are copies of `champion-pr-merge.md`'s;
# a question is no instruction.
RELEASE_DEFS='
  def lead: sub("^[[:space:]]+"; "") | split("\n")[0]
    | match("^[^.?!]*[.?!]?").string
    | sub("^@[A-Za-z0-9_-]+[[:space:]]+"; "")
    | sub("^please[[:space:]]*,?[[:space:]]*"; ""; "i");
  def is_release_instruction: lead as $l
    | ($l | test("\\?[[:space:]]*$") | not)
    and ($l | test("^(clear|clearing|cleared|lift|lifting|lifted|override|overriding)([[:space:]]+(this[[:space:]]+|the[[:space:]]+)?hold\\b|[[:space:]]*[:,.—-]|[[:space:]]*$)|^merge[[:space:]]+(it[[:space:]]+)?anyway\\b|^ok[[:space:]]+to[[:space:]]+merge\\b|^proceed[[:space:]]+with[[:space:]]+(the[[:space:]]+)?merge\\b"; "i"));
'
# `release_basis`: what one comment says about who decided (#18013). "" unless it is a
# release instruction on the trusted thread by neither a bot nor Champion; `authorization`
# when it cites a standing authorization, names a configured class ($classes, matched
# literally), or says it was auto-selected; else `decision`, only from an operator
# (`isOperator`, the daemon's authority test: a trusted service account decides nothing).
# `release_state`: the episode's answer, the one rule the tick and the census share.
# A waiting notice records the instruction it assessed (`release-assessed at=`), so
# only LATER instructions can change it, wherever they sit in the thread. No
# instruction at all is `unconfirmed`.
BASIS_DEFS='
  def release_basis($classes):
    select(((.author.login // "") | test("\\[bot\\]$") | not)
      and (.body | test("^<!-- champion:|Automated by [A-Za-z]+ role") | not))
    | . as $m | .body | select(is_release_instruction) | . as $b
    | if test("standing[ -]?authorization|auto[ -]?selected|not an operator ruling|--yolo"; "i")
         or any($classes[]; . as $id | ($b | split($id)) as $p
              | any(range(1; $p | length); . as $n
                  | ($p[$n - 1] | test("[A-Za-z0-9_-]$") | not) and ($p[$n] | test("^[A-Za-z0-9_-]") | not)))
      then "authorization"
      elif $m.isOperator == true then "decision"
      elif $m.isOperator == false then empty
      else error("operator authority unread") end;
  # `$head` is the current head, `$since` the latest re-apply of the label: an
  # older decision or acknowledgement belongs to an earlier label episode.
  def audited($head):
    .isOperator == true and (.body | startswith("**Champion hold released by operator** @")
      and contains("<!-- champion:hold-released-by-operator head=" + $head + " -->"));
  def release_state($classes; $head; $since):
    . as $c
    | ([range(0; $c | length) | select($c[.].body | startswith("<!-- champion:critical-file-hold -->"))] | last // -1) as $i
    | ([$c[($i + 1):][] | select($since == "" or (.createdAt // "") > $since)] ) as $ep
    | ([$ep[].body | select(startswith("<!-- champion:critical-file-release-waiting -->"))] | last) as $w
    | ((($w // "") | [capture("champion:release-assessed at=(?<a>[^ ]*) ")][0].a) // "") as $seen
    | ([$ep[] | select($w == null or (.createdAt // "") > $seen) | . as $m
        | (if audited($head) then "decision" else release_basis($classes) end)
        | {state: ., at: ($m.createdAt // "")}] | last)
      // {state: (if (($w // "") | contains("release-basis state=authorization-uncovered")) then "authorization" else "unconfirmed" end), at: $seen};
'
# Evidence of a release (#18013). An absent label is none: the notice posts before the
# label add, and `cf_park` ignores a failed write. `yes` = the LATEST `loom:blocked`
# transition is a person's removal, after the latest hold notice; `no` = the events read
# and say otherwise (an earlier removal does not outlive a re-applied label).
CF_PROOF=unread; CF_SINCE=""
HOLD_AT=$(jq -r --arg h "$HOLD_MARKER" '[.comments[] | select(.body | startswith($h))] | last | .createdAt // ""' <<<"$CF_JSON")
if [ "$HOLD_LABEL_NOW" = false ] && [ -n "$HOLD_AT" ] && TRANSITIONS=$(gh api "repos/{owner}/{repo}/issues/$PR_NUMBER/events" --paginate --jq \
  '.[] | select((.event == "labeled" or .event == "unlabeled") and .label.name == "loom:blocked") | "\(.event) \(.created_at) \(.actor.type // "-") \(.actor.login // "-")"' 2>/dev/null); then
  CF_PROOF=no
  # The latest re-apply of the label opens a new episode (#18013).
  CF_SINCE=$(awk '$1 == "labeled" { at = $2 } END { print at }' <<<"$TRANSITIONS")
  [[ "$CF_SINCE" > "$HOLD_AT" ]] || CF_SINCE=""
  read -r EV EV_AT EV_TYPE EV_LOGIN <<<"$(tail -n1 <<<"$TRANSITIONS")"
  if [ "$EV" = unlabeled ] && [[ "$EV_AT" > "$HOLD_AT" ]] && [ "$EV_TYPE" = User ] && [ "$EV_LOGIN" != - ] && [[ "$EV_LOGIN" != *"[bot]" ]]; then
    CF_PROOF=yes
  fi
fi
# The configured class ids. A failed read, or a seat that does not know the set
# (`tier=unresolved`, which still exits 0), leaves this empty, never `[]`.
CF_CLASSES=$(loom-daemon config get champion.standingAuthorizations --json 2>/dev/null \
  | jq -c --arg private "${LOOM_PRIVATE_WORKSPACE:-}" 'if .tier == "unresolved" or ($private == "1" and .tier != "dispatcher") then empty
      else [(.value // [])[] | .id // empty | tostring | select(length > 0)] end' 2>/dev/null)
read -r CF_RELEASE_BASIS CF_ASSESSED <<<"$(jq -r --argjson classes "${CF_CLASSES:-null}" --arg head "$HEAD_SHA" --arg since "$CF_SINCE" "$RELEASE_DEFS$BASIS_DEFS"'
  if $classes == null then error("classes unread") else . end
  | .comments | release_state($classes; $head; $since) | "\(.state) \(.at)"' <<<"$CF_JSON" 2>/dev/null)"
[ -n "$CF_RELEASE_BASIS" ] || CF_RELEASE_BASIS=unread   # an unreadable thread, class set or operator flag decides nothing

# Head moved; did the PR's change? Sets CF_EQUIV_KIND (empty => re-arm), CF_EQUIV_WHY,
# CF_EQUIV_CAUSE (`unread`: the forge compare never answered, #13114; `base-unread`: the PR base branch was unreadable, #13149).
# requires-daemon: forge optional   Without `forge verdict-equivalent` an equivalent head move re-arms (pre-#9416 behavior: one extra removal, never an unreviewed merge).
cf_change_unmoved() {
  CF_EQUIV_KIND="" CF_EQUIV_WHY="no head recorded (legacy hold)" CF_EQUIV_CAUSE=""
  [ -n "$STATE_HEAD" ] || return 1
  # shellcheck disable=SC2086  # CF_SCOPE is a space-joined, charset-checked path list
  # #13150: pass --repo when LOOM_REPO is known; a daemon predating the flag (clap usage error
  # naming `--repo`) is retried once without it so the fail-safe is not widened.
  CF_EQUIV_WHY=$("${LOOM_DAEMON_BIN:-loom-daemon}" forge verdict-equivalent ${LOOM_REPO:+--repo "$LOOM_REPO"} \
    "$PR_NUMBER" "$STATE_HEAD" "$HEAD_SHA" ${CF_SCOPE:+--allowed-paths $CF_SCOPE} 2>&1)
  if [ -n "${LOOM_REPO:-}" ] && ! grep -q '^EQUIVALENCE_KIND=' <<<"$CF_EQUIV_WHY" && grep -q -- '--repo' <<<"$CF_EQUIV_WHY"; then
    CF_EQUIV_WHY=$("${LOOM_DAEMON_BIN:-loom-daemon}" forge verdict-equivalent \
      "$PR_NUMBER" "$STATE_HEAD" "$HEAD_SHA" ${CF_SCOPE:+--allowed-paths $CF_SCOPE} 2>&1)
  fi
  CF_EQUIV_KIND=$(sed -n 's/^EQUIVALENCE_KIND=//p' <<<"$CF_EQUIV_WHY")
  CF_EQUIV_WHY=$(grep -v '^[A-Z_]*=' <<<"$CF_EQUIV_WHY" | tail -1)
  # First `equivalence=<cause>` token wins; only a fixed list becomes a cause, never raw text.
  case "$(grep -o 'equivalence=[a-z-]*' <<<"$CF_EQUIV_WHY" | head -1)" in
    equivalence=unread) CF_EQUIV_CAUSE=unread ;;
    equivalence=base-unread) CF_EQUIV_CAUSE=base-unread ;;
  esac
  [ -n "$CF_EQUIV_KIND" ]
}

CF_HANDOFF=0; CF_HANDOFF_SHA=""; CF_HANDOFF_MODE=""   # reset every tick, whatever the verdict (#13321, #18013)
# #18013: the acknowledgement of a release that decides nothing. It leaves the episode
# `released` at this head (the label is never re-added) without reading as a clear.
cf_post_waiting() {
  local state=unconfirmed why="No release comment from an operator says who decided: a bare label removal can be a person's or an automation's, so Champion waits for explicit confirmation."
  if [ "$CF_RELEASE_BASIS" = authorization ]; then
    state=authorization-uncovered
    why="The release comment names a standing authorization as its basis, and no standing authorization covers this PR — the \`critical-files\` criterion failed in this pass.${CF_AUTH_WHY} The release is read neither as a person's decision nor as an applied authorization."
  fi
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$WAITING_MARKER
<!-- champion:hold-state head=$HEAD_SHA -->
<!-- champion:release-basis state=$state -->
<!-- champion:release-assessed at=$CF_ASSESSED -->
$CF_EQUIV_LINE
**Champion: Critical-File Hold Released — Waiting for a Person (#18013)**

\`loom:blocked\` was removed while this hold stood, and the change is still the one the hold described${CF_EQUIV_NOTE}: the removal is recorded and the label is **not** coming back. ${why} Champion merges nothing here. A person decides. To merge this head, post a comment of your own that starts \`clear the hold — <why>\` and names no standing authorization: Champion merges on its next pass, pinned to \`$HEAD_SHA\`, in direct and queue repos alike. To keep the hold, re-add \`loom:blocked\`. (\`merge-pr.sh --release-hold\` needs that label, so it refuses while the label is off.)

---
*Automated by Champion role*"
  echo "Critical-file release for #$PR_NUMBER at $HEAD_SHA is $state — waiting for a person, no merge (#18013)"
}
# The ordinary acknowledgement: the record the queue's clear gate and the census read.
cf_post_released() {
  # No proven mode (older daemon, no answer): the operator merges, as before #18013.
  CF_MERGE_NOTE="Merge with \`./.loom/scripts/merge-pr.sh $PR_NUMBER\`. "
  [ "$CF_DIRECT" = 1 ] && CF_MERGE_NOTE="This repo merges directly, so Champion merges it on its next pass, pinned to \`$HEAD_SHA\`, if CI, the Judge approval and the merge state are still good (#18013); \`./.loom/scripts/merge-pr.sh $PR_NUMBER\` also works. "
  [ "$CF_QUEUE" = 1 ] && CF_MERGE_NOTE="This repo merges through the merge queue, so Champion hands the PR to the queue pinned to \`$HEAD_SHA\` on its next pass if every other criterion passes (#13321); do not run \`merge-pr.sh\`. "
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$RELEASED_MARKER
<!-- champion:hold-state head=$HEAD_SHA -->
<!-- champion:release-basis state=decision -->
$CF_EQUIV_LINE
**Champion: Critical-File Hold Released by Operator (#9016)**

\`loom:blocked\` was removed by hand while this hold stood, and the change is still the one the hold described${CF_EQUIV_NOTE}: your release. Champion is **not** re-adding the label. ${CF_MERGE_NOTE}A push that changes the diff re-arms the hold.

---
*Automated by Champion role*"
}
CF_AUTH_WHY=""   # the check-loop's evaluator output, when this shell ran it
[ -z "${STANDING_AUTH_WHY:-}" ] || CF_AUTH_WHY=" Its reason:

${STANDING_AUTH_WHY}"
if [ "$CRITICAL_FILES_RESULT" = "FAIL" ]; then
  CF_EQUIV_KIND=""
  if [ "$CF_STATE" = released ] && [ "$STATE_HEAD" = "$HEAD_SHA" ]; then
    CF_ACTION=none          # released at this head, already acknowledged
  elif [ "$HOLD_LABEL_NOW" = true ] && [ "$CF_STATE" != none ] && [ -n "$STATE_HEAD" ] && [ "$STATE_HEAD" = "$HEAD_SHA" ]; then
    CF_ACTION=stands        # label on AND the latest marker is at this head: a repeat tick
  elif [ "$CF_STATE" = held ] && [ -n "$STATE_HEAD" ] && [ "$STATE_HEAD" = "$HEAD_SHA" ]; then
    CF_ACTION=respect
  elif [ "$CF_STATE" = none ]; then
    CF_ACTION=hold          # fresh episode
  elif [ "$HOLD_LABEL_NOW" = true ]; then
    CF_ACTION=hold          # label on but the marker is at an OLDER head (or legacy): this
                            # FAIL re-holds the PR at a NEW head (#14833) — a fresh notice
                            # records it, or `--release-hold` reads the stale head and refuses
                            # a valid release. No equivalence carry: the label's presence is
                            # the operator's standing decision (row order above).
  elif cf_change_unmoved; then
    CF_ACTION=respect       # head moved, the PR's own change did not (#9416)
  else
    CF_ACTION=rearm         # a genuinely different diff, or a legacy hold
  fi
  [ "$CF_TRUST" = ok ] || case "$CF_ACTION" in none|respect) CF_ACTION=defer ;; esac
  # #18013: a standing hold whose label is off with no removal on record was never
  # released (the add failed): assert it again. Unread events: decide nothing.
  if [ "$CF_ACTION" = respect ] && [ "$CF_STATE" = held ] && [ "$HOLD_LABEL_NOW" = false ]; then
    case "$CF_PROOF" in
      no) CF_ACTION=hold; [ "$STATE_HEAD" != "$HEAD_SHA" ] || CF_ACTION=stands ;;
      unread) CF_ACTION=defer ;;
    esac
  fi

  # Merge mode (#13321, #18013): only a literal answer counts. `queue` hands a released
  # PR to the queue, `direct` merges it here; an older daemon or no answer proves
  # neither (fail closed: the operator merges, as before).
  CF_QUEUE=0; CF_DIRECT=0; CF_QM=$(loom-daemon forge merge-queue mode 2>/dev/null | head -n1)
  case "${CF_QM%% source=*}" in
    "merge-queue: mode=queue")  CF_QUEUE=1 ;;
    "merge-queue: mode=direct") CF_DIRECT=1 ;;
  esac

  case "$CF_ACTION" in
    none)
      echo "Critical-file hold for #$PR_NUMBER was released at $HEAD_SHA — not re-holding (#9016)"
      # #18013: anything but an operator's own instruction waits for a person, recorded
      # once per assessed input (an older "released" acknowledgement is re-recorded).
      # A person's decision after a wait gets the ordinary acknowledgement.
      if [ "$CF_TRUST" = ok ] && [ "$HOLD_LABEL_NOW" = false ]; then
        CF_EQUIV_LINE="<!-- champion:hold-equivalence kind=same-head -->"; CF_EQUIV_NOTE=""
        case "$CF_RELEASE_BASIS" in
          authorization|unconfirmed)
            CF_WANT=$CF_RELEASE_BASIS; [ "$CF_WANT" != authorization ] || CF_WANT=authorization-uncovered
            [[ "$LAST_STATE" == "$WAITING_MARKER"* && "$LAST_STATE" == *"release-basis state=$CF_WANT -->"* \
              && "$LAST_STATE" == *"release-assessed at=$CF_ASSESSED -->"* ]] || cf_post_waiting ;;
          decision)
            LAST_AT=$(jq -r --arg b "$LAST_STATE" '[.comments[] | select(.body == $b)] | last | .createdAt // ""' <<<"$CF_JSON")
            if [ "$CF_PROOF" = yes ] && { [[ "$LAST_STATE" != *"release-basis state=decision -->"* ]] || [[ -n "$CF_SINCE" && ! "$LAST_AT" > "$CF_SINCE" ]]; }; then
              cf_post_released
            fi ;;
        esac
      fi
      ;;
    defer) echo "#$PR_NUMBER: untrusted markers or unread label events, no release honored (#10875)" ;;
    stands)
      if [ "$CF_TRUST" = ok ]; then
        protected_merge_record_hold "$PR_NUMBER" critical-file "$HEAD_SHA" "${CRITERION3_PROTECTED_RESULT:-}" "$CF_JSON"
      fi
      # Idempotent; this and hold|rearm alone assert the hold.
      echo "Critical-file hold already posted for #$PR_NUMBER — hold stands, no comment"
      # #12933: the daemon drew this hold because the standing-authorization
      # digest moved (or a legacy record has none). No class covered it, so
      # record the current digest ONCE at this head — the daemon reads the
      # LAST trusted `champion:hold-state` record — or every later tick
      # redraws it (the #12901 no-op loop). Not one of the three state
      # markers, so LAST_STATE / STATE_HEAD are unchanged.
      hold_auth_read
      RECORDED_AUTH=$(jq -r '[.comments[].body | capture("<!-- champion:hold-state head=[0-9a-f]+(?: auth=(?<a>[0-9a-f]+))?")] | last | .a // ""' <<<"$CF_JSON")
      if [ -n "$HOLD_AUTH" ] && [ "$RECORDED_AUTH" != "$HOLD_AUTH" ]; then
        ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "<!-- champion:hold-state head=$HEAD_SHA auth=$HOLD_AUTH -->
**Champion: critical-file hold re-read under changed standing authorizations (#12933)** — no class covers this PR's critical-file hits; the hold notice above still applies. The digest is recorded so this re-read happens once per policy change."
      fi
      cf_park
      ;;
    hold|rearm)
      if [ "$CF_ACTION" = rearm ]; then
        CF_REARM_NOTE="The head moved to \`$HEAD_SHA\` after a release of \`$STATE_HEAD\`, and the change it makes is not provably the one you saw, so the hold is **re-armed** (#9416 fails closed). Why: ${CF_EQUIV_WHY:-the change differs}
"
      else
        CF_REARM_NOTE=""
      fi
      # #12999: name the suspect line the `critical-files` criterion matched, not just the file.
      # Empty when the hold is a plain pattern hit (migrations, workflows, no patch).
      CF_SUSPECT_NOTE=""
      [ -n "${CRITERION3_SUSPECT_LINE:-}" ] &&
        CF_SUSPECT_NOTE="
- **Matched suspect line** (in \`[${CRITERION3_SUSPECT_SECTION:-?}]\`): \`${CRITERION3_SUSPECT_LINE}\`"
      # #13296: a forge read failure holds too; show its HTTP status/message, not just "could not read".
      [ -n "${CRITERION3_SUSPECT_ERROR:-}" ] &&
        CF_SUSPECT_NOTE="${CF_SUSPECT_NOTE}
- **Suspect-line check error**: \`${CRITERION3_SUSPECT_ERROR}\`"
      # #13542: a repo-declared path (`champion.extraCriticalPaths`) held it: name the glob. Such a
      # hold is never waivable by a class; only the operator's release applies. Empty otherwise.
      CF_DECLARED_NOTE=""
      [ -n "${CRITERION3_DECLARED_PATH:-}" ] &&
        CF_DECLARED_NOTE="
- **Declared critical path** (\`champion.extraCriticalPaths\`): \`${CRITERION3_DECLARED_FILE}\` matches \`${CRITERION3_DECLARED_PATH}\`"
      # #16712: the protected-merge safeguards did not admit this PR. Say whether it waits for
      # the operator (a grant widening) or for evidence; the marker lets the census tell them apart.
      CF_PROTECTED_NOTE=""
      case "${CRITERION3_PROTECTED_RESULT:-}" in
        OPERATOR) CF_PROTECTED_NOTE="
<!-- champion:protected-merge state=operator head=$HEAD_SHA -->
- **Permission increase (human approval, #16712)**: ${PROTECTED_MERGE_WHY}" ;;
        WAIT) CF_PROTECTED_NOTE="
<!-- champion:protected-merge state=waiting head=$HEAD_SHA -->
- **Awaiting automatic safeguards (#16712)**: ${PROTECTED_MERGE_WHY}. $(case "$PROTECTED_MERGE_WHY" in "reversal not established"*) printf 'This waits for rework or evidence: Champion re-checks every tick, but a reversal that is not established does not resolve by itself.' ;; *) printf 'No operator action is needed; Champion re-checks every tick and the hold clears once the evidence exists.' ;; esac)" ;;
      esac
      CF_WF_NOTE=""   # #10539
      gh pr diff "$PR_NUMBER" --name-only 2>/dev/null | grep -q '^\.github/workflows/' &&
        CF_WF_NOTE="
Merging workflow files needs the \`workflow\` token scope: \`gh auth refresh -h github.com -s workflow\`
"
      # Standing-authorization digest (#12933): a later change to
      # `champion.standingAuthorizations` differs from it and re-reads this hold once.
      hold_auth_read
      ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$HOLD_MARKER
<!-- champion:hold-state head=$HEAD_SHA${HOLD_AUTH_FIELD} -->${HOLD_AUTH_UNRESOLVED}
**Champion: Holding for Human Merge — Critical File**

${CF_REARM_NOTE}This PR modifies a critical file and cannot be automatically merged:

- **Critical File Exclusion Check**: <FILE_PATH> matches critical-file pattern \`<PATTERN>\`${CF_SUSPECT_NOTE}${CF_DECLARED_NOTE}${CF_PROTECTED_NOTE}

**Next steps** — to merge it yourself, one audited command (#13517):

\`\`\`bash
./.loom/scripts/merge-pr.sh $PR_NUMBER --release-hold
\`\`\`

It refuses if the head moved since this hold or the Judge approval, and records who released it.

On a merge-queue repo, skip \`merge-pr.sh\`: after your release Champion hands the PR to the queue itself (#13321). Elsewhere Champion merges it on its next pass, pinned to the head it was released at, when CI, the Judge approval and the merge state are still good (#18013). Champion merges only on an operator's own comment starting \`clear the hold — <why>\`: a bare label removal, or a release whose comment names a standing authorization that does not cover this PR or says it was auto-selected, merges nothing and waits for a person.

Removing \`loom:blocked\` is your release, and it is durable (#9016): Champion
will **not** put it back while this PR's change is the one this notice
describes. A push that changes the diff re-arms the hold (a tree-identical push or a
clean merge of \`main\` does not, #9416); one that leaves every critical-file
pattern clears it. \`loom:pr\` stays: Judge's approval stands.
${CF_WF_NOTE}
---
*Automated by Champion role*"
      cf_park
      ;;
    respect)
      # Do NOT re-add `loom:blocked`; this records the release at the current head.
      if [ -n "$CF_EQUIV_KIND" ]; then
        CF_EQUIV_LINE="<!-- champion:hold-equivalence kind=$CF_EQUIV_KIND from=$STATE_HEAD to=$HEAD_SHA -->"
        CF_EQUIV_NOTE=" — carried from \`$STATE_HEAD\` by equivalence \`$CF_EQUIV_KIND\`, re-derived from the repository (#9416)"
        [ "$CF_EQUIV_KIND" = requested-change ] && CF_EQUIV_NOTE=" — carried from \`$STATE_HEAD\` by \`requested-change\` (#13114): the only paths whose diff moved are the ones your \`release-scope:\` line named (\`$CF_SCOPE\`). Judge's re-verdict confirms the change itself; CI is not exempted"
      else
        CF_EQUIV_LINE="<!-- champion:hold-equivalence kind=same-head -->"
        CF_EQUIV_NOTE=""
      fi
      case "$CF_RELEASE_BASIS" in
        decision) cf_post_released ;;
        authorization|unconfirmed) cf_post_waiting ;;   # #18013: not a person's decision; Champion merges nothing
        *) echo "#$PR_NUMBER: release basis $CF_RELEASE_BASIS — not acknowledged yet, re-read next tick (#18013)" ;;
      esac
      echo "Critical-file release respected for #$PR_NUMBER at $HEAD_SHA (${CF_EQUIV_KIND:-same-head}) — not reapplying loom:blocked (#9016)"
      ;;
  esac

  # Handoff (#13321, #18013). Emitted ONLY for a release proven by a trusted record at the
  # CURRENT head (`none`, or `respect` just re-recorded at it), label absent (a label present,
  # shared with a merge-risk hold, is never a release), whose comment named no standing
  # authorization, and a merge mode the daemon answers literally: `queue` or `direct`.
  # `defer`, `stands`, `hold`, `rearm` never reach it, and neither does an unproven mode.
  # The consumer is Step 3, which pins `--approved-sha` / `--expected-head` to
  # $CF_HANDOFF_SHA: the queue merges it in `queue` mode, `merge-pr.sh` in `direct` mode,
  # and no older daemon's compat path merges it either way.
  if [ "$CF_TRUST" = ok ] && [ "$HOLD_LABEL_NOW" = false ] && [ "$CF_RELEASE_BASIS" = decision ] && [ "$CF_PROOF" = yes ] \
     && { [ "$CF_ACTION" = none ] || [ "$CF_ACTION" = respect ]; }; then
    if [ "$CF_QUEUE" = 1 ]; then CF_HANDOFF_MODE=queue
    elif [ "$CF_DIRECT" = 1 ]; then CF_HANDOFF_MODE=direct
    fi
    if [ -n "$CF_HANDOFF_MODE" ]; then
      CF_HANDOFF=1; CF_HANDOFF_SHA=$HEAD_SHA
      echo "CF-RELEASED-HANDOFF pr=$PR_NUMBER head=$CF_HANDOFF_SHA mode=$CF_HANDOFF_MODE: operator-released critical-file PR (#13321, #18013)"
    fi
  fi
elif [ "$CF_TRUST" != ok ] && { [ "$CF_STATE" = held ] || [ "$CF_STATE" = released ]; }; then
  echo "#$PR_NUMBER: trusted comments unreadable — clear deferred, loom:blocked kept (#11861)"
elif [ "$CF_STATE" = held ] || [ "$CF_STATE" = released ]; then
  # PASS with an episode open — a push narrowed the diff. Post a one-time
  # reversal notice, then continue as an ordinary PASS. The label is shared
  # with the merge-risk hold: remove it only if no merge-risk hold stands
  # (#11861), or the merge-risk criterion would read Champion's removal as a human release.
  MR_STANDS=$(jq -r '[.comments[].body] | (map(startswith("<!-- champion:merge-risk-hold -->")) | rindex(true)) as $h
    | (map(contains("<!-- champion:merge-risk-hold-cleared -->")) | rindex(true)) as $c | $h != null and ($c == null or $h > $c)' <<<"$CF_JSON")
  [ "$MR_STANDS" = true ] || gh pr edit "$PR_NUMBER" --remove-label "loom:blocked" 2>/dev/null || true
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$CLEARED_MARKER
**Champion: Critical-File Hold Cleared**

A later push narrowed this PR off every critical-file pattern. Re-evaluating normally going forward.

---
*Automated by Champion role*"
  echo "Critical-file hold cleared for #$PR_NUMBER — re-evaluating normally"
fi
```

## Handoff for a released PR (#13321, #18013)

The release is the human decision; the merge is mechanical. A released PR that
nobody merges is a stall with no surface but its own comment: on 2026-12-28 four
approved, green, mergeable PRs across the fleet had waited up to ten days after a
release. On a `merge-queue`
repo the operator cannot even finish it (`merge-pr.sh` holds for the missing
`loom/merge-authorization` context, which only the queue handoff posts). So when
the tick prints `CF-RELEASED-HANDOFF pr=N head=<sha> mode=<queue|direct>`
(`CF_HANDOFF=1`), `champion-pr-merge.md` treats `critical-files` as passed **for
this pass only**, runs the remaining criteria as usual, and Step 3 merges pinned
to the released head: `forge merge-queue step --approved-sha <sha>` hands a
`queue` repo to the queue, and a `direct` answer falls through to
`merge-pr.sh --expected-head <sha>`. It adds no flag or config key, and nothing
else changes:

- **A release needs evidence**: the latest `loom:blocked` transition in the PR's events is
  a person's removal after the latest hold notice. An absent label alone is not one.
- **A release needs an operator's instruction**: a comment after the latest hold notice
  opening `clear the hold — <why>` (or another release instruction) from an account with
  operator authority (`isOperator` on `forge trusted-comments --gh-shape`). A bare label
  removal is `unconfirmed` for as long as it stays bare: an automated release may state
  its basis late or never, so no timer turns silence into a decision. A trusted service
  account's instruction decides nothing.
- **Unreleased is never merged**: a `held` or never-held state, a `rearm`, `hold`,
  `stands` or `defer` action, an untrusted or unreadable marker read, or `loom:blocked`
  present (it is shared with the `merge-risk` hold) all leave `CF_HANDOFF=0`.
- **A moved head re-arms**: the handoff exists only at the head the release record names,
  or one proven equivalent by the same #9416/#13114 rules, re-recorded first.
- **An unproven mode hands nothing off**: anything but a literal `mode=queue` or
  `mode=direct` answer (an older daemon, a failed read) leaves `CF_HANDOFF=0` and the
  operator merges with `merge-pr.sh`. In Step 3 an older daemon's compat path never
  merges a handoff either.
- **Anything else waits for a person (#18013)**: a release naming a standing authorization,
  or a bare removal, leaves `CF_HANDOFF=0` and gets the *waiting for a person*
  acknowledgement (first line `champion:critical-file-release-waiting`). The daemon reads
  that notice as the hold still standing, over any earlier release acknowledgement, and the
  Held-PR Census lists the PR. On a FAIL no class covers the PR, so a named authorization
  cannot apply; the comment's author is no evidence of that, because `/fleet:decide --yolo`
  posts under a person's account. The notice records the instruction it assessed, so only a
  later one changes the answer. An unread class set (including `tier=unresolved`) or an
  unread operator flag (an older daemon) acknowledges nothing.

A cleared notice ends an episode; a later FAIL is a **fresh** episode, never a
permanent exemption. A re-arm is likewise a new hold notice: no marker comment is
ever rewritten or deleted.

Regression: `defaults/scripts/tests/test-critical-file-hold-tick.sh` runs this tick;
`test-champion-merge-queue-step-no-fallthrough.sh` runs Step 3's side.
