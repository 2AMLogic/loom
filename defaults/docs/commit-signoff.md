# Commit sign-off (DCO): roles never attest it

Some repositories require a [Developer Certificate of Origin](https://developercertificate.org/)
(DCO) sign-off on **every** commit: a `Signed-off-by: Name <email>` trailer,
produced by `git commit --signoff`. It is enforced by a required status check:
the DCO App's own `DCO` check, or a GitHub Actions job such as safehouse's
historical `sign-off check` (`.github/workflows/dco.yml`).

## Policy (operator ruling 2026-10-25, #13089)

**No role attests a DCO sign-off.** A `Signed-off-by:` trailer is a human's
certification of origin; an agent cannot give it. Builder, Doctor and every other
role therefore:

- never pass `--signoff` / `-s` (including on `--amend` and rebase re-authoring);
- never write a `Signed-off-by:` trailer by hand;
- **route to the operator instead.** When an agent-authored PR's base branch
  requires a **DCO gate** — a required check that the decision below ties to the
  DCO App or to a job that enforces the trailer — apply `loom:operator` with a
  comment saying an operator-signed replacement is needed, **before** any Judge or
  Doctor pass.

The `commit.signoff` knob in `.loom/config.json` and the `CONTRIBUTING.md` /
`DCO`-file heuristic that used to make the roles sign off are retired. A repo that
still sets `commit.signoff` gets no behavior change from it.

## A required check is a DCO gate only on evidence, never on its name

A required check **named** `dco` or `sign-?off` (case-insensitive) is only a
*candidate*. In the chip-design repos `signoff` is the GitHub Actions job that
re-runs DRC / LVS and the signoff report, and it passes on commits that carry no
trailer at all. Routing on the name parked every `changes-requested` PR there on
`loom:operator` with Judge's finding unfixed: on 2AMLogic/gf180-buck#313
(2026-12-03) the required `signoff` check passed at `11a4ab8`, whose two commits
have no `Signed-off-by`.

A candidate is tied to DCO only by a **run of that required context** on a commit
with no `Signed-off-by:` trailer:

| The run | What it shows | Verdict |
|---|---|---|
| is served by the DCO App (`app.slug` `dco`) | the DCO App itself | **DCO gate** — route |
| **failed**, and its failure names the sign-off: a failed step or annotation matching `signed-off-by` or the word `dco` (safehouse: step "Verify Signed-off-by on every commit") | the job enforces the trailer | **DCO gate** — route |
| **passed** (gf180-buck: `signoff` at `11a4ab8`) | the check passes without a trailer | not a DCO gate — proceed |
| anything else: no run yet, runs only on commits that carry a trailer, or a failure that never names the sign-off | no tie established | not a DCO gate — proceed |

A pass outranks a failure: a DCO check cannot pass a commit with no trailer, so a
later failure of the same check is about something else (a DRC error, a flaky
job). Merge commits are never sampled, because a DCO check exempts them. A
similar name, a `dco.yml` / `CONTRIBUTING.md` / `DCO` file, or a failing
chip-design `signoff` job cannot establish the tie.

"No tie" is deliberately **not** a route. A wrong `loom:operator` holds the PR
until a human clears it; a missed gate corrects itself, because the agent's own
trailer-less commit fails the check and the next pass reads that failure. The
one gap is a job whose failed step and annotations never name the sign-off: when
CI assessment reads such a job's log and it demands a `Signed-off-by:` trailer,
that log is the same tie — route.

### Decision block

Run it from the repository checkout. `BASE` is the PR's base branch, `HEAD_SHA`
the PR head (optional; its runs are read first). It reads the base branch's
required contexts (a ruleset, then classic branch protection), samples check runs
on `HEAD_SHA` and on the base branch's 15 most recent commits (trailer-less,
non-merge ones only), and prints exactly one `DCO_GATE=` line.

