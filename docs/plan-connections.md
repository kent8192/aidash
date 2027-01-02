# ChatGPT Plan Connections

A Plan Connection lets a subject on a Self-hosted Deployment run agents on
their own ChatGPT plan. It belongs to that subject in that Tenant. It does not
provide a Tenant-wide credential, an Aidash sign-in method or a fallback for
OpenRouter. Cloud and Dedicated Plan Connections remain disabled pending
[OpenAI's hosted-app approval](https://github.com/kent8192/aidash/issues/248).

## Connect a ChatGPT plan

On Self-hosted, configuring the encrypted PostgreSQL Secret Store makes Plan
Connections available. Supply its Master Key and independent fingerprint key.
Whoever operates the host can read the Plan Tokens it holds. Without this Store,
personal settings show `needs_postgres_secret_store`.

Remove the obsolete `[plan_connections]` table before upgrading. To forbid
plan usage across every Tenant, set `forbid_plan_connections = true` under
`[deployment]` and restart the server and workers. Settings then show
`forbidden_by_deployment`. Owners retain their connections and can disconnect.
Cloud and Dedicated expose no Plan Connection routes.

Sign in as the subject that will own the connection and open personal ChatGPT
plan settings in the current Tenant. Connect opens OpenAI's consent screen.
Choose whether to grant ChatGPT plan usage; identity-only consent does not
authorize model calls. Aidash never asks for an OpenAI API key or Plan Tokens.

The server keeps the PKCE verifier, nonce and pending authorization. OpenAI
returns the browser to an HTTP callback on `127.0.0.1`:

- **Desktop:** the native client opens the browser, receives the callback on a
  temporary loopback port and relays its URL over the same Aidash session.
- **Browser on the server's machine.** Keep the settings tab open. Choose
  **Continue in browser** and approve in the tab it opens. The callback
  page sends a one-time receipt to the settings tab, which completes the
  connection. Return to settings to confirm the result.
- **If the connection does not complete automatically**, open **Not
  completing automatically?** in the original settings tab. Copy the
  `127.0.0.1` address from the callback tab and paste it there. This works
  even if the browser shows a connection error. A remote browser cannot
  reach the server's loopback, and some browsers block communication
  between tabs. If the server cannot open a listener, the form is already
  visible.

Only approve a connection you started. Never share the callback address.
It contains a single-use authorization code. The attempt expires after
15 minutes.

The callback must match the initiating session and pending authorization.
Changing Tenant, Mapping, connection or session cancels the local flow. The
server alone exchanges the code and writes Plan Tokens into the encrypted
Store. Callback URLs are transient and are not saved in browser storage.

The connecting External Identity must be the subject's only active mapped
identity. Adding another identity to a subject with a connection is refused;
changing the effective identity never gives that identity the old owner's
plan. Deployment Administrators have no separate execution or connection path.

## Configure an agent's model

Choose ChatGPT in the Registry model form and select a model available to your
connection. The picker requires the provider's reported maximum output and
flags a default context window for review when the catalog omits it.
Start with the provider's default, choose its reported maximum, or enter
a custom token count. If the provider omits `max_context_window`, the
picker marks it unknown and still accepts a custom window. When the maximum
is known the selected window cannot exceed it.

The Compaction Threshold controls when ordinary inference reduces history.
Automatic uses the smaller of 400,000 tokens and the selected window.
Maximum uses the full selected window. Custom accepts a positive integer up
to and including that window. For example, a 272,000-token window accepts
272,000 and rejects 272,001 even if the provider offers 872,000 tokens.
The threshold is a soft input-token trigger. These choices also apply to OpenRouter
and Keyless models. New model versions leave existing Runs on their pins.

The Run's owner still needs an eligible connection to that model.
Plan model availability depends on that connection and the provider. The model
source is `plan_connection: "chatgpt"`; do not combine it
with `provider_credential` or an environment key. The Responses endpoint is
`https://api.openai.com/v1`.

A model's context window, maximum output tokens and modalities are Registry
metadata. The
provider model slug must be one the owner's connection can use. Registering or
approving a model never shares a Plan Connection with another subject.

The Agent form first selects a provider and credential source, then a versioned
model definition from the Tenant's Registry. The ChatGPT group links to personal
settings when the current subject has no active connection. Tenant Provider
Credentials, personal Plan Connections and Keyless endpoints stay distinct.

Native projection maps messages, function calls and matching function outputs
to Responses items. Aidash reconstructs the projected history for each call
and sends it with `store: false` and `stream: true`. Encrypted reasoning is
not retained or replayed (ADR 0083). Reasoning continuity and cache benefits
from encrypted-reasoning replay are not promised.

Plan usage accepts function tools, text and supported image input. Audio and
OpenRouter-specific media routes or explicit cache breakpoints are unavailable.
Ordinary requests leave output allocation to the provider. Aidash records the usage the plan reports.

Only Runs whose delegation chain starts at the owner may use the connection,
including their scheduled, event-triggered and local child Runs. It serves the
owner's Tenant across Nodes of this Deployment. It does not serve federated
Runs, Tenant maintenance or delegation rooted at a service subject.

During compaction, the Summary Stage uses the Agent's own model (ADR 0125).
A Tenant with only a ChatGPT Plan Connection can compact without an OpenRouter binding.

### Codex External Agent on ChatGPT Plan

In a Personal Tenant on a Self-hosted Deployment with an Egress gateway, an
External Agent configured with Codex and no API-key Connection also bills
through the owner's ChatGPT Plan Connection ([ADR 0295](adr/0295-rebuild-run-environments-from-scratch-checkpoints.md)).
The Run pins the same `personal_plan` registration as internal models, and the
Egress gateway attaches the bearer token outside the Execution Pod so OAuth
tokens never enter the Sandbox. Where Plan Connections are unavailable (for
example, without the PostgreSQL Secret Store or with `forbid_plan_connections`),
Codex personal subscription is unavailable and Codex Agents must use an API-key
or gateway Connection instead.

## Usage, failures and lifecycle

The dashboard identifies applicable calls with **Using ChatGPT plan** and links
to [ChatGPT usage settings](https://chatgpt.com/settings/usage). The owner can
review their allowance and per-app limits there. When the plan allowance or
per-app limit is reached, the Run shows a ChatGPT plan usage limit in Outage Wait
and retries hourly. After 24 hours it pauses for manual resumption (ADR 0129).
The Run keeps using the same Plan Connection.

Connection settings and a persistent dashboard notice distinguish a connection
that needs reconnection from an ineligible account. Refresh occurs only when a
call needs it and is serialized per connection. An unused connection needs
reconnection after its refresh lifetime; Aidash does not keep it alive with
background refreshes.

If a rotating refresh may have succeeded but its replacement cannot be
recovered safely, the connection needs reconnection. Aidash does not replay an
old grant indefinitely. Interrupted locally durable replacements must be
recovered before another refresh or disconnect completes.

Disabling plan usage stops new authorizations, model discovery, Run admission and
subsequent model calls. The Registry continues to accept plan model definitions. Existing owners can still inspect and disconnect their connections.
Identity disablement pauses eligibility. Removing the owner's Mapping, leaving
the Tenant or deleting the Tenant retires its connection. Restoring a deleted
Tenant requires a new connection. A Run admitted before disconnection fails at
its next provider call.

Disconnect removes Aidash's local tokens and attempts to revoke the upstream
grant. If revocation is unconfirmed, the screen directs the owner to remove
the connection in ChatGPT too. Local deletion is not proof of provider-side
revocation. See [Store recovery](provider-credentials.md) for Master Key loss.

## Acceptance evidence

The [credential-security acceptance record](operations/provider-credential-security-acceptance.md)
tracks local regression checks separately from real provider, IAM and
protected-workflow acceptance. Fake OAuth and Responses fixtures do not prove a
real connection. A real authorization requires the owner's interactive account
selection, login/MFA where needed and consent. Record only sanitized result
metadata; no callback URLs, tokens or provider account identifiers belong in
acceptance artifacts.
