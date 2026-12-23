# Skills-first agent creation

Register reusable Skills, then select their exact versions when creating an agent.
The agent's additional instructions are optional when at least one Skill is selected.
Existing agents with custom instructions and no Skills remain valid. Generation
policy templates also accept Skills without additional instructions.

## Importing existing Skills

In Registry, choose `skill` in the registration form. Enter a public GitHub
repository, root tree (`/tree/<ref>`) or Skill directory (`/tree/<ref>/<path>`),
`SKILL.md` blob or raw URL, or upload a local `SKILL.md`. A
`skills.sh/<owner>/<repo>/<skill>` page URL loads
the registry's complete snapshot; a `skills.sh/<owner>/<repo>` URL lists
Skills from its GitHub repository. Repository URLs list discovered Skills for
selection.
The GitHub importer pins the source to a commit and copies files from the
selected Skill directory (up to 64 files and 256 KB total). Binary assets are
stored as base64 and oversized packages are rejected. Root-level Skills load
`SKILL.md` and common `references/`, `scripts/`, `assets/`, and `templates/`
directories. The importer
validates YAML `name` and `description` fields, preserves the complete Markdown
(including license metadata), and lets the Deployment Administrator review all imported text
before saving. Private repositories, arbitrary hosts, packs, and archive URLs
are not supported by this importer.
The UI links to the Anthropic and OpenAI Skills repositories. Register a new
version when adopting an upstream update.

## Preinstalled Office Skills

New Tenant Registries receive **PowerPoint (Anthropic, Apache-2.0)**,
**Word (Anthropic, Apache-2.0)**, and **Excel (Anthropic, Apache-2.0)**.
Existing Tenants keep their Registries: the preinstallation runs when a
Tenant is created, so an upgrade does not add these definitions, and a
Tenant that wants them registers the same versions through the normal
Registry import.
Approve the formats you need in Catalog and bind
`anthropic-office.pptx@1.0.0`, `anthropic-office.docx@1.0.0`, or
`anthropic-office.xlsx@1.0.0` to the Agent. Give the Agent
an approved command capability in its Scratch Space and an approved way to
deliver the resulting file. Binding a Skill does not grant either permission.
To remove a format from an Agent, register a new Agent version without that
Skill Binding. To disable it for a Node, withdraw its Catalog Approval. The
Registry retains version history and startup leaves approval decisions intact.
With deferred exposure, load one Office Skill at a time or set
`exposure.skill_bytes` to at least `65536` to keep all three loaded together
on a model with sufficient context.

