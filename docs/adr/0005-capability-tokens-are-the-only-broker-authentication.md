# Capability Tokens are the only authentication to the Credential Broker

Decided on 2026-10-08 (#137). Each provider call made with a Provider Credential carries a Capability Token that the worker mints right after the `model.infer` policy decision. The token is signed with a Cloud KMS asymmetric key and expires about 60 seconds after issue. The Credential Broker checks it only when a request starts and keeps no per-token state. The broker accepts only internal ingress and runs with the Cloud Run invoker IAM check disabled, so the token signature is its only caller authentication.

## Considered Options

- Keep the Cloud Run invoker IAM check and send a Google ID token in `X-Serverless-Authorization`. Rejected: every Pod on the host can already obtain the VM identity, so the check adds little. It would also keep worker Pods on the metadata server and add a second header to every provider call.
- Sign with an Ed25519 key stored in the environment runtime secret. Rejected: a host compromise would copy the signing key and keep minting after eviction. With KMS, the key never leaves Google, every signature is audited, and disabling the key version stops minting.
- Enforce cumulative spend budgets and single-use tokens in the broker. Rejected for now: both need shared state across Cloud Run instances. Short expiry, per-call claims (model, maximum output tokens, mandatory ZDR) and Aidash's existing allowance accounting bound misuse instead.

## Consequences

- A compromised host can mint tokens while the compromise lasts but cannot read Key Material. Misuse is bounded by token expiry and claims, and is attributed through broker audit logs.
- A token can be replayed until it expires. Streaming may continue past expiry until the inference deadline.
- The VM runtime service account has no role on the broker and no access to BYOK secrets. Its only related permission is signing with the KMS key.
- The deploy pipeline (GitHub Actions through Workload Identity Federation) is part of the trust root for Key Material. Two paths remain open to it. The deploy service account holds project-wide `iam.serviceAccountAdmin` in the shared project, so it can grant itself token-creation rights on the broker service account. It also deploys the broker, so it can ship a modified broker. Decided on 2026-10-09: accept the pipeline as trust root for v1, and harden its entry point (protected GitHub Environment with required reviewers, and a WIF attribute condition on protected refs). Add an IAM deny policy that blocks the impersonation path, and alert on broker revision changes and BYOK data-access anomalies. Moving the broker into a separately deployed enclave is deferred, for Enterprise or for growth in key count.

## Implementation note (proposed by the #151 worker on 2026-10-11, filed by the batch lead; PR #210)

Implemented in #151: bootstrap tags broker service accounts and an IAM deny policy denies the deploy service account policy changes, token, signing, key creation, deletion, undeletion, disabling and OpenID-token permissions on them (ten permissions). Bootstrap-owned alerts cover broker redeploys through Cloud Run, Compute and GKE, broker IAM changes, BYOK-project audit-config changes, and Key Material reads by non-broker principals. `actAs` stays allowed (Cloud Run needs it), so broker redeploy remains the accepted residual path, detected by bootstrap-owned alerts. The broker image digest is reviewed code (`infra/gcp/environments/broker-image.json`). The `gcp-deploy` Environment is required by the WIF condition; a second reviewed Environment covers build runs (option C of the #151 reviewer question, adopted 2026-10-11). Live verification of the deny policy, tag targeting and alerts belongs to #152.

## Amendment (2026-10-26, #310)

- A Tenant Secret Capability Token is a second kind, with its own type and audience, that names one Tenant Secret at one version, a destination and its methods; the broker never accepts one kind as the other (ADR 0095).
- The server signs Tenant Secret Capability Tokens with a KMS key of its own, separate from the worker's, and the broker accepts both public keys.

## Amendment (2026-12-19, #1933)

[ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md) updates Broker Capability Token output limits **for generative inference (`Chat` / `Responses`) only** and adds normalized rejection classification:

| Operation                               | Output-limit claim & wire rule                                                                                                                                                                                                      |
| --------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Chat` / `Responses` (`Capped(n)`)      | Wire limit strictly required in `1..=n` across all alternate output fields (`max_tokens`, `max_completion_tokens`, `max_output_tokens`). Legacy finite claims always decode as `Capped(n)` and never permit omission.               |
| `Chat` / `Responses` (`ModelDefault`)   | Explicitly signed to omit wire output limits; any injected output cap is rejected. Missing, `null`, unknown or conflicting claims never coerce into `ModelDefault`.                                                                 |
| `Decision` / `Discovery` / `Embeddings` | Existing operation-specific contracts are unchanged (`Decision` = `0`; `Discovery` = `GET` with empty body; `Embeddings` = non-completion). Provider Tool internal approved `max_completion_tokens` (ADR 0103) also stays enforced. |

- **Residual risk & rollout**: Because Broker tokens are stateless and replayable until expiry and Money Budgets are post-hoc ledgers (ADR 0143), `ModelDefault` explicitly removes Broker's per-call finite output ceiling during token misuse; residual risk is bounded by short expiry, Credential rate limits, model/ZDR pinning and audit logs. Deploy Broker support before Workers mint `ModelDefault`.
- **Rejection normalization**: Broker classifies recognized rejection causes (`provider_context_overflow`, `provider_payload_too_large`, `broker_request_body_too_large`, `capability_violation`, uncertain failure) without leaking raw upstream error bodies.

## Amendment (2026-12-31)

The Tenant Configurator spends the OpenRouter key of a Tenant on Cloud and Dedicated too ([ADR 0292](0292-tenant-configurator-for-the-tenant-registry.md)). It runs in the server and in no Run, so the Key Material broker now takes tokens from a second signer:

- The server signs with the KMS key that it already has for Tenant Secret Capability Tokens. The broker gets the public half in variables of its own, apart from the Worker's keys, and refuses to start if one key is in both sets.
- The key that verified a token decides what it may ask for. The Worker's speaks for Runs and maintenance, the server's only for one answer of the Configurator: the Tenant, the session, the message that is being written, and no Workspace. Such a token allows one chat request with a finite output bound to one model, or one model lookup.
- The broker asks the server before it reads the key, before it forwards the call and every second while the answer arrives. The server agrees only while that message is being written, its person administers the Tenant and the Connection may pay for it.
- **Residual risk**: whoever controls the server can already act for every administrator who uses it. With this key they can also spend a Tenant's OpenRouter credits, and at any time, because the server itself answers the broker's question. The same holds for the Anthropic, Google and OpenAI keys that a Tenant pasted, at the Tenant Secret broker. They still cannot read a key. A Worker gains nothing.
- **Rollout**: deploy the broker with the server's key before a server that signs for it. An older broker answers `capability_unknown_kid`, and the Configurator then offers the next account.

## Amendment (2026-12-31, #2850)

The broker's question to the server needs an answer to "who asks?". It was a token that both sides shared, and no deployment ever set it. The broker now sends an ID token that Google signs for its own service account, with the server's public address and the path as audience. The server accepts the two broker accounts of its own environment and no other.

- **Why an ID token here and not above.** The option above was rejected for worker to broker, because every Pod on the host had the VM identity. Here the caller is the broker: each broker has an account of its own, runs apart from every Pod, and the deny policy of #151 keeps the deploy identity from making its ID tokens.
- **Why no shared token.** It would have to be made, stored, given to both sides and replaced on both at once. The deploy identity can read every runtime secret of the environment, so it could also ask in the broker's name.
- **No and no answer are two things.** If the server says no, the call is refused with 403 and an answer under way is cut at once. If the server gives no answer, a new call is refused with 503 before the key is read or used, and an answer under way goes on for up to 10 seconds. Otherwise each restart of the server would cut every answer that is arriving, and the Tenant would pay for it.
- **Residual risk**: when a Run ends or a Connection is revoked while the server cannot be reached, an answer that is already arriving can go on for 10 seconds.
- The server refuses to start when it has a broker but no public HTTPS address.
