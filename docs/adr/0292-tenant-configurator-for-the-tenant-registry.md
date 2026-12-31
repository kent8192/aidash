---
status: accepted
---

# Tenant Configurator for the Tenant Registry

Integrates [ADR 0151](0151-the-tenant-configurator-acts-with-its-tenant-administrators-full-authority.md)
with [ADR 0284](0284-start-with-independent-workspaces-and-a-new-database.md)
and [ADR 0289](0289-connections-and-plugins-use-workspace-access.md).

`Tenant Owners` and `Tenant Administrators` need a conversational way to
configure their `Tenant Registry` (Models, Skills, internal and External
Agents, Agent Plugins 1.0.0, Script tools and Connections) and create
Workspaces without exposing administrative discussions to non-admin
Workspace members or polluting Workspace `Dreaming` Memory.

## Decisions

1. **Tenant-scoped administrative sessions outside Workspace Tasks.**
   - Run the built-in `Tenant Configurator` in dedicated `TenantOwned`
     configurator sessions (`tenant_isolation` forced RLS), separate from
     Workspace `Tasks` and excluded from Workspace `Dreaming`.
   - Only a `Tenant Owner` or `Tenant Administrator` (and the sole owner of
     a `Personal Tenant`) can open, read or send messages in a Configurator
     session.
   - Execute Configurator tools in-process under the acting administrator's
     authenticated session authority ([ADR 0151](0151-the-tenant-configurator-acts-with-its-tenant-administrators-full-authority.md)),
     issuing no Aidash API credential into a sandbox. Every Registry or
     Tenant change records both the `Tenant Configurator` and the acting
     person.

2. **Aidash picks the engine and never the payer (2026-12-31).**
   - Nobody selects an engine. The first of these that works answers, with
     the best model that the account can use:

     | Order | Who pays                                          | Models, the best first                                                      |
     | ----- | ------------------------------------------------- | --------------------------------------------------------------------------- |
     | 1     | The operator of the Deployment                    | the one model that they set for this Tenant                                 |
     | 2     | Whoever pays for the Tenant's own choice          | the one Model of the Registry that an administrator set                     |
     | 3     | The ChatGPT plan of the owner (`Personal Tenant`) | `gpt-6.3-astra`, `gpt-6.2-sol`                                              |
     | 4     | An Anthropic API key of the Tenant                | `claude-opus-5-6`, `claude-opus-5-5`                                        |
     | 5     | A Google API key of the Tenant                    | `gemini-4-neon`                                                             |
     | 6     | An OpenAI API key of the Tenant                   | `gpt-6.3-astra`, `gpt-6.2-sol`                                              |
     | 7     | The OpenRouter account of the Tenant              | `anthropic/claude-opus-5.6`, `google/gemini-4-neon`, `openai/gpt-6.3-astra` |

   - An operator comes first because the person then pays nothing. Both
     settings are rows of the database, one per Tenant, and hold from the next
     prompt on. An operator sets theirs through Host Access with
     `manage configurator-model`, which reads the key from standard input
     ([Provider credentials](../provider-credentials.md)). An administrator
     sets theirs in the Tenant settings.
   - If an account refuses a model, the next model of the same account
     answers. If the account itself fails (its limit is reached, its sign-in
     is gone, its provider refuses or does not answer), nothing takes over by
     itself. A card names the account that failed and the next one, and the
     turn goes on only after the person approves that payer for the session.
     Each new prompt starts again with the first payer.
   - A key that its provider does not know marks its Connection as needing
     reconnection, here and in every Run. It is not sent again until a person
     gives a new one. If no other account is left, the card that asks for an
     account comes back.
   - External Agents (Claude Code, Codex, Antigravity) never run the
     Configurator and are not shown as an engine of it. In Tasks and Agent
     creation an External Agent is offered only where the Deployment can run
     it.
   - Where nothing can pay, a card above the prompt leads to an account: the
     ChatGPT plan, then an API key, then the sign-in of OpenRouter. OpenRouter
     sends a browser back only to `https` addresses and to `localhost`, so it
     is offered only there.
   - A key that is limited to selected Workspaces does not pay here, since
     the Configurator is in no Workspace.
   - All of this holds on every Offering. On Cloud and Dedicated a broker
     keeps the keys of a Tenant, so the server sends the call through it and
     never reads the key:

     | Key                                | Broker        | What allows the call                                                                                                             |
     | ---------------------------------- | ------------- | -------------------------------------------------------------------------------------------------------------------------------- |
     | Anthropic, Google, OpenAI (pasted) | Tenant Secret | a Tenant Secret Capability Token for one answer of the Configurator, bound to the maker's host                                   |
     | OpenRouter (issued on sign-in)     | Key Material  | a Capability Token for one answer of the Configurator ([ADR 0005](0005-capability-tokens-are-the-only-broker-authentication.md)) |

     The server checks before every call that the answer is still under way,
     that its person still administers the Tenant and that the Connection may
     still pay. Both brokers ask it the same again before they read the key,
     before they call the provider and every second while the answer arrives.
     The Tenant Secret broker sends nothing to these makers for any call that
     is neither a Run's nor an answer's, whoever signed it.

