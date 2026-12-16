# server

A Reinhardt project.

## Getting Started

### Using cargo-make (Recommended)

Install cargo-make:

```bash
cargo install cargo-make
```

Run the development server:

```bash
cargo make runserver
```

### Using manage command

```bash
# Run the development server
cargo run --bin manage runserver

# Run migrations
cargo run --bin manage migrate

# Create a new app
cargo run --bin manage startapp myapp

# Export the deterministic application contract
cargo run --bin manage contract export --format json
```

### Rust management shell (opt-in)

The generated `commands-shell` feature is intentionally not a default feature.
Enable it when starting the stateful Rust shell:

```bash
cargo run --bin manage --features commands-shell -- shell
cargo run --bin manage --features commands-shell -- shell -c \
  'println!("{}", settings.core.debug)'
```

`src/config/shell.rs` supplies `get_shell_config()`. The generated native
entry calls `shell_runtime_hook()` before Tokio starts, then selects
`execute_from_command_line_with_resolved_settings_and_shell` when the feature is
enabled; without it, the resolved-settings dispatcher remains active for
non-shell commands.

The shell binds concrete project `settings`, the copyable ORM `db` handle,
the application `di` context, and the stable `framework` alias. Unique
installed model names are imported automatically. A collision emits a
deterministically ordered warning with concrete registered crate paths instead
of choosing an ambiguous short name; the evaluator's `project_crate` alias can
reference those same types. Add project Rust with
`ShellConfig::with_prelude(...)`.

Interactive input supports top-level `.await`, preserves successful state, and
uses `>>> ` / `... ` for primary / multiline input. A panic, evaluator exit,
or Ctrl+C during evaluation clears user state and reloads every prelude layer.
`shell -c` evaluates one snippet, returns zero only on success, returns non-zero
on failure, and Reinhardt's own diagnostics do not repeat the raw source.
Arbitrary Rust, compiler output, panics, and user code can still print literals;
the shell is not a sandbox. History is best-effort at
`<platform local data directory>/reinhardt/shell/<package-name>.history`.
A missing file is a silent first run; directory-resolution, read, or write
failures warn without preventing startup.

`shell-rhai` has been removed. `shell` now means the Rust evaluator; old Rhai
syntax is not supported.

## Common Tasks

### Development

```bash
cargo make dev              # Run checks + build + start server
cargo make runserver-watch  # Start server with auto-reload
```

### Database

```bash
cargo make makemigrations   # Create new migrations
cargo make migrate          # Apply migrations
```

### Testing

```bash
cargo make test             # Run all tests
cargo make test-watch       # Run tests with auto-reload
```

### Code Quality

```bash
cargo make quality          # Run all checks (format + lint)
cargo make quality-fix      # Fix all issues automatically
```

### Help

```bash
cargo make help             # Show all available tasks
```

## Learn More

- [Generated ORM and Migration Guide](instructions/ORM_GUIDANCE.md)

## Routing

Each app exposes `urls::url_patterns() -> UnifiedRouter`. HTTP endpoints and
their access middleware are configured inside the `.server(...)` closure.
The single `#[routes]` function in `src/config/urls.rs` combines these app
aggregates with `mount_unified`, retaining child routing metadata and deferred
dependency registrations. Endpoint paths already include their public prefixes,
so the root mounts at `/` and preserves the existing API, authentication,
Federation, SSE, and frontend URLs.

The native HTTP listener acquires the shared request permit before reading a
body, applies route-specific body limits and a receive deadline, and retains
admission through handler completion. See [HTTP protection and observability](../docs/operations/http-observability.md).

The implementation follows the pinned framework's
[unified router](https://github.com/kent8192/reinhardt-web/blob/6e12816090b3dd4db592bfc74d0d622de4cef3d7/crates/reinhardt-urls/src/routers/unified_router.rs)
and [routing guide](https://github.com/kent8192/reinhardt-web/blob/6e12816090b3dd4db592bfc74d0d622de4cef3d7/crates/reinhardt-urls/README.md).

## Decision history

Apply the identity migrations before starting workers that record auxiliary
denial counts. The decision history endpoint accepts `include_counts=true` for
clients that can distinguish checks from count updates. The default response
keeps the original decision-only cursor. See [Authorization](../docs/authorization.md#what-the-decision-history-records)
for interruption and pagination semantics.

## PNG attachment validation

When a person acting directly attaches a finished PNG upload of at most
8 MiB to their own ordinary Thread on the original single Cell, the server
verifies the bytes under the channel lease. It releases that lease while
the local decoder checks the image. A credential or policy change can
finish during this calculation.

The attachment request reopens the channel as the same user and checks
the policy revision, Thread, placement and locked upload before using even
a decoder refusal. A stale input or policy revision produces a conflict.
A concurrent successful attachment can supply its existing receipt.
Blob reads, cross-Cell transfers, delegated access, Agent work and other
decoders retain their existing protection.

## Per-person MCP OAuth Connections

Connections belong to a person within a Tenant. A browser session, desktop
session, or Subject Credential for that person can list and disconnect their
own Connections through `/api/tenants/{tenant}/connections`. Both operations
check the live policy and require a user Subject. Member administration routes
require `connection.administer`.

Starting an authorization at `POST /api/tenants/{tenant}/connections/authorizations`
requires a dashboard browser session. The callback consumes a single-use state
bound to that browser and session, then checks the original Tenant and person
again before exchanging the code. Tokens remain in the Secret Store; API
responses contain Connection metadata only.
When the Secret Store cannot hold Connections, authorization returns HTTP 503
with `connection_unavailable`.

The callback's nonce-protected page posts an `aidash.connection` outcome to its
opener using the configured dashboard origin and closes. Without an opener,
it navigates to the dashboard path validated when authorization began, adding
the `connection` outcome parameter. A noscript link reaches the same destination.
See [ADR 0100](../docs/adr/0100-mcp-servers-authenticate-with-each-persons-own-oauth-connection.md) for the shared
contract.

## Resuming an interrupted upload

After a lost PATCH response, use HEAD on the same upload and continue at
the returned offset. An empty PATCH at the final offset waits for assembly
or restarts it. Retry after `UPLOAD_BUSY` or `UPLOAD_ASSEMBLING`. A stored
part that fails verification leaves the upload intact for recovery. Only
a mismatch between verified parts and the declared SHA-256 rejects the
upload with `UPLOAD_DIGEST_MISMATCH`.

Each transfer holds a database reservation for two minutes on the writer's
clock. Assembly renews it every 30 seconds during copying and transfer.
Maintenance checks expired reservations every minute and resumes complete
uploads from the retained parts. It can take multiple sweeps to drain a
backlog. The upload owner, offset, lease and digest are checked again
before exposing the bytes. Debug logs for completed parts and assemblies
include separate transport and publication durations.

## Generated with

This project was created using `reinhardt-admin startproject`.

Use `execution-pod ensure --space <space-uuid> --task <task-uuid>` to check an assigned Task Pod. Add `--layer-bytes <bytes>` to expand its PVC within the Space storage budget. The StorageClass must support volume expansion.
