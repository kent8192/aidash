# Self-hosted Plan Connections use the PostgreSQL Secret Store

Decided on 2026-11-30 for #1167. This supersedes the Self-hosted opt-in in ADR 0007.

Self-hosted offers Sign in with ChatGPT whenever its Secret Store can hold Plan Tokens.
The PostgreSQL Store can hold them. The operator may forbid Plan Connections for all
Tenants by setting `[deployment] forbid_plan_connections = true`.

## Considered options

The separate opt-in required operators who already provided encrypted storage to
enable plan usage a second time. A Deployment-wide prohibition expresses the
restriction directly and lets each Tenant impose its own restriction.

## Consequences

Self-hosted always exposes the personal settings panel and Plan routes. Without
PostgreSQL they explain the missing Store. A Deployment prohibition keeps tokens,
status, disconnect and model registration available. It prevents authorization,
model discovery, Run admission and the next model call of an admitted Run.
Cloud and Dedicated continue to omit Plan routes pending #248.
