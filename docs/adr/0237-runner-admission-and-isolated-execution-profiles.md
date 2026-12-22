---
status: accepted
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

The Runner executes the image's guest probe directly in a disposable admission Pod. The image builder checks the probe protocol in `enterprise/infra/gcp/control/images.py`. Startup runs `admission_probe.py` when supplied by the image, otherwise `probe.py`. Only startup may invoke this proof. A failed proof blocks new work while supervision and stops continue.

## Choose a profile by the authority the work needs

- **Task execution** runs commands against the Task Layer with the Task's Egress policy and Background process lifecycle.
- **Journal evaluation** runs within one Run as UID 10000 with no network and a read-only root and mounts. Read the latest authorized export for each evaluation. Freeze writers before verifying and accepting the result.
  Each evaluation has its own Pod and keeps no variables (#2196). The current export arrives with every call, so one call can hold the whole computation. Nothing withdrawn can survive in a kernel, and no idle kernel holds memory. The cost is that a later call cannot reuse an expensive intermediate result. One Pod per session would keep it, but needs idle expiry and a stop on every authority change.
- **Document processing** runs a fixed extractor on isolated read-only input. Bound the output and confirm termination before releasing resources.

## Retirement and cutover

Drain old operations and stop old sessions before upgrading. The Runner enforces this at startup. It marks each journal record it creates with its sidecar protocol. An unmarked record left unfinished by the previous Runner blocks admission. This covers a running or unacknowledged `/v1/operations` result, a profile record that is not yet stopped, harvested and acknowledged, and a session whose Pod still runs the old `collector.py` sidecar. A receipt is acknowledged on the Runner generation that produced it, so a rollback can always finish it. While blocked, the Runner reports `Drain work from before the isolated-profile cutover` as its admission error and runs no probe. It answers every isolated-profile route with 503. Recovery and the uncertain-output sweep leave those records alone, and nothing calls into their Pods. Usage observation of their allocations continues under the permanent `/v1/allocations` contract. Activity still counts them, so the Cell is not stopped as idle. Stop new work on the previous Runner, roll back to it, finish the stops and receipts there, and upgrade again. An undelivered-cancel refusal and an old admission probe hold nothing and do not block. On the server, a Reference row committed before the cutover names no Document job. No remaining Runner route can start it, so reclamation and extraction settle it only when the Runner verifies the operation absent. The Runner reports a drained legacy operation as absent: stopped and acknowledged, or an undelivered-cancel refusal. It reports any other record under that ID as not a Document job. A row the Runner still holds, or a Runner refusing until its drain, keeps the row and its bytes. The Runner no longer serves `/v1/operations` or `/v1/sessions`, including their child routes. The four control contracts above remain permanent. A missing stop proof cannot release a writer.

Remove `runner/sandbox.py`, `runner/collector.py`, `runner/kernel.py` and `runner/python_cells.py`. Task commands and Completion Gate checks use Task Pods. Journal Query and Reference extraction use `/v2/journal-eval/sessions` and `/v2/document-jobs` respectively. Both isolated profiles start `isolated_worker.py` with an explicit profile. The Journal kernel reads `journal_access.py` and its trusted sidecar uses `journal_client.py`. The Document sidecar publishes a Unix socket on the request volume only after listening. Neither profile depends on a loopback output listener (#1961).
