# Verify provider credentials and recovery

The [historical acceptance record](provider-credential-security-acceptance.md)
covers the revisions recorded for #135. Repeat the checks below for each
new deployment. Keep local evidence, hosted results, and actual provider
responses separate.

## Check Workspace credentials

The Owner configures each Workspace's Connections and credentials. Verify
that a Member can invoke a permitted operation without seeing a secret.
Test both read and write access with known IDs from a different Workspace.
Bind write-only secrets to their allowed hosts. Revoke during an active
call and [check the gateway](egress.md). Verify secret purge after a
Workspace deletion.

For the PostgreSQL store, inspect the key check and test a recovery with
the original master key. Preserve the HKDF-SHA256 salt
`aidash-provider-credential-store/v1` and the key check label
`aidash-provider-credential-store/key-check/v1`. Each AES-256-GCM version
uses the Workspace ID string, resource, and signed 64-bit version as
authenticated data. Reject a ciphertext copied to another Workspace,
resource, or version. Keep key material out of evidence.

## Check the personal ChatGPT plan

The plan belongs to one identity in its Personal Workspace. Inspect
`/api/workspaces/{ws}/plan-connections/chatgpt` as that identity.
Status responses must exclude tokens and provider account identifiers.
In a Shared Workspace, verify that an expired or unavailable Connection
never redirects a call to a personal plan. Repeat for a replacement Run,
a Duty, and Goal judgment.

The server retains `state`, `nonce` and the PKCE verifier and alone exchanges
the authorization code. Browser users may paste the loopback callback URL;
this is a single-use code, not Key Material. Desktop binds a loopback listener
on `127.0.0.1` with an available port, opens the provider authorization and
relays the callback over the same authenticated Desktop session. The backend
enforces pending-flow/session ownership and one-time consumption. Neither
client receives or uploads Plan Tokens in this design.

The Desktop listener waits without holding the IPC operation mutex needed by
authenticated API transport. Workspace, identity, or session changes and logout
cancel the listener and pending UI; late responses cannot attach to another
subject. Callback URLs remain in transient memory only.

## Test token rotation and recovery

Interrupt a refresh between storing a new token version and updating
the Connection's version pin. Confirm that recovery preserves the
association and serializes concurrent refreshes.

The upstream token refresh cannot be made atomic with a local transaction. If
the process loses the replacement before local durability, fail closed and
require reconnection rather than repeatedly replaying an invalid old grant.
Disconnect and identity or Workspace lifecycle cleanup must account for every locally
retained token version, including interrupted rotations. Never leave a newer
grant usable while reporting a completed disconnect. Distinguish confirmed
upstream revocation from local deletion when the provider cannot be reached.

## Native Responses mapping

Map Native messages in order to Responses input items, including text, supported
images, `function_call` and matching `function_call_output` items. Preserve tool
call IDs, names and arguments across multiple tools, retries and recovery.
Continue to reject unsupported input explicitly. Preserve streaming output,
cancellation and bounded resource handling.

Request Estimates and Stable Prefix handling use the serialized Native request.
Store no reasoning output and request no encrypted reasoning replay. Validate
multi-step tool execution and resumed Runs in addition to a single completion.

## Cloud sandbox and evidence

Use a dedicated disposable application project and a distinct BYOK project,
without customer data. Existing production and nonproduction projects are not
disposable. Inspect the target
project IDs and the pinned broker image before provisioning.

Prepare reviewable Terraform variables/plans and a bounded probe/cleanup runner
before cloud mutations. Project IDs, billing scope and permission to provision
the concrete sandbox must be established at that point. Use dummy secret
payloads for all #152 probes; never provider keys or customer credentials.

| Assumption | Required evidence                                                                                                                                                                                           |
| ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1          | Deploy grants only the fixed Create/Manage roles; other grants and audit-configuration escalation fail                                                                                                      |
| 2          | Project-number prefix conditions allow the intended management/read calls and reject other prefixes                                                                                                         |
| 3          | Runtime, server, worker and deploy cannot read payloads; each broker reads only its environment                                                                                                             |
| 4          | Current GKE Pods reach the internal broker; an internet caller cannot; relevant workloads cannot bypass metadata policy                                                                                     |
| 5          | Authorized KMS Ed25519 signing verifies against the exported public key; unauthorized signing fails                                                                                                         |
| 6          | Scoped GCIP viewer lookup succeeds only in the permitted directory without project-wide user access                                                                                                         |
| 7          | Record which account changes advance `validSince`, and verify resulting session/account denial behavior                                                                                                     |
| 8          | Broker-targeted deny covers the current ten permissions and tag lifecycle; authorized deployment works; forbidden WIF entry points fail; revision/IAM/non-broker read alerts reach the configured test sink |
| 9          | Hosted Plan-secret refresh scope belongs to #248; record its approval-dependent deferral and do not claim it verified                                                                                       |

Preserve ADR 0081's current nonproduction/production trust anchors. Verify
GitHub Environment and WIF behavior against current deployment code rather than
the stale `gcp-deploy` wording in ADR 0005. Determine whether observed reviewer
settings meet the accepted trust boundary and fix only an evidenced mismatch.

Record the revision, command/probe identifier, identity, target, expected and
observed status, timestamps and sanitized response metadata. Do not record
payloads, authorization codes, tokens, cookies or raw provider bodies. A
rejected assumption is a design failure to repair and re-probe, or a separately
approved explicit deferral, not a successful probe.

Design teardown for protected KMS/state resources before provisioning. A
sandbox-only project envelope owns only the two new projects and cannot adopt
an existing one. It disposes of them through project shutdown without changing
production `prevent_destroy` protections. Record credential cleanup, billing
unlinking and the projects' `DELETE_REQUESTED` state. Google retains a recovery
period before permanent deletion; label that pending state accurately rather
than claiming immediate permanent removal. A requested cleanup without observed
shutdown is not teardown evidence.

Real OpenRouter and ChatGPT acceptance uses the Provider Authorization screens
and the owner's interactive consent. Keep all resulting credentials inside the
configured Store and redact callback URLs from artifacts. Browser consent may
require the owner; no acceptance is inferred from a fake provider or a past PR.

## Record acceptance

Exercise the API, browser, and Desktop flow. Verify interrupted rotation,
session binding, model discovery, streamed tool calls, usage settlement,
cancellation, and secret protection. Keep the source revision, sanitized
results, and reasons for omitted probes.

For a probe that requires a protected workflow ref, record the exact
merge commit, run URL, identities, outcomes, and cleanup. Keep the WIF
and GitHub Environment restrictions intact. See the [original scope](https://github.com/kent8192/aidash/issues/135)
for hosted access dependencies.
