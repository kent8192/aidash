---
status: deprecated
---

# Exchange files in Threads and retain copies in Node Drive

For [#1341](https://github.com/kent8192/aidash/issues/1341), Participants on the same Node exchange files directly through the Threads declared in their Topology while work is underway. The sender attaches the selected bytes to a message for the intended recipient. The host checks the sender and recipient under the existing authorization rules. The recipient identifies the exact file by its Thread Attachment and SHA-256 digest and can import it into its own Task Layer.

Node Drive holds a copy of the exact bytes exchanged, as well as other work by-products. By default they go in a Root Task folder under the requester's private folder. Drive copies follow the Node Drive publication, visibility and Read dependency rules in [ADR 0160](0160-deliverables-live-in-node-drives.md) and [ADR 0182](../0182-drive-publication-checks-what-was-read-and-merges-by-file-kind.md). Sharing with a wider audience is an explicit Drive publication. [ADR 0177](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md) governs Tasks that wait for a confirmed version of a result.

The host checks permission for both the Thread exchange and the Drive copy before dispatch. A recipient can use the Thread Attachment while the Drive copy is pending. A temporary Drive failure leaves the copy pending for retry against the same attachment and digest. The host reports copy status and notifies the Conductor when a failure such as revoked authority requires intervention.

The host can read the files into temporary storage before it decides whether to
send a message. It commits the attachments, their [lineage bindings](../0253-task-settlement-typed-failures-and-deliverable-lineage.md)
and the Drive copy request with the source message. A refused exchange leaves
no attachment. For example, a Participant who can answer an Ask but cannot
write in its Thread can retry the reply with text alone.

The Participant chooses which other by-products to publish, such as a source ledger, a validation log or a reusable script. A Task can require named by-products in its completion criteria. Temporary files and regenerable caches follow normal Task Layer handling.

Successful Root Task completion checks the by-products a Task declares in
`required_byproducts`: each named file must exist in the Root Task's Node Drive
`byproducts` folder and be written by one of that Task's Participant Tasks. An
exchange copy is not part of that check. The host queues exchange copies under
the Root Task's `exchanges` folder when a message carries files; a pending or
failed copy is reported and retried against the same attachment and digest, but
it does not block completion, because the recipient already holds the Thread
Attachment. If the original destination becomes unavailable, the publisher can
use another authorized destination under the existing Drive rules.

For a file exchange, include local Task Layer paths in `files` on `ask`, `pass`,
`work_return` or `write_note`. An intended recipient receives attachment IDs and
SHA-256 digests in its Thread. A confirmed Task Plan input can name the original
message without the exchange notice. Read that message with `thread_read`
(`kind=message`) for the attachment ID, then read the attachment with
`kind=attachment` and `representation=metadata` for `metadata.sha256`. This
field is available for files delivered to the Run, including confirmed Node
inputs, under the current read checks. Call `attachment_copy` with the attachment
ID to import it into the receiver's Task Layer. Its response contains the local path,
the byte count and the digest. Pass `expected_sha256` to make the copy fail
unless the attachment has that digest; the recipient can then reject bytes that
do not match what the sender reported.

The default archive paths are `private/<requester>/tasks/<root-task>/exchanges`
for exchanges and `private/<requester>/tasks/<root-task>/byproducts` for other
files. A Participant publishes by-products with `drive_publish`. A planned Task
can list required names in `required_byproducts`. The Root Task checks the
current Drive entries before completing successfully.
