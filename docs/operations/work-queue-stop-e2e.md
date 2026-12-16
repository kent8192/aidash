# Work Queue Stop & Settle E2E (#1732)

Verifies on a real local Aidash stack (`aidash server`, `aidash worker`, PostgreSQL, NATS, OIDC fixture, and a deterministic HTTP model fixture) that stopping a Task Plan Card with a 3-item Work Queue while 2 items are running and 1 is pending settles cleanly:

1. Within 60 s of the stop, every Item Task and Participant Task has status `CANCELLED`.
2. Within 60 s of the stop, every Item/Participant Task Run is in a terminal phase (`COMPLETED`, `FAILED`, `CANCELLED`).
3. All 3 queue items report `cancelled`.
4. The Task Plan entry never reports `finished` (or `stopped`) before all Item/Participant Tasks are `CANCELLED` and all Runs are terminal.

## Prerequisites

- Docker running locally (for `tests/fixtures/compose.yaml` PostgreSQL + NATS containers).
- Built `aidash` and `manage` binaries in the same directory (either debug or release):

```bash
cargo build --locked -p aidash-server --bin aidash --bin manage
```

## Run

Default mode stops the Card through the user-facing flow stop endpoint (`POST /api/tenants/{tenant}/flows/{root_task}/stop`):

```bash
python3 scripts/e2e_work_queue_stop_settle.py --binary target/debug/aidash
```

To test stopping the Task Plan entry through `task_plan_apply` (`operation: "stop"`) instead:

```bash
python3 scripts/e2e_work_queue_stop_settle.py --binary target/debug/aidash --stop-mode plan
```

Useful options:

- `--binary PATH`: path to `aidash` (expects sibling `manage`; defaults to `$AIDASH_BINARY` or `target/debug/aidash`).
- `--stop-timeout SECONDS`: settle SLA in seconds (default `60.0`).
- `--keep`: leave the server running after verification for manual inspection.
- `AIDASH_E2E_PORT`: override the loopback server port (default `18082`).

Logs and the final JSON report are written under `private/e2e-wq-stop/`.

## Unit tests for the E2E fixture

```bash
python3 -m unittest scripts/test_e2e_work_queue_stop_settle.py
```
