# `loom-worker-session` image

`ghcr.io/2amlogic/loom-worker-session:<version>` (+ `:latest`) is the
**session-capable** image layer Epic #6896 Phase 2's per-account persistent
Codex session containers run — published by `.github/workflows/release.yml`
FROM the same-version `ghcr.io/2amlogic/loom-worker:<version>` base image, so
the two version in lockstep by construction: `<version>` always matches the
loom version both images ship at.

Full architecture context: **ADR-0017**,
[`docs/adr/0017-session-container-architecture.md`](../../docs/adr/0017-session-container-architecture.md)
— read it first if the "why" below is unclear. This README documents the
"what" for someone building, running, or debugging this specific image.

## What this image adds on top of `loom-worker`, and nothing else

The base image's own `FROM` contract (Ubuntu 26.04, `loom-daemon`, Claude Code
CLI, `git`/`gh`/`jq`/`tmux`/build-essential, non-root `loom` user uid/gid
`1000`, `/workspace`) is unchanged — see
[`docker/worker/README.md`](../worker/README.md) for that contract in full.
This layer adds exactly these things:

| Addition | Detail |
|---|---|
| OpenAI Codex CLI | Native standalone package installed via OpenAI's official release-verified `install.sh` (`https://releases.openai.com/codex` with GitHub Releases `openai/codex` fallback — no Node.js or `npm`), pinned to `CODEX_VERSION`, unpacked under `/home/loom/.codex/packages/standalone` (outside `/home/loom/.codex-profile`) with `codex` and `codex-code-mode-host` linked into `/home/loom/.local/bin`. Version-checked at build time against both the pinned `CODEX_VERSION` and the runtime-adapter floor — `codex >= 0.146.0` per [`.loom/docs/runtime-adapters.md`](../../.loom/docs/runtime-adapters.md). |
| tmux-server entrypoint | `tini` (PID 1) → a thin entrypoint script that starts (or resumes) a detached tmux session named `session`, then blocks forever. This is what makes the container *persistent* — see "Entrypoint behavior" below. |
| `CODEX_HOME` convention | `ENV CODEX_HOME=/home/loom/.codex-profile` — an empty, read-write directory owned by uid `1000` at build time. A per-account Codex profile volume binds over this path at container-start time (Phase 2's session lifecycle); it is never baked with content. |
| `uv` + `UV_PROJECT_ENVIRONMENT` | Pinned static `uv` binary (multi-arch, from `ghcr.io/astral-sh/uv`) so Judge/Auditor sessions can `uv run pytest` a Python repo; `python3` and `git` already come from loom-worker. `UV_PROJECT_ENVIRONMENT=/tmp/loom-uv-venv` (and `UV_CACHE_DIR=/tmp/loom-uv-cache`) keep uv's venv out of the mounted checkout, whose `.venv` may be a macOS one. `/tmp` is the image default for the non-private host-mounted shape (where `/workspace` is the checkout itself). A private-workspace seat overrides `UV_CACHE_DIR` and `UV_PROJECT_ENVIRONMENT` (`/workspace/cache/uv-venv`, outside `/workspace/repo` and on the same volume as `/workspace/cache/uv` so `uv` hardlinks packages instead of copying 330+ MiB onto `/tmp`), plus `GH_CACHE_DIR` and the Loom state dirs, to `/workspace/cache/*` at container create (#14929) — keeping the seat's 512 MB `/tmp` tmpfs clear; a step's own scratch is pointed at `/workspace/cache/<role>-<issue>.<id>` too, for the same reason (#17174, `defaults/docs/private-session-dispatch.md` → "A step's scratch directory"). |

On the next job admission after a host daemon update, Loom frees the legacy
`/tmp/loom-uv-venv` under the idle private seat's lease and sets
`UV_PROJECT_ENVIRONMENT=/workspace/cache/uv-venv` on the Docker exec. The
running container can keep using its existing worker binary.

**Zero secrets in this image**, same guarantee as the base image — verified
by [`test-image.sh`](test-image.sh)'s `docker history` scan (extended with
Codex/`CODEX_HOME`-adjacent patterns on top of the base image's own set).

## Entrypoint behavior

```
ENTRYPOINT ["/usr/bin/tini", "--", "/home/loom/.local/bin/loom-session-entrypoint.sh"]
CMD []
```

`tini` is PID 1: a minimal, well-tested init that forwards signals
(`SIGTERM`/`SIGINT` from `docker stop`) and reaps every zombie process
reparented to it — including anything a `docker exec`'d command leaves
behind. This is the "equivalent thin init that reaps zombies" ADR-0017
Decision 2 calls for as the alternative to a hand-rolled reaper loop.

Its one child, [`entrypoint.sh`](entrypoint.sh), does exactly two things:

1. Start a detached tmux session named `session` (`$LOOM_SESSION_TMUX_NAME`
   overrides the name) if one is not already running.
2. Block forever (`exec sleep infinity`).

**No daemon, no supervisor, no auto-start of any agent.** The container
idles at ~zero cost until something execs work into it. This image never
prescribes "the container IS the worker" any more than `loom-worker` does —
it just adds a persistence boundary the base image has no reason to need.

## Two ways to interact with a running container

Both use `docker exec`. Headless invocations have a bounded lifetime separate
from the persistent account container.

**Headless dispatch** (ADR-0017 Decision 2 — the normal path, what
Phase 2's session lifecycle CLI actually runs):

```bash
loom-daemon session-exec host --container <container> \
  --workdir "$PWD" --env "LOOM_WORKSPACE=$WORKSPACE" -- codex exec "do the thing"
```

`--workdir` is load-bearing (issue #8518): `docker exec` does not inherit
the caller's cwd, and Codex started in the image's `WORKDIR` (`/home/loom`)
refuses every prompt with "Not inside a trusted directory". Path parity
(`docker/worker/MOUNT-CONTRACT.md` §1) is what makes the host cwd valid
inside the container — which is also why the mount root handed to
`loom-daemon accounts session start --mount-workspace` should be the
directory that holds *every* checkout the container will serve, not one
repo. The image sets `git config --system safe.directory '*'` so a bind
mount that Docker Desktop presents as root-owned is still a repository to
git (and therefore to Codex) as uid 1000.

Exit codes, stdout/stderr, and the Codex `exec` transcript are exactly what
they would be running `codex exec` directly on a bare-metal host — nothing
about running inside this container changes `classify-error.sh`'s exit-code
handling or the runtime-adapter contract's usage accounting.

The adapter uses this transport automatically (#8773). It feature-checks
`loom-daemon session-exec protocol` **inside the container** before starting
Codex. Both host and image must support `loom-session-exec-v1`; older images
fail with exit 78 and an update prerequisite, never an unsupervised fallback.

Each invocation has a UUID and its own attached stdin lease. The host renews
every 250ms; the container refuses to start without an unexpired lease and
cancels after at most 2s without renewal. Expiry timestamps prevent delayed,
buffered startup from reviving an abandoned invocation; a monotonic 2s timer
also bounds recovery across wall-clock changes. Host/VM clocks must agree
within the 2s lease (a larger skew fails closed).

The host pins the launcher's lifetime with a Linux pidfd or macOS kqueue exit
watch, after verifying the adapter still belongs to that launcher. Thus a
daemon dying while intermediate shells survive also revokes the lease; PID
reuse cannot keep it alive. The captured shell uses a unique temporary cancel
marker to request cleanup and then waits, instead of signalling a reused PID.

On cancellation the Linux supervisor sends TERM to its own children, then
KILL after 1s, repeatedly adopting/reaping descendants as a subreaper. This
includes tools using `setsid` or double-forking. Only unreaped direct children
are signalled: no PID files, reusable PID lookup, account-wide `pkill`, or
container stop. Completion also reaps any descendants left by a normally
exiting worker. A private acknowledgement is stripped from stderr only after
the complete tree has been reaped; the captured adapter waits for that
acknowledgement before returning to the role runner's 5s TERM deadline.

Cooperative cancellation normally completes in about 1s. An uncatchable host
SIGKILL, lost transport, or daemon restart stops lease renewal: recovery takes
at most 2s to begin, then the 1s escalation grace plus scheduling/reaping time
(the fake-worker regression enforces a 4s budget). There can therefore be a
short overlap after abrupt death; restart recovery must wait at least 4s
before redispatching an abandoned invocation. These bounds assume a responsive
kernel and Docker VM; an uninterruptible process or frozen VM cannot be
acknowledged as clean. Missing acknowledgement is an explicit failure, not
proof of cleanup, and requires checking session health before redispatch.

Updating only the host does not upgrade an existing container. At an **idle
account boundary**, use `loom-daemon accounts session stop NAME` without
`--force` (it refuses active execs), then `loom-daemon accounts session start
NAME --image IMAGE --mount-workspace /Users/you/GitHub`. Stop removes the old
container while preserving the canonical external profile; the subsequent
start recreates it. Plain start on an existing container reuses its old image.
Verify its protocol before resuming dispatch. No auth copying or fresh login
is part of this update; the interactive re-login surface below is unchanged.

**Interactive re-login / inspection** (operator-only, rare — e.g. after a
dead Codex refresh chain requires an interactive `codex login`):

```bash
docker exec -it <container> tmux attach -t session
# ... interact, run `codex login`, etc. ...
# detach without killing the session: Ctrl-b d
```

Explicitly **not** a dispatch mechanism: nothing in the normal dispatch path
ever writes to this tmux session or scrapes its pane output. Driving work
through `tmux send-keys` was considered and rejected — see ADR-0017
Decision 2's "Rejected alternative" for the full reasoning (no real exit
code, no structured transcript, a second bespoke scraper).

## `CODEX_HOME` mount contract

```
ENV CODEX_HOME=/home/loom/.codex-profile
```

Empty at build time — a mount point, not baked content, following the same
pattern the base image already uses for `/home/loom/.loom/tokens`. The
standalone Codex package itself lives separately under
`/home/loom/.codex/packages/standalone` on the immutable rootfs (with symlinks
in `/home/loom/.local/bin`), so binding a per-account Codex profile volume
(owning that account's `auth.json` refresh chain — see ADR-0017 Decision 1)
over `/home/loom/.codex-profile` at container-start time never shadows the
installed binary:

```bash
docker run -d --name codex-session-<account> \
  --restart unless-stopped \
  -v "/path/to/codex-profiles/<account>:/home/loom/.codex-profile" \
  ghcr.io/2amlogic/loom-worker-session:<version>
```

The volume, not the image, is what makes a session container
account-specific — the image itself carries no account identity. Owning the
volume's lifecycle (creation, backup, session start/stop/status/attach
tooling) is Phase 2 scope, not this image's — shipped as `loom-daemon accounts
session start|stop|status|attach <name>` (issue #6925), layered on the
existing `loom-daemon accounts` profile store
(`loom-daemon/src/tokens_pool/session_lifecycle.rs`). Once a profile is
adopted by `session start`, it refuses further host-direct `CODEX_HOME` use
(`accounts reauth`/`status` on that profile) — the container is the sole
process allowed to touch the volume from then on.

## Derived session images and extra read-only mounts (issue #14019)

A repo whose checks need a domain toolchain (EDA tools, a Rust toolchain,
simulators) runs its contained sessions from a **derived image** built on
top of this one, named by two config keys (`accounts.session.image`,
`accounts.session.extraMounts` — full semantics in
[`defaults/docs/daemon-reference.md`](../../defaults/docs/daemon-reference.md)):

```dockerfile
# Dockerfile for the derived image
FROM ghcr.io/2amlogic/loom-worker-session:<version>
RUN apt-get update && apt-get install -y --no-install-recommends \
      gdsci-yosys ngspice \
    && rm -rf /var/lib/apt/lists/*
```

Build it, read its digest, and pin that digest in the consuming repo's
`.loom/config.json` (or the host-shared defaults tier):

```bash
docker build -t ghcr.io/example/loom-worker-session-eda:2026-11-01 -f Dockerfile .
docker push ghcr.io/example/loom-worker-session-eda:2026-11-01
docker inspect --format '{{index .RepoDigests 0}}' \
  ghcr.io/example/loom-worker-session-eda:2026-11-01
# → ghcr.io/example/loom-worker-session-eda@sha256:0123abcd…  ← this is what
#   accounts.session.image must carry: a tag alone is refused at parse.
```

**Layers that must not be touched.** The derived image may install
packages and files anywhere **except**:

* `/opt/loom/private-control/` — the sealed control bundle. The daemon
  verifies, before any container is created from the configured image, that
  the manifest's protocol, control version, forced guard policy, managed
  registration and per-asset digests still match what the running daemon
  enforces ([`private-control-bundle.md`](../../defaults/docs/private-control-bundle.md));
  an image that alters or drops them is refused with a diagnostic naming
  the asset.
* `CODEX_HOME` (`/home/loom/.codex-profile`) — a mount point by contract,
  never baked content.
* the entrypoint chain (`tini` → `loom-session-entrypoint.sh`) and the
  `session` tmux session it creates — the dispatch and stop-safety
  contracts observe them.

A daemon roll **refuses** a derived image that is not rebuilt: the
version-skew reconciler never recreates a host-mounted override seat (not
from its own digest pin and never from the stock tag), and a create-time
verification against the new daemon's enforced constants fails closed. The
fix is always "rebuild FROM the new base, push, update the digest pin" —
never pointing the pin back at the stock image — then either `stop` and
`start` the seat, or, for a private-clone seat recorded as following the pin
(created from it without `--image`, or marked once with `loom-daemon
accounts session follow-pin`, issue #17632), nothing more: the reconcile
pass moves the idle seat onto the new pin once that pin's bundle verifies.

**`accounts.session.extraMounts` is for data, not tools.** System-package
tools are linked against shared libraries across `/usr`; no per-path mount
carries that. A read-only mount of host data (`{"host": "/opt/pdk",
"container": "/opt/pdk"}`) is refused when its source touches the home
directory or a firewalled repository, or when its container target shadows
the workspace, the profile, the bundle or a credential path — see the
daemon reference for the full denylist. Track the derived image's
repository in `autonomous.dockerImageRetention.trackedRepos` so its old
tags are pruned per `keepLastN`.

**OpenCode seats need the CLI in the derived image (issue #14370).** This
image installs the native standalone Codex CLI (with no Node.js / `npm`) and
inherits Claude Code from the base; it installs **no** OpenCode CLI.
`loom-daemon accounts session start <name> --provider opencode` therefore
refuses the stock image, and the plumbing never installs the CLI for you. A
derived image serving OpenCode seats installs Node.js + `npm` (following the
checksum-verified tarball pattern in `docker/native/Dockerfile`) and
`opencode-ai@<OPENCODE_VERSION>` at the version
`.loom/docs/guardrail-parity-native.md` records as tested — the same pin
`docker/native/Dockerfile` and `.github/workflows/harness-pins.yml` carry.

`start` runs `opencode --version` in a throwaway container from the image and
refuses a CLI that is missing or outside the guarded range; the container runs
with `OPENCODE_DISABLE_AUTOUPDATE=1`. Seat mounts: `/home/loom/.loom-opencode-seat/data`
and `/home/loom/.loom-opencode-seat/config` are the seat's own directories —
treat them like `CODEX_HOME`, as mount points rather than baked content.

## Security posture of a host-mode session container (issue #9979)

Codex runs with its own sandbox off inside a session container
(`spawn-codex.sh` emits `-s danger-full-access`). Codex's bubblewrap sandbox
can't create a user namespace under Docker's default seccomp profile, nor
under Ubuntu's AppArmor userns restriction. The operator ruled on 2026-10-03
that the container is the boundary. `loom-daemon accounts session start`
therefore creates the container with:

- `--cap-drop ALL --security-opt no-new-privileges`, with Docker's default
  seccomp/AppArmor left in force;
- the account profile read-write at `CODEX_HOME`, **except** its
  `hooks.json`, `config.toml` and `loom-codex-hooks.json`. Each of those is
  bound read-only over its own path, as private-clone sessions bind them, and
  is created as an inert placeholder first if missing. With the sandbox off, a
  session could otherwise rewrite its own hook registration or trust state.
  The next session would then read as guard-ready while Codex skipped Loom's
  hook;
- **only the registered repositories** (`~/.loom/workspaces.json`) under
  `--mount-workspace`, read-write at path parity, not the whole parent;
- never `/`, the home directory or its ancestors, nor anything overlapping a
  `firewall: true` repository in the cached fleet roster (explicit deny);
- the daemon's GitHub App token dirs, read-only (overlaid read-only even
  inside a mounted repository);
- the label `loom.session-posture=container-boundary-v1`. `spawn-codex.sh`
  won't dispatch into a host-mode container without it, and also checks the
  container's actual `HostConfig` (no privileged mode, host namespaces, added
  caps, `unconfined` or docker.sock; `CapDrop ALL` and `no-new-privileges`
  present).
- The gate also requires the three profile control files to be read-only
  binds. In host mode it requires the container's copy of each to hash the
  same as the host file (`docker exec … sha256sum`).

A file bind does not follow a host-side replace: after `provision-codex-hooks.sh
install` or accepting hook trust, the container sees the old file, or (Docker
Desktop) no file. So after either step, **restart the session**:
`accounts session stop` and then `start`. The daemon's session reconciler does
not do this for you (it restarts stopped or missing containers and recreates
ones whose mounts drifted, not ones whose control files changed); the loop is
in `guardrail-parity-codex.md`, "Restarting or recreating session containers
by hand". Until then dispatch exits 78. Codex
0.160 runs normally with these files frozen. The exception is its interactive
TUI, which cannot save a folder-trust or hook-trust decision. For now, take
those decisions in a throwaway container with the profile writable (see
`guardrail-parity-codex.md`, "Procedure").

The Claude token pool and the operator's `~/.config/gh` are no longer mounted.
[`defaults/docs/guardrail-parity-codex.md`](../../defaults/docs/guardrail-parity-codex.md#session-containers-the-container-is-the-boundary-issue-9979)
has the full reach audit, the residual exposures (cloud metadata, host
services) and the rollout steps.

## Seat restart policy and engine-restart recovery (issue #14912)

Every persistent seat container is created `--restart unless-stopped` —
host-mounted seats since #10452, private-clone seats since #14912. Before
that, the private-clone `docker run` omitted the flag, so on a host with no
`loom-daemon` (session-only mode, #12708) — where no reconcile pass runs —
a Docker engine restart left every seat `Exited` until someone ran
`docker start` on each by hand. `unless-stopped`, not `always`, because
`accounts session stop` writes the operator hold and then removes the
container: the policy returns a seat after an engine restart or host reboot
and never resurrects one an operator retired. The disposable `--rm` helpers
of a private-clone create (control provisioning, the fresh-volume `chown`
initializer, the image bundle probe) carry no policy and stay ephemeral.

**One-time migration of a running legacy seat.** A binary upgrade does not
change an existing container's policy: both start paths reuse a running
seat or resume a stopped one as-is, so a seat created before #14912 keeps
its old `no` policy until it is recreated or migrated. For each account on
a session-only host, while its seat is running and not held:

```bash
seat="loom-codex-session-ACCOUNT"
docker inspect -f '{{.Id}} {{.HostConfig.RestartPolicy.Name}} {{.State.Running}}' "$seat"
# policy "no" → migrate in place (same container, no workspace churn):
docker update --restart unless-stopped "$seat"
docker inspect -f '{{.Id}} {{.HostConfig.RestartPolicy.Name}} {{.State.Running}}' "$seat"
```

The re-inspect must show the **same container ID** with the new policy. An
account deliberately stopped (`accounts session stop`, which holds it) or a
missing seat needs no migration: the next `accounts session start` recreates
the container with the policy. ([Docker restart
policies](https://docs.docker.com/engine/containers/start-containers-automatically/).)

**What an attended host recovers through Docker alone.** On a session-only
host Docker's policy is the whole recovery story:

- A healthy running seat returns after a Docker engine restart or host
  reboot with no Loom command.
- An account deliberately stopped through `accounts session stop` stays
  held and down — the container is removed and the hold stands until an
  operator `start`.
- A **missing** container is not something Docker can recover: recreating
  one is a separate lifecycle operation — the daemon's reconcile pass on a
  daemon host
  ([daemon-reference](../../defaults/docs/daemon-reference.md#codex-session-container-reconciler-10453)),
  the operator's `accounts session start` on a session-only host.

**Check on a disposable host** (the acceptance check for this issue): start
a healthy seat and let it run at least 10 s; deliberately stop a second
account with `accounts session stop`; restart Docker with no Loom daemon
running; then, before invoking any Loom start or shell command, inspect
each seat with the `docker inspect` line above. Expect the healthy seat's
original container ID, `unless-stopped`, and `running=true`; the stopped
account stays held and down. Repeat the healthy-seat check once more on a
pre-existing seat after the one-time migration.

## Re-authenticating a session-managed account (the ownership rule, issue #7389)

Once `session start` adopts a profile (writes its
`.session-managed.json` sentinel), `loom-daemon accounts reauth`/`status`
refuse to touch that profile's `CODEX_HOME` directly —
[`is_session_managed`](../../loom-daemon/src/tokens_pool/account_lifecycle.rs)
is the check both call sites consult before running a host-direct `codex
login`/`codex login status`. This is deliberate, not a bug to work around:
the session container is the single serializing owner of that account's
`auth.json` refresh chain (ADR-0017 Decision 1), and an ambient host `codex`
process racing it is exactly the clobber class the rule exists to prevent.

**So how do you interactively re-authenticate a session-managed account?**
Inside the container that already owns it — which is also the account's own
day-to-day interactive portal, not a special-case re-auth-only mode:

```bash
loom-daemon accounts session shell <account>   # or the `codex-agent <account>` alias
# ... inside the tmux window, if Codex reports an expired/invalid session:
codex login
# ... complete the login flow, then detach (Ctrl-b d) to leave Codex running
```

`shell` runs Codex *inside* the session container (a `docker exec`), so it is
the container's own process — it never opens `CODEX_HOME` from the host and
never trips `is_session_managed`'s refusal. A bare `docker exec -it <container>
tmux attach -t session` (no `shell` composite) works the same way for the same
reason: any process running *inside* the container is exempt from the
host-direct rule by construction, whether or not it went through `shell`.

If `accounts reauth <account>` on an already-adopted profile returns the
`is_session_managed` refusal, the fix is always this runbook, not overriding
or removing the sentinel file.

## Building and testing locally

Like the base image, this Dockerfile expects the base image to already exist
(locally or in a registry) rather than rebuilding it as part of the same
`docker build` — `BASE_IMAGE` is a plain build arg naming whatever tag you
want to build FROM:

```bash
# From the repo root, having already built (or pulled) a loom-worker image:
docker build -f docker/worker/Dockerfile -t loom-worker:dev .

docker build -f docker/session/Dockerfile \
  --build-arg BASE_IMAGE=loom-worker:dev \
  -t loom-worker-session:dev .

./docker/session/test-image.sh loom-worker-session:dev
```

`BASE_IMAGE` defaults to `ghcr.io/2amlogic/loom-worker:latest` if omitted,
for a quick pull-and-build without a local base image.

Manual smoke check beyond what `test-image.sh` automates:

```bash
docker run -d --name session-dev loom-worker-session:dev
docker exec session-dev tmux has-session -t session   # exit 0 = live
docker exec session-dev codex --version
docker exec -it session-dev tmux attach -t session    # Ctrl-b d to detach
docker rm -f session-dev
```

## Versioning and publishing

`.github/workflows/release.yml`'s `build-session-image` job builds and
pushes `ghcr.io/2amlogic/loom-worker-session:<version>` and `:latest` on
every GitHub Release, immediately after (and depending on) the
`build-worker-image` job — `<version>` is the same `scripts/version.sh`
value the base image and every other version-bearing file in the repo share,
passed as `--build-arg BASE_IMAGE=ghcr.io/2amlogic/loom-worker:<version>` so
the pair is always built against each other's exact matching version, never
`:latest`-to-`:latest` drift.

`build-session-image` publishes a multi-arch (`linux/amd64` + `linux/arm64`)
manifest under the same tags, mirroring `docker/worker/README.md`'s own
"Versioning and publishing" section — including pulling its `BASE_IMAGE`
from the already-published multi-arch `loom-worker` manifest rather than a
locally-built, single-arch one, so each platform's session layer builds FROM
the matching platform's base layer. Verify post-release with `docker
manifest inspect ghcr.io/2amlogic/loom-worker-session:<version>`. As with
the base image, CI's own smoke test only runs natively against the
`linux/amd64` leg (no native arm64 GitHub Actions runner here); verify an
arm64 build/run manually on an Apple Silicon or other arm64 host if you need
to validate that leg end to end.


## Private-clone workspaces

Issue #8785 adds an opt-in foundational lifecycle. Host-mounted sessions keep
all existing behavior; daemon routing and mutable Codex admission are separate
work in #8786/#8787. Use a session image containing both
`private-workspace protocol` (`loom-private-workspace-v1`) and `session-exec
protocol`; old images fail clearly, without an unsupervised fallback.

```bash
loom-daemon accounts session start agent-1 \
  --private-clone https://github.com/OWNER/REPO.git --base main --image SESSION_IMAGE
loom-daemon accounts session status agent-1 --json
loom-daemon accounts session job agent-1 --kind role --owner manual-check \
  --issue 123 --branch feature/issue-123 -- git status
loom-daemon accounts session stop agent-1 --json
```

Start persists the configured HTTPS repository/base and creates an independent
clone in `loom-codex-workspace-ACCOUNT` at `/workspace/repo`. Status and stop
continue reporting the private identity even after container removal. Repeat
the same start command to reuse the volume. Different repositories/bases,
account profiles, engines, container mounts or volume owners refuse reuse.
No credential is copied into the clone or URL. Existing external gh configuration
is mounted read-only; `GH_TOKEN`/`GITHUB_TOKEN` (GitHub) or
`GITEA_TOKEN`/`FORGE_TOKEN` (other HTTPS forges) may be supplied at job time.
Git's native helper accepts requests only for the configured forge host.
Local-path/SSH remotes and URL credentials are unsupported and fail before
creation. The account's existing persistent authentication profile remains its
single refresh owner.

**The seat image follows the daemon's release (#14112).** A private-clone
seat started without `--image` is created from
`ghcr.io/2amlogic/loom-worker-session:<daemon version>` — the tag this
release publishes, never the mutable `:latest` (which a seat created from an
older daemon still runs). `accounts.session.image` wins when it is
configured, and an explicit `--image` wins over both. The daemon's session
reconcile pass keeps a seat on the stock image in step with the daemon: when
a running seat's image is not the running daemon's release image, an **idle**
seat moves to the release image using its existing volume, clones and profile.
A busy seat waits. The reconciler obtains the image, checks mounts and rechecks
the seat and holds under the account lease. It keeps the original container
stopped while it provisions and verifies the replacement. If the replacement
fails, it restores the original container's name, controls and running state
before returning the error. If Docker also refuses restoration, the error
identifies the original container for recovery. Failed pulls back off because
the session image follows a release by about 25 minutes.
`accounts session status` reports the running and expected images when they differ.

An explicit `--image` selects the starting image. A tag or digest in the
current or legacy stock repository still follows the daemon's release once
idle, unless the seat is already on a newer release. The reconciler keeps
images from other repositories, a seat started with `--image`, and the
recorded `accounts.session.image` digest pin of a seat that does not follow
it.

**A seat can follow the configured pin (#17632).** The seat's record says how
its image was chosen. A seat started without `--image` while
`accounts.session.image` is set *follows the pin*: an idle following seat is
moved onto the pin whenever it changes (from its previous digest, or from a
stock image), after the new pin is pulled and its sealed bundle is proven
against this daemon. A seat started with `--image` never moves, even when
that equalled the pin; and a seat whose record predates this — every seat
created before #17632 — is never moved onto the pin until an operator marks
it once with `loom-daemon accounts session follow-pin`, which marks every
private seat on the host, reports each, converts no seat started with
`--image` and touches no container. Rolls onto the pin are limited to two
seats per host and pass. To move a seat that does not follow the pin to a
new release by hand, rebuild the image `FROM` the new base, update the
configured digest, then stop and start the seat.

**Several repositories per account (#10795).** The first `--private-clone`
repository stays at `/workspace/repo` (an existing single-repository volume,
container and unfinished work are untouched). Repeating `session start
--private-clone URL [--base B]` while the account is idle *registers* another
repository; nothing is cloned yet. `session job --repository URL` clones it
lazily to `/workspace/work/<owner>-<name>-<hash>` (the hash of the canonical
`host/path` keeps one basename under different owners or hosts apart), as an
independent Git root on the same account volume. A clone is staged and renamed
into place only when complete, so an interrupted clone is retried, never
treated as ready. A repository the fleet roster marks `firewall: true`
(notebook, corporate) is refused before any clone, and a job for an
unregistered repository is refused. The account-wide lease still admits one
job at a time across all of the account's clones, and every additional
registration is HTTPS only (like the primary) and keeps the base chosen when
it was registered: re-registering an existing repository with a different
base is refused until its clone is resolved deliberately. Dispatch is no
longer primary-repository-only (#10796): it resolves the workspace's
repository exactly as `session job --repository` does, so a seat holding
several repositories serves each of them. A launch admitted on private-clone
containment (#8787) draws only accounts whose registrations (primary or
additional) cover the workspace's repository; when no such account exists,
the refusal is one line naming the repository and any host-mode accounts,
which cannot provide containment (#14110).

**Declaring the repositories instead of starting each by hand (#14111).** The
per-account, per-host `session start --private-clone` step can be replaced by a
config key, `autonomous.sessionReconcile.privateClones`, in the machine or fleet
tier (or any other config tier):

```json
{ "autonomous": { "sessionReconcile": { "privateClones": {
  "ACCOUNT": [
    { "repository": "https://github.com/OWNER/REPO", "base": "main" }
  ]
} } } }
```

`base` defaults to `main`. The daemon's session reconcile pass registers each
declared repository that is missing, exactly as repeating `session start
--private-clone URL` would while the account is idle (still lazy: the clone is
made by the first job). A busy account is retried on a later pass and never
interrupted, and an operator `session stop` hold is never lifted. An account
with no binding behaves as before. Removing a binding never deletes a clone or
unfinished work: the pass WARNs that the repository is registered but no longer
declared, and keeps it. An unknown account, a non-HTTPS URL, a repository the
fleet roster marks `firewall: true`, a base that differs from the registered one,
or an account running a host-mounted session is refused with a log line naming
the key. A binding does not convert a host-mounted session. Edits apply on the
next pass (every `autonomous.sessionReconcile.intervalSecs`, default 60 s)
without a daemon restart. The full table is in
[daemon-reference](../../defaults/docs/daemon-reference.md) (session reconcile).

Several accounts serving the same repositories can share one named list
(#14699): declare it once under `autonomous.sessionReconcile.privateCloneSets`
and reference it per account instead of repeating the list for every seat —

```json
{ "autonomous": { "sessionReconcile": {
  "privateCloneSets": { "fleet": [ { "repository": "https://github.com/OWNER/REPO" } ] },
  "privateClones": { "seat-1": { "set": "fleet" }, "seat-2": { "set": "fleet" } }
} } }
```

— the reference resolves into exactly the bindings the inline list form yields
(same registration, drift and fail-closed rules; both forms can be mixed per
account). A reference naming an undefined or malformed set fails closed for
that account only.

`session job` is the explicit lease-consuming primitive for future dispatch.
`--kind role|sweep|interactive` shares one exclusion domain. It prepares the
remote base, optionally selects an issue branch, and runs the supplied command
through the supervised session-exec protocol. Existing branch tips are never
reset. Existing issue helpers may create worktrees entirely inside the volume.
The command is headless: interactive TTY/input is unsupported. Unleased
`session attach`/`session shell` refuse private sessions, including while idle;
private containers have no baseline tmux shell. Host Docker access remains an
operator authority, not an agent capability, and raw `docker exec` bypasses
must not be used for normal job dispatch.

Account coordination metadata lives in `.private-sessions/ACCOUNT` beside the
external profile directories. The process lock is account-wide; durable job
records contain owner, kind, issue/branch, container identity and resolved base.
A missing cleanup acknowledgement retains the job record. A dead PID or expired
timer cannot reclaim it: the original container must be absent/stopped on the
same Docker engine, or its process inventory must prove only the private idle
baseline remains. Detached/surviving children block recovery. Dirty worktrees,
untracked files and unpublished branch/detached commits block reuse without
resetting or deleting anything. Recover/publish that work deliberately before
retrying; unknown origin/metadata state also requires operator recovery.

To migrate a host-mounted session, finish its active work, run the existing
`session stop ACCOUNT` without `--force`, then run the private start command
with the selected repository and current image. Never try to change a live
container's mounts. Private stop retains the volume and account profile. To
retire a private configuration, first stop it, recover/publish all retained
work, and archive its external `.private-sessions/ACCOUNT` metadata and volume
before configuring another workspace; there is no automatic destructive
migration or volume cleanup. Shared caches and extra jobs per account are
explicitly deferred to #8788.

The ignored `private_workspace_docker` integration target is explicitly run by the
daily `ci-daily.yml` backstop. It builds synthetic credential-free fixtures and proves clone/worktree
operations, persistence, host/peer write denial, job exclusion, and retained
dirty/unpublished work. On macOS, supply a Linux build of the worker endpoint
with `LOOM_TEST_LINUX_BIN`; `LOOM_TEST_HOST_BIN` optionally selects the host build.

See [private session dispatch](../../defaults/docs/private-session-dispatch.md) for
scheduled roles, durable issue recovery, and the v1 host-control boundary.
