# A Preinstalled tool asks for sign-in only when a call is refused

Decided on 2026-12-05 for #1349. This amends ADR 0100 and its #954 amendment.

A Preinstalled tool first calls its service without a sign-in. Only when the service refuses for lack of one does the Run ask the person it acts for, with a connection request in the Thread, and the same call is retried once they connect. A service that never answers without a sign-in, such as GitHub, therefore asks on first use, and a service with an anonymous allowance asks only when the allowance runs out. This holds for OAuth Connections and for keys alike. Under #954 a refused key that was entered fails the call; a refusal of a call made without any key asks instead.

Sign-in is per person. The person or the Tenant registers the OAuth client (ADR 0152), never the Deployment. When the ask takes a key, the person chooses whether it is their own or, if they are a Tenant Administrator, the Tenant's; a person's own key wins over the Tenant's.

Anonymous calls are made only on Self-hosted and Dedicated Deployments. On Cloud, many Tenants share one source address and so one anonymous allowance, so Cloud asks for a key from the start.

## Considered options

- Ask on first use for every service. Rejected: it asks for keys a service does not need.
- Decide per tool whether to ask first. Rejected: one rule is easier to explain and needs no table to keep current.

## Amendment (2026-12-19)

Under the 2026-12-19 amendment to [ADR 0187](0187-preinstalled-tools-reach-outside-and-only-their-effects-need-approval.md), Preinstalled tools include internal Aidash tools as well as external ones. This ADR's refusal-driven sign-in rule and Cloud anonymous-call exception apply only to External Preinstalled tools that authenticate to outside services; Internal Preinstalled tools (such as Built-in Memory tools in [ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md)) use Aidash's internal Run authorization and never request external sign-in.
