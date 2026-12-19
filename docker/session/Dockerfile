# syntax=docker/dockerfile:1
#
# loom-worker-session image (#6899, Epic #6896 Phase 1) — the session-capable
# layer FROM loom-worker that Phase 2's per-account persistent Codex session
# containers run. Full architecture: docs/adr/0017-session-container-architecture.md
# (two container lifetimes — this image serves the PERSISTENT one; headless
# `docker exec` dispatch; tmux as an operator-only interactive re-login
# surface, never a dispatch mechanism).
#
# What this layer adds ON TOP OF loom-worker, and nothing else:
#   1. OpenAI Codex CLI (native standalone package via OpenAI's official
#      release-verified `install.sh` — no Node.js / npm required),
#      version-verified at build time against both the pinned `CODEX_VERSION`
#      and the runtime-adapter floor — codex >= 0.146.0, see
#      .loom/docs/runtime-adapters.md. Unpacked under `/home/loom/.codex`
#      (outside the `/home/loom/.codex-profile` mount point) with symlinks in
#      `/home/loom/.local/bin`.
#   2. A long-lived tmux-server entrypoint: `tini` (a real, zombie-reaping
#      init) is PID 1, and its one child starts a detached tmux session and
#      then blocks forever. `docker exec <container> codex exec …` delivers
#      headless work (ADR-0017 Decision 2); `docker exec -it <container>
#      tmux attach -t session` is the operator's interactive re-login surface
#      (e.g. `codex login` after a dead refresh chain). No daemon, no
#      supervisor, no auto-start of any agent — the container idles at
#      ~zero cost until something execs work into it.
#   3. CODEX_HOME convention: ENV CODEX_HOME=/home/loom/.codex-profile, an
#      empty, read-write directory owned by uid 1000 at build time — the
#      mount point a per-account Codex profile volume binds over at
#      `docker run`/session-start time (Phase 2). Zero secrets baked in,
#      verified by docker/session/test-image.sh's docker-history scan.
#
# FROM contract: same-version pin. `BASE_IMAGE` defaults to `:latest` for
# convenient local/manual builds, but the release workflow always passes
# --build-arg BASE_IMAGE=ghcr.io/2amlogic/loom-worker:<version> so the pair
# locksteps exactly the way loom-worker locksteps with loom-daemon. See
# docker/session/README.md for the full contract, entrypoint behavior, and
# attach/exec usage.

ARG BASE_IMAGE=ghcr.io/2amlogic/loom-worker:latest
FROM ${BASE_IMAGE}

# SHELL (bash -o pipefail -c, #6409) is inherited from the base image's own
# SHELL instruction — Docker persists it into the image config, so a failing
# `curl | sh`-shaped RUN step below fails this build immediately instead of
# silently producing a broken layer. See docker/worker/README.md "Build
# SHELL" for the mechanism this relies on.

ARG DEBIAN_FRONTEND=noninteractive

# Pinned, already-verified Codex CLI version — NOT floating `@latest`, so a
# future upstream Codex release cannot silently change this image's behavior
# out from under an unrelated rebuild. The pin itself tracks upstream latest:
# .github/workflows/harness-pins.yml bumps it in a PR whose CI runs
# test-image.sh, including the real-engine hook check, against the new CLI. CODEX_MIN_VERSION is the
# runtime-adapter floor this build enforces regardless of which version is
# pinned above it; bump both deliberately together when the floor moves.
ARG CODEX_VERSION=0.179.0
ARG CODEX_MIN_VERSION=0.146.0

USER root

# --- tini + safe.directory ------------------------------------------------
# tini: a minimal, well-tested init (~750 lines of C) that becomes this
# image's PID 1 below — it forwards signals and reaps every zombie
# reparented to it (including anything a `docker exec`'d command leaves
# behind), which is the "equivalent thin init that reaps zombies" ADR-0017
# Decision 2 calls for as an alternative to a bespoke reaper loop.
# safe.directory=*: the only repositories this container ever sees are the
# ones `session_lifecycle::create()` bind-mounted on purpose, and on Docker
# Desktop (macOS) a bind mount is presented as owned by root while Codex runs
# as uid 1000 — without this, `git` reports "dubious ownership", Codex's own
# repo check then sees "not a repository", and every headless dispatch is
# refused with "Not inside a trusted directory" (issue #8518). System-level
# so it holds for whatever HOME a `docker exec` ends up with.
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends tini \
    && git config --system --add safe.directory '*' \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

# --- uv (Python project runner) ---------------------------------------
# python3 and git are already in loom-worker; uv is the missing piece for a
# Judge/Auditor session to run a Python repo's tests (`uv run pytest`). Pinned
# static multi-arch binary copied from Astral's official image — not the
# unpinned `curl | sh` installer.
#
# UV_PROJECT_ENVIRONMENT keeps uv's venv out of the mounted checkout, whose
# `.venv` may be a macOS one that exec-fails on Linux. It lives under /tmp
# because private-workspace sessions run `--read-only --user 1000:1000` with
# only /tmp (tmpfs) and the workspace volume writable, so a path under
# /home/loom would be read-only there; /tmp is writable in both session
# shapes. UV_CACHE_DIR is moved for the same reason (default ~/.cache/uv).
# The env dir is shared by every project in the container, so uv recreates it
# when switching repos.
COPY --from=ghcr.io/astral-sh/uv:0.13.5 /uv /uvx /usr/local/bin/
ENV UV_PROJECT_ENVIRONMENT=/tmp/loom-uv-venv
ENV UV_CACHE_DIR=/tmp/loom-uv-cache

