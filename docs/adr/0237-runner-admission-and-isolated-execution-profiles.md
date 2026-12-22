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
- **Document processing** runs a fixed extractor on isolated read-only input. Bound the output and confirm termination before releasing resources.

## Settle work the Runner has no record of

Every Runner refusal carries a code, and the server decides by the code alone (#2197, [ADR 0196](0196-outside-failures-are-typed-not-flattened.md)). Two codes that share the status 404 mean different things:

- `operation_not_found`: the Runner serves this route and has no record under this ID. The work is lost, or it never started.
- `route_not_found`: the Runner does not serve this route. The server and the Runner run different versions. The work may still run, so nothing is settled.

A reply without a code, from a proxy or from another version, is an error of the call. It never counts as lost work. The Space Base transfer keeps the statuses of tus 1.0.

What a loss means depends on what the work could have done:

| Work                         | When the Runner has no record                                                                                     | Reason                                                                                |
| ---------------------------- | ----------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| Reference file extraction    | Send it again under a new operation ID. After three losses, counting the first request, fail with `runtime_lost`. | It only reads its own copy of the original. The loss says nothing about the document. |
| Extraction of a removed file | Release its storage at once.                                                                                      | A Pod that is left reads only its own copy and ends with its lifetime.                |
| One-shot document job        | Retry it as any other Runner failure. A cancel that finds no job is done.                                         | A refusal does not prove that no job exists, so the cancel is always sent.            |
| Journal Query session        | Treat it as stopped and answer `SESSION_RESET` with a new session.                                                | The kernel has no network and reads only its own export.                              |
| External Agent job           | Settle it as `uncertain`. Never send it again.                                                                    | It may have acted outside Aidash.                                                     |

A Runner that lost its state volume answers `operation_not_found` for work whose Pod still runs. That is accepted for the isolated profiles, because such a Pod can change nothing outside itself. The bound of three keeps a document that ends the Runner each time from being sent forever.

## Retirement and cutover

Drain old operations and stop old sessions before upgrading. The Runner enforces this at startup. It marks each journal record it creates with its sidecar protocol. An unmarked record left unfinished by the previous Runner blocks admission. This covers a running or unacknowledged `/v1/operations` result, a profile record that is not yet stopped, harvested and acknowledged, and a session whose Pod still runs the old `collector.py` sidecar. A receipt is acknowledged on the Runner generation that produced it, so a rollback can always finish it. While blocked, the Runner reports `Drain work from before the isolated-profile cutover` as its admission error and runs no probe. It answers every isolated-profile route with 503. Recovery and the uncertain-output sweep leave those records alone, and nothing calls into their Pods. Usage observation of their allocations continues under the permanent `/v1/allocations` contract. Activity still counts them, so the Cell is not stopped as idle. Stop new work on the previous Runner, roll back to it, finish the stops and receipts there, and upgrade again. An undelivered-cancel refusal and an old admission probe hold nothing and do not block. On the server, a Reference row committed before the cutover names no Document job. No remaining Runner route can start it, so reclamation and extraction settle it only when the Runner verifies the operation absent. The Runner reports a drained legacy operation as absent: stopped and acknowledged, or an undelivered-cancel refusal. It reports any other record under that ID as not a Document job. A row the Runner still holds, or a Runner refusing until its drain, keeps the row and its bytes. The Runner no longer serves `/v1/operations` or `/v1/sessions`, including their child routes. The four control contracts above remain permanent. A missing stop proof cannot release a writer.

Remove `runner/sandbox.py`, `runner/collector.py`, `runner/kernel.py` and `runner/python_cells.py`. Task commands and Completion Gate checks use Task Pods. Journal Query and Reference extraction use `/v2/journal-eval/sessions` and `/v2/document-jobs` respectively. Both isolated profiles start `isolated_worker.py` with an explicit profile. The Journal kernel reads `journal_access.py` and its trusted sidecar uses `journal_client.py`. The Document sidecar publishes a Unix socket on the request volume only after listening. Neither profile depends on a loopback output listener (#1961).
