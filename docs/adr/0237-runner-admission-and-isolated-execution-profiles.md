---
status: accepted
---

# 0237. Separate Runner admission from isolated execution profiles

The Runner has no generic execution route (#1944, #2018). It proves isolation once at startup, and isolated work names a fixed profile. Four production control contracts remain permanently under `/v1`.

| Route                           | Contract                                          |
| ------------------------------- | ------------------------------------------------- |
| `GET /v1/health`                | Report Runner health and admission readiness.     |
| `GET /v1/activity`              | Supply the Cell's activity for the stop decision. |
| `GET /v1/allocations/receipts`  | Return outstanding allocation receipts.           |
| `POST /v1/allocations/{id}/ack` | Acknowledge a recorded receipt.                   |

Apply [ADR 0200](0200-workload-certificates.md) mutual TLS and Cell authorization. The Activity identity may only read its own Cell's activity. Aggregate unsettled work and latest completion across the operation journal, Execution Pods, Background processes and External Agent jobs. Count writers whose stop remains unconfirmed as active. Incomplete evidence cannot establish that the Cell is idle.

## Prove isolation before admitting work

The Runner executes the image's guest probe directly in a disposable admission Pod. The image builder checks the probe protocol in `enterprise/infra/gcp/control/images.py`. Startup runs `admission_probe.py` when supplied by the image, otherwise `probe.py`. Only startup may invoke this proof. A failed proof blocks new work while supervision and stops continue.

## Choose a profile by the authority the work needs

- **Task execution** runs commands against the Task Layer with the Task's Egress policy and Background process lifecycle.
- **Journal evaluation** runs within one Run as UID 10000 with no network and a read-only root and mounts. Read the latest authorized export for each evaluation. Freeze writers before verifying and accepting the result.
- **Document processing** runs a fixed extractor on isolated read-only input. Bound the output and confirm termination before releasing resources.

## Profile routes and stop proof

Task commands and Completion Gate checks use Task Pods. Journal Query and Reference extraction use `/v2/journal-eval/sessions` and `/v2/document-jobs` respectively. `/v1/operations` and `/v1/sessions` do not exist, including their child routes.

Both isolated profiles start `isolated_worker.py` with an explicit profile. The Journal kernel reads `journal_access.py` and its trusted sidecar uses `journal_client.py`. The Document sidecar publishes a Unix socket on the request volume only after listening. Neither profile depends on a loopback output listener (#1961).

A missing stop proof cannot release a writer. Once a container has started, its Pod is deleted only after the node guard proves the stop. This also holds after a failed run and when the Runner restarts. The Runner finishes the stops of its earlier isolated Pods before it admits new work.

The Runner reports a Document job it does not know as absent. The server settles a Reference row that names no Document job only on that answer. Any other answer keeps the row and its bytes.
