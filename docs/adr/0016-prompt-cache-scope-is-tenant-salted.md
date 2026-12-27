# Prompt Cache Scope is separated per Tenant by a keyed salt at the start of the system prompt

Decided on 2026-10-09 (#116, #142, #172). Model calls currently use one node-wide OpenRouter key, so a provider's prompt cache is shared by every Tenant on the Node. A matching prefix does not return another Tenant's content. It does open a timing side channel: a fast response reveals that someone else sent the same prefix, and system and tool prefixes can be identical across Tenants.

From `Ordered` on, the first line of `system` is the Tenant Cache Salt: `aidash-cache-scope:v{version}:{hex}`, where `hex` is HMAC-SHA256 of the Tenant ID under the node-configured Cache Salt Key of that version, truncated to 128 bits. Stable Prefixes therefore never match across Tenants. Within one Tenant, Runs may share cached prefixes. Only the transport adapter computes the salt, immediately before sending; request metadata carries just the Tenant and the key version, so compaction state, digests and diagnostics never contain it. A remote Run is salted with the receiver's local Tenant and the receiver's key, because the receiver's provider account defines the shared cache. A node without a Cache Salt Key rejects Run creation on a salted version instead of sending unsalted requests.

## Considered Options

- Allow explicit `cache_control` only on Tenant-bound Provider Credentials. Rejected for now: BYOK is not implemented, and this would not stop cross-Tenant hits from automatic prefix caching on OpenAI or DeepSeek routes.
- Accept cross-Tenant sharing for prefixes without Tenant data. Rejected: it leaves the timing side channel open.
- Use the raw Tenant ID as the salt. Rejected: it would put a Tenant identifier into prompts and provider logs.
- A provider cache-key parameter. Not relied on: support varies by route, and a salt in the content also works for automatic caching.

## Consequences

- Anthropic's cache order is tools → system → messages. No cache breakpoint may end before `system` does, so no tools-only entry can be shared across Tenants.
- The Cache Salt Key lives in node configuration (`cache_salt.keys` and `cache_salt.current`), not in the Provider Credential Store, because it is not Key Material. It is never logged or returned. Diagnostics and Usage Records show only the key version. Rotating the key only causes cache misses.
- `Legacy` Runs keep their exact bytes and therefore stay unsalted.
- When BYOK lands, the scope may move to the Provider Credential. It never widens beyond one Tenant.
- Each of the following ends the Stable Prefix at the point it changes and changes its cache identity:
  - Load or Unload in the Exposure set (#115);
  - a change to a resident Skill body;
  - a change to instructions, policy or profile.

  Loads and unloads are applied in batches per step, and every identity change is recorded in the Usage Record (#177).

Amended by ADR 0115 (2026-11-07): a node with no configured key derives one from `core.secret_key` instead of creating only Legacy Runs.

## Amendment (2026-11-29, #1188)

On the ChatGPT plan route, the Tenant Cache Salt no longer goes in top-level `instructions`. The salt line and the instructions are sent together as the first `input` item, a `developer` message, and `instructions` is sent empty.

The reason is a provider change. From GPT-6.2 on, OpenAI appends top-level `instructions` after `input`, beyond every cache breakpoint, and never caches them. The salt therefore did not start the cached prefix, which began with the tool definitions and the first conversation items.

The plan route's cache is per ChatGPT organization, so a Tenant could share a prefix with another Tenant only if the same ChatGPT account was connected in both.

The provider puts its tool definitions before any `input`, so the salt cannot come first. What matters is where cache entries end. An implicit write ends at the latest eligible message, and on the plan route the earliest of these is now the developer message that holds the salt. So every new entry contains the salt, and no request writes an entry that holds only the tool block. In the measured Runs:

- before the move, the most common shared read was the 2,816-token tool block;
- after it, 50 of 114 calls read the 8,192-token prefix that ends after the instructions, and 1 read the tool block, most likely from an entry written before the move.

## Amendment (2026-11-30, #1199)

The OpenRouter Responses route (`wire_api = responses`) also sends the Tenant Cache Salt and the instructions together in the first `input` item, a `developer` message, and sends top-level `instructions` empty. When the request has a salt, it is the first line of that message. This puts the salt before the conversation history in the request sent to OpenRouter.

The OpenRouter Chat route continues to send the salt as the first line of its `system` message.

Amended by ADR 0188 (2026-12-11, #1487): on in-history routes a Load or Unload no longer ends the Stable Prefix; its change is an Exposure Entry in the conversation, and `cache_identity` digests the Request Head, which changes only at a head rewrite, a fallback or a route switch.

## OpenRouter Responses measurements (2026-12-22, #1199)

The [four-step probe](../operations/evidence/2026-12-22-openrouter-responses-probes/README.md#instructions-first-1199) compared both placements. On step four, GPT-6.2 Sol read 2,648 of 6,171 prompt tokens from cache with top-level instructions and 5,562 of 6,147 with the leading developer message. GPT-6.3 Astra read 2,560 of 6,070 and 5,504 of 6,090 respectively.

Both models read cached tokens when the probe repeated the request and read zero when only the salt line changed. These calls measured cache behavior through OpenRouter. They did not expose the exact request forwarded upstream. [ADR 0251](0251-openrouter-responses-api-parity-and-per-family-default-promotion.md) tracks model-specific exceptions and the separate Agent Run checks.
