# The Tenant Configurator acts with its Tenant Administrator's full authority

Amended by [the 2026-12-30 amendment to ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md#amendment-2026-12-30). Money Budgets are retired, so the Tenant Configurator no longer creates or raises them.

Decided on 2026-11-26 in the Tenant Configurator grilling (Issues #1154 and #1155). A Tenant Administrator should be able to say what they want in plain words and have an Agent configure the Tenant to fit, without learning where each setting lives. ADR 0143's fourth brake keeps every Agent away from approvals, policy, groups, invitations, Approval Modes and Rules, Instructions and Budget raises, even when its root person is a Tenant Administrator, so no Agent could do this work.

## Decisions

- **One Built-in agent, the Tenant Configurator, is exempt from brake 4.** Within the authority of the Tenant Administrator who started it, it may make Catalog Approvals, decide Registration Requests, invite, change the policy, groups, Approval Modes, Approval Rules, Tenant and Node Instructions, and create or raise Budgets. Every other Agent keeps brake 4.
- **Its authority is still the chain's.** It acts as its root person through the ordinary intersection along the delegation chain; the last-administrator check and every other policy check apply unchanged. Only Tenant Administrators may start it, and no Remote Grant can.
- **It never purges a Tenant or a Node.** A purge is offered to the person as a Setting Request button that they press themselves.
- **It never sets a Tenant Secret's value or hosts.** The hosts decide where the value is sent, so a prompt-injected Configurator could otherwise redirect a Secret; it asks the person with a Setting Request secret form instead.
- **It never receives a webhook's signing secret** (#1675, 2026-12-23). It may add a webhook trigger to a Duty, but the trigger then has no secret and refuses every request until a person issues one on the Duty's screen, where it is shown once. Whoever holds the secret can send events the Duty accepts, and a tool result stays in the Run's history.
- **Its tools run in-process as the root person's browser request.** Tenant administration routes that require a browser session accept its calls; Runs still receive no Aidash API credential, and Tenant Secrets still refuse Aidash Subject Credentials.
- **Its Threads start in Bypass.** Whatever the Tenant Administrator's default Approval Mode, a Thread running the Tenant Configurator starts in Bypass and may be switched like any Thread.

## Considered Options

- **Lift brake 4 for every Agent.** Rejected: one named Agent that can change authority keeps the audit question "which Agent changed the policy?" answerable.
- **Give the Run an Aidash API credential.** Rejected: in-process execution needs no secret in the sandbox and no change to the Tenant Secret refusal.
- **A plan-then-confirm step before any change.** Rejected by the Tenant Administrator's choice of Bypass; tool call approval and Approval Modes already let a person slow it down.

## Consequences

- A Tenant Administrator who runs the Tenant Configurator in Bypass delegates their whole administrative authority, except purges, to it for that Thread.
- Change records name the Tenant Configurator and the person it acted for through the Run's delegation chain.
- ADR 0143's brake 4 now reads "except the Tenant Configurator (ADR 0151)".

## Amendment (2026-12-19, #1657)

[ADR 0266](0266-script-tools-and-the-script-sdk.md): the Tenant Configurator keeps its authority to author, test and self-approve Tenant-authored Script tools (#1654 decision 8), including tools that write Collection Records or call External services. This is an accepted risk of running the Configurator in Bypass as a Tenant Administrator so single-administrator Tenants are not blocked; requiring a second approver was rejected. Every registration still requires passing example tests, and every approval and invocation records the Configurator, the acting person and the exact version.
