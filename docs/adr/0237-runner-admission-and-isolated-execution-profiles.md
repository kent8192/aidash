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
  Each evaluation has its own Pod and keeps no variables (#2196). The current export arrives with every call, so one call can hold the whole computation. Nothing withdrawn can survive in a kernel, and no idle kernel holds memory. The cost is that a later call cannot reuse an expensive intermediate result. One Pod per session would keep it, but needs idle expiry and a stop on every authority change.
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

## Profile routes and stop proof

Task commands and Completion Gate checks use Task Pods. Journal Query and Reference extraction use `/v2/journal-eval/sessions` and `/v2/document-jobs` respectively. `/v1/operations` and `/v1/sessions` do not exist, including their child routes.

Both isolated profiles start `isolated_worker.py` with an explicit profile. The Journal kernel reads `journal_access.py` and its trusted sidecar uses `journal_client.py`. The Document sidecar publishes a Unix socket on the request volume only after listening. Neither profile depends on a loopback output listener (#1961).

A missing stop proof cannot release a writer. Once a container has started, its Pod is deleted only after the node guard proves the stop. This also holds after a failed run and when the Runner restarts. The one other proof is the loss of the Node: Kubernetes then marks the Pod `DeletionByPodGC`, and the Runner releases it. A Pod that ended without the times of its containers, on a lost Node or not, is not charged: the allocation keeps `evidence_lost` and counts as pending evidence. The Runner finishes the stops of its earlier isolated Pods before it admits new work.

The typed Runner replaced the previous journal format (ADR 0236). The deployment-wide cutover drain was withdrawn because the typed Runner cannot resume or settle the old protocol and an unrelated old operation must not block new work. Drain old work with the matching Runner before upgrading. A legacy journal record at `<uuid>.json` reserves that operation ID. Document requests for it return unavailable and leave its evidence intact until the old work has been reconciled.

The Runner reports a Document job it does not know as absent. The server settles a Reference row that names no Document job only on that answer. Any other answer keeps the row and its bytes.
