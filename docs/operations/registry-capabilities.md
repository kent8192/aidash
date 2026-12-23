# Registry capability contract 1

Agent registration, generation templates, Workbench and native execution use Binding contract 1. Admission saves the complete immutable closure before activation; execution reads that closure and checks current authority and Provider compatibility at each protected boundary. See the [capability glossary](registry-capability-glossary.md) for the terms used here.

See [Registry Harness operation](registry-harness.md) for default compaction approval, independent Shadow observation and Registry-declared context-source policies.

## Immutable declarations

Tools declare a registering Node, a versioned provider operation, a stable default model alias, a tier and supported narrowing. The provider owns effects, replay safety, fitting, continuation, disclosure and approval requirements. Generic HTTP/MCP calls remain `Unsafe` even if their transport configuration contains a stronger replay label. Native echo fixtures are not ordinary deployable integrations.

Bundle member IDs must be unique within each bundle, including across versions and Nodes, so an ID selection identifies one exact member. Root Agents and cluster coordinators reject undeclared member selections. Installing a bundle rewrites verified dependency identities and their qualifiers to the receiving Node. Published dependency graphs cannot contain system Built-ins; their Node-qualified declarations have no portable receiver substitution. Saved Run snapshots must match the Agent's normalized Binding closure, including selected bundle members, lifecycle companions, aliases, restrictions and origins. Snapshots retain the admission's remote/local placement and validate Provider contract digests and placement-derived exclusions when restored. Excluded defaults cannot carry a Provider implementation.

New Tool registrations require qualified Provider descriptors. Old transport-tagged definitions and old Agent configurations are unsupported for new execution; they remain historical records and are not converted. HTTP/MCP/Agent integration configuration is nested under the descriptor's `transport` field. A Tenant chooses an HTTP or MCP tool's endpoint, so it follows the Keyless endpoint rule (ADR 0036): an address literal outside the public ranges is refused when the Tool is registered, imported or installed (`TOOL_ENDPOINT_FORBIDDEN`), a host name needs HTTPS, and every call resolves the host again and pins public addresses. An origin listed in `[keyless_endpoints] permitted_private_origins` is the exception and may also use plain HTTP; tools share that list with Keyless model endpoints and Workbench test endpoints. A refused call is an authority failure, not an outage. Tool calls follow no redirects and use no proxy.