```bash
BASE="${BASE:-main}"       # the PR's base branch
HEAD_SHA="${HEAD_SHA:-}"   # the PR head; its runs are read first
dco_gate() {
  local base="$1" head_sha="$2" sha c name app conclusion id details text candidates
  local cand=() sample=() cruns=() notes=() pass_hit i
  local fsha=() fid=() fjob=()
  # 1. Required contexts on the base branch whose NAME matches: candidates only.
  candidates="$({ gh api "repos/{owner}/{repo}/rules/branches/$base" --jq \
      '.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[].context' 2>/dev/null
    gh api "repos/{owner}/{repo}/branches/$base/protection/required_status_checks" --jq \
      '(.contexts[]?, .checks[]?.context)' 2>/dev/null
  } | sort -u | grep -iE 'dco|sign-?off' || true)"
  while IFS= read -r c; do [[ -n "$c" ]] && cand+=("$c"); done <<<"$candidates"
  [[ ${#cand[@]} -gt 0 ]] || { echo "DCO_GATE=proceed — no required check on $base is named dco/sign-off"; return 0; }
  # 2. Commits with no trailer to read runs from: the PR head, then the base
  #    branch's recent non-merge commits (a DCO check exempts merge commits).
  if [[ -n "$head_sha" ]]; then
    sha="$(gh api "repos/{owner}/{repo}/commits/$head_sha" --jq \
      'if (.parents | length) > 1 or (.commit.message | split("\n") | any(.[]; test("^signed-off-by:"; "i"))) then empty else .sha end' 2>/dev/null)"
    [[ -n "$sha" ]] && sample+=("$sha")
  fi
  while IFS= read -r sha; do [[ -n "$sha" ]] && sample+=("$sha"); done < <(gh api \
    "repos/{owner}/{repo}/commits?sha=$base&per_page=15" --jq \
    '.[] | select((.parents | length) < 2) | select(.commit.message | split("\n") | any(.[]; test("^signed-off-by:"; "i")) | not) | .sha' 2>/dev/null)
  [[ ${#sample[@]} -gt 0 ]] || { echo "DCO_GATE=proceed — no trailer-less commit to read a run of ${cand[*]} from"; return 0; }
  # 3. One check-run read per sampled commit; each candidate is decided alone.
  for sha in "${sample[@]}"; do
    cruns+=("$(gh api "repos/{owner}/{repo}/commits/$sha/check-runs?per_page=100" --jq \
      '.check_runs[] | [.name, .app.slug, .conclusion, (.id | tostring), (.details_url // "")] | @tsv' 2>/dev/null)")
  done
  for c in "${cand[@]}"; do
    pass_hit="" fsha=() fid=() fjob=()
    for i in "${!sample[@]}"; do
      while IFS=$'\t' read -r name app conclusion id details; do
        [[ "$name" == "$c" ]] || continue
        [[ "$app" == "dco" ]] && { echo "DCO_GATE=operator — required check '$c' on $base is served by the DCO App"; return 0; }
        [[ "$conclusion" == "success" ]] && { pass_hit="${sample[$i]}"; break; }
        [[ "$conclusion" == "failure" ]] && { fsha+=("${sample[$i]}"); fid+=("$id"); fjob+=("${details##*/}"); }
      done <<<"${cruns[$i]}"
      [[ -n "$pass_hit" ]] && break
    done
    if [[ -n "$pass_hit" ]]; then notes+=("'$c' passed on $pass_hit, a commit with no trailer"); continue; fi
    # A failure ties the candidate to DCO only when it names the sign-off.
    for i in "${!fsha[@]}"; do
      text="$({ gh api "repos/{owner}/{repo}/actions/jobs/${fjob[$i]}" --jq '.steps[]? | select(.conclusion == "failure") | .name' 2>/dev/null
                gh api "repos/{owner}/{repo}/check-runs/${fid[$i]}/annotations" --jq '.[].message' 2>/dev/null
              } | tr '\n' ' ')"
      if grep -qi 'signed-off-by' <<<"$text" || grep -qiwe dco <<<"$text"; then
        echo "DCO_GATE=operator — required check '$c' failed on ${fsha[$i]}, a commit with no trailer, naming the sign-off (${text})"; return 0
      fi
      notes+=("'$c' failed on ${fsha[$i]} without naming the sign-off")
    done
    [[ ${#fsha[@]} -eq 0 ]] && notes+=("no run of '$c' on a commit with no trailer")
  done
  echo "DCO_GATE=proceed — no DCO tie: $(IFS=';'; echo "${notes[*]}")"
}
dco_gate "$BASE" "$HEAD_SHA"
```

- `DCO_GATE=operator`: stop. Apply the routing recipe below; fix nothing else.
- `DCO_GATE=proceed`: not a DCO gate. Carry on with the review findings; the PR
  needs no sign-off.

## Routing recipe

```bash
gh pr edit <PR> --add-label "loom:operator"
./.loom/scripts/post-comment.sh <PR> --body "DCO required: agent-authored commits carry no sign-off (operator ruling 2026-10-25, #13089). An operator-signed replacement PR is needed."
```

The operator signs the work off and opens the replacement; the agent PR is closed.
