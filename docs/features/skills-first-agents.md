# Agents and Skills

A Skill supplies instructions and bundled files. An Agent version can pin
a Skill directly or through a [Plugin](connections-and-plugins.md). Adding
a Skill grants no extra access. Additional instructions are optional when
at least one Skill is selected. An Agent can also use instructions alone.

Register Skills and Agents within the [Workspace](workspaces.md) using
`POST /api/workspaces/{ws}/skills` and `POST /api/workspaces/{ws}/agents`.
A participant can define a specialist [for one Task](shared-tasks.md#help-and-retirement).
A person must save it before future Tasks can use it.

## Importing existing Skills

For an imported Skill, select a public GitHub
repository, root tree (`/tree/<ref>`) or Skill directory (`/tree/<ref>/<path>`),
`SKILL.md` blob or raw URL, or upload a local `SKILL.md`. A
`skills.sh/<owner>/<repo>/<skill>` page URL loads
the registry's complete snapshot. A `skills.sh/<owner>/<repo>` URL lists
Skills from its GitHub repository. Repository URLs list discovered Skills for
selection.
The GitHub importer pins the source to a commit and copies files from the
selected Skill directory (up to 64 files and 256 KB total). Binary assets are
stored as base64 and oversized packages are rejected. Root-level Skills load
`SKILL.md` and common `references/`, `scripts/`, `assets/`, and `templates/`
directories. The importer
validates YAML `name` and `description` fields, preserves the complete Markdown
(including license metadata), and lets you review the imported text
before saving. Private repositories, arbitrary hosts, packs, and archive URLs
are not supported by this importer.
The UI links to the Anthropic and OpenAI Skills repositories. Register a new
version when adopting an upstream update.

## Office Skills

The Anthropic Office Skills cover PowerPoint, Word, and Excel. Bind the
format you need with `anthropic-office.pptx@1.0.0`,
`anthropic-office.docx@1.0.0`, or `anthropic-office.xlsx@1.0.0`. The Agent
also needs access to commands in its [Scratch Space](scratch-spaces.md).
It can publish the resulting file as an Artifact. To remove a Skill,
register a new Agent version without it.

The standard execution image supplies the matching Skill revision, scripts,
schemas, Office libraries, and LibreOffice. See the source and license details in
[Third-party notices](../../THIRD_PARTY_NOTICES.md#anthropic-office-skills).

## Loading Skills during a Run

With `legacy@1` exposure, an Agent sees the Skill instructions
and the paths of its bundled files. It can read those files on demand with
`skill_read`, bound to its exact registered Skill version. Reads preserve UTF-8
character boundaries, and an unknown file path is returned as a recoverable tool
error. Bundled scripts remain text and are not run. Configure the tools a Skill
needs separately. The `allowed-tools` field grants no permissions.

An Agent registered with `"exposure": {"version": "deferred@1"}` loads Skills
on demand instead. Each bound Skill appears as a Discoverable capability with a
`skill_` Model alias. The capability index in the instructions lists it, and
`capability_search` and `capability_describe` show its description and packaged
files. `capability_load` makes its instructions resident in later requests, and
a Skill Binding with `"exposure": "eager"` is resident from the first request.
Bundled files are read with `skill_asset_read`, using the Skill alias and
digest, the file path, and optional `offset` and `max_chars`. Like `skill_read`,
a page that would not fit the remaining request budget is cut short, and its
`next_offset` continues from the cut. Loading a Skill
never runs its scripts or grants permissions. See
[deferred capability exposure](../operations/registry-capabilities.md#deferred-capability-exposure).

Skill text reads count Unicode scalar values in `offset`,
`max_chars`, `next_offset`, and `total_chars` wherever those fields are present.
Combining marks and the base characters they modify count separately.
Pinned Skill reads and `skill_asset_read` accept `max_chars`.
Encoded-byte resource limits still cap the returned text independently of that
character quota.

See the [Skill format](https://agentskills.io/specification) and examples from
[Anthropic](https://github.com/anthropics/skills) and [OpenAI](https://github.com/openai/skills).

## Reference documents

Keep documents in the Workspace where the Agent runs. Use
`POST /api/workspaces/{ws}/uploads` to start a resumable upload and
`PATCH /api/workspaces/{ws}/uploads/{id}` to continue it with tus 1.0.
Workspace input and reference files use `/api/workspaces/{ws}/files`.

Reference material can reach a model provider and appear in published
results. Use only material appropriate for everyone who can run the Agent.
A Skill cannot make documents from a Personal Workspace available in a
Shared Workspace. Reference documents are separate from
[Workspace Memory](workspaces.md#memory-and-dreaming).

PDF text uses a form feed between pages. For a scan without a text layer,
an Agent can request a page image with `file_read` and
`representation: "page_image"`. Excel extraction keeps sheet names and cell
addresses. It does not recalculate formulas or preserve formatting.
Convert `.xls` files to `.xlsx` first.

A Run keeps each image or audio clip with the result or Message that
introduced it. New requests include the media while access remains valid
and the model's input limits permit it. When older media no longer fit,
a note replaces them. Read the page or attachment again to see it.

### Table of contents

A Run sends its Agent version's Reference Documents in full only when their
combined JSON representation is smaller than both 4,000 bytes and a quarter
of the [Stable Prefix snapshot quota](context-projection.md#how-much-of-a-task-description-reaches-the-agent).
That quota is `context_window / 4` bytes, so the document budget is
`context_window / 16` bytes, rounded down. It uses the selected model's
registered window without subtracting an output allowance.

At or above either threshold, the request carries a table of contents.
Each document's line gives its `file_id`, name, pages, extracted text size
in bytes and top-level PDF bookmarks where available. Images are listed by
name. When the table itself would exceed `context_window / 16` bytes, it
lists as many documents as fit, says how many it
leaves out, and names the call that lists them all
(`file_search` with `scope: "reference_documents"`, `mode: "path"` and an empty
query).

An Agent opens a document with `file_read` (`scope: "reference_documents"`, the
`file_id`, and `offset`/`max_bytes`, continuing from `next_offset`) and searches the
documents with `file_search` (`scope: "reference_documents"`).