Every Tenant's Registry holds the built-in declarations at exact immutable versions (`aidash.<operation>@1.0.0`): the 17 legacy required/default operations, `capability_search`, `capability_describe`, `capability_load`, `capability_unload`, `skill_asset_read` and `task_assign`. Tenant creation writes them, and startup writes any that a Tenant lacks (ADR 0033). All are seeded whatever Exposure policies Agents use; an Agent's [Exposure policy](#deferred-capability-exposure) decides which of them it binds implicitly. Seeding verifies existing bytes and fails on a reserved-name conflict. These built-ins need no Catalog Approval and add no resource grants. Built-ins cannot be published, installed or mutated through Marketplace.

A Keyless model uses a non-catalog endpoint and must support OpenAI-compatible
Chat Completions tool calls. It must accept tool definitions, return tool
calls with IDs, and accept the matching tool results in later messages.
Every Run sends Native messages. Registration validates the definition without
contacting its endpoint.

### OpenRouter Page Image evidence

For a Work Queue that requires Page Image evidence, verify that the OpenRouter
account and each eligible Media Route honor the request to disable context
compression. Check account and organization settings for forced compression,
including **Prevent overrides**. Probe the selected wire API with known content
in the middle of a long request. Keep the probe record in the Media Route's
`source` and set a short validity period. If you cannot verify the result,
omit `compression_opt_out`. Ordinary media inference still uses the approved
routes. An Accepted Response supplies new [Media Delivery evidence](../adr/0211-evidence-for-a-work-queue-item.md)
only if every possible route for the request has current verification.

After verification, set the optional `compression_opt_out` string in each
`media_routes` entry. This example computes the value locally from the Provider
Credential metadata, model configuration and route. Use UTC Unix milliseconds
for both times. Keep the credential ID local and never enter Key Material.

```python
import hashlib
import json

def compression_opt_out(credential, model, route, verified_ms, expires_ms):
    approval = [
        "openrouter/context-compression:disabled/v1",
        credential["id"], credential["revision"], model["model_id"],
        model.get("wire_api") or "chat", (model.get("provider_route") or {}).get("tag"),
        route["tag"], route["formats"], route["source"], verified_ms, expires_ms,
    ]
    payload = json.dumps(approval, ensure_ascii=False, separators=(",", ":")).encode()
    return "sha256:" + hashlib.sha256(payload).hexdigest()
```

Set `wire_api` in the model definition before computing the digest. A new
definition that omits it and carries `compression_opt_out` is registered with
`chat`, the value this example assumes.

The digest binds the administrator's verification to the exact settings. It
does not query the account. Repeat the check and register a new model version
when account settings, credentials, routes or the wire API change. Existing
Runs retain their pinned model and Provider Credential. Rotating the key
invalidates the verification even if the credential ID stays the same.

## Sandboxed Built-ins and Preinstalled tools

Sandboxed Built-ins use Aidash or an Execution Pod. A Tenant approves a Sandboxed group before use (ADR 0034). The Deployment offers shell and Python groups when it has a runner. Startup and Tenant creation seed the groups into every Tenant’s Registry.

| Group         | Bundle                      | Operations                                         |
| ------------- | --------------------------- | -------------------------------------------------- |
| `shell`       | `aidash.bundle.shell`       | `shell`, `shell_poll`, `shell_cancel`              |
| `python`      | `aidash.bundle.python`      | `code_interpreter`, `python_poll`, `python_cancel` |
| `apply_patch` | `aidash.bundle.apply_patch` | `apply_patch`                                      |
| `file_share`  | `aidash.bundle.file_share`  | `file_share`                                       |

`shell` and `code_interpreter` wait for completion by default without another
model call. Their poll companions do the same: `wait_seconds` defaults to 300,
is capped at 3600, and zero returns immediately. The wait ends when the command
completes or after `wait_seconds`, whichever comes first. The command's own
deadline does not cut it short, because saving the command's files comes after
the stop. A running command exposes the latest bounded window of
stored output. Poll replies provide an absolute byte `next_offset` for subsequent
output; if the window has advanced past an older offset, the reply starts at the
available window. When nothing has changed they omit `output` and set
`output_unchanged`.

The Deployment seeds the existing Tool definitions for Page reading, `outbound_get` and OpenRouter Provider tools as External Preinstalled tools (ADR 0187); internal tools seeded with Tenant enable/disable controls (such as Built-in Memory tools under ADR 0241) are Internal Preinstalled tools. Their saved IDs and versions remain usable. Bind Preinstalled tools under `deferred@1` and load each alias before calling it. For External Preinstalled tools, a read-only operation skips Catalog Approval and Tool call approval, while an operation with effects needs both; Internal Preinstalled tools follow the confirmation and authorization rules in their governing ADR rather than external MCP hints. Preinstalled MCP tools use the service's positive `readOnlyHint`, checked again before a read dispatch. [MCP tool annotations](https://blog.modelcontextprotocol.io/posts/2026-03-16-tool-annotations/)

Page reading is `aidash.research.page.fetch@2.0.0`, exposed as `research_fetch`. It takes `url` and an optional 1-based `part`, reads the page again on each call and returns one bounded part of its text. The Deployment can configure its page reader with `[research_providers].page_reading`. Deferred `outbound_get` keeps its Deployment origin allowlist and destination policy checks. Saved Agents on legacy Exposure retain the historical outbound authorization flow.

Web request is `aidash.web_request@1.0.0`, exposed as `web_request`. It takes an HTTP `method`, a `url` and optional textual `body`. It uses public destinations and checks each redirect before following it. Cross-origin redirects can continue a body-free GET or HEAD. GET and HEAD are reads. Other methods need the effect approval. The Run's Context Journal records the status, a text excerpt when decodable, and the full response's file ID, digest and size. Storage availability bounds the retained response. Request and response body bytes use the Deployment's Egress prices and count against the Run's Budget. [HTTP semantics and redirects](https://www.rfc-editor.org/rfc/rfc9110.html)

A Tenant Administrator can update `disabled_preinstalled_tools` in `PUT /api/tenants/{tenant}/execution-settings` with the current revision. List the tool IDs to turn off for all versions. An empty list enables them all. Omission preserves the current choices. Reseeding writes definitions independently of those choices.

An OAuth or key-backed Preinstalled connection uses existing personal credentials when present. Self-hosted and Dedicated can try without credentials and ask through the Run's connection request after an authentication refusal. Cloud asks before sending an unauthenticated call. The key prompt can save a personal key, or a Tenant key when the requester is a Tenant Administrator with secret management permission. A personal key takes precedence. The tool's definition binds its named key to its service host.

OpenRouter Provider tools still need the applicable Data Protection Level. Supported read-only operations are Web search, Web fetch, Datetime and Tool search. Shell, Fusion, Advisor and Subagent run inside inference, where the provider can't wait for an Aidash approval of an individual effect. They remain out of inference requests. The experimental Model search operation also stays out pending an official contract. [OpenRouter server tools](https://openrouter.ai/tools/), [Tool search](https://openrouter.ai/tool/tool-search/)

A Tenant subject with `catalog.approve` approves a group by approving its bundle and every member in one `POST /api/authorization/{tenant}/catalog/approvals` request; a bundle's approval is refused while a member is unapproved. `task_assign` only starts a generation inside Aidash, so it is an ordinary built-in.

## Marketplace installations

A Tenant installs a Marketplace package as its own copy (`marketplace.install` and `registry.create`) and then approves and activates the installed revision. `POST /api/marketplace/installations/{id}/activation` and `POST /api/marketplace/approval-sets` are Tenant routes: they need `catalog.approve` on every definition they approve, in the caller's own Tenant. An approval set names the tenant and an exact array of installations (`installation`, `revision`, `digest`, `expected_activation_revision`) and approvals (`reference`, `expected_catalog_revision`). Dependencies outside the selection must already be active and approved. The operation never adds unreviewed approvals.

Every digest, revision, provider, dependency kind and lifecycle member is checked before approval writes. Conflicting or stale selections fail the entire transaction. Successful activation updates all selected catalog approvals and pointers together. The same request cannot reactivate a set using stale pointer revisions.

## Binding-only registration and execution

An Agent submits `schema_version: 1`, its exact `model` reference, `instructions`,
`bindings`, `remove_default` and an optional `exposure` policy. Each Binding has a
typed kind (`tool`, `bundle`, `skill`, `memory` or `source`), a Node-qualified
exact target, narrowing-only restrictions and, under a deferred policy only, an
optional `exposure`. Tool aliases are stable declaration names; collisions fail
after bundle expansion. The required `workspace_read` and `human_request` cannot
be removed. Under the legacy policy, bound Skills and Skill Sources require all
three Skill support tools; Skill Sources retain the canonical `skill_list`,
`skill_load` and `skill_read` aliases at admission and snapshot recovery. Under
`deferred@1`, bound Skills require `skill_asset_read`, and Skill Sources require
`capability_search`, `capability_describe`, `capability_load`,
`capability_unload` and `skill_asset_read`, all with their canonical aliases.
Cluster coordinators require all three coordination tools.

```json
{
  "schema_version": 1,
  "model": { "id": "model", "version": "1.0.0" },
  "instructions": "Work within the authorized thread.",
  "bindings": [
    {
      "kind": "memory",
      "target": {
        "registry_deployment": "aidash://example",
        "id": "conversation-memory",
        "version": "1.0.0"
      },
      "narrow": {}
    }
  ],
  "remove_default": ["task_delegate"]
}
```

Marketplace supports immutable native Memory/Source descriptor packages. Their
configuration cannot replace the adapter or its pinned references; private
documents remain separately stored and must be available with the exact digest
on the installing Node.

For historical Hindsight-backed Agents (superseded across Stages 2–4 by the Internal Preinstalled `Memory Lookup` and `Memory Edit` tools in ADR 0241), memory reads require a Memory provider Binding and the admitted recall/reflect
operations. An Agent whose only memory Binding is a native conversation or
semantic memory source is not offered `memory_recall`, `memory_reflect` or
`memory_mutate`; that memory reaches the model only as automatic context.
`memory_mutate` alone does not enable reading. Supported native
context declarations wrap the existing conversation/semantic memory, thread
retrieval, private-reference, original-reference and Skill adapters. Private
Agent documents become immutable private Source definitions. Their contents
retain separate knowledge/reference authorization and are never made public by
Registry visibility. Inference journals a bounded content observation before
calling the model; recovery at the same boundary reuses that content after
checking current authority. A Run reuses semantic retrieval while the query
inputs, Run-fixed retrieval budget, binding, authorization scope and the
policy, index and memory-binding revisions in its Retrieval Key hold. It
reuses Skill context while the Skill record revision is unchanged. Each
reuse checks current authority. Revoked or narrowed authority pauses the
Run, and stale retrieval is refreshed once. The Source observation cache
is retained for authorized recovery and omitted from Run inspection and
state responses.

Local execution, remote admission and Workbench save the same complete Binding
snapshot. Updating an active installation does not replace an admitted Run's
approved retained revision. Revocation or missing Provider support stops the
Run and retains its snapshot and journals. Restoring availability does not
resume work automatically; an explicit resume rechecks the saved contracts.
Direct capability HTTP requests recheck the selected Tool's current catalog
approval, pinned installation and immutable definition before dispatch.

## Deferred capability exposure

An Agent's `exposure` field names its [Exposure policy](registry-capability-glossary.md).
The policy is part of the Agent definition, so it is fixed with each Run's
Binding snapshot. Without the field, or with `{"version": "legacy@1"}`, every
model request carries every bound capability. Model requests, dispatch, Skill
records and errors are then exactly those of earlier releases, and
`skill_read@1.0.0` is unchanged. `legacy@1` accepts no other field.

```json
{
  "exposure": {
    "version": "deferred@1",
    "metadata_bytes": 4096,
    "schema_bytes": 16384,
    "skill_bytes": 32768
  }
}
```

| Budget           | Default | Accepted range | Measures                                                                                                                                                                   |
| ---------------- | ------- | -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `metadata_bytes` | 4,096   | 512–65,536     | JSON-escaped bytes of the capability index in the instructions                                                                                                             |
| `schema_bytes`   | 16,384  | 1,024–262,144  | Request JSON of every exposed tool definition as sent (`{"type":"function","function":…}` plus its delimiter), including Mandatory exposure, Eager bindings and companions |
| `skill_bytes`    | 32,768  | 1,024–262,144  | JSON-escaped bytes of the resident Skill blocks                                                                                                                            |

Any budget may be omitted and takes its default. Registration rejects an
out-of-range budget or an unknown field. Budgets are UTF-8 bytes of the JSON
request text, the same conservative estimate used by
[context compaction](../protocol.md#context-compaction); no tokenizer or model
call is involved.

### Bindings under `deferred@1`

A `tool`, `bundle` or `skill` Binding may set `"exposure": "eager"` or
`"exposure": "deferred"`; an absent value means `deferred`. Registration rejects
the field on other kinds and under the legacy policy. An Eager binding is in
the Exposure set from the Run's first request. An eager bundle makes its selected
members eager unless a member also has its own `tool` Binding that sets
`exposure`, which then decides. That Binding, with its alias and narrowing,
replaces the bundle's expansion for the member instead of conflicting with it.
Eagerness affects only exposure, never authority.

Normalization adds `capability_search`, `capability_describe`,
`capability_load` and `capability_unload` as Required Bindings with canonical
aliases; they cannot be removed. The implicit defaults replace `skill_list`,
`skill_load` and `skill_read` with `skill_asset_read`. `remove_default` may name
`skill_asset_read` only when no Skill Binding or Skill Source is bound, and
cannot name the legacy Skill tools. The legacy Skill tools cannot be bound
explicitly either, alone, in a bundle or through a Tool definition: they would
return Skill instructions without a Load or the `skill_bytes` budget, so
registration and snapshot recovery reject them. Under the legacy policy,
`remove_default` cannot name `skill_asset_read`, and the four `capability_*`
tools and `skill_asset_read` cannot be bound at all, since they read the
deferred catalog and would fail every call.

Mandatory exposure is `workspace_read`, `human_request`, the four
`capability_*` tools and, when bound, `skill_asset_read`. It is identified by
the bound operation, so `skill_asset_read` bound under a custom alias is still
Mandatory. Registration measures
Mandatory exposure, Eager tool definitions and eager Skill blocks, plus all
three budgets in full, against the selected model window with output and context
reserves. It also rejects any single tool definition larger than `schema_bytes`
and any Registry or attached Skill block larger than `skill_bytes`, naming the
alias and its size. If Mandatory exposure and Eager bindings exceed
`schema_bytes` or `skill_bytes` at a step, that step fails instead of running
with less.

### Requests

At each step the Harness rebuilds the Run's Discoverable capabilities, sorted by
alias. These are:

- every non-excluded aliased Tool Binding that passes its authority and Provider
  checks at that step, described exactly as dispatch advertises it (name = Model
  alias, parameters = declared schema, description = English declaration
  description, falling back to the Provider description);
- every Registry Skill, with its body taken from the Binding snapshot;
- on local Runs, every direct Skill (attachment or root).

Lifecycle companions such as `shell_poll` and `shell_cancel` are folded into
their parent Tool and exposed with it; they are not separate capabilities. A
companion shared by several exposed parents, such as `python_poll`, counts
against `schema_bytes` once. A run-message catch-up request sends only the
tools catch-up permits, and an interim media-intake request sends none; the
recorded usage counts only the tools sent. A
Skill's Model alias is `skill_<stem>_<hash>`. The stem is the Skill name or ID,
lowercased, with characters outside `[a-z0-9_]` replaced by `_` and truncated to
40 characters. The hash is the first eight hex digits of the SHA-256 of its
identity. Duplicate aliases fail the step.

A request's Exposure set has three parts:

- Mandatory exposure;
- Eager bindings that have not been unloaded;
- loaded capabilities whose alias, kind, identity and digest still match the
  catalog, in load order.

Only those tool definitions are sent. Every call of a response is checked
against the Exposure set of the request that produced it. A call to any other
alias returns a recoverable tool error and nothing is invoked: it tells the
model to use `capability_load`, or to retry after the next request when an
earlier call of the same response loaded it. The instructions carry each
resident Skill body, eager Skills first and then loaded Skills in load order:

```text
Skill <alias> (<identity>; digest <digest>; origin <registry|attachment|root>):
<SKILL.md body>
```

`<identity>` is `<registry_deployment>/<id>@<version>` for a Registry Skill and
`<origin>#<skill_id>` for a direct Skill. The legacy Registry Skill instructions
and `Pinned Skills` listing are not emitted. A Registry Skill with packaged
files ends its body with `Skill files are available through <tool> with alias
<alias> and digest <digest>. Read a listed path only when needed:` and one
`- <path>` line per file (`- <path> (binary; metadata only)` for base64 files),
where `<tool>` is the bound `skill_asset_read` alias; the legacy `skill_read`
guidance is not emitted. After the Skill blocks comes the
index. It lists every Discoverable capability outside the Exposure set, in alias
order, under a header naming `capability_search` and `capability_load`. Each line
is `<alias> [tool|skill]: <first description line, at most 160 characters>`.
Lines are added while they fit `metadata_bytes`; the rest are replaced by
`<n> more — use capability_search`.

Each request records `context.usage.exposure`:
`{"metadata_bytes", "schema_bytes", "skill_bytes", "exposed": [[alias, digest], …]}`.
Requests with eager Exposure omit it.

### Capability tools

These tools are `core.exposure@1` Built-ins. They read only the Run's own catalog
and change only the Run's Exposure set. Identities serialize as
`{"registry": {"registry_deployment", "id", "version"}}` or
`{"direct_skill": {"skill_id", "origin"}}`.

| Tool                  | Arguments                                | Result                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| --------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `capability_search`   | `query?`, `cursor?`                      | `{"results": [{alias, kind, name, description, digest, loaded}], "next_cursor", "truncated"}`. The query is split into lowercase alphanumeric tokens. Each token adds 2 for each of the alias and name that contains it and 1 for each of the description and bundle that contains it. Results with a positive score (all, for an empty query) are ordered by score and then alias, 16 per page. `description` is the first description line, at most 160 characters. `loaded` is true for anything in the Exposure set. |
| `capability_describe` | `alias`                                  | `{alias, kind, identity, digest, detail, bytes, budget}`. For a Tool, `detail` is the exact tool definition `{name, description, parameters}`. For a Skill, it is `{name, description, origin, license, files: [{path, digest, size}]}`. `bytes` counts the Tool definition with its companions, or the resident Skill block. `budget` is `schema_bytes` or `skill_bytes`.                                                                                                                                               |
| `capability_load`     | `alias`, `digest` (from search/describe) | `{"status": "loaded", alias, identity, digest, bytes}`; `{"status": "already_loaded", identity, digest}` for Mandatory exposure, a current Eager binding or a loaded capability                                                                                                                                                                                                                                                                                                                                          |
| `capability_unload`   | `alias`                                  | `{"status": "unloaded"}`; `{"status": "not_loaded"}` when the capability is not in the Exposure set                                                                                                                                                                                                                                                                                                                                                                                                                      |

| Code                       | Returned by            | Meaning                                                                                      |
| -------------------------- | ---------------------- | -------------------------------------------------------------------------------------------- |
| `capability_unknown`       | describe, load, unload | The alias is not a Discoverable capability of the Run                                        |
| `capability_mandatory`     | unload                 | Mandatory exposure cannot be unloaded                                                        |
| `capability_changed`       | load                   | The supplied digest is not the capability's current digest                                   |
| `exposure_budget_exceeded` | load                   | The message names the bytes needed and the budget; the exposed `[{alias, bytes}]` are quoted |

Each code is the `error.code` of a refused call: nothing changes, and the Run
continues.

An invalid search cursor is a recoverable tool error. A description is recorded
whole or not at all: when it would not fit the remaining request budget, with
room reserved for the response's later calls, the step is deferred like a
`skill_read` that does not fit (`execution.description_deferred`). The retained
context is compacted and the next request asks the model to retry the call.

A search page is recorded with only its leading results that fit the remaining
request budget, with the same reserve. A cut page sets `truncated` and
`budget_limited`, and its `next_cursor` resumes at the first dropped result.
When no result fits but the empty page does, the page also sets `deferred` and
a `message` to continue on a later turn. When not even the empty page fits, the
step is deferred (`execution.search_deferred`) like a description.

A successful load or unload also returns an `exposure_update`. The Executor
stages it in `context.exposure` only for tools whose contract declares
`exposure_update`; tools never write the Run. The state is
`{"loaded": [{alias, kind, identity, digest, step}], "unloaded_eager": [alias, …], "pending": [update, …]}`,
with `pending` omitted when empty. Staged updates are applied in call order at
the next inference, so a load or unload takes effect from the next request and
never changes which calls of the current response are dispatched. Discovery,
load and unload decide against the state including staged updates: a capability
loaded earlier in the response reports `loaded` and `already_loaded`, and
counts against its budget. Applying an update is idempotent, including on
replay of a completed invocation. A loaded Skill's body is not returned
in the load result; it becomes resident in later requests. Unloading an Eager
binding records it in `unloaded_eager`, and loading it again removes that
record, so it counts against its budget again.

Loading never evicts. If the capability would raise exposed Tool definitions
above `schema_bytes`, or resident Skill blocks above `skill_bytes`, the call is
refused with `exposure_budget_exceeded`. The message names the bytes the load
would need and the applicable budget, and the exposed capabilities of the same
kind are quoted with their bytes. The model must unload something before
retrying.

### Skills, authority and placement

Under `deferred@1`, all Skill load state lives in `context.exposure`; the Run's
Skill record is never written. Under the legacy policy, `skill_load` still sets
the record's `loaded` flag. `skill_asset_read` (`core.skills@1`) takes `alias`,
`digest`, `path`, `offset?` and `max_chars?`. It reads one packaged file of a
Registry or direct Skill named by its Skill alias and current digest. Text is
returned in Unicode-scalar chunks capped by the `read_bytes` limit, with
`next_offset` and `truncated`; binary files, including every Registry file
declared `"encoding": "base64"`, return metadata only. A direct
Skill's `SKILL.md` is its instruction body, not a packaged file: it is absent
from `files` and reading it returns `skill_file_unavailable`, so it becomes
resident only through `capability_load` under `skill_bytes`. A stale
digest returns the recoverable tool error `capability_changed` and an unknown
path returns `skill_file_unavailable`; neither fails the step.

Loading never installs a package, grants authority or changes the Binding
snapshot. Every step still checks current authority and Provider support for
every Binding, and a failed check fails the step exactly as it does under the
legacy policy, whether or not the capability is loaded. `capability_*` add no
Agent flag, Core capability or resource requirement. `skill_asset_read`
authorization depends on the target: a Registry Skill requires its configured
Skill and `skill.use`, and a direct Skill requires the Agent's Skills Core
capability (see [authorization](../authorization.md#tenant-catalog-and-local-execution)).
An alias that names no Registry Skill, on an Agent without Skill attachments or
roots, returns the recoverable `capability_unknown`.

The four capability tools and `skill_asset_read` are exposed to remote Runs.
Direct Skills are never Discoverable remotely; Registry Skills behave as under
the legacy policy. Remote headroom reserves the deferred budgets as registration
does.

A Workbench test of a `deferred@1` draft carries the session's Exposure set
across turns. Each request is selected as a Run selects it, with attachments
Discoverable and mounted roots absent. The `capability_*` tools are evaluated
against the pinned snapshot rather than fixtures, and calls to capabilities
outside the request's Exposure set are answered with the same recoverable
errors; both are recorded with the outcome `evaluated`. Load and unload results
apply from the next turn, and a continued session resumes the Exposure set its
evaluated results produced. A session never compacts its conversation, so
evaluated results are fitted before they are retained. A search page keeps only
its leading results that leave the next test request within the session's
input, model-window and total-token limits, as described above. A description
is kept only if that request also has room for the definition a load would add.
Otherwise the session omits its `detail` and sets `deferred` and a `message`,
and the digest still loads the capability. When not even an empty page or the
description without its detail fits, nothing is retained. The call is recorded
as `denied`, and the session stops with an error instead of sending a request
that exceeds its limits. Other tools still need fixtures or a real-tool profile.

To measure both policies on the same tools against a running server, see the
[capability exposure evaluation](../capability-exposure-evaluation.md).

## Agent Plugins

An Agent version can take in Agent Plugins: packages in the open Agent Plugins
1.0.0 format with a root `plugin.json`, Skills under `skills/` and MCP servers
in a root `mcp.json` (ADR 0072, ADR 0073). Only that Agent's Runs use what the
package carries. An Agent Plugin is a pinned copy inside the Agent version and
adds no definition to the Tenant's Registry.

### Import and the pinned copy

`POST /api/agent-plugins/import` takes a public `github.com` HTTPS URL, finds
the `plugin.json` files in the repository, and lets the caller choose one. It
fetches the tree at a commit SHA within 512 files and 8 MiB per plugin. A
`plugin.json` that violates the vendored 1.0.0 schema refuses the plugin;
nothing is fetched while loading. A Skill or server entry that does not conform,
and a transport the Deployment does not support (`sse`), is skipped, and an
unknown top-level field is ignored. The response reports every component as
accepted, skipped or ignored with its reason.

The copy is stored in the Tenant under its tree digest and never changes. The
Agent definition holds references in `agent_plugins`, each equal to the
stored copy. Registering the Agent compares the reference with the copy
(`AGENT_PLUGIN_MISSING`, `AGENT_PLUGIN_CHANGED`), so changing a plugin needs a
new Agent version.

A header a remote server's `headers` names and HTTP or MCP own (`host`,
`content-length`, `content-type`, `transfer-encoding`, `connection`, `upgrade`,
`te`, `trailer`, `keep-alive`, `proxy-connection`, `accept`, `mcp-session-id`
and `mcp-protocol-version`, in any casing) makes the server entry invalid, so
the server is skipped and reported. A copy imported before this rule keeps the
findings it was imported with.

### Catalog Approval

The Catalog Approval of an Agent version lists every MCP server of its plugins,
with a remote server's URL and header names, and every entry the import skipped,
and approving it admits that they exist. For a remote server it also shows how
it authenticates: the Tenant Secret name, the effective header and form (Bearer
or raw), and whether only each person's own secret may be used, never the value.
It lists the tools declared Read-only. A plugin is not a Registry definition, so
it adds no dependency to approve first.

### Skills

A plugin's Skills behave as direct Skills of the Agent. The Run pins them,
and they are Discoverable capabilities under `deferred@1`. Loading a Skill never executes
anything, `allowed-tools` never raises authority, and an Agent with plugin
Skills may have empty instructions, as one with a Skill Binding may.

### Remote MCP servers at a Run's first step

Only `streamable-http` servers are called from the server process. A Run lists
every remote server of its Agent's plugins (`tools/list`) at its first step,
before its first model request and outside any transaction, at most four at a
time, for up to 15 s per server and 30 s in all. The per-server budget includes the modern discovery probe and legacy fallback. The result is the Run's
`plugin_tools`. It is saved with `execution.plugin_tools_pinned`, so a recovered Run
never lists again, and the Binding snapshot stays what admission resolved.

The tools a server listed are pinned as follows.

- A tool's Model alias is `<plugin>__<server>__<tool>`, limited to
  `[A-Za-z0-9_-]` and 64 characters; a longer alias keeps its first 55
  characters, `_` and eight hex digits of a hash. A tool whose alias another
  Binding, a reserved name or an earlier plugin tool already uses is skipped
  and reported.
- A tool's input schema must be a valid JSON Schema object. Plugin tools
  exposed to the model count toward its context window. If the mandatory
  request cannot fit after compaction, the Run reports `context_unreducible`.
- `agent_plugin_settings` holds the Agent's choices, plugin name then server
  name. `tools` is an allowlist that can only narrow what the server lists.
  `exposure` is `eager` or `deferred` under `deferred@1`, like a Binding's;
  without it a tool is a Discoverable capability.
- `read_only` declares tools Read-only, each with the digest of the
  `inputSchema` it was declared against. The digest decides: a tool whose schema
  changed since the declaration is not Read-only for the Run, and that is
  reported. What a server says about its own tools, such as `readOnlyHint`, never
  declares anything.
- `secret` names the pasted secret a remote server authenticates with when it
  offers no OAuth; see below.

### Authentication of remote servers

A remote server authenticates as a Registry MCP tool does (ADR 0100, ADR 0073
amended 2026-11-16). The Run's chain-root person's OAuth Connection to the
server comes first. Without one, the server uses the pasted secret its
`agent_plugin_settings` entry names:

```json
{
  "secret": { "name": "docs-token", "header": "X-Api-Key", "owner": "personal" }
}
```

`name` is a Tenant Secret name. The person's own secret of that name wins over
the shared Tenant Secret; `owner: personal` refuses the shared one. `header`
defaults to `Authorization`. `form` is `bearer` or `raw`; without it,
`Authorization` carries `Bearer <value>` and any other header the raw value.
`form: raw` sends the raw value in `Authorization` too, for a server that
expects `Authorization: <key>`. `form: bearer` is refused on any other header,
because the Credential Broker sends the Bearer form only in `Authorization`.
The secret replaces a header of the plugin with the same
name, compared without case. A header name is refused when either the plugin
transport's list above or the Credential Broker's rule refuses it: the broker
accepts only letters, digits and `-`, and refuses `cookie`, `expect`,
`proxy-authorization`, `sec-*`, `x-forwarded-*` and `x-aidash-*` besides the
framing headers. There is no separate per-server Tenant Secret binding.
Registering or installing the Agent refuses a server secret on a Deployment
without Tenant Secrets or toward plain HTTP other than a loopback literal, and,
unless `owner` is `personal`, one whose shared Tenant Secret does not exist or
does not record the server's host. Naming such a secret also needs `secret.use`
on it, as for a Tool's `secret`, when the Agent is registered (including a
personal Agent or a Workbench draft), installed from the Marketplace, or
written as a Generation Policy's Agent template; a personal-only server secret
names only each person's own row and needs none.
The Agent version's secret readiness lists each such server as
`agent_plugin_server` with item `<plugin>/<server>`, so a missing or
host-mismatched shared secret shows as a warning.

The secret is resolved at each session, after the arguments are valid and
before anything is sent, with the same checks as a Registry tool's: the row
must be active and record the server's host. On Cloud and Dedicated the
Credential Broker attaches it and the application host never reads it. A call
that carried a secret records its id, pinned version and host. A missing
personal secret answers the call with `secret_unavailable` and a hint, and the
listing at Run start leaves the server out with the cause `secret_unavailable`;
the server never receives an unauthenticated request in its place. A Run with no
person at the root of its chain can use only the shared secret.

When a server refuses a pasted secret with `401`, or with `403` and
`insufficient_scope`, the call fails with `secret_rejected` instead of
`connection_required`: the operation did not execute, no connection a person
could make would change the answer, and nothing waits. The model reads it as an
ordinary tool result, and the listing at Run start leaves the server out with
the cause `secret_rejected`. Registry HTTP and MCP tools that carry a pasted
secret answer the same way.

### Declaring Read-only tools at attach time

`POST /api/agent-plugins/tools` lists one remote server of the Tenant's copy of
a plugin for the person attaching or editing it, with `digest`, `server` and
optionally the `secret` the definition names. It needs `registry.create` on an
Agent, as importing does. It uses that person's OAuth Connection, otherwise
their own personal secret of the named secret's name, through the same
public-address rule and transport as a Run's sessions. It never uses the shared
Tenant Secret, whatever `owner` says: a listing has no Run and no Catalog
Approval. The answer is
`{"outcome": "listed", "tools": [{"name", "schema_digest"}]}`, with digests
computed as the Run-start pin computes them, or
`{"outcome": "unavailable", "reason": "<code>"}` such as `connection_required`,
`secret_unavailable` (no personal secret of that name) or `secret_rejected`
(the server refused it). Nothing is stored: no row is written. The Agent form offers the secret
choice, the listing and a Read-only checkbox per listed tool, and Read-only
cannot be declared for a server it could not list. Run start still checks every
declared digest against the Run's own listing.

A server that times out, is refused, cannot initialize or answers nonsense is
left out with a typed cause and the Run continues without its tools. The event
`execution.plugin_tools_pinned` carries `skipped`, a list of `plugin`, `server` and
`reason` codes, and no URL, header, detail or server answer. The Run channel
shows which servers could not be reached.

Servers list concurrently. Each remote server has 15 seconds, and each stdio
server has 330 seconds for setup and listing. Once listing starts, every
transport has 15 seconds to read all pages and reports `mcp_listing_too_large`
if the listing exceeds 1 MiB.

A Run keeps one MCP session per server. If a session is lost the next call
opens another, lists the tools again and answers `CAPABILITY_CHANGED` for a
tool whose input schema no longer has the pinned digest. A call that may already
have run is never sent again. All of a Run's sessions end when it finishes,
fails or expires, and unused HTTP sessions expire after 10 minutes. When API
replica memory is above 80%, a Tenant already holding more than the mean
number of HTTP sessions receives `mcp_session_memory_short` for new sessions.
Admission returns to normal below 70%.

### MCP client inputs and continuations

Agent Plugin servers may use MCP 2025-06-18's initialized session or MCP
2026-07-28's discovery and self-contained requests. The package format remains
Agent Plugins 1.0.0. Modern HTTP has no protocol session. A recognized modern
version or authentication rejection never causes a downgrade. All connections
retain the public-address rule below.

A modern `input_required` result is a checkpoint of the original logical tool
call. Its opaque `requestState`, required inputs, responses and deadlines are
saved in the Run, separately from model-visible tool results. Inputs are handled
one at a time, up to 16 in a batch; every required response must be ready before
a continuation is sent. The original tool, arguments, pinned server, schema and
Tool call approval remain in force. The worker releases its lease during a
modern human wait. A legacy callback instead keeps the call and lease open;
overlapping or out-of-call requests are refused. Roots are not advertised and
root requests are refused; resources, prompts, URL elicitation and sampling tools
are not used.

Sampling is decided by an Eligible approver through the existing capability
approval API, with `kind: sampling`. Its card shows the server, copy, origin,
messages, system prompt and capped maxTokens. `includeContext` is always `none`,
model preferences are ignored, and the completion uses the Run's model and
Provider Credential Binding without prompt caching. Each sampling request has
its own inference reservation, Inference Attempt and Usage Record. There is no
automatic provider retry. A journaled completion is reused after a worker restart;
an uncertain attempt is never sampled again.

A sampling Run grant covers one Agent Plugin server of this Run until its grant
expiry; new user input does not end it. `sampling.request_unapproved` requires an
explicit policy action on a resource of kind `sampling`; a wildcard allow does
not bypass this approval. The resource id is the logical target
`sampling:["<agent>","<plugin>","<server>"]`. An individual allow or ask Approval
Rule adds the copy digest and origin to that array. An individual deny rule
keeps only the first three elements, following copy/origin changes. Explicit
`every` rules retain their stated scope. Don't ask refuses, Bypass works within
the policy ceiling, and Auto asks a person instead of the approval Decider.

Form elicitation appears in the Thread with primitive fields and
accept/decline/cancel actions. Answers are schema-checked and the form warns
against entering secrets. The deadline is the shorter of the person's Answer
Deadline and the remaining MCP human-wait allowance; expiry declines the form.
Late answers are rejected atomically under the request lock.

The capability profile (`AIDASH_CAPABILITY_PROFILE`) accepts an optional `mcp`
object. Defaults are `human_wait_seconds: 604800` (7 days: the Stint sleeps while
a person answers) and `continuation_sends: 10`. Human waiting is cumulative across all inputs and rounds of one logical call and is capped by `approval_seconds`. Sampling honours the MCP server’s `maxTokens`, the provider maximum and remaining context space, with reasoning disabled. The supported Deployment ranges are 1–2592000 seconds and 1–100 continuation sends. Initial
requests do not count as continuations; state-only continuation rounds do.
Exhaustion produces `MCP_CONTINUATION_LIMIT` and an `mcp.input_failed` event.

A modern sampling refusal, expiry, budget failure or provider failure ends the
logical call locally without a continuation. Legacy replies with an MCP error
and lets its open tool call continue. Elicitation decline/cancel are normal
responses in both protocols. Lost sent calls and continuations are reconciled;
even Read-only calls are never automatically replayed.

Stdio servers are currently left out with `stdio_session_unavailable`. Their
runner, package preparation/installation and PLUGIN_DATA follow the remaining
#405-dependent phase; importing their package
still executes nothing. See [the accepted remaining-work decisions](../design/agent-plugin-mcp-continuations.md).

### Tool call approval

A call of a plugin tool needs a Tool call approval, like a call of a Tenant's
HTTP or MCP tool, unless the Agent declares the tool Read-only against the
pinned schema digest. The approval is decided by an Eligible approver, who
sees the plugin, the server, the tool, the copy of the plugin and the exact
call, and decides through the capability approval API. The approved call runs as
asked.

The target of the approval is the plugin tool, not a Registry entry: Tenant
policy and the approver name it `agent-plugin:<plugin>/<server>/<tool>`, and
`tool.call_unapproved` on a resource of kind `tool` with that id permits it
directly. A Run grant covers one operation of that plugin tool of one copy of
the plugin, until its expiry and across new user input; another tool of the
same server, or the same tool of another copy, needs its own approval. Approval
Rules target a plugin tool with the same kind as a Tenant's tools, and a rule
for every target of that kind covers it.

A Read-only declaration only removes the approval. The tool stays `Unsafe` and
Sequential, so a worker that stops during its call asks a person to reconcile
it instead of calling again, as for any Tenant tool.

### The public-address rule

A remote server follows the same rule as a Tenant's HTTP and MCP tool endpoints
and the Keyless endpoints (#376, ADR 0036). Registering an Agent that takes in
the plugin refuses a server at a non-public address literal
(`AGENT_PLUGIN_SERVER_FORBIDDEN`), and one over plain HTTP unless its origin is
permitted. An exact origin in `[keyless_endpoints] permitted_private_origins` is
the exception for private and loopback addresses. Every connection resolves the
host and pins public addresses, a proxy is never used, and a redirect is not
followed.

### Federation

An Agent that takes in an Agent Plugin runs only on its home Node. Resolving its
Bindings for remote admission refuses it ("Agent Plugins are unavailable
remotely"), so a Run for another Node never carries a plugin.

### Workbench

A Workbench test lists the draft's remote servers once, when it starts and before
it takes its draft and Tenant-limit locks, and only for a caller who may test the
draft. The test offers the tools that listing pinned, with their aliases and
Read-only declarations, and answers them only from fixtures keyed by alias; it
never calls a server after the listing. A server that does not answer is left
out and the test tells the model so. A continuation reuses the tools its first
request pinned.

## Home protocol and Human continuations

Peer execution requires protocol `0.2` or later; the `/v0.1/` URL namespace remains
a path name and does not negotiate an old contract. Both Nodes verify that the
protocol header is a version they accept, and the Provider contracts. Protocol
`0.3` additionally lets a remote Run see changes to the Home's semantic
corpus (see [context projection](../features/context-projection.md)). Remote mandatory thread and Human operations
use Home authority under the exact task, grant, admission and Run. Unsupported
remote defaults have persisted placement exclusions; explicit incompatible
Bindings fail admission.

The `task_delegate` Provider contract is local-only, so its implicit default is
excluded on a remote executor. Calling a Home command directly does not restore
an excluded operation or broaden that contract.

Scoped Home Human requests are stored on the existing remote execution binding.
Delegations keep their bounded journal on the existing task delegation,
and mirror each request under the receiver's real Run for Mesh inspection and
answer controls. Receiver answers are first committed at Home. Neither route
creates a shadow Run at Home. Lost replies replay the same request only for identical input.
Remote waiting Runs retain the Home request ID without a receiver-local foreign
key. Their Worker polls the Home journal at most once per second through the
current admission authority; local waiting Runs retain their ownership foreign
key. Apply both the physical and model-state continuation migrations before
restarting Workers.
The requester can inspect them in remote execution status and answer through
`POST /api/tasks/{task}/remote-grants/{grant}/human-requests/answer` with
`{ "id": "request-uuid", "response": { "answer": "Continue" } }`.
Current task/Human authority and a live grant are required; expiry, revocation,
foreign IDs and changed replay input fail. Unsafe-effect reconciliation uses
this same durable continuation and requires an explicit reconciled result.

## Foreign Agents

A Tenant reaches another Node's Agent only through scoped federation, with its
retained subject and mapping grants. The public foreign Agent Tool, which read
a peer's Deployment-wide Registry through the legacy discovery routes, is
removed with them (ADR 0043).

Agent Tool delegation from a Run uses scoped remote execution only. The
unscoped offer path that carried `delegations.binding_snapshot` is removed
(ADR 0043); the column keeps historical reservations readable.

## Workbench test connections

External HTTP test connections require a Test Profile of the Tenant whose
`read_only_verified` field is true. A subject of the Tenant writes it with
`PUT /api/workbench/test-profiles/{tenant}/{id}` under
`workbench.test_profile.update`; a Deployment Administrator may not (ADR 0102). `read_only_verified` is the writer's own claim: set it only after
independently checking the exact connection's supported operations and
read-only contract. A publisher's `transport.replay` claim does not establish
this guarantee. Unattested external calls require fixtures. Binding digests,
the admitted draft, test profile and current permissions are rechecked at
every test step.

Profile writers read the same Tenant's profiles and rules through
`GET /api/workbench/test-profiles/{tenant}` under the same update action.
Each request returns at most 100 profiles ordered by ID. Pass the last returned
ID as the exclusive `after` cursor to read the next page; the dashboard provides
Previous and Next controls without loading the entire collection. Ordinary
draft profile discovery retains its bounded, authority-filtered summary list.

A profile rule may name a [Tenant Secret](../tenant-secrets.md) with
`secret: "<name>"`. Its writer needs `secret.use`, and the test endpoint must
be among that Secret's recorded hosts. Rules never accept `credential_env`,
because a Deployment secret never reaches an endpoint a Tenant chooses
(ADR 0051). A test endpoint
is the Tenant's choice, so it reaches public addresses only: an address
literal outside them is refused when the profile is written, and every
connection resolves the host and pins public addresses. An origin listed in
`[keyless_endpoints] permitted_private_origins` is the exception, and may also
use plain HTTP; otherwise test endpoints require HTTPS. Loopback endpoints
are no longer accepted without that listing.

## Workbench Test Limits

Each Tenant sets its own Test Limits under `workbench.test_limits.update`:
`GET /api/workbench/test-limits/{tenant}` returns `limits`, as the Tenant set
them, and the Deployment's `ceilings`. `PUT` on the same path sends the limits
back with the `revision` they were read at; another write in between answers
409, and the response carries the new revision. A value above a ceiling is
refused. Whoever runs the Deployment sets the ceilings in
`[workbench_test_limits]`:

| Setting                  | Default | Bounds                                           |
| ------------------------ | ------- | ------------------------------------------------ |
| `max_input_bytes`        | 1000000 | Test input bytes                                 |
| `max_steps`              | 64      | Model steps of a Workbench test (Runs have none) |
| `max_duration_secs`      | 900     | Seconds per test                                 |
| `max_concurrent`         | 32      | Tests running at once for one Tenant             |
| `payload_days`           | 365     | Days a test payload is kept                      |
| `incident_evidence_days` | 3650    | Days incident evidence is kept                   |

The defaults are the largest values a Tenant may set at all, so a Deployment
that sets nothing leaves its Tenants the full range. Lowering a ceiling also
lowers values a Tenant already set, from the next test on; the stored values
stay as they were. When billing Tiers arrive (#242), the stricter of the Tier
and the ceiling applies.

## Drained fleet rollout and rollback

1. Stop new admissions on every Node. Pause or drain existing Runs and reconcile
   uncertain effects with the existing software before replacing it.
2. Preserve historical definitions, grants, receipts, execution journals, private
   references and working objects. Apply the additive Home Human journal migration.
3. Deploy the Binding contract and peer protocol `0.2` or later across the fleet. Verify
   seeded system definitions and the deployment's admitted isolation profile.
4. Register fresh descriptors, explicit context definitions and Binding-only
   Agent versions. Prepare Host groups; review and approve their exact pending
   set, then approve Agents and grant exact descriptor/resource authority.
5. Validate selected tenant work through the native runtime acceptance gate and
   enable new admissions explicitly. Expand scope only after the evidence passes.

Old Agent configurations, `plugin_N` aliases and `builtin:*` grants are not
migrated. Existing tenants receive no automatic active installations. These
accepted scope decisions supersede the compatibility proposals in #105–#107.
They do not authorize deleting records or resetting a database. An old pending
Run requires re-registration and new admission; it cannot be resumed by silently
substituting a new graph.

For an operational rollback, disable admission while retaining the controller,
reconciliation workers and persistent journals/objects. Drain new-contract work
before rolling back software. Do not down-migrate, rewrite admitted snapshots or
resume old software against new-contract Runs. Runtime acceptance is per
architecture and deployment; portable tests and hosted CI do not certify a
production isolation profile.

## Native Memory providers (historical; superseded by ADR 0241–0242)

A `memory` Binding may target the immutable Rust Hindsight provider during the transitional stages before Stage 4 removal (ADR 0241). Its exact extraction, derivation, reflection, embedding, reranker and tokenizer dependencies join the admitted closure. Native thread `source` Bindings must share one exact provider, use compatible embedding configuration and fit its policy bounds; participant Sources must use the Agent's Memory provider. The Agent schema remains Binding-only. The `memory_mutate`, `memory_recall` and `memory_reflect` operations replace the historical `memory_write` operation. Cached native memory observations recheck current visibility before restart recovery uses them.

A `memory` descriptor's configuration is the `ProviderConfig` in `crates/aidash-domain/src/memory.rs`: the engine and its policy only. It rejects unknown fields, so do not add operation, pinning, disclosure or binding controls to it. Those are separate Registry and admission controls: the memory operations are their own builtin Tool descriptors, the admitted Binding snapshot pins exact versions, authorization governs disclosure, and the Agent's Binding list selects the provider. Private memory bodies and credentials are not part of a descriptor: they stay in authorized provider storage, and catalog metadata never exposes them (see [Registry boundary](../architecture.md#registry-boundary)). The memory contracts that these providers serve are described in [architecture](../architecture.md#memory-contracts).

Page reading's definitions moved to `2.0.0` when it became an ordinary tool
(#987). Earlier declarations remain immutable and are left in place during
seeding. Bind `2.0.0` under `deferred@1` to read pages.