USER loom
WORKDIR /home/loom

ENV PATH="/home/loom/.local/bin:${PATH}"

# --- OpenAI Codex CLI (native standalone installer, #17393) ---------------
# Fetches the version-matched `install.sh` and its published SHA-256 digest
# from `releases.openai.com/codex` (falling back to GitHub Releases
# `openai/codex` `rust-v*`), verifies the installer digest, and runs it with
# `CODEX_HOME=/home/loom/.codex` BEFORE `ENV CODEX_HOME=/home/loom/.codex-profile`
# is set below so `packages/standalone` lives on the immutable container
# rootfs and is never shadowed when a per-account profile volume binds over
# `/home/loom/.codex-profile`. `install.sh` itself verifies the downloaded
# platform archive against `codex-package_SHA256SUMS` and the release digest.
# A checksum mismatch is fatal even when a fallback source is available.
RUN set -euo pipefail; \
    DOWNLOAD_DIR="$(mktemp -d)"; \
    trap 'rm -rf -- "$DOWNLOAD_DIR"' EXIT; \
    RELEASE_JSON="${DOWNLOAD_DIR}/release.json"; \
    INSTALL_SCRIPT="${DOWNLOAD_DIR}/install.sh"; \
    CURL=(curl -fsSL --retry 5 --retry-all-errors --retry-max-time 60 --connect-timeout 30 --max-time 60); \
    fetch_codex_installer() { \
      local asset url digest; \
      "${CURL[@]}" --output "${RELEASE_JSON}" "$1" || return; \
      asset="$(jq -ers 'select(length == 1) | .[0] \
        | first(.assets[] | select(.name == "install.sh")) \
        | select((.browser_download_url | strings | test("^https://[^[:space:][:cntrl:]]+\\z")) \
          and (.digest | strings | test("^sha256:[0-9a-fA-F]{64}\\z"))) \
        | [.browser_download_url, .digest] | @tsv' "${RELEASE_JSON}")" || { \
          echo "No install.sh asset with a published SHA-256 in $1" >&2; \
          return 1; \
        }; \
      IFS=$'\t' read -r url digest <<< "$asset"; \
      "${CURL[@]}" --output "${INSTALL_SCRIPT}" "$url" || return; \
      INSTALL_SHA256="${digest#sha256:}"; \
    }; \
    if ! fetch_codex_installer "https://releases.openai.com/codex/releases/${CODEX_VERSION}/release.json" \
      && ! fetch_codex_installer "https://api.github.com/repos/openai/codex/releases/tags/rust-v${CODEX_VERSION}"; then \
      echo "FATAL: could not download Codex ${CODEX_VERSION} install.sh from OpenAI or GitHub" >&2; \
      exit 1; \
    fi; \
    printf '%s  %s\n' "${INSTALL_SHA256}" "${INSTALL_SCRIPT}" | sha256sum -c -; \
    CODEX_NON_INTERACTIVE=1 \
      CODEX_HOME=/home/loom/.codex \
      CODEX_INSTALL_DIR=/home/loom/.local/bin \
      sh "${INSTALL_SCRIPT}" --release "${CODEX_VERSION}"; \
    if [ -x /home/loom/.codex/packages/standalone/current/bin/codex-code-mode-host ] \
         && [ ! -e /home/loom/.local/bin/codex-code-mode-host ]; then \
      ln -s /home/loom/.codex/packages/standalone/current/bin/codex-code-mode-host \
        /home/loom/.local/bin/codex-code-mode-host; \
    fi; \
    test -x /home/loom/.local/bin/codex; \
    test -x /home/loom/.local/bin/codex-code-mode-host; \
    CODEX_VERSION_OUTPUT="$(codex --version)"; \
    echo "Installed: ${CODEX_VERSION_OUTPUT}"; \
    CODEX_VERSION_RE='^codex-cli ([0-9]+\.[0-9]+\.[0-9]+)$'; \
    if [[ ! "${CODEX_VERSION_OUTPUT}" =~ ${CODEX_VERSION_RE} ]]; then \
      echo "FATAL: unrecognized codex --version output: ${CODEX_VERSION_OUTPUT}" >&2; \
      exit 1; \
    fi; \
    CODEX_ACTUAL="${BASH_REMATCH[1]}"; \
    if [ "${CODEX_ACTUAL}" != "${CODEX_VERSION}" ]; then \
      echo "FATAL: codex ${CODEX_ACTUAL} != pinned ${CODEX_VERSION}" >&2; \
      exit 1; \
    fi; \
    LOWEST="$(printf '%s\n%s\n' "${CODEX_MIN_VERSION}" "${CODEX_ACTUAL}" | sort -V | head -1)"; \
    if [ "${LOWEST}" != "${CODEX_MIN_VERSION}" ]; then \
      echo "FATAL: codex ${CODEX_ACTUAL} is below the ${CODEX_MIN_VERSION} floor (.loom/docs/runtime-adapters.md)" >&2; \
      exit 1; \
    fi

