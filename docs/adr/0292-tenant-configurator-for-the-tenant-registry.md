---
status: accepted
---

# Tenant Configurator for the Tenant Registry

Integrates [ADR 0151](0151-the-tenant-configurator-acts-with-its-tenant-administrators-full-authority.md)
with [ADR 0284](0284-start-with-independent-workspaces-and-a-new-database.md)
and [ADR 0289](0289-connections-and-plugins-use-workspace-access.md).

`Tenant Owners` and `Tenant Administrators` need a conversational way to
configure their `Tenant Registry` (Models, Skills, internal and External
Agents, Agent Plugins 1.0.0, Script tools and Connections), create
Workspaces and adjust Budgets without exposing administrative discussions
to non-admin Workspace members or polluting Workspace `Dreaming` Memory.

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

2. **Bootstrap model selection and Claude Code-style streaming interface.**
   - Select the backing model in priority order: (a) a configured
     deployment system model if available, (b) the administrator's selected
     Model or External Agent in the Tenant Registry (including Personal
     Plan / OAuth in a `Personal Tenant`), or (c) an inline first-provider
     Connection setup card at the top of the Configurator stream when a new
     Tenant has no usable model yet.
   - Community and Enterprise servers read the deployment system model from
     `AIDASH_CONFIGURATOR_MODEL` and `AIDASH_CONFIGURATOR_MODEL_KEY`, and
     refuse to start on wrong values. It serves Configurator turns alone: no
     Workspace, Task or Run can use it.
   - If the selected engine loses its Plan, account or Connection before the
     turn has said or done anything, the deployment system model takes the
     turn over. The session keeps its selection and returns to it once that
     engine works again. This is an exception for the Configurator to the rule
     that nothing stands in for a Plan Connection
     ([ADR 0007](0007-plan-connections-belong-to-one-subject.md)); a Run still
     waits for its own payer.
   - Present a single-stream conversational CLI-like interface modeled on
     Claude Code, with collapsible tool-call execution blocks, inline diffs
     of created or updated Registry definitions, slash commands (`/model`,
     `/skill`, `/agent`, `/plugin`, `/script`, `/connection`, `/workspace`,
     `/budget`) and inline action cards for human-only gates.

3. **Three preserved safety brakes (ADR 0151).**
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
