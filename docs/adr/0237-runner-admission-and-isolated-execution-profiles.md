---
status: proposed
---

# 0237. Separate Runner admission from isolated execution profiles

Retire generic execution only after replacing its startup proof and migrating its callers (#1944, #2018). Four production control contracts remain permanently under `/v1`.

| Route                           | Contract                                          |
| ------------------------------- | ------------------------------------------------- |
| `GET /v1/health`                | Report Runner health and admission readiness.     |
| `GET /v1/activity`              | Supply the Cell's activity for the stop decision. |
| `GET /v1/allocations/receipts`  | Return outstanding allocation receipts.           |
| `POST /v1/allocations/{id}/ack` | Acknowledge a recorded receipt.                   |

Apply [ADR 0200](0200-workload-certificates.md) mutual TLS and Cell authorization. The Activity identity may only read its own Cell's activity. Aggregate unsettled work and latest completion across the operation journal, Execution Pods, Background processes and External Agent jobs. Count writers whose stop remains unconfirmed as active. Incomplete evidence cannot establish that the Cell is idle.

## Prove isolation before admitting work

Today `verify_isolation` submits a special operation to run `probe.py`. Give the trusted Runner a dedicated startup path independent of `/v1/operations`. Keep the source image's probe protocol gate in `enterprise/infra/gcp/control/images.py` and verify the live probe's isolation and resource evidence before admission. Only startup may invoke this proof. A failed proof blocks new work while supervision and stops continue.

## Choose a profile by the authority the work needs

- **Task execution** runs commands against the Task Layer with the Task's Egress policy and Background process lifecycle.
- **Journal evaluation** runs within one Run as UID 10000 with no network and a read-only root and mounts. Read the latest authorized export for each evaluation. Freeze writers before verifying and accepting the result.
- **Document processing** runs a fixed extractor on isolated read-only input. Bound the output and confirm termination before releasing resources.

Use ephemeral Pods wherever the profile needs stronger isolation than a Task's Execution Pod provides. Migrate Journal Query, Reference extraction, Completion Gate checks and their reconciliation paths to explicit profiles. Keep the collector readiness fix (#1961) active until retirement. Only after the independent proof and caller migration remove `/v1/operations`, `/v1/sessions`, `sandbox.py`, `collector.py`, `kernel.py` and `python_cells.py`.