The standard execution image supplies the matching Skill revision, scripts,
schemas, Office libraries, and LibreOffice. Existing Scratch Spaces that
still use an older system image must switch to an updated image or use a new
Scratch Space. The licensed sources and attribution are listed in
[Third-party notices](../../THIRD_PARTY_NOTICES.md#anthropic-office-skills).

## Loading Skills during a Run

At runtime, an Agent under the legacy Exposure policy sees the Skill instructions
and the paths of its bundled files. It can read those files on demand with
`skill_read`, bound to its exact registered Skill version. Reads preserve UTF-8
character boundaries, and an unknown file path is returned as a recoverable tool
error. Bundled scripts remain text and are not run. Configure the tools a Skill
needs separately; do not infer tool permissions from `allowed-tools`.

An Agent registered with `"exposure": {"version": "deferred@1"}` loads Skills
on demand instead. Each bound Skill appears as a Discoverable capability with a
`skill_` Model alias. The capability index in the instructions lists it, and
`capability_search` and `capability_describe` show its description and packaged
files. `capability_load` makes its instructions resident in later requests,
within the Agent's `skill_bytes` budget. `capability_unload` removes them, and
a Skill Binding with `"exposure": "eager"` is resident from the first request.
Bundled files are read with `skill_asset_read`, using the Skill alias and
digest, the file path, and optional `offset` and `max_chars`. Like `skill_read`,
a page that would not fit the remaining request budget is cut short, and its
`next_offset` continues from the cut. Loading a Skill
never runs its scripts or grants permissions. See
[deferred capability exposure](../operations/registry-capabilities.md#deferred-capability-exposure).

Thread and Skill text reads count Unicode scalar values in `offset`,
`max_chars`, `next_offset`, and `total_chars` wherever those fields are present.
Japanese characters and emoji each count as one scalar value; a combining mark
counts separately. Pinned Skill reads and `skill_asset_read` accept `max_chars`.
Encoded-byte resource limits still cap the returned text independently of that
character quota.

Format reference: <https://agentskills.io/specification>.
Sources: <https://github.com/anthropics/skills>, <https://github.com/openai/skills>.

## Personal reference documents

These are an Agent's private knowledge. A small set is sent with every request; a
larger one is sent as a table of contents that the Agent opens on demand (see
"Table of contents" below). A project's documents belong in a Reference set
instead, which a Run reads on demand: see [Reference sets](../operations/core-capabilities.md#reference-sets).

The agent form accepts PDF, Excel `.xlsx`, `.txt`/`.md`/`.csv`, and PNG, JPEG, GIF or WebP images. It uploads
each original through resumable uploads (tus 1.0, ADR 0168) and sends its
`upload_id`; nothing is extracted in the browser (#1168 decision 16). Saving the
agent records each original and answers at once; a server worker then extracts PDF
and Excel originals on the Runner, page by page with 30 s per page (decision 6),
and reads text files as they are, while images are kept whole when the agent is
saved. `GET /api/agents/personal/{id}/{version}/documents` shows the person who
registered the agent where each document stands (`extracting`, `ready`, `failed`
or `cancelled`, with its reason), and the form and the agent's details show it
as it changes. No Run of the version starts while a document is still
`extracting`: claiming its Task is refused with `REFERENCE_DOCUMENTS_EXTRACTING`
and can be tried again. A document the Runner cannot open fails with its reason
and does not hold the agent up. One that waits on the Runner shows why and when
it is tried next: 60 s after the first wait, doubling to at most an hour, and
never given up. The person who registered the agent may try it now
(`POST /api/agents/personal/{id}/{version}/documents/{document}/retry`) or cancel
it (`.../cancel`); a cancelled document keeps the version from running, refused
with `REFERENCE_DOCUMENTS_CANCELLED`, until it is retried. PDF text separates pages with a form feed and the document records its
pages, pages without text, skipped pages and top-level bookmarks; Excel values
retain sheet names and cell addresses. It does not perform OCR, recalculate
formulas or preserve formatting. The original is kept privately by its digest, so
an Agent can read a PDF page as an image with `file_read` `representation=page_image`
in scope `reference_documents`. Old `.xls` files must first be converted to `.xlsx`.

The Run keeps each image or audio clip with the read result or Run message that
introduced it. Later inference requests include it while the Run can still read
the source and the item fits the model's limits. When older media no longer fit,
the request substitutes a note. Read the page or attachment again to see it.
Compaction folds the media with the rest of its turn. [ADR 0208](../adr/0208-images-the-model-was-shown-stay-in-the-runs-history.md)

There is no limit on the number of documents, their size, their pages, their
extracted text or their image bytes (#1168). The Tenant's storage bounds what a
set holds. No content is silently truncated. A PDF without a text layer, such as
a scan, registers with no text; `.txt`, `.md`, `.csv` and `.xlsx` documents
without text are rejected. PDF.js and ExcelJS are loaded only when their
respective file types are selected.

### Table of contents

A Run sends the Reference Documents of its Agent version in full only while their
total stays below the smaller of 4,000 estimated tokens and a quarter of the
Stable Prefix quota of the Agent's model (`(window - output limit) / 4`), as the
harness's own estimator counts them (one token per byte today). Both numbers come
from the model's declared limits, so the choice is the same at registration and on
every step of every Run, and full loading never reaches the Stable Prefix's
halving.

Above that threshold, every request carries a table of contents instead: one line
per document with its `file_id`, name, pages, estimated tokens and top-level PDF
bookmarks. Images are listed by name. When the table itself would pass a quarter
of the Stable Prefix quota, it lists as many documents as fit, says how many it
leaves out, and names the call that lists them all
(`file_search` with `scope: "reference_documents"`, `mode: "path"` and an empty
query).

An Agent opens a document with `file_read` (`scope: "reference_documents"`, the
`file_id`, and `offset`/`max_bytes`, continuing from `next_offset`) and searches the
documents with `file_search` (`scope: "reference_documents"`). Only Runs of the
Agent version the documents were registered with can read them, OnDemand Sources
included. The stored extracted text lives apart from the document records
(`agent_knowledge_texts`), so a request that carries only the table of contents
never reads it.

`POST /api/agents/personal` requires a Tenant Subject with `registry.create` and accepts an `entry`, `documents`,
and a required `Idempotency-Key` UUID. Registration, private document storage, and
the registration event share a database transaction. Retries preserve the assigned
agent ID; changing documents with the same key is rejected. A document sent with
its text is validated as it is; one sent as an upload is extracted first, and only
the server records where its original is stored.

Document records live in `agent_knowledge` and their extracted texts in
`agent_knowledge_texts`, bound to the exact agent ID/version. Registry
entries contain only their SHA-256 digest. Registry reads, discovery, package
metadata, and registration events do not include document names or contents.
At inference time, the original agent loads extracted reference text and image names, or their table of contents, as reference data in the
user context, separate from Skill and additional instructions. Image bytes are not loaded into every Run. Image references require an approved image-capable embedding pinned by the Agent version; registration embeds every image before atomically saving the documents and its private vector collection. Each Run queries that collection with the pinned definition, separately from Thread retrieval. If the definition is missing, its Catalog Approval is withdrawn, or its provider no longer has the model, register a new Agent version; temporary provider outages retry. Execution sends this
data to the configured model provider and may produce derived content in artifacts.
Anyone authorized to run the agent can therefore cause it to use its attached data.

For a generated Agent, the reference embedding must be the exact embedding
version approved by every ancestor's Generation Policy. A mismatch is rejected
explicitly and does not widen the policy's provider or usage limits.

Private documents remain on their owning node; they are not transferred through
package installation, cloning, or federation. Copies containing images fail explicitly; unavailable private documents likewise fail rather than executing without the references.
Generation templates cannot contain a personal agent's document digest. To use
personal documents, run the registered agent on its owning node. The first version
has no separate document update/delete endpoint; use a new agent version to change
its reference set.
