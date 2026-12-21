//! Exec-through systemd fixture shared by native launcher tests.
use super::exec_support;
use std::process::Command;

pub fn scoped_worker(root: &std::path::Path, mut command: Command) -> Command {
    let runner = r#"#!/bin/sh
set -eu
unit=unnamed literal=no memory=unset description=unset
while [ "$1" != -- ]; do
    case "$1" in
        --version) exit 0 ;;
        --unit=*)
            [ "${REJECT_UNIT:-0}" = 0 ] || exit 1
            unit=${1#--unit=} ;;
        MemoryMax=*)
            [ "${REJECT_MEMORY:-0}" = 0 ] || exit 1
            memory=${1#MemoryMax=} ;;
        --description=*) description=${1#--description=} ;;
        --expand-environment=no) literal=yes ;;
    esac
    shift
done
shift
if [ "${DBUS_SESSION_BUS_ADDRESS:-}" != unix:path=/fixture/bus ]; then
    echo 'Failed to connect to bus' >&2
    exit 1
fi
if [ "$1" != true ]; then
    printf '%s literal=%s memory=%s description=%s\n' "$unit" "$literal" "$memory" "$description" >> "$SCOPE_LOG"
    # systemd-run reports its own exit 1 when it cannot execute the CLI.
    target=$(command -v "$1") && [ -x "$target" ] || exit 1
fi
exec "$@"
"#;
    exec_support::write_executable(&root.join("systemd-run"), runner);
    command
        .env("PATH", format!("{}:{}", root.display(), std::env::var("PATH").unwrap()))
        .env_remove("XDG_RUNTIME_DIR")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/fixture/bus")
        .env("LOOM_AGENT_SCOPE", "1")
        .env("LOOM_SWEEP_MEMORY_MAX", "off")
        .env("LOOM_NATIVE_CONTAINERIZED", "0")
        .env_remove("LOOM_SPAWN_CONTAINERIZED")
        .env("SCOPE_LOG", root.join("scopes"));
    command
}
