# OpenRouter Provider tools

OpenRouter can supply search, fetch, datetime, and Fusion tools to a
Run that uses the Workspace's OpenRouter Connection. Their IDs are
`provider.openrouter.web_search`, `provider.openrouter.web_fetch`,
`provider.openrouter.datetime`, and `provider.openrouter.fusion`.
Plan Connections, keyless calls, and compaction requests omit them.

[Connection limits](connections-and-plugins.md) apply before dispatch.
A provider tool operates outside the Run's local execution environment.
Model retention terms need not cover tool backends. A tool that cannot
enforce required consent cannot perform that operation. Aidash never
provides Workspace secrets to the tools.

## Parameters and spending

An Agent Binding pins the tool version, parameters, and call limits.
For example, the `provider_tool` restriction for web search can specify
three calls and up to five results per call.

```json
{
  "max_tool_calls": 3,
  "parameters": {
    "engine": "exa",
    "max_results": 5,
    "max_total_results": 15
  }
}
```

The model cannot override these parameters. Deferred Exposure discovers, loads
and unloads each bound capability normally. Only selected tools reach a request.
The strictest bound among selected tools controls the shared outer loop.

| Limit                                         | Aidash maximum |
| --------------------------------------------- | -------------: |
| Outer `max_tool_calls`                        |              8 |
| Search `max_results`                          |             10 |
| Search `max_total_results`                    |             30 |
| Fetch `max_content_tokens`                    |          16384 |
| Fusion `analysis_models`                      |              4 |
| Fusion inner `max_tool_calls`                 |              4 |
| Fusion `max_completion_tokens` per inner call |           8192 |

Search pins Exa by default. Fetch pins the OpenRouter fetcher. Automatic/native
engine selection and Firecrawl are excluded from this version's closed schema.
Fusion requires an explicit panel and analyst. It never relies on an upstream
panel default. Domain filters may also be pinned.

The Capability Token signs each type, the canonical parameter digest and the
outer call bound. The broker and Self-hosted transport apply the same domain
check, including Aidash's hard limits. Unknown provider-owned tools, plugin
controls, presets and stop conditions that override the signed cap are refused.
Aidash rejects the `:online` suffix and preset model controls that can add
tools after admission.

The Context Journal records activity and annotations, including URLs,
snippets, and Fusion results. A preview can show at most 64 KiB. The
original entry remains complete. The Inference Attempt's Usage Record
includes reported tool counts and OpenRouter's total cost. Aidash counts
each charge once in the Workspace's [spending](budgets.md).

## OpenRouter references

These OpenRouter references describe tool requests and responses.

