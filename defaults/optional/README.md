# Optional Loom Components

This directory contains optional components that are **not** installed by default but can be manually added to your workspace.

## Available Components

### `github-workflows/merge-group-check.yml`

Publishes nothing (#16590). It is the authority-free replacement for copies of the earlier `merge_group` workflow, which ran `loom-daemon forge merge-queue group-check --commit <merge_group.head_sha>` with `statuses: write` and so let a queued PR edit its own authorization. `loom/merge-authorization` is now posted by the queue-mode daemon's writer App, outside Actions, and the merge-queue ruleset accepts it only from that App.

**Install nothing.** A repository whose default branch has a merge queue and `champion.mergeMode: queue` needs the daemon and a ruleset binding, not a workflow:

- The queue-mode daemon evaluates each live group and posts `loom/merge-authorization` on its head SHA through the owner's writer or enrolled broker. Before cutover, verify that candidate workflows cannot mint the selected App's tokens, request statuses from its broker, or post or edit comments as any identity the target trusts to issue grants or Judge verdicts. Keep direct mode until the operator records the evidence for each authority and the verified publisher App ID in the pilot cutover procedure.
- **Ruleset:** list `loom/merge-authorization` and your CI check (for `2AMLogic/loom`, `CI Result`) as required, and set the authorization entry's `integration_id` to the writer's GitHub App ID. A same-name status from any other source, an Actions run included, does not satisfy the rule. `2AMLogic/loom`'s unapplied shape is `docs/merge-queue-pilot/desired-state.json`.
- **Policy:** the daemon reads `.loom/config.json` from its protected base checkout, never from the merge-group commit.
- **Check it:** `loom-daemon merge-group-ci eligibility --repo <org>/<repo>` fails with `AUTHORIZATION_SOURCE_UNBOUND`, `AUTHORIZATION_SOURCE_MISMATCH` or `AUTHORIZATION_SOURCE_UNKNOWN` while the binding is missing, wrong or unknowable, and with `ACTIONS_AUTHORIZATION_PUBLISHER` while any workflow still runs `forge merge-queue group-check` from Actions.

If you installed the earlier template, replace it with this file or delete it. The shipped file triggers only on `workflow_dispatch`, where its job fails with an explanation instead of authorizing; it holds `permissions: {}`. The ruleset binding is what enforces the boundary: a copy edited to publish from Actions still cannot satisfy a context bound to the writer App, and `eligibility` reports it. See "Trust boundary" and "Pilot cutover" in [`defaults/docs/merge-queue-ci.md`](../docs/merge-queue-ci.md), and the protocol table in [`defaults/docs/merge-queue-authorization.md`](../docs/merge-queue-authorization.md#publisher-and-source-binding-16590).

### `github-workflows/label-external-issues.yml`

A GitHub Actions workflow that automatically labels issues created by non-collaborators with an `external` label and posts a welcome comment. Useful for repositories that expect contributions from external users.

**Why not installed by default?** In single-contributor repos (the common case for Loom-managed projects), this workflow fires on every issue event and generates "No jobs were run" email notifications from GitHub, creating spam during active Loom sessions.

**To install manually:**

```bash
# From your workspace root
mkdir -p .github/workflows
cp /path/to/loom/defaults/optional/github-workflows/label-external-issues.yml .github/workflows/

# Replace template variables with your repo info
sed -i '' 's/{{REPO_OWNER}}/your-username/g; s/{{REPO_NAME}}/your-repo/g' \
  .github/workflows/label-external-issues.yml

# Create the required 'external' label
gh label create external --description "External contribution requiring manual triage" --color "6B7280"
```