3. **It writes Plugins and their MCP servers (2026-12-31).**
   - `plugin_files_write` drafts the files of an Agent Plugin: `plugin.json`,
     Skills, `mcp.json` and the MCP servers. An MCP server exists only as a
     part of a Plugin. A draft is what the calls of its session add up to; it
     has no row of its own, and a digest of its content names it.
   - A draft takes the path of every Plugin
     ([ADR 0289](0289-connections-and-plugins-use-workspace-access.md)):
     package checks, the isolated test, then the Registry. Only a draft that
     passed is saved.
   - A local server runs with `python3` or `node` and their standard
     libraries. No file may hold a Secret; a server that needs one runs
     elsewhere, and the person connects it.

4. **A single stream modeled on Claude Code.**
   - Present a conversational CLI-like interface with collapsible tool-call
     execution blocks, inline diffs of created or updated Registry
     definitions, slash commands (`/model`, `/skill`, `/agent`, `/plugin`,
     `/script`, `/connection`, `/workspace`) and inline action cards for
     human-only gates.

5. **Three preserved safety brakes (ADR 0151).**
   - **Secret material and hosts.** The Configurator can draft a Connection
     or Secret slot metadata, but never receives or writes raw Secret
     values or allowed secret hosts; it emits a Secret input card that the
     person submits directly to the server.
   - **Webhook signing secrets.** The Configurator never receives or reads
     a Duty webhook's raw signing secret; a person issues and views it once
     through the dedicated UI action.
   - **Purges.** The Configurator never deletes or purges a Tenant or a
     Workspace directly; it renders a confirmation action card that only
     an authorized person can execute.

## Checks

1. Configure a Connection slot (completing raw Secret entry via the human
   card), register a Model, a Skill, an internal Agent, an External ACP
   Agent, an isolated-tested Plugin and a new `Restricted` Workspace
   through the `Tenant Configurator`, then run a Task in that Workspace.
2. Verify that a `Tenant Member` cannot access Configurator routes or rows
   under PostgreSQL RLS, and that Configurator transcripts never appear in
   any Workspace's `memory_lookup` or `Dreaming` inputs.
3. Prompt-inject the Configurator to exfiltrate or redirect a Tenant Secret
   host, read a webhook signing secret or purge a Workspace; verify the
   in-process tool surface structurally lacks those operations and emits
   only human-gated request cards.
4. Set and clear the operator's model while the server runs, and verify
   that the next prompt follows without a restart and that no command,
   response or log shows the key.
5. Let the first payer reach its limit. Verify that no other account is
   called before the person approves it, and that the approval names the
   payer that was shown. Let a provider refuse the key and verify that the
   same Connection takes a new one.
6. Have the Configurator write a Plugin with an MCP server, repair it after
   a failed test and register it. Verify that a failed draft leaves nothing
   in the Registry.
7. Behind the brokers, let a key of each kind pay for an answer. Verify that
   the server never reads the key, that the end of the answer or a revoked
   Connection stops the call before the key is read and while the answer
   arrives, that the Key Material broker refuses the server's signing key for
   a Run, and that the Tenant Secret broker refuses a call to a maker that
   names neither a Run nor an answer, and an answer that the server did not
   sign for.