- [Server tools](https://openrouter.ai/docs/guides/features/server-tools) covers tool entry shape, shared outer loop, usage and privacy boundaries.
- [Web search](https://openrouter.ai/docs/guides/features/server-tools/web-search) covers parameters, both transports and `url_citation` annotations.
- [Web fetch](https://openrouter.ai/docs/guides/features/server-tools/web-fetch) covers engines, domain filters, content cap and returned page data.
- [Datetime](https://openrouter.ai/docs/guides/features/server-tools/datetime) covers timezone and datetime result.
- [Fusion](https://openrouter.ai/docs/guides/features/server-tools/fusion) covers both transports, explicit panel/analyst and separate inner budgets. Request-level provider preferences do not propagate into its inner generations.

The tools are beta. Activity parsing retains observable supported items and
annotations, never private reasoning. No paid live call is part of local tests.

## Tools that require the Responses API

Version `1.0.0` also offers `provider.openrouter.advisor`,
`provider.openrouter.subagent`, `provider.openrouter.experimental__search_models`,
`provider.openrouter.tool_search` and `provider.openrouter.shell` (one-tool
bundles use the aliases `provider_advisor`, `provider_subagent`,
`provider_search_models`, `provider_tool_search`, `provider_shell`). This first
version requires `wire_api: responses` for these tools. Registration writes it
for the [model families checked on that API](context-projection.md#chat-completions-or-responses).
Set it explicitly for any other model. Although OpenRouter also
supports advisor, subagent and model search on Chat Completions, Aidash's Chat
adapter does not receive their complete paired server transcript for faithful
replay. No Messages transport is added.

These tools run on the provider's infrastructure. Before using them, check
the Connection scope, permitted data, and the spending limit in the provider
account. A provider subagent does not join the [Task](shared-tasks.md) as a
participant.

Advisor and subagent require a pinned child model and completion budget (maximum
8192 tokens, including reasoning). Advisor pins `stream: false` and an explicit
`forward_transcript` boolean. A request carries at most one unnamed advisor,
always at index zero, so replayed `instance_name` retains its positional identity.
Subagent allows up to four inner calls and pins `tools: []` with
`inherit_functions: false`. This excludes nested server tools and
experimental client function inheritance.
OpenRouter includes child usage in the request's reported cost. Aidash does not
charge it a second time. Search models and tool search pin `max_results <= 10`.
Tool search defers only the already admitted function definitions in that request.
It cannot discover an unbound or unloaded Aidash capability. The separate
`deferred_tools` encrypted-state protocol remains disallowed.

### Shell lifetime and spending

Shell pins `engine: openrouter` and `environment.type: container_reference`.
Before the first send, an ORM transaction locks the Run and records its custom
container id and network policy. The remote container is created lazily by
OpenRouter, and later sends and worker recovery reuse the durable pin. The
network policy defaults to `disabled`. A Binding may instead pin at most 32
exact lowercase hostnames. Wildcards, unrestricted egress, local/native engines,
caller-selected container ids and attached files are refused. The
policy cannot change during a Run. Ended Runs cannot initiate another shell send.

**Aidash does not delete containers.** OpenRouter exposes no container deletion
API. It sleeps a container after five idle minutes and keeps home-directory files
up to 30 days after its last use. Open processes, environment variables and system
state do not survive sleep. The durable pin is retained when a Run completes,
fails, or stops.

The outer `max_tool_calls` limits a request to eight calls. OpenRouter
limits each call to 100 commands, each command to 300,000 milliseconds,
and each output stream to 65,536 characters per command. The
[model request timeout](inference-timeouts.md) applies through the last
response byte. The broker also enforces its inference deadline.

Observable commands, stdout/stderr, exit/timeout outcomes and file citations are
retained as Provider tool activity. OpenRouter returns at most ten recently
changed files per result. Other changed files can still persist remotely. Aidash
lists the files without importing them into the Run's Scratch Space.
A response that exceeds 1 MiB or the journal limits fails the request.

Replayed provider items are model-authored history. The broker accepts one only
if it has the closed key set that the inference adapter retains, bounded depth,
no media or remote references, no nested server tool and a `container_id` equal
to the Run's signed shell container.

### Excluded candidates

| Tool                                   | Reason                                                                                                                                                                                                    |
| -------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bash`, including `engine: openrouter` | Aidash does not implement the required Messages transport. Client-side bash is also outside the Provider tool execution boundary.                                                                         |
| `apply_patch`                          | OpenRouter validates a patch but requires the client to execute it and return a result. There is no provider-owned patch executor to bind here.                                                           |
| `files`                                | API-key-wide access, indefinite storage and no configurable per-call file count, size or path limits prevent enforcement of Binding limits.                                                               |
| `image_generation`                     | The documented tool has no enforceable image-count parameter. Size and options depend on the chosen image model. A bounded image contract is needed before adding it. The outer broker remains text-only. |

### Provider references

These limits reflect the OpenRouter documentation checked on 2026-10-28.

- [Advisor](https://openrouter.ai/docs/guides/features/server-tools/advisor) covers inner model, budget and positional replay identity.
- [Subagent](https://openrouter.ai/docs/guides/features/server-tools/subagent) covers worker budgets, nested tools and experimental inheritance.
- [Model search](https://openrouter.ai/docs/guides/features/server-tools/search-models) covers experimental type, result bounds, and billing.
- [Tool search](https://openrouter.ai/docs/guides/features/server-tools/tool-search) covers Responses deferral, result cap and separate encrypted-state protocol.
- [Shell](https://openrouter.ai/docs/guides/features/server-tools/shell) covers model-generated arguments, network policy, files and sandbox pricing.
- [Containers](https://openrouter.ai/docs/guides/features/containers) covers reference ids, sleeping, retention, and file endpoints.
- [Bash](https://openrouter.ai/docs/guides/features/server-tools/bash), [Apply patch](https://openrouter.ai/docs/guides/features/server-tools/apply-patch), [Files](https://openrouter.ai/docs/guides/features/server-tools/files), and [Image generation](https://openrouter.ai/docs/guides/features/server-tools/image-generation) describe the excluded tools.
