# Testing Strategy

## Daemon Integration Tests (Issue #13)

**Location**: `loom-daemon/tests/`

Comprehensive integration test suite for the daemon with 9 passing test cases:

**Test Infrastructure** (`tests/common/mod.rs`):
- `TestDaemon`: Manages isolated daemon instances with unique socket paths
- `TestClient`: Async IPC client with helper methods for all operations
- tmux helper functions for session management and cleanup
- Proper isolation with `#[serial]` attribute to prevent race conditions

**Test Coverage** (`tests/integration_basic.rs`):
1. Basic IPC (Ping/Pong, malformed JSON handling)
2. Terminal lifecycle (create, list, destroy)
3. Working directory support
4. Input handling
5. Multiple concurrent clients
6. Error conditions (non-existent terminals)

**Running Tests**:
```bash
npm run daemon:test                    # Run all daemon tests
npm run daemon:test:verbose           # With full output
cargo test --test integration_basic   # Run specific test file
```

**Key Implementation Details**:
- Daemon uses internally-tagged JSON: `{"type": "Ping"}`, `{"type": "CreateTerminal", "payload": {...}}`
- Tests use `LOOM_SOCKET_PATH` env var for isolation
- Each test spawns isolated daemon in temp directory
- Automatic cleanup on test completion

## Debugging

1. **Running-sweep inspection**: `mcp__loom__list_sweeps` and `mcp__loom__get_sweep_status --sweep_id <id>` (the daemon holds sweep state in memory)
2. **Tail logs**: `tail -f ~/.loom/daemon.log` (Rust daemon) and `tail -f .loom/logs/sweep-issue-<N>.log` (per-sweep logs, also tailable via `mcp__loom__tail_sweep_log`)
3. **tmux sessions**: `tmux -L loom list-sessions`