# --- Private-session control bundle (issue #8839) ----------------------
# The image-owned half of the `loom-private-control-v1` boundary: every guard
# script a private Codex session's `pre_tool_use` hook executes, plus every
# library those guards source, staged OUTSIDE the worker's clone and sealed by
# digest. A private session's registered hook names
# /opt/loom/private-control/hooks/guard-codex-bridge.sh, so deleting or
# rewriting the copies in the worker's own writable clone changes nothing about
# enforcement — the demonstrated escalation in #8839.
#
# root-owned + `chmod a-w` + the container's read-only rootfs
# (`session_lifecycle`/`private_workspace::docker::create` runs with
# `--read-only` and uid 1000) are three independent reasons the worker cannot
# write here; `loom-daemon private-workspace control` additionally PROVES
# non-writability at every admission rather than trusting any of them.
#
# guard-destructive.sh is deliberately a COPY OF THE GENERIC GUARD, not the
# dispatcher: the dispatcher prefers
# $LOOM_PROJECT_ROOT/.claude/skills/repo/hooks/guard-destructive.sh, which
# inside a private session is a worker-writable path — "switch to another
# guard" is exactly one of the routes this boundary has to close. The seal step
# refuses to build if those two digests ever diverge.
#
# THIS IMAGE IS ONLY HALF THE BOUNDARY. Control v2 additionally requires the
# account profile's hook registration ($CODEX_HOME/hooks.json), Codex's own
# trust state (config.toml) and Loom's readiness receipt to be bound READ-ONLY
# over their own paths — mount topology only the HOST can establish, at
# `docker run` time. A plain `docker run` of this image therefore reports
# `profile-mutable`, not `ready`, and that is correct: an image that claimed
# `ready` without those binds would be claiming a protection it does not have.
# docker/session/test-image.sh asserts both shapes.
USER root
COPY defaults/hooks/guard-codex-bridge.sh \
     defaults/hooks/guard-destructive-generic.sh \
     defaults/hooks/guard-loom-workflow.sh \
     defaults/hooks/guard-worktree-paths.sh \
     /opt/loom/private-control/hooks/
COPY defaults/hooks/guard-destructive-generic.sh /opt/loom/private-control/hooks/guard-destructive.sh
COPY defaults/scripts/lib/canonical-path.sh \
     defaults/scripts/lib/config-resolver.sh \
     defaults/scripts/lib/default-branch.sh \
     defaults/scripts/lib/installed-file-guard.sh \
     defaults/scripts/lib/worktree-root.sh \
     /opt/loom/private-control/scripts/lib/
# The hook provisioner is sealed here too, because it both WRITES and CHECKS
# the readiness evidence: running the clone's copy would let a worker certify
# its own readiness by replacing one tracked file. Sealed beside the bridge, so
# its own default resolution ($SCRIPT_DIR/../hooks/guard-codex-bridge.sh)
# already lands inside this bundle.
COPY defaults/scripts/provision-codex-hooks.sh /opt/loom/private-control/scripts/
# Seal with the Codex CLI actually installed above on PATH — the manifest
# records the OBSERVED version, never the build argument, so a bumped pin
# cannot claim compatibility it did not demonstrate. Fails the build if the
# CLI is missing, below the schema floor, or if any declared asset is absent.
RUN PATH="/home/loom/.local/bin:${PATH}" \
      loom-daemon private-workspace seal-control --root /opt/loom/private-control \
    && chown -R root:root /opt/loom/private-control \
    && chmod -R a-w /opt/loom/private-control \
    && chmod -R a+rX /opt/loom/private-control
USER loom

# --- CODEX_HOME convention --------------------------------------------
# Empty at build time (mount point, not baked content) — a per-account
# Codex profile volume binds over this path at container-start time
# (Phase 2). Created by the `loom` user so it is owned by uid 1000 with no
# extra chown step.
ENV CODEX_HOME=/home/loom/.codex-profile
RUN mkdir -p "${CODEX_HOME}"

# --- tmux-server entrypoint (Decision 2) --------------------------------
COPY --chown=loom:loom docker/session/entrypoint.sh /home/loom/.local/bin/loom-session-entrypoint.sh
RUN chmod 0755 /home/loom/.local/bin/loom-session-entrypoint.sh

WORKDIR /home/loom

# tini is PID 1 (signal forwarding + zombie reaping); its one child is the
# entrypoint script, which starts the detached tmux session and then blocks
# forever. No CMD — this image is not the "run a shell for inspection"
# shape the base image's own CMD ["/bin/bash"] is; it is always the
# persistent session server, so any inherited CMD is cleared below.
ENTRYPOINT ["/usr/bin/tini", "--", "/home/loom/.local/bin/loom-session-entrypoint.sh"]
CMD []
