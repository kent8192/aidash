# Aidash

Aidash runs and governs AI agents for tenants across federated nodes. This glossary fixes the terms used in issues, code and documentation.

## Language

### Tenancy and authorization

**Tenant**:
An isolation boundary that owns subjects, policies, catalog approvals and Provider Credentials.
_Avoid_: Aidash tenant, organization, customer

**Tenant-owned**:
Said of data that exists for exactly one Tenant, such as its Registry, Workspaces, Runs, memory and Provider Credentials. Work done for one Tenant never reads or changes another Tenant's Tenant-owned data.
_Avoid_: tenant-scoped (unqualified), tenant data

**Deployment-wide**:
Said of data that belongs to the Deployment and to no Tenant, such as External Identities, Deployment Administrator grants and Registration Requests.
_Avoid_: global, shared, common

**Deployment Scope**:
Work that reaches the Tenant-owned data of every Tenant at once, for one declared reason, such as finding due Runs or purging expired evidence. Other work either happens within exactly one Tenant, including a Deployment Administrator's work on a single Tenant, or touches only Deployment-wide data, such as signing in, and reaches no Tenant's data.
_Avoid_: bypass, superuser access, cross-tenant access, admin mode

**GCIP Tenant**:
An isolated user pool in Google Cloud Identity Platform with its own sign-in methods and identity providers. It is never a Tenant by itself. GCIP is part of Enterprise, so only Cloud and Dedicated Deployments have GCIP Tenants and the concepts built on them: Shared Pool, Tenant Binding, Sign-in Domain and MFA Requirement.
_Avoid_: Tenant (unqualified), identity tenant, realm

**Shared Pool**:
A GCIP Tenant with no Tenant Binding. Its External Identities may hold a Personal Tenant, create Tenants and join any Tenant through Invitations. A Deployment names at most one; a GCIP Tenant that is neither its Shared Pool nor bound admits nobody, and an External Identity whose GCIP Tenant changes between shared and bound is disabled.
_Avoid_: public pool, default tenant, open tenant

**Tenant Binding**:
The optional one-to-one association between a GCIP Tenant and the only Tenant its users may be mapped into. Only a Tenant that brings its own single sign-on has one. Its users never hold a Personal Tenant, create Tenants or join another Tenant through an Invitation, whatever the Tenancy Rules say.
_Avoid_: tenant mapping (collides with Mapping)

**Tenant name**:
The identifier of a Tenant, in the form `<adjective>-<noun>-<random string>`, such as `brave-otter-k3m9q2xa`. Aidash assigns it to every Tenant, including those a Deployment Administrator creates, and nobody chooses it; it reveals nothing about the Tenant or its people, it never changes, and it is never reused, even after its Tenant is purged. People never type it to sign in.
_Avoid_: organization identifier, org, org ID

**Tenant label**:
The human-readable name of a Tenant, chosen and changed freely by those who manage it. It never identifies or routes to a Tenant.
_Avoid_: Tenant name, display name (collides with Display Attributes)

**Personal Tenant**:
A Tenant that Aidash creates for one External Identity at sign-in, where the Tenancy Rules allow it. That External Identity is its Tenant Creator. It is otherwise an ordinary Tenant: its administrators may invite others into it. An External Identity has at most one at a time; Aidash never re-creates one at sign-in, and once it is deleted, creates another only when the person asks for it, first offering to restore the deleted one. A deleted Personal Tenant restored after its replacement was created is no longer that identity's Personal Tenant, yet still counts toward no Tenant-creation limit.
_Avoid_: private tenant, user tenant, home tenant

**Tenancy Rules**:
The deployment-wide rules for how Tenants come to exist and how people join and leave them: whether Personal Tenants are created, who may create Tenants and how many, how many Nodes a Tenant may have, and whether Invitations exist. Each Offering supplies their defaults and the Deployment Administrators may change them; no Tenant's policy decides them.
_Avoid_: tenancy policy (collides with a Tenant's policy), tenant settings

**Tenant Deletion**:
A recorded decision to delete a Tenant. From that moment nobody can use the Tenant, and its running and queued work is cancelled rather than paused. Until the grace period ends its Tenant Administrators or a Deployment Administrator can restore it (only a Deployment Administrator, when one deleted it), which brings back its data and configuration but not cancelled work, revoked Plan Connections or revoked Invitations; afterwards its data is purged, while its audit history is kept for its own retention period.
_Avoid_: soft delete, deactivation, archive

**Leaving a Tenant**:
A member's own decision to end their membership by disabling their own Mapping. Aidash refuses it when it would leave the Tenant without a Tenant Administrator, and a member mapped through a Tenant Binding cannot leave. A member who left returns only through a new Invitation, as the same user subject.
_Avoid_: unsubscribe, quit, self-removal

**Tenant Creator**:
The External Identity that created a Tenant through Aidash. It receives that Tenant's first Mapping and becomes its first Tenant Administrator. It is a historical fact, not a standing role: another Tenant Administrator may later remove its administration. A Tenant a Deployment Administrator creates has no Tenant Creator; its first administrator joins through an Invitation. Being a Tenant Creator never confers Deployment Administrator authority.
_Avoid_: owner (the Tenant Creator's subject name), founder

**Sign-in Domain**:
A verified email domain that routes sign-in to exactly one Tenant Binding's GCIP Tenant; addresses in no Sign-in Domain sign in through the Shared Pool. It only routes; it never grants or decides authority.
_Avoid_: domain (unqualified), home realm, domain route, authorized domain

**Catalog Approval**:
A decision, by a subject its Tenant's policy permits, that one exact version of a definition in the Tenant's Registry may be used on the Nodes of its Approval Scope, optionally only by certain subjects or Assignable Groups there. The restriction applies to whoever uses the definition directly: for an agent version, who may start its Runs; for a definition an agent depends on, which agents may use it. Built-in definitions need none, except Sandboxed ones, Page reading and Provider tools. Approving an agent version also makes that agent a subject of the Tenant's policy, so that it can run. It can be withdrawn but never turned into a standing refusal. It governs use and what is offered for use: withdrawing it stops the Runs using that version and takes the version off offer, and who may read what Runs have already produced still depends on `registry.read`.
_Avoid_: installation (taking something from the Marketplace into the Registry), operator approval, deny

**Approval Review**:
What one approver sees and decides for one definition and one Node at once: every definition it needs, followed transitively and including any the Node binds to it by default, each with what it enables, its exact version and what still keeps it from being usable. The approver approves, in one decision, any part of it they are permitted to approve, and nothing outside what they reviewed. A definition is ready only once the whole of its Approval Review is approved.
_Avoid_: approval set (the Marketplace operation), install plan, dependency approval

**Catalog Approval Request**:
A person's request, to whoever may approve, that one definition and everything its Approval Review names be approved on one Node, with a reason. It grants the requester nothing; an approver approves through an Approval Review or declines it with a reason, and it no longer counts once what it names changes.
_Avoid_: approval ticket, access request, Registration Request

**Approval Scope**:
The Nodes a Catalog Approval covers, chosen by its approver: one Node, or every Node of the Tenant on the same Deployment, including Nodes created later. A Node on another Deployment is never in another Node's Approval Scope.
_Avoid_: tenant-wide approval, global approval

**Version Carry-over**:
An approver's choice, made with a Catalog Approval, that later versions of the same definition are approved too, as long as what the approval consented to is unchanged: what the version may use, where it sends content and how long it is kept there. A later version that changes any of these is not carried and waits for an Approval Review.
_Avoid_: auto-approval, approval inheritance, preapproval

**Carried Approval**:
A Catalog Approval that Version Carry-over gave a later version, recording the approval it came from. Once given it is an ordinary Catalog Approval: it can be withdrawn on its own, and withdrawing the approval it came from leaves it in place.
_Avoid_: inherited approval, automatic approval

**Subject Credential**:
A revocable bearer token issued by the policy service to a subject in a Tenant. A member may issue one only for its own subject, and it ends when the Mapping it was issued through is disabled; one issued for a service or agent subject belongs to the Tenant.
_Avoid_: Credential (unqualified), API key, personal access token

**Child Credential**:
A Subject Credential issued by presenting another Subject Credential, its parent, for the same subject. It expires no later than its parent, ends when its parent ends, and cannot issue a Child Credential of its own.
_Avoid_: derived credential, sub-token, scoped token

**Host Access**:
Reaching a Deployment through its own settings and database on the machine that runs it, outside every HTTP route and every policy check. It is a way in, not a role: whoever has it can issue the first Subject Credential of a Tenant before any Mapping exists, which no Deployment Administrator can do over HTTP. Records it makes name it as their issuer unless told otherwise.
_Avoid_: host operator, Operator, Host Administrator, root

**Node Registration**:
A Tenant Administrator's decision that one of their Tenant's Nodes accepts Federation from one named Node of another Tenant, trusting that Node's Deployment Key and the Key Rollovers it signs. Within one Tenant no Node Registration is needed, because the Tenant's policy decides.
_Avoid_: peer, peering, Peer Credential (removed), trust (unqualified)

**Peer Mapping**:
A receiving Node's mapping of one subject of a registered Node in another Tenant to a subject of its own Tenant, under whose authority that subject's requests are decided.
_Avoid_: federation mapping, remote user, Mapping (unqualified, an External Identity's link)

**Authorization Decision**:
A record in a Tenant's audit history of who requested which action on which resource, the policy revision, and why the check allowed or denied it. A refusal of a request or a denial that stops a Run always has its own record.
_Avoid_: access log, audit row, Decision Evidence (an Approval Judge record), decision (unqualified)

**Denial count**:
The number of equivalent checks denied within one worker step, with a separate count of how often the worker reused the answer. If the step was interrupted, the recorded counts may be lower bounds.
_Avoid_: denied requests, failed calls

**Read Recheck**:
The check, repeated at each worker boundary and every 30 seconds for a running command or Live preview, that everything the Run has read reached it as a Run Input or was written by it, and that everyone on the Run's delegation chain may still read it; the check then goes on to what the producers of that content read, including the Built-in Memory documents (and their scopes) they read. It follows Run Inputs only and never asks who belongs to a Thread. It hands over nothing new; it is what makes a revoked permission to read stop a Run. It never looks at a Catalog Approval; that is the Use Recheck's job. No outcome is remembered from one Read Recheck to the next. A Node that does not answer has not refused: a Run pauses at its worker boundary, a running command goes on to its own limit, and a Live preview stops after five misses in a row.
_Avoid_: read walk, provenance walk, revalidation

**Audience** (ADR 0221):
Who one piece of written content reaches: one Run, the Participants of one Work Queue Item, the creator and members of one Subnode, or the Participants of one Thread. Every write names exactly one. What is written to an Item reaches no one outside it; its result leaves only as a Work Queue Delivery to one recipient.
_Avoid_: scope, visibility, recipients

**Run Input** (ADR 0221):
The record that one piece of content reached one Run, because the Run was in the content's Audience when it was written or joined that Audience later. A Run sees and reads only its Run Inputs and what it wrote itself. Leaving a Thread or Item never removes a Run Input; only a policy change takes away what may be read.
_Avoid_: delivery, publication, membership

**Continuation Check**:
The light check, on each Egress request and each pass over a running command, that a Run is not stopped and may still run. It never looks at what the Run has read; that is the Read Recheck's job.
_Avoid_: liveness check, Run gate

**Use Recheck**:
The check, at each worker boundary, on each request to resume a Run and every 30 seconds for a running command or Live preview, that the Run may still use every definition its Binding names under their current Catalog Approvals. It is what makes a withdrawal stop the Runs using that version. It never looks at what the Run has read.
_Avoid_: guard, approval recheck

**Read Coalescing**:
The rule that equivalent allowed reads share one Authorization Decision for the same Run or Remote Grant, subject, action, resource, and policy revision. It covers Read Rechecks, Use Rechecks, Continuation Checks, a Run's own reads, and the Read dependencies behind a person's request to open an output, while each actual opening and each check that authorizes an effect keeps its own record.
_Avoid_: audit dedupe, audit sampling, deduplication

**Read dependency**:
Something a Run read, recorded with the Run: a Task, Message, memory record or definition, or an Agent it found on another Node. A Run's outputs are shown only to a reader who may still read every Read dependency of that Run and of the Runs it read from, and one held by another Node is confirmed with that Node, except an Agent found on another Node of the same Tenant, which that Tenant's policy decides without asking. When that Node does not answer, the output stays hidden and the reader is told the Node could not be reached; that is not a refusal. The exception is the Run that produced the output: it always sees its own outputs, because its own Read Recheck is what checks its Read dependencies. What a Run wrote itself is never one of its own Read dependencies: reading it back brings in nothing from outside, however deep in the chain of Runs that Run sits.
_Avoid_: provenance, taint, dependency (unqualified)

**Unconfirmed item**:
An item withheld because a Node holding one of its Read dependencies did not answer. Once the Node answers, the reader may gain access or receive a refusal.
_Avoid_: hidden item, omitted item, missing item

### Bring your own key (BYOK)

**Provider Credential**:
A Tenant-owned record of one model-provider API key, bound to a single Provider Catalog entry. It holds only non-secret metadata and a reference to the stored Key Material.
_Avoid_: Credential (unqualified), BYOK credential, provider key

**Key Material**:
The plaintext provider API key itself. It is accepted once and is never returned, persisted outside the Secret Store, or logged.
_Avoid_: Secret, token

**Secret Store**:
The store that holds Key Material, Plan Tokens and the values of Tenant Secrets. On Cloud and Dedicated the application host can only write to it; on a self-hosted node the server can also read it. When none is configured, Provider Credentials, Plan Connections and Tenant Secrets are unavailable.
_Avoid_: Provider Credential Store (former name), Vault, Secret Vault, secret backend, self-hosted store

**Master Key**:
The key, supplied by whoever runs a self-hosted node, that protects its Secret Store. It lives outside the database and outside Registry configuration; a node without one has no Store.
_Avoid_: Encryption key, store key, KEK, Key Material

**Provider Catalog**:
The closed, code-defined list of model providers Aidash calls with a grant, each with a fixed base URL and the one kind of grant that serves it: a Provider Credential or a Plan Connection. A Keyless endpoint is not in it.
_Avoid_: Provider allowlist

**Keyless endpoint**:
The endpoint of a model or embedding definition that Aidash calls without any grant. It lies outside the Provider Catalog, and Aidash promises nothing about what it retains. Aidash calls it as an OpenAI-compatible API and sends it nothing that only OpenRouter understands. A Tenant's Keyless endpoint must be publicly reachable unless the Deployment Administrators of the Deployment making the call permit its private origin. No Data Protection Level governs it; a Tenant may forbid Keyless endpoints, and then no Run whose delegation chain carries that Tenant's content calls one, nor does a chain that includes a Tenant on another Deployment. A Deployment-hosted model is never forbidden this way, since nothing sent to it leaves the Deployment.
_Avoid_: unauthenticated provider, local provider, open endpoint, self-hosted model

**Data Protection Level**:
A setting of a Tenant's policy for what Aidash asks of OpenRouter whenever it calls a model there with the Tenant's content: No Restriction asks nothing, No Training sends the content only to endpoints that never train on it, Safety Retention only to endpoints that keep it at most to prevent abuse, and Zero Data Retention only to endpoints that do not keep it. Aidash refuses, rather than falls back from, a call that would not meet it. It governs nothing else Aidash sends: Research, Keyless endpoints, Plan Connections and Tenant tools are outside it. New Tenants start at No Training. A Deployment may set a floor its Tenants cannot go below, and a delegation chain is held to the strictest level of any Tenant in it, a Tenant on another Deployment counting as Zero Data Retention. Wherever Aidash requires zero data retention it is strict: an endpoint with only Safety Retention never meets it. OpenRouter screens all traffic, zero data retention included, for child sexual abuse material and may keep flagged content for review and legal preservation; no level avoids that exception.
_Avoid_: ZDR mode, privacy mode, Zero Data Retention requirement (former name), Standard (former name of No Restriction), model-call ZDR, model-call level

**Safety Retention**:
An endpoint's published promise that content is never trained on but may be kept, from any request, only to detect and prevent abuse. It sits between no training and zero data retention and never meets zero data retention.
_Avoid_: ZDR with safety retention, ZDR compatible, soft ZDR

**Provider Route**:
The one OpenRouter endpoint a model version pins every request to, named by a leaf endpoint tag: a tag no other endpoint of that model sits under. Its approval is time-bounded, and the endpoint must be on OpenRouter's zero data retention list whenever a request goes out. When it is unusable, the request is refused with every reason that applies, never sent elsewhere.
_Avoid_: route pin, endpoint pin, provider tag, pinned route

**Media Route**:
An OpenRouter endpoint approved, for a bounded time, to receive the named image or audio formats of one model version, named by a leaf endpoint tag like a Provider Route. A model version with a Provider Route sends media only through a Media Route for that same tag; one without may use any of its usable Media Routes.
_Avoid_: media endpoint, media pin

**Provider Credential Binding**:
A Tenant's choice of which Provider Credential serves a given Provider Catalog entry. A Registry configuration declares that it needs a tenant key; the binding supplies it.
_Avoid_: Credential reference, key assignment

**Fingerprint**:
A short, Tenant-keyed digest that identifies Key Material within one Tenant without enabling cross-Tenant correlation.

**Revocation**:
The irreversible end of a Provider Credential's use. A revoked Provider Credential can only be deleted.
_Avoid_: Disable, suspend

**Provider Authorization**:
The provider-hosted consent through which a Tenant obtains a Provider Credential. It is the only way to obtain one; Key Material is never typed or pasted into Aidash.
_Avoid_: Key upload, key entry, connect flow

**Plan Connection**:
One subject's grant, obtained through Sign in with ChatGPT, that lets Runs whose delegation chain starts at that subject draw on that person's ChatGPT plan allowance, in any Node of the subject's Tenant. It belongs to one subject in one Tenant, is never shared with other subjects, never serves a Run that arrived through Federation or Tenant maintenance, and is not a Provider Credential. A subject that more than one External Identity is mapped to cannot hold one, and only the External Identity that connected it may use it. No Data Protection Level governs it; a Tenant may forbid Plan Connections, and then no Run whose delegation chain carries that Tenant's content uses one, nor does a chain that includes a Tenant on another Deployment. A Deployment may forbid Plan Connections for every Tenant on it.
_Avoid_: ChatGPT credential, subscription key, ChatGPT login

**Plan Token**:
An access or refresh token held by a Plan Connection. Aidash obtains one only by exchanging an authorization code it requested itself, or by refreshing; a Plan Token is never typed, pasted or uploaded into Aidash. It is kept in the Secret Store, is never returned or logged, and is not Key Material.
_Avoid_: ChatGPT token, plan credential, Key Material

**OAuth Connection**:
A person's authorization for Aidash to call a particular resource in one Tenant. MCP servers, HTTP tools and External services can use it. At dispatch Aidash refreshes an access token that expires within 60 seconds. The Run's root person owns the grant.

**OAuth Client**:
A personal or Tenant registration with an OAuth authorization server. For a provider without MCP discovery, it records the authorization and token endpoints, the protected resource and scopes. A confidential client also has a write-only secret.

**Tenant Secret**:
A named value a Tenant stores so that its External services and tool definitions can send it to the services they call, and only to the hosts recorded with it. It can be written and replaced but never read back, and it is neither Key Material nor a Provider Credential. On Cloud and Dedicated only the Credential Broker ever reads it, and its hosts are sealed together with each value, so changing where it may go there means entering the value again.
_Avoid_: Secret Vault, vault entry, tool secret, credential (unqualified)

**Deployment secret**:
A secret supplied in a Deployment's own settings. It is sent only to endpoints those settings name; no tool definition, built-in or a Tenant's, can name one.
_Avoid_: tool secret, environment secret, Tenant Secret

### Identity and sign-in

**External Identity**:
A person as known to the configured issuer and, for GCIP, to one GCIP Tenant. The same person in two GCIP Tenants is two External Identities.
_Avoid_: account, user, login

**Account Status**:
The issuer-reported state of an External Identity: whether it is disabled, and since when its sign-ins remain valid.
_Avoid_: user status

**Display Attributes**:
The verified email address and display name an issuer reports for an External Identity. Only Deployment Administrators, and the Tenant Administrators of a Tenant the person chose, see them, solely to recognize the person; they never grant or decide authority. A person chose a Tenant by addressing a Registration Request to it, through a Tenant Binding or an Invitation, or by creating it.
_Avoid_: profile, PII, claims

**Display Erasure**:
A Deployment Administrator's permanent removal of an External Identity's Display Attributes: later sign-ins no longer record them. The External Identity, its Mappings and its authorization history remain.
_Avoid_: deletion, anonymization, GDPR delete

**MFA Requirement**:
The declared second-factor rule of one GCIP Tenant, enforced by the issuer and never read by Aidash as authority. A GCIP Tenant with federated identity providers has none; its identity provider performs MFA.
_Avoid_: MFA claim, 2FA setting, MFA policy

**Registration Request**:
An External Identity's pending request to be approved into a Tenant. Where a Tenant Binding exists, the only Tenant it can be approved into is the bound one. A request made through an Invitation is addressed to the inviting Tenant. An addressed request is approved only into its Tenant; a request addressed to no Tenant is decided only by Deployment Administrators.
_Avoid_: signup, invitation

**Invitation**:
A single-use, expiring link a Tenant Administrator or a Deployment Administrator issues so that whoever opens it can make a Registration Request addressed to that Tenant. Opening it spends nothing; the first request made with it spends it, whatever that request's outcome. It may propose Assignable Groups. Unless its issuer chose that opening it joins directly, an administrator still approves the request and chooses the groups; when they did, the request counts as approved by the issuer, provided the issuer can still approve it then.
_Avoid_: invite code, join link, signup

**Mapping**:
An approved link from an External Identity to one subject in one Tenant, approved by a Deployment Administrator or by a Tenant Administrator of that Tenant.
_Avoid_: binding, membership

**Demo Reservation**:
A promise, made only by loading Demo data, that the first External Identity signing in with a given verified email address is mapped to a named subject of a Demo data Tenant, as a Tenant Administrator or a member. When exactly one such External Identity already exists, loading maps it at once instead. It never reaches an External Identity whose GCIP Tenant has a Tenant Binding, and it adds only the Mapping: a Personal Tenant is still provisioned as the Tenancy Rules say. It is the only way an email address ever leads to a Mapping, and a Deployment that does not load Demo data holds none.
_Avoid_: pre-mapping, email mapping, invitation (a link that only leads to a Registration Request)

**Deployment Administrator**:
A deployment-wide administrator who creates Tenants, approves Registration Requests, issues Invitations for any Tenant, and manages Mappings and Deployment Administrator grants. That authority is never scoped to a Tenant, and it never reads or changes a Tenant's content or settings: for that it acts through its own Mapping or a Subject Credential, under the Tenant's policy. Its only content-free reach into a Tenant's work is stopping a known Run.
_Avoid_: Operator (former name), System Administrator, sysadmin, admin, scoped Deployment Administrator

**Safety Stop**:
A Deployment Administrator's pause or cancellation of one Run that this Deployment executes, named by its Tenant and Run, made without seeing anything the Run contains and always with a reason. It is the only way a Deployment Administrator controls a Tenant's Run: it never resumes one, and a Run it paused stays paused until someone with the Tenant's own authority resumes it. The Tenant's people see that a Deployment Administrator stopped the Run, and those who may read the Tenant's audit history also see who did it and why.
_Avoid_: emergency stop, kill, Run management (the route's name, which Tenant subjects also use)

**Run Control**:
A person's pause, resume or cancellation of a Run under their Tenant's own authority, or their declining the call it paused on. Pausing and cancelling never depend on what the Run has read and show nothing it contains; resuming and declining do depend on it, and resuming also on the Use Recheck. Cancelling stops the Run; it never withdraws what the Run already handed to other Runs, which stay readable to those that received them.
_Avoid_: Run management (the route's name)

**Authority Change**:
A change such as a policy update, a change to Catalog Approvals, a credential withdrawal or a Tenant deletion that waits for work admitted under the old rules to end. A calculation already using only previously authorized inputs may finish later if it has no outside effects and the result can be used only after a fresh check of access and input versions.
_Avoid_: policy write, exclusive holder, revocation (for anything but a Provider Credential)

**Policy Busy**:
The refusal of an Authority Change when the required wait exceeds its limit. Nothing was applied, and the same request can be sent again. For a short while afterwards, further Authority Changes in that Tenant are refused at once, so repeated attempts cannot keep the Tenant's new work waiting.
_Avoid_: lock timeout, transaction pending

**Tenant Administrator**:
An External Identity mapped to a subject that its Tenant's policy permits to decide Registration Requests addressed to that Tenant, issue its Invitations, create user subjects for approved requests, place user and agent subjects in Assignable Groups, disable that Tenant's Mappings, and read and replace that Tenant's policy. It needs no Tenant Binding, and it remains an ordinary user of the Tenant through the same Mapping. Aidash refuses any change by a Tenant's own members that would leave it without a Tenant Administrator.
_Avoid_: tenant admin, tenant operator, owner, scoped Deployment Administrator

**Initial Policy**:
The policy Aidash gives a new Tenant. It includes the Assignable Groups `administrators` and `members` and the policies that grant them access. A whole-policy replacement can remove these entries. The Tenant's current policy determines who can administer it.
_Avoid_: standard groups, default policy, built-in groups

**Assignable Group**:
A group that a Tenant's policy marks as one Tenant Administrators may add user and agent subjects to or remove them from without replacing the policy. It is the only authority a Tenant Administrator can confer without permission to replace the policy.
_Avoid_: admin group, delegable role

**Identity Disablement**:
Marking an External Identity unusable: its sessions are revoked, its work pauses, and only a Deployment Administrator restore permits a fresh sign-in.
_Avoid_: ban, lockout

**Session Revocation**:
Ending browser or desktop sessions without affecting work already admitted on the External Identity's behalf. Unrelated to the Revocation of a Provider Credential.
_Avoid_: logout (when issued by the issuer rather than the user)

**Credential Broker**:
The service that, on Cloud and Dedicated, alone reads the Secret Store and attaches what it reads on Aidash's behalf: Key Material to provider calls, and Tenant Secrets to Tenant tool calls and to Egress gateway requests for External services. It holds the two under separate identities, so that reaching one never reaches the other. It sends a value only to the destination its Capability Token names, and never takes a value, destination or Tenant from the request. Each Dedicated deployment has its own Store and Credential Broker; Self-hosted nodes have neither.
_Avoid_: Proxy, gateway, key service

**Capability Token**:
A short-lived, signed grant that lets its holder have the Credential Broker use one stored value until it expires, without ever holding the value. A provider Capability Token is issued for one provider call and names one Provider Credential; a Tenant Secret Capability Token names one Tenant Secret at one version, the destination it may go to and the methods allowed there. Neither kind is ever accepted as the other.
_Avoid_: Broker token, access token, Subject Credential

**Token Subject**:
What a Capability Token is issued for: either one provider call a Run makes (an inference call, or a Decision Attempt), or a Tenant-scoped maintenance purpose such as memory indexing.
_Avoid_: Caller, principal

### Billing

**Billing Account**:
Who pays: an account owned by one External Identity, possibly acting for an organization, which can pay for several Tenants and buys Marketplace Agent Plugins for them. A Tenant is attached to or moved between Billing Accounts only with the consent of both a Tenant Administrator of that Tenant and the receiving account's owner.
_Avoid_: customer, payer, wallet

**Billing Contact**:
The email address the payment processor collects when a Billing Account subscribes, to which the processor sends receipts and payment notices; Aidash itself sends it nothing. It is kept for billing only, apart from Display Attributes, and it never identifies anyone or grants authority.
_Avoid_: verified email, Display Attributes, account email

**Subscription**:
A Billing Account's contract for one Tier, with its renewal and metered overage. Tenants are covered by a Subscription.
_Avoid_: plan (collides with Plan Connection), license

**Usage Credit**:
Prepaid usage, such as Execution Pod time and Egress gateway traffic, that a Billing Account buys in advance and that is drawn down as Tenants use it. When it runs out, new Runs and Sandboxed tools stop; reading and export continue.
_Avoid_: points, tokens (collides with model tokens), balance

**Tier**:
A named set of limits a Subscription grants, such as Tenants, Nodes, included Execution Pod time and storage. The stricter of the Tier and the Tenancy Rules applies. On Cloud, only a Personal Tenant whose sole member is its Tenant Creator needs no Subscription; it gets the Free Tier.
_Avoid_: plan, edition, level

### Deployment and execution

**Task**:
One piece of requested work in a Workspace, such as "total last month's sales sheet". A Task may have a parent and depend on other Tasks; it is completed, failed or abandoned as a whole.
_Avoid_: job, ticket, request (unqualified)

**Task Dependency** (ADRs 0177 and 0213):
A prerequisite that names a result one Task needs from another and who confirms it, such as an editor approving a particular draft for publication. A confirmed version retains its original source even after the producing Task leaves the active plan.

**Task Plan** (ADR 0177):
The committed Tasks, Topologies and Task Dependencies through which a Root Task pursues its Goal.

**Task Plan read** (ADR 0116):
One view of a Root Task's plan and progress under the reader's authority. A person can see a partial view while a dependency remains unconfirmed, but the Conductor needs a complete view of the information it may read.

**Unassigned Task**:
An open Task that nobody is working on or can start: none of its Runs is under way, no other Node has taken it and no generated specialist awaits approval for it, or it has been handed over but waits on another Unassigned Task. When only Unassigned Tasks are left under a Run's Task, the Run tells its model about each one once. If the model gives a final answer again, those created by Runs of that Task are abandoned as it completes, and a person is asked about any others.
_Avoid_: orphan Task, unstarted child, undelegated Task

**Run**:
One execution life of one agent version at one Task. Authority, budgets, cancellation and recovery all apply per Run, and a Run that is retried after an eligible failure or a rewritten Goal keeps its history and records a separate Task Settlement for each terminal attempt. A Task can have several Runs, such as a follow-up after new input or a delegated attempt elsewhere. A Run is not tied to any container: the place its commands execute outlives it.
_Avoid_: session, job, execution (unqualified), container, Sprint (considered and rejected in #1271)

**Current Wait** (#1848):
What a Run is waiting for right now, such as a busy record, a reply or its Settle. It is shown while the Run waits and cleared when the Run moves on.
_Avoid_: error, status (unqualified)

**Intervention** (#1934):
Work that cannot continue until someone acts. Aidash shows what is preventing progress, who can act and what they can do. An Intervention stays open until the problem is resolved or another decision replaces it.
_Avoid_: blocker (unqualified), attention, stall, silent pause

**Last Transient Error** (#1848):
The most recent failure that Aidash retries on its own, such as a busy database record, shown as a fixed code. It never explains why a Run ended.
_Avoid_: error (unqualified), failure reason

**Terminal Cause** (#1848):
Why a Run ended: the Agent's declared outcome (`could_not` or an impossible Goal), a harness failure, a budget stop, a cancellation, Orphaned Work, a failed Settle, or a database failure that retrying cannot fix. A declaration the Agent made before a later cancellation stays the cause. A failure no Completion Message describes keeps its own words in the Run's details; lists and other Nodes show only which cause it was.
_Avoid_: error, last error, failure reason

**Sandboxed**:
The tier of tools that act outside Aidash (shell, code, package installs, outbound requests, patches, file sharing). They are built-in definitions, yet each needs a Catalog Approval before a Tenant uses it, through which the Tenant decides where they may be used. The stdio MCP servers of Agent Plugins are Sandboxed too, enabled by approving one built-in group rather than as definitions of their own. They run in an Execution Pod from the Deployment's Runner; the Deployment sets the limits, and a Deployment without a Runner offers none.
_Avoid_: Host tier (its former name), host tools

**Test Limits**:
The bounds on a Tenant's Workbench tests, such as how many run at once and how many tokens, steps and seconds each may use. A Tenant sets its own within the ceilings the Deployment sets, and a lowered ceiling applies to values already set.
_Avoid_: test budget, test quota, Tenancy Rules

**Offering**:
How Aidash is provided: Self-hosted, Cloud or Dedicated. One deployment runs exactly one Offering, which fixes who operates it and the defaults of its tenancy rules.
_Avoid_: edition, tier, plan, distribution

**Community**:
The Apache-2.0 licensed part of Aidash, complete enough to run a Self-hosted Deployment on its own.
_Avoid_: open-source edition, free tier

**Enterprise**:
The BUSL-1.1 licensed part of Aidash that exists only to run the Offerings Aidash operates, Cloud and Dedicated: their cloud adapters, the Credential Broker, billing and operations tooling. Its source is public so that anyone can read it and report bugs; Self-hosted Deployments do not use it, and only Aidash runs it in production.
_Avoid_: Dedicated (the Offering), premium, pro

**Community build**:
An artifact made from Community alone, such as a binary, container image, UI bundle or source export. Self-hosted Deployments run it.
_Avoid_: community edition, open-source build, edition

**Enterprise build**:
An artifact that also contains Enterprise. Cloud and Dedicated Deployments run it.
_Avoid_: enterprise edition, cloud build, edition

**Change Date**:
The date on which one Enterprise version, meaning every snapshot and release of one `x.y.z`, becomes available under Apache-2.0. It is fixed four years after that version first carries Enterprise code publicly and never moves later.
_Avoid_: expiry, conversion date

**Self-hosted**:
The Offering whose Deployment the user runs themselves, under the Community license. Its Deployment Administrators are whoever runs it.
_Avoid_: on-prem, community edition

**Cloud**:
The Offering in which Aidash runs one shared, multi-Tenant Deployment. Only Aidash staff are its Deployment Administrators.
_Avoid_: SaaS (unqualified), hosted

**Dedicated**:
The Offering in which Aidash runs a separate deployment for one customer on infrastructure Aidash controls. The customer's administrators are its Deployment Administrators; Aidash staff keep the infrastructure and only break-glass recovery.
_Avoid_: Enterprise (the license, not the Offering), single-tenant, private cloud

**Deployment**:
One running Aidash installation with its own identity, Deployment Key and database. It holds many Tenants and runs exactly one Offering.
_Avoid_: node (now a Tenant's agent hub), instance, server, cluster

**Cell**:
A PostgreSQL group together with NATS and the workers that serve the Nodes placed there. Each Node lives in one Cell. Each Tenant has a home Cell for its shared data.

**Cell Directory**:
The Deployment-wide record of the home Cell of each Tenant and the Cell of each Node.

**Node**:
An agent hub inside one Tenant, with its own identity. Its agent and service subjects, Workspaces and Runs live in it, and all execution happens inside a Node. People are not owned by a Node: a user subject belongs to the Tenant and may work in any of its Nodes. A Node talks to any other Node, in the same Tenant, another Tenant or another Deployment, the same way: the receiver's authority decides. Across Tenants the receiving Node accepts only Nodes its Tenant Administrators registered; within one Tenant the Tenant's policy decides without registration. Every Tenant gets a default Node when it is created, and its Tenant Administrators may add more. An agent cannot create Nodes; a Subnode it creates is not a Node.
_Avoid_: cluster node (a machine), Deployment, server, instance

**Node name**:
The identifier of a Node, assigned by Aidash in the same form as a Tenant name, unique within its Deployment, never changed and never reused. It is enough to name a Node wherever the thing named stays inside one Deployment, such as a Drive.
_Avoid_: node ID, Node label

**Node address**:
The name of a Node that any Deployment can use: its Deployment's identity combined with its Node name. It never reveals the Node's Tenant. Where only a Node of the same Deployment can be meant, an Agent may give either form and means the same Node; an address of another Deployment never names a Node there.
_Avoid_: node ID, Node URL

**Node label**:
The human-readable name of a Node, chosen and changed freely by its Tenant Administrators. It never identifies or routes to a Node.
_Avoid_: Node name, display name

**Node Deletion**:
A recorded decision to delete a Node. From that moment nobody can use the Node, and its running and queued work is cancelled rather than paused; it stops counting toward the Tenant's Node limit at once. Until its grace period ends, fixed when the deletion is recorded, its Tenant Administrators can restore it if the Tenant has room for it, which brings back its data and configuration under the Tenant's current policy but not cancelled work. Afterwards, or earlier when a Deployment Administrator purges it, its data is purged while its Node name stays retired. A Tenant's default Node and its last Node cannot be deleted.
_Avoid_: Node removal, decommission, soft delete

**Workload**:
A running part of a Deployment with its own service identity. A Registry Component describes a capability. GCP Workload Identity grants access to Google Cloud resources.

**Workload Certificate**:
The short-lived certificate a Deployment issues to a Workload to authenticate its connections. For a Cell-bound Workload it identifies the Cell as well.

**Deployment Key**:
The signing key with which a Deployment vouches for its own Nodes in Federation. Its public part belongs to the Deployment's published identity. A Node Registration trusts the key it was registered with and follows each Key Rollover that key signs.
_Avoid_: Peer Credential (removed), node key, federation secret

**Key Rollover**:
A planned change of a Deployment's Deployment Key, announced by a transition the current key signs. Receivers that trust the current key accept the successor without action; the Deployment signs with the successor after a day, and the old key stops being accepted a week later. A receiver that missed that week must confirm the successor by hand. Only one Key Rollover runs at a time.
_Avoid_: key rotation, Key Replacement

**Key Replacement**:
A change of Deployment Key after the old key is lost or suspected compromised. The old key cannot vouch for its successor, so each receiving Node's administrators must confirm the new key themselves; until they do, that receiver does not trust it.
_Avoid_: Key Rollover, key rotation, revocation (unqualified)

**Federation**:
Communication between Nodes. It does not matter whether the two Nodes share a Tenant or a Deployment.
_Avoid_: peering (unqualified), cross-tenant sharing

**Remote Grant**:
A permission for one agent version on another Node to run one Task, carrying the Home's Federation Tool Request. The asking Node creates it from the Run's delegation chain and its Tenant's policy, whether a person or an Agent asks, and the receiving Node decides by its own Catalog Approval and authority whether to take it. It lasts one hour; once its own Run has started (its activation is recorded), it stays live past that hour while its Task is open and the receiver's agent still owns it, however long that Run's Stints sleep, and it ends with the Task or when the delegation chain breaks; the receiving Node may revoke it at any time (#1013). A Run that a Remote Grant started may hand work on to a further Node: every hop is a Remote Grant from the Task's Home Node, judged by the Home's policy over the whole chain (#654).
_Avoid_: remote delegation (unqualified), peer grant, federation grant

**Tool Reach**:
What a tool touches, which decides whether and where a Run started by a Remote Grant could use it: the Run itself (always usable), the Home's Workspace, the receiving Agent version's own material, the receiving Node's Agents, people, external services, an execution environment, or never. Only the kinds between the first and the last can be listed in a Federation Tool Request or Federation Tool Allowance.
_Avoid_: remote exposure (former boolean), tool class

**Federation Tool Request**:
The tools, by name or pattern, and the hosts that one Node asks another Node to let the Runs it starts there use. Its people with the right permission keep it per registered Node of another Tenant they send work to, and each Remote Grant carries it. Between Nodes of one Tenant there is none: the Tenant's policy decides.
_Avoid_: tool allowlist, requested scopes

**Federation Tool Allowance**:
The tools, by name or pattern, that a receiving Node lets Runs started by one registered Node of another Tenant use. Such a Run may use a tool only when both this and the Home's Federation Tool Request name it; a call that lacks either stops the Run, without a time limit, and asks the side that lacks it, whose people may allow it for that Run, add it, decline the call or block it. Only that other Node can look it up, after authenticating.
_Avoid_: tool allowlist, Federation Tool Approval, permitted tools

**Federation Tool Block**:
The tools, by name or pattern, that a receiving Node never lets Runs started by one other Node's Remote Grants use and never asks its people about. It wins over the Federation Tool Allowance and is never shown to the other Node.
_Avoid_: blacklist, deny list

**Home**:
The Node that created a Remote Grant. Its people follow and control the Run the grant started on the other Node; the other Node's people only pause and cancel it, and answer the asks about that Node's Federation Tool Allowance.
_Avoid_: source node, asking node

**Requester**:
The person a Remote Grant acts for, whether they asked themselves or their Agent asked. It is the same person the started Run acts for. Others on the Home may hold authority over that Run without being its Requester.
_Avoid_: owner, delegator

**Registry**:
The definitions of agents, models, tools, skills and other components that belong to one Tenant. There is no Registry shared between Tenants: a Tenant installs what it takes from the Marketplace or from a file as its own copy, and only built-in definitions are common to a Deployment.
_Avoid_: shared registry, global registry, catalog

**Built-in definition**:
A definition the Deployment provides to every Tenant that Aidash itself defines and that works inside Aidash or inside an Execution Pod. No Tenant can change it, no Tenant definition can take its identifier, and it may be used without a Catalog Approval unless it is Sandboxed. A tool seeded into every Tenant's Registry so a Tenant Administrator can switch it on or off is a Preinstalled tool.
_Avoid_: system entry, core definition, host package

**Preinstalled tool**:
A tool Aidash seeds into every Tenant's Registry, whether internal to Aidash (such as Built-in Memory tools) or reaching outside the Deployment (such as Web request, Page reading, a model provider's tool or a connector like GitHub). A Tenant Administrator can switch it off and back on without Deployment re-seeding overriding that choice, and no Tenant can delete it. When a Preinstalled tool reaches an external service, read-only operations need no approval, operations with effects need a Catalog Approval and a Tool call approval, and sign-in is asked only when the service refuses.
_Avoid_: default tool (bound implicitly), bundled tool, stock tool, Marketplace Listing

**Tenant Configurator**:
The Built-in agent that changes a Tenant's settings to fit what a Tenant Administrator says they want. Only a Tenant Administrator starts it, and it acts as that person: it may do whatever they may, including approvals and policy changes no other Agent makes, except purging a Tenant or a Node.
_Avoid_: setup wizard, admin agent, configuration bot

**Subnode**:
A group of agents that an agent creates inside its own Node to carry out one part of a larger Task, lasting until its creator dissolves it or the creating Run ends. It is not a Node: it has no identity or address of its own. Its members are agent versions approved on that Node, the creator's own agent among them if it chooses, and one of them, its leader, runs every Task given to the Subnode. Its members may use only what the creating Run, the Subnode's allowance and their own definitions all permit, and hand work only to each other, though they may write to the agent that created it. The creator and the members alike may add approved agents to it or remove idle ones. It has its own Workspace, which the creating Run may read and which stays readable with the creating Run's records once the Subnode ends. Once it ends, nothing new can be written to that Workspace, and no Agent can write to its Memory or ask a person anything from it. A Run that was working there can still end, and a person can still correct or delete that Memory. A Read Recheck of the creating Run crosses into that Workspace, though only the creating Run reads it directly. A Task the creating Run gives the Subnode reaches its members without a Read Recheck of what that Run had read, so withdrawing what that Run read does not stop them; anyone else who opens it is still checked. The other way does not hold: what a member writes to the creating Run stays bound to what that member read, so withdrawing it hides the message from everyone and stops the creating Run that received it. A Subnode never creates another Subnode. A Subnode Task may carry a range of the creating Run's Context Journal, which counts as that Run's read and which the members read only through Journal Query.
_Avoid_: Crew, team, Node (a Subnode has no identity)

**Agent Plugin**:
A package in the open Agent Plugins format, carrying Skills and MCP servers, that an Agent version holds as a pinned copy, together with the exact packages its stdio MCP servers need, so that only that Agent's Runs can use them. It comes from a GitHub repository or from the Marketplace. It adds no definition of its own to the Tenant's Registry, and a changed copy needs a new Agent version.
_Avoid_: plugin (unqualified)

**Agent Plugin data**:
The files an Agent Plugin's stdio MCP servers keep between Runs, one set per Scratch Space, Agent and Agent Plugin. Everyone allowed to use that Scratch Space shares it, as they share the space's content, and it survives new Agent versions and the space's wipes. It disappears with its Scratch Space or its Agent, and anyone allowed to use the space can clear it for one Agent Plugin.
_Avoid_: plugin state (also used for session memory), plugin data (unqualified)

**Marketplace**:
The one place, operated by Aidash, where Publishers offer Listings that set up or extend a Tenant to every Deployment connected to it. A Self-hosted Deployment is connected only if its Deployment Administrators connect it, and nothing installed from it needs it to keep running. Tenants share definitions with each other only through it or through a file.
_Avoid_: store, app store, plugin registry, Shared Package (removed)

**Listing**:
One thing a Publisher offers on the Marketplace, free or for sale, publicly or only to the Tenants and people it names: a Registry definition, an Agent Plugin, or a Pack. Aidash checks it automatically and does not review it by hand.
_Avoid_: Merchandise, product (Aidash itself), item, offer, Offering

**Pack**:
A Listing that lists other Listings, possibly by other Publishers, that a Tenant installs together. It carries no content of its own, has no price, names no versions and never becomes a Registry definition: each item installs, updates, is approved and is paid for on its own.
_Avoid_: bundle (a Registry definition grouping tools and skills), extension pack, set

**Publisher**:
An account on the Marketplace that offers Listings and receives what they earn. Aidash itself is one. A Publisher is not a Tenant.
_Avoid_: owner Tenant, vendor, developer, seller

**Declared Permissions**:
What one version of a Listing may reach and use: destinations, Tenant Secrets, providers, the packages of its stdio MCP servers, and sampling or elicitation. The Marketplace derives them from a definition; only for an Agent Plugin does its Publisher declare them. Aidash lets that version reach and use nothing else, and what a remote server does with what it receives is only disclosed.
_Avoid_: permissions (unqualified), scopes, manifest permissions

**Entitlement**:
The right of one Tenant or one person to use one Listing, either without end or until a date. A Billing Account pays for it unless the Listing is free.
_Avoid_: license (the software license), purchase, Subscription (a Billing Account's Tier contract)

**Recall**:
Aidash's forced stop of one version of a Listing: no Deployment connected to the Marketplace starts a new Run of an Agent version that carries it or depends on it, directly or through other definitions, and every Tenant that took in that version of a Tenant App has it withdrawn.
_Avoid_: Revocation (of a Provider Credential), takedown, delisting

**Library**:
The Listings that one Tenant or one person holds an Entitlement to. A Tenant Administrator manages a Tenant's Library. Listings from a person's Library may be used in a Tenant other than a Personal Tenant only if the Tenant's policy allows it, which it does not by default.
_Avoid_: purchases, collection, installed plugins, installed Listings

**Marketplace Connection**:
A Deployment's registration with the Marketplace, through which its Tenants browse it, obtain Listings, publish Listings and receive Recalls. A Cloud Deployment always has one; on Dedicated and Self-hosted only the Deployment Administrators create it.
_Avoid_: marketplace sync, Plan Connection

**Marketplace Account Link**:
A Tenant's or a person's authorized link, through a Marketplace Connection, to an account on Aidash Cloud, so that a Tenant can be attached to a Billing Account there and a person can use their own Library. Signing in to the Deployment itself never goes through it.
_Avoid_: account linking (unqualified), Sign in with Aidash

**Deployment-hosted model**:
A Built-in definition of a model or embedding model, whose model and version (and, for an embedding model, dimensions) Aidash fixes, that the Deployment Administrators run inside their Deployment. It is called as a Keyless endpoint, nothing sent to it leaves the Deployment, and a Deployment that does not run it offers none. It is never a failover target for another model.
_Avoid_: self-hosted model, self-hosted embeddings, local model, in-deployment model, built-in model

**Reference Document**:
A text or an image registered together with one agent version as that agent's private knowledge. The agent's definition carries only its digest, so discovering or reading the agent never reveals its content. While the version's Reference Documents are small they are sent with every request; above that threshold each request carries only their table of contents, and the agent opens a document when it needs it, in Runs of that version only.
_Avoid_: personal agent (for an agent registered with them; collides with Personal Tenant), knowledge file, attachment

**Cluster Node**:
One machine in a Kubernetes cluster that hosts Pods. It carries no Aidash identity and may be replaced at any time.
_Avoid_: node (unqualified), worker node, VM, host

**Environment**:
One nonproduction Deployment, such as develop, pr-N or test, with its own public origin and retained data.
_Avoid_: stage, cluster

**Demo data**:
A set of Tenants, subjects, Registry contents and Catalog Approvals loaded once into an Environment or a local development Deployment so that people can try Aidash. It is never loaded into a production Deployment. It holds no Provider Credentials: a person connects one through Provider Authorization as usual. An Environment built from a fork never receives the real people Demo data names.
_Avoid_: seed or seed data (writing Built-in definitions into every Registry), fixture (test data), sample data, preview environment

**Runner**:
The Deployment service that provisions, fences, observes and supervises Execution Pods, their Task Layers and External Agent jobs for the server. The server decides how their state changes. A Deployment without a Runner offers no Sandboxed tools.
_Avoid_: worker, Execution Pod, Agent

**Node Guard**:
The privileged per-release watchdog on a Cluster Node that verifies Execution Pod isolation boundaries, enforces resource and process limits, records termination proof, and cleans up stopped sandbox runtimes within its own sandbox namespace.
_Avoid_: guard daemon, node watcher, host guard

**Execution Pod**:
The gVisor-isolated Pod in which one running Task's commands, interpreter sessions, stdio MCP servers and Live previews run, for the Scratch Space that Task works in. A Scratch Space has as many as it has running Tasks, within its capacity, and none while nothing runs. A Pod starts when its Task needs one and stops when the Task waits or ends, unless a Background process started with a time limit or a Live preview is still within its limit. Its processes may outlive the Run that started them. It sees the Space Base read-only and writes only to its Task Layer. It can reach nothing but the Egress gateway, nothing but the Preview gateway reaches it, and no Tenant Secret ever enters it. Where the Deployment allows it, a Scratch Space may instead let several of its Tasks share one Pod, each still writing only to its own Task Layer.
_Avoid_: the Scratch Space's Pod (a Space has many), sandbox (unqualified), runner pod, container, workstation

**Execution Pod base**:
The digest-pinned image that supplies an Execution Pod's immutable bootstrap, guest-root entry and operation helpers. It mounts the Scratch Space at `/work` and advertises its protocol capabilities to the Runner. A base update may wait for time-limited Background processes until a deadline the server tracks, at most 24 hours, unless a Deployment Administrator applies it immediately.
_Avoid_: helper image, Scratch Space execution image (supplies the guest root)

**Background process**:
A process that an Agent's command leaves running in the Execution Pod after the command returns, whether started on purpose or left behind by a command that finished. One started on purpose has a time limit and keeps its Execution Pod running until it ends or the limit passes; one left behind has no limit and keeps nothing running. It belongs to the Run that started it, is listed with that Run, and its output can be read later. A person or an Agent can stop it, and it stops when that Run is cancelled or its authority to read what it read is revoked, but not when the Run completes.
_Avoid_: daemon, detached job, orphan process

**External service**:
A definition of one secure Web address that Sandboxed code may reach through the Egress gateway using the methods it allows. The gateway can attach a Tenant Secret or the Run owner's OAuth access token. A Tenant defines its own and makes it available to a Scratch Space, whose users' Agents may then all use it; no Agent definition names one, and only code in an Execution Pod can reach one. It is usable there only through a Catalog Approval that covers the Scratch Space's Node and is not limited to certain users or Agents, and always in the newest version so approved. Withdrawing that approval, or taking the service off the Scratch Space, also stops requests already under way. Approving one admits anything the code sends to it.
_Avoid_: egress allowlist, allowed domain, proxy target, Agent's External service binding

**Egress gateway**:
The only destination an Execution Pod can reach. It lets code reach the hosts its Scratch Space allows, recording the host and the bytes, and forwards requests to the External services available to that Scratch Space, attaching their configured credentials and recording each request.
_Avoid_: proxy (unqualified), NAT, sandbox network

**Host connection**:
One connection that Sandboxed code makes through the Egress gateway to a host its Scratch Space allows. Aidash records its host, its bytes and the Run whose code made it, not its contents, and attaches no Tenant Secret, unlike a request to an External service. The Run is what the code says it is: code in a shared Execution Pod can claim another Run, so the record is not a security boundary.
_Avoid_: proxy connection, tunnel, HTTPS proxy

**Run Credential**:
The secret that processes a Run starts in an Execution Pod present to the Egress gateway, so the gateway can name the Run and refuse it once the Run is stopped or refused. It authorizes traffic; it does not identify a command, so a resent command may carry a different one. A Run may hold more than one at a time.
_Avoid_: proxy credential, egress token, Run token

**Egress fair share**:
The share of Host connections and External service requests that each Tenant with open connections gets while an Egress gateway runs short of open files or memory: an equal part of what is open. Otherwise nothing caps them. A new connection over its Tenant's share waits until a shortage of open files ends, and its wait is recorded; during a shortage of memory it is refused instead, because a waiting connection holds memory itself.
_Avoid_: connection limit, tunnel limit, connection quota, rate limit

**Database fair share**:
The share of a server process's database connections for Tenant work that each Tenant holding some gets while most of them are in use: an equal part of them, and never less than one. Otherwise nothing caps a Tenant. Work over its Tenant's share waits its turn behind the other Tenants, so many Tenants are served in rotation, and after a short wait it is refused with a reason naming the share. Connections for state changes and for maintenance are not shared out by Tenant.
_Avoid_: connection limit, DB quota, connection quota

**Scratch Space egress allowance**:
An optional cap, set in a Scratch Space's settings and absent by default, on the bytes its code may send, and on those it may receive, through the Egress gateway in one day, counted apart. It covers both its Host connections and its requests to External services; an External service may have a smaller share of its own. A slow store does not count as running out of it.
_Avoid_: budget (an Operation's budget is another thing), quota

**Egress IP group**:
The Tenants whose traffic leaves the Egress gateway from the same public addresses. Whoever runs the Deployment assigns Tenants to groups; a Tenant not assigned shares the default group.
_Avoid_: NAT pool, egress pool

**Egress request record**:
The record of one request that Sandboxed code makes through the Egress gateway to an External service. Its status is the one the client received, not the one the upstream answered. Like a Host connection's, the Run it names is the one the code says it is.
_Avoid_: egress log, audit entry

**Database fair share**:
The share of a server process's database connections for Tenant work that each Tenant holding some gets while most of them are in use: an equal part of them, and never less than one. Otherwise nothing caps a Tenant. Work over its Tenant's share waits its turn behind the other Tenants, so many Tenants are served in rotation, and after a short wait it is refused with a reason naming the share. Connections for state changes and for maintenance are not shared out by Tenant.
_Avoid_: connection limit, DB quota, connection quota

**Retention Rules**:
The rules for how long Aidash keeps content it holds only for a while. The deployment-wide periods are the same in every Offering unless whoever runs the deployment sets other finite periods, and they are also the longest any Tenant may keep. A Tenant may keep its own shorter periods. A change applies to everything already kept, not only to what is kept afterwards.
_Avoid_: retention policy (collides with a memory policy's retention), TTL

**Lease Recovery**:
Another worker taking over a Run because its previous lease expired without being released, whether the process running it died, stalled, was stopped mid-step or was cut off from the database. A worker that gets its own expired lease back before anyone else takes the Run, such as after a database outage, has not had its Run recovered. Consecutive Lease Recoveries are counted until one of the Run's steps is saved.
_Avoid_: retry (a step that returned an error), restart, reclaim

**Isolated Step**:
The step after a Lease Recovery, run with nothing else in flight in its process, so that a process death during it can be attributed to that Run alone.
_Avoid_: quarantine, exclusive run

**Step Admission** (#1166, ADR 0153):
A worker waiting, before it claims a Run, until the database can give that step every connection it may hold at once. A step that cannot be admitted waits; it never starts and then fails for lack of a connection.
_Avoid_: worker slots, throttling, concurrency limit

**Crash Loop Failure**:
The terminal failure of a Run whose step never got saved across a bounded number of consecutive Lease Recoveries. The Run is not handed out again, and its failure says the worker kept stopping on that step.
_Avoid_: crash (unqualified), poison Run, retries exhausted

**Step Admission** (#1166, ADR 0153):
A worker waiting, before it claims a Run, until the database can give that step every connection it may hold at once. A step that cannot be admitted waits; it never starts and then fails for lack of a connection.
_Avoid_: worker slots, throttling, concurrency limit

### Preview

**File preview**:
The dashboard's display of a Drive File at one exact Drive Version as a document rather than as bytes.
_Avoid_: preview (unqualified), artifact preview, rendered file

**Agent Browser**:
A real browser an Agent drives inside its Scratch Space's Execution Pod, to work on Web pages for which no API exists. It reaches any public host, ends with its Run, and is not a boundary: other code in the same Execution Pod can use it.
_Avoid_: browser session (a person's sign-in to Aidash), headless browser, Live preview (a person's view of a Web server)

**Browser Handover**:
A Run's wait while one person operates its Agent Browser on their own screen, typically to sign in, pass a second factor or solve a CAPTCHA. Only the person asked may see or operate it, and the Agent does not touch the browser until they finish or the wait ends.
_Avoid_: takeover (a Duty's change of owner), remote desktop, Live preview

**Saved Site Sign-in**:
What a person's sign-in to one site leaves in the Agent Browser, kept per person and Tenant so that later Runs acting for that person, including Duties, stay signed in for as long as the site allows. It is never used for another person's Run or a Run delegated through Federation.
_Avoid_: browser sign-in (signing in to Aidash), session cookie, Tenant Secret

**Live preview**:
A person's view, in their own browser, of a Web server that Sandboxed code runs in an Execution Pod. It belongs to the Run that started it and outlives that Run's completion only within its limits.
_Avoid_: preview (unqualified), preview environment (an Environment), port forward, tunnel

**Preview gateway**:
The only way into an Execution Pod or an App Pod. It admits a person allowed to view a Live preview or a Tenant App, forwards their browser's requests to that preview's Web server or App Server (with `Partitioned` cookies, `Sec-Fetch-Site: same-origin` write guards, HTMX/`Last-Event-ID` forwarding and Pod-less `static/` serving for apps), and serves `/_aidash/events` pointer-only SSE streams directly.
_Avoid_: ingress, reverse proxy (unqualified), tunnel

**Tenant App** (#1658; ADR 0250):
A versioned web application definition in a Tenant's Registry, built in by Aidash, installed from the Marketplace as a Listing, or written or customized by the Tenant Configurator. Each version packages an App Server, HTMX pages, pre-built CSS, `static/` assets, a settings JSON Schema, unified Declared Effects and optional bundled Python or TypeScript (Deno) Script tools (`<app>.<tool>`) and Duty templates. Built-in apps need no Catalog Approval; every other app is approved per version.
_Avoid_: custom app, plugin (an Agent Plugin), Dashboard widget

**App Placement** (#1658; ADR 0250):
One Tenant App placed inside one Node or across the Tenant, with a name, settings validated against the package's JSON Schema, and its own stable origin (`core_previews.kind = 'app'`). One app can have many Placements. Settings and viewer narrowing never widen what the app version declared or what its approval allows.
_Avoid_: App Instance, app install, app deployment

**App Server** (#1658; ADR 0250):
The single TypeScript module in a Tenant App package, run by Deno, whose default export provides a web-standard `fetch(request)` handler receiving every HTTP method and returning HTML for HTMX. It calls the App API using a Viewer Token and reads live settings from `placementSettings`.
_Avoid_: app backend, app service, shared rendering server

**App Pod** (#1658; ADR 0250):
The gVisor-isolated Pod, with a read-only root filesystem, Deno and Python, in which one Tenant's App Server and its bundled Script tools run for one app version. It can reach only the App API through the Egress gateway, never External services. It is shared across viewers of that Tenant and version (never across Tenants), reserves resources by use (ADR 0206), has no fixed count limit or idle clock, and stops by LRU eviction when cluster room runs short (with `always_on` apps evicted last).
_Avoid_: Execution Pod (for Tasks), app container, worker pod

**Viewer Token** (#1658; ADR 0250):
A 60-second token minted per request by the Preview gateway for one viewer, one Tenant App version and one App Placement. The App Server forwards it to the App API, which acts as the viewer within the Placement's scope. For `GET` and `HEAD` requests it is read-only. It never reaches the browser and is never a Run credential (ADR 0151).
_Avoid_: Subject Credential, Child Credential, session cookie, Run credential

**Serving Version** (#1658; ADR 0250):
The approved version of a Tenant App that its App Placements currently serve, chosen separately from Catalog Approval by someone authorized to approve (never by a Configurator tool). Built-in apps follow the Deployment release. Switching starts the new App Pod first and drains the old one for at most 60 seconds; withdrawing approval stops the Pod within 60 seconds with no automatic fallback and leaves stored data intact.
_Avoid_: active version, latest approved version, default version

**App Trial** (#1658; ADR 0250):
A read-only opening of a Tenant App version that is not in service, by a person who may approve it, on real data. It can change nothing, notify nobody and start no Agent, model call or event.
_Avoid_: App Preview, Live preview (a Run's Web server), draft

### Model-facing context

**Projection Version**:
The immutable rule for rendering a Context Projection into the bytes of a model request. An Agent definition selects Native, the only active family, explicitly or by omission. The Binding snapshot retains that choice. Admission fixes its numbered revision for the lifetime of the Run. Existing Runs with no revision keep Native 3. Historical definitions keep their Legacy or Ordered pins, and admission and dispatch refuse those pins with `projection_retired`. It is separate from the State Version, which versions persisted state.
_Avoid_: prompt version, layout version, protocol version

**Harness Contract**:
The versioned text Aidash itself gives every Agent's model about how Aidash works: which content instructs and which is data, what completes a task, and where tool aliases are defined. An Agent definition names it, it is copied into the Run's Binding snapshot, and Native renders the active Structured contracts. Admission and dispatch refuse a retired pin. Agent definition instructions and Skill bodies are not part of it.
_Avoid_: system prompt, boilerplate, prompt version, base prompt

**Instruction precedence**:
The order in which a Run's model resolves conflicting directions: the Harness Contract, then human answers, then the Agent definition's instructions and Skills, then the task and run messages, then Repository rules, then data. It shapes only how work is done; runtime authorization alone decides what may execute.
_Avoid_: priority, override order, trust order

**Model Turn**:
One Accepted Response together with every tool call it made and the result of each call. A Model Turn is summarized and rendered as a unit, never partially; only its results may be offloaded one by one. Every Run records its Model Turns in the Context Journal.
_Avoid_: round trip, step (a step can contain no Model Turn)

**Prompt Cache Hit Rate**:
The share of all input tokens that the provider reports reading from its prompt cache. Each input token counts once, including tokens in the first request of a Run.
_Avoid_: share of requests with a hit

**Prefix Reuse Rate**:
The share of eligible prior tokens the provider reads from cache, including any prior output demonstrably reusable as input. An unintended rewrite leaves the lost tokens in the denominator.
_Avoid_: Prompt Cache Hit Rate

**Prefix Preservation Rate**:
The share of the required prefix that remains identical in model-visible input across requests. A provider can miss even when the Harness preserves the entire required prefix.
_Avoid_: Prefix Reuse Rate

**Cache Diagnostic**:
The evidence for one Inference Attempt about which prior input remained stable, which parts changed and what the provider reported reusing. Its absence leaves the cause of a miss unknown.
_Avoid_: Usage Record, prompt transcript

**Stable Prefix**:
The leading bytes of a model request that stay identical across the steps of one Run, up to the first change in the Request Head or in earlier history. They start with the Tenant Cache Salt and include the instructions, the tool definitions of the Request Head, Run-stable context and all earlier history. On a route that rebuilds its head, a Load or a resident Skill body change ends it; on a route that appends Exposure Entries, ordinary Loads preserve it until a rewrite such as a Head Rebase, compaction, redaction, lost source access, rendition change or replacing earlier media with Media Omission.
_Avoid_: system prompt (it is only part of the Stable Prefix), cached prompt

**Request Head**:
Everything a model request carries before its first conversation item: the Tenant Cache Salt, the instructions with the capability index, and the tool definitions. A Run that appends Exposure Entries keeps its Request Head fixed between Head Rebases and compactions.
_Avoid_: system prompt, preamble

**Exposure Entry**:
An item appended to a Run's history where a Load takes effect, right after the tool outputs of the step that made it. It carries the definitions of newly loaded tools and newly loaded Skill bodies. It stays in the Context Journal; a Head Rebase or compaction drops it from the Context Projection.
_Avoid_: tool update message, exposure event

**Head Rebase**:
Rewriting a Run's Request Head from its current Exposure set, without summarizing, when a provider-owned tool is loaded, when Mandatory exposure changes across a Topology Migration, or when overflow recovery evicts dynamically loaded capabilities. Earlier Exposure Entries leave the Context Projection, at the cost of one cache miss.
_Avoid_: re-prime, cache reset

**Cache Scope**:
The set of requests that may share a provider's cached prefix. It is never wider than one Tenant.
_Avoid_: cache key, cache namespace

**Tenant Cache Salt**:
The first line of the leading instruction block in every request of a Run (`system` on Chat routes, or the leading `developer` message on Responses routes): a truncated HMAC of the Tenant ID under a Cache Salt Key, labeled with that key's version. Only the transport adapter computes it; it never appears in request metadata, logs, diagnostics or Usage Records.
_Avoid_: cache key, tenant hash, prompt salt

**Sticky-routing id**:
The opaque `session_id` every step of a Run sends, so OpenRouter keeps the Run on one provider and its prompt cache stays reachable. An HMAC of the Tenant and the Run under a Cache Salt Key, because it reaches OpenRouter's Broadcast destinations.
_Avoid_: session (a Run has no session), Run ID (the raw ID is never sent)

**Cache Salt Key**:
A versioned, node-configured secret from which Tenant Cache Salts are derived. It is not Key Material and never lives in the Secret Store. A node without one cannot create Runs; rotating it only causes cache misses.
_Avoid_: cache key, salt secret, Master Key

**Retrieval Key**:
The inputs that determine one Run's semantic retrieval: query inputs, the Run-fixed retrieval budget, binding digest, authorization scope and the authority and index revisions. While it is unchanged and current authority still permits the result, later steps reuse the same Source observation.
_Avoid_: cache key, retrieval cache key, boundary

**Query Policy**:
The versioned rule that orders authorized accepted inputs and the Task seed into bounded semantic retrieval query text. `accepted-inputs-first@1`, newest input first and the Task seed last, is the only one, and registration writes it into every new declaration. A stored declaration that names `task-inputs@1`, or names none, is refused (ADR 0249).
_Avoid_: retrieval order, search prompt

**Outage**:
A shared dependency failure. The affected Runs elect one representative to retry the dependency and wait for its result.

**Throttle**:
A provider response saying it cannot take the request now: 429, a 503 with Retry-After, or an overloaded response. The Run waits for the time the provider names without spending an attempt; a Work Queue lowers its concurrency.
_Avoid_: rate limit error, outage (that is a Shared Outage)

**Outage Wait**:
A Run waiting without a worker for a dependency to recover. It sleeps until it is its turn: the Outage ends, it becomes the representative, or it gets a place in the group released after recovery. Budget waits and Sleep belong to the individual Run. Attempts during a service outage incur no charge and consume no turn. After 24 hours of outage the Run pauses for a person to resume it. Once #2199 lands, a Runner is waited for only when it gives no answer or is in a condition that ends by itself; for a condition a person must fix, or one Aidash does not know, a person is told after short retries (ADR 0258).

**Placement contention**:
A delay in assigning a Task its Execution Pod because another operation is changing placement in the same Scratch Space. The Pod might fit, and a Work Queue Item that has already started still counts as running.
_Avoid_: Capacity wait, Outage Wait, Policy Busy

**Command Admission**:
The check that an Execution Pod has a foreground command slot, enough free memory and threads, and sufficient storage for the kind of command requested. A Task can still inspect its Layer and free space while new writes are on hold.

**System Change**:
An observed addition, modification or removal in an Execution Pod's writable system files. The record names the active command or lists candidates when commands overlap.

**Repeat Pause**:
A Run pause after three consecutive identical calls return the same Agent-fixable error. The second result warns the Agent; resuming clears the count. Once #2199 lands, only refusals in which nothing ran count, compared by refusal code; failures of outside services and waits do not, and the second refusal states that a third pauses the Run (ADR 0258).

**Input Correction**:
A harmless adjustment the tool makes when the intended input is clear. The tool reports what it changed.

**Degraded context**:
Optional Workspace semantic context that a local Run step went without, wholly or in part, because its retrieval stayed unavailable after the bounded retry or its index was not yet complete, and no source feeding it chose to wait instead; a typed unavailable marker naming the cause stands in for what is missing. A later step never reuses it. Required-Home semantic context never degrades.
_Avoid_: Fallback, skipped context, partial context

**Retry Cycle**:
The span of one semantic operation between authorized manual retries of its Run. Its retry ledger bounds automatic retries only within the current Retry Cycle; memoized results and the operation's durable call budget span every cycle.
_Avoid_: resume count, retry round, cycle (unqualified)

**Cache Mode**:
A model definition's declared prompt-caching behavior: none, automatic or explicit. A Run sends cache breakpoints whenever its effective model declares explicit, unless the Agent definition turns them off (ADR 0115).
_Avoid_: cache profile, caching support

**Cache TTL**:
The idle lifetime of an explicit prompt-cache entry without a hit, either five minutes or one hour. Multi-Stint seats such as a Conductor or a board Participant default to one hour on routes that offer it, while single-Stint work and standalone Model Calls default to five minutes unless the Agent definition overrides the choice.
_Avoid_: cache lifetime, retention window

**Usage Record**:
The append-only record of one Inference Attempt's provider-reported tokens, cache reads and writes, cost and rejection class. Any value the provider did not report is unknown, never zero.
_Avoid_: usage (unqualified), billing record

### Inference

**Inference Attempt**:
One provider call, owned by exactly one Stint (for a step of its Run) or one Model Call. It has a public identifier that is separate from the worker's lease token, has one Usage Record, and is settled at most once. A retry or a re-execution under a new lease is a new Inference Attempt of the same owner.
_Avoid_: attempt (unqualified), request, claim

**Model Call**:
One model request made for a purpose other than a step of a Run: a compaction summary, a Goal judgment, a memory role, a Workbench test or MCP sampling. It is sent in the Native form and is to these purposes what a Stint is to a Run's steps: the owner of their Inference Attempts. One made during a Run belongs to the Stint awake at the time and counts against that Run's Budgets; one made outside a Run belongs to its Tenant and Node. It records its purpose, owner, model version, a digest of what was sent (never the content), its outcome, usage and cost, and when it started and ended. A Compaction Attempt keeps its own record and names the Model Call it used; an Approval Judge request is a Decision Attempt.
_Avoid_: Call (unqualified; a Call is a tool call), auxiliary request, side call, Inference Attempt

**Accepted Response**:
The single complete model response of an Inference Attempt that passed the same validation as a non-streamed response and ended with an accepted finish reason. Output truncation, mid-generation context-window exhaustion, refusals and provider rejections are not Accepted Responses. Only an Accepted Response enters ToolCall state, accepted context or Media Delivery evidence. A final Accepted Response without tool calls can trigger Goal judgment.
_Avoid_: final delta, completed stream

**Inference Progress**:
Bounded, sanitized, tentative display data from one Inference Attempt: text deltas and tool-call identity, name and argument size. It never carries partial tool arguments or provider reasoning, is never executed, never enters context and never becomes a Completion Message.
_Avoid_: partial response, delta journal, streaming output

**Progress Outcome**:
How an Inference Attempt's displayed progress ended: accepted (an Accepted Response replaced it), discarded (new user input superseded it), or interrupted (cancellation, lease loss, revoked authority or a failed stream). Until then it is pending. It is written exactly once and never changes; a later discard of the Accepted Response is a fact about the Run, not about the progress.
_Avoid_: stream status, delta state

### Capability exposure

**Exposure policy**:
The versioned rule, fixed with a Run's Binding snapshot, that decides which bound capabilities and Skill bodies a model request carries. `deferred@1` is the only active policy. The legacy immediate-exposure policy and its Skill readers are retired.
_Avoid_: Tool selection, prompt policy

**Discoverable capability**:
A capability in a Run's Binding snapshot that current authority still permits the Run's model to find and describe. Being discoverable does not place its definition in a model request. A default or Preinstalled capability that a Tenant Administrator disabled or whose prerequisite the Binding snapshot lacks is excluded from the snapshot and is never discoverable, so it can cause neither a call nor an Authority Pause.
_Avoid_: Eligible binding, available tool

**Pinned Skill**:
A Skill copied for one Run when it starts; the Run reads only this copy. The Run's model names it by its Skill ID alone.
_Avoid_: Skill snapshot

**Exposure set**:
The capability definitions and Skill bodies carried by one model request. Only a capability in the Exposure set can be invoked by its Model alias.
_Avoid_: Active tools, visible tools, tool list

**Load**:
A Run's model bringing a Discoverable capability into the Exposure set of its later requests. Loaded capabilities stay in the Exposure set across ordinary compaction and leave only if emergency overflow recovery evicts dynamically loaded entries; loading never installs a package, widens authority, or changes the Binding snapshot.
_Avoid_: Activate, enable, install, unload (retired in ADR 0272)

**Mandatory exposure**:
The capabilities a deferred Exposure policy always carries: the Required Bindings, the means to find, describe and load capabilities, `Memory Lookup` while Built-in Memory L0 is enabled, and any Subnode coordination, Journal Query or delivery tools the host injects for the Run's execution context. An Agent definition whose Mandatory exposure cannot fit its model is rejected rather than run with less.
_Avoid_: Core tools, always-on tools, mandatory envelope

**Eager binding**:
A Binding its Agent definition places in the Exposure set from a Run's first request under a deferred Exposure policy. Eagerness affects only exposure, never authority.
_Avoid_: Pinned tool, preloaded tool

### Context recovery

**Context Journal**:
The append-only, sequence-numbered record of every context event in a Run. Compaction never edits or removes from it; after a Run reaches a terminal state, it follows a five-state lifecycle (`Active`, `Closed`, `Archived`, `Expired`, `Erased`) while preserving finalized execution proofs and its last committed sequence independently (ADR 0243).
_Avoid_: History log, transcript

**Context Projection**:
The view of the Context Journal a Run sends to its model. It can include recent Model Turns, Offloaded Results, an Execution Summary and references to earlier states and evidence, while message coverage, read dependencies and pending execution state remain independent of it.
_Avoid_: Context (unqualified), saved context, prompt history

**Context Policy**:
The versioned rule, fixed with a Run's Binding snapshot, that governs proactive Context Projection reduction and recovery after provider rejections. Proactive reduction uses Offloaded Results and optional Summary Stage without permanently omitting unrejected current-turn Agent media; Context Overflow recovery reduces older history and older media, allowed summaries, and then current-turn Agent media prefixes; payload-size rejection reduces bytes and media without running summaries; human-sent Run Message media keep deferral and delivery guarantees. A Run pauses with `context_unreducible` only when the provider confirms rejection of the minimal mandatory request. No model decides what is kept.
_Avoid_: Compaction settings, compactor config

**Registered Context Window**:
The context window selected for a model version in the Registry, pinned in a Run's Binding snapshot as the planning reference for proactive compaction and fixed read sizes. It never blocks sending a request that the provider accepts.
_Avoid_: Compaction Threshold, provider maximum

**Compaction Threshold**:
The input-token level, anchored on the provider's last reported input tokens plus newly added projection delta, above which a Run proactively reduces its Context Projection for ordinary inference. It never blocks dispatch if no reduction is available.
_Avoid_: Model context window, provider token count

**Summary Stage**:
The pipeline step that folds older Context Journal events into the Execution Summary with the Agent's own model, once Offloaded Results are not enough. Goal, people's words and tool outcomes are copied from the Context Journal rather than written by the model; an item without support is dropped, and an item of the previous summary is never dropped.
_Avoid_: Summarization fallback, auto-summary

**Run Message Summary**:
The cumulative account of the user's goal, constraints, corrections and open requests through a particular Run input sequence. A later correction changes only the affected part of that account, and the account grants no authority or proof of a required read.
_Avoid_: Execution Summary, summary (unqualified)

**Summary Allowance**:
The number of automatic Summary Stage calls available until the Run's next accepted ordinary inference. An explicit allowance covers all Summary Stage attempts over the Run's lifetime.
_Avoid_: Summary Budget, token limit

**Manual Recompaction**:
A person's authorization for one additional Summary Stage dispatch on a specific Run paused after exhausting its default Summary Allowance.
_Avoid_: Resume, allowance reset

**Execution Summary**:
The bounded, structured summary in a Context Projection. It records intent, constraints, decisions, unresolved work and references, the exact journal range it covers and that range's source dependencies.
_Avoid_: Summary (unqualified), run message summary

**Offloaded Result**:
A tool result that the Context Projection shows only as a marker naming its place in the Context Journal, either on arrival because it is too large or later to free room. The original stays in the Context Journal, and the Agent reads it back with Journal Query.
_Avoid_: pruned result, truncated result, elided result, cleared result

**Offload Extraction**:
The background learning pass that runs while a Run is still working. It extracts facts from Context Journal ranges that became Offloaded Results. Closing Extraction is its counterpart after the Run ends.
_Avoid_: offload learning, learn job (unqualified)

**Closing Extraction**:
The Phase 1 Dreaming pass for a completed or failed Run. It extracts a Memory Episode from the Run's eligible Context Journal (reading offloaded ranges in bounded slices when needed) without a separate offload-time extraction pass. When the last accepted provider request is still available and compatible with the authorized route, the pass may replay its prefix as an optimization.

**Built-in Memory**:
The Tenant's collection of versioned Memory Documents maintained by Dreaming and Agent Memory Edits across three Memory Scopes (Personal, Node and Tenant), navigated progressively through Memory Indexes and Memory Lookup. Each document preserves optional category tags (`Fact`, `Preference`, `Procedure`, `Failure`), temporal validity, durable human-confirmed amendments and conflicting evidence, and is immediately revoked and regenerated from surviving Memory Episodes, amendments and current sources when a contributing source is deleted, unshared or loses access.
_Avoid_: default memory, preinstalled memory, Dreaming Memory, Hindsight (the upstream project)

**Node-shared Memory** (superseded by Memory Scope):
The former name for the Node-scoped portion of Built-in Memory, now one of the three Memory Scopes (Personal, Node and Tenant).
_Avoid_: Tenant-public memory, Agent-private memory (for this scope)

**Dreaming**:
Background extraction, synthesis, compression and pruning that distills eligible sources into Memory Episodes and maintains Memory Indexes, Memory Topics and Skill or Playbook candidates within each Memory Scope.
_Avoid_: memory consolidation, background synthesis

**Memory Scope**:
One of the three visibility boundaries for Memory Documents — Personal (partitioned per individual subject across their Agents, per Duty Thread generation, or per Home Remote Grant participant), Node or Tenant — governing bodies, indexes, snippets and candidates, with no separate restricted scope.
_Avoid_: memory bank, restricted memory

**Memory Document**:
A versioned Markdown record addressed by a virtual path within a Memory Scope: a Memory Index, Memory Topic or Memory Episode.
_Avoid_: memory file, memory note, memory unit

**Memory Index**:
A compact Memory Document held within a strict size cap that maps a Memory Scope or domain to its Memory Topics; Run-eligible top-level indexes load at Run start in fixed order (Tenant, Node, Personal) based on the Run's sharing shape.
_Avoid_: MEMORY.md, memory summary

**Memory Topic**:
A synthesized Memory Document holding consolidated knowledge, conventions or procedures for one domain or subject, rebuilt from surviving Memory Episodes, confirmed amendments and current sources when a contributing source is deleted, unshared or loses access.
_Avoid_: observation, mental model, derived fact

**Memory Episode**:
A structured summary of one Run or source revision produced during Dreaming's extraction pass, serving as the compact input for synthesis and regeneration even after a Context Journal expires or is archived.
_Avoid_: rollout summary, raw memory

**Episode Fact**:
An individual source-backed statement with a host-assigned identity and canonical source timestamp inside a Memory Episode, immutable once recorded and evaluated individually during Memory Reconciliation.
_Avoid_: claim (collides with transaction Claim), memory unit

**Memory Reconciliation**:
The independent asynchronous Dreaming pass that resolves contradictions and duplicates across eligible Episode Facts (and attaches counter-evidence to Verified amendments) using Stage 1 text comparison and Stage 2 canonical source freshness, without blocking deterministic topic rebuilds or unshare paths.
_Avoid_: memory consolidation, claim reconciliation, dreaming judge

**Fact Supersession**:
An independent, role-tagged provenance record from Memory Reconciliation stating that one Episode Fact completely replaces or duplicates another, excluding the superseded Episode Fact from Memory Topic synthesis without mutating its Memory Episode and reverting dynamically if the winning provenance is revoked or a person pins the superseded fact via Undo.
_Avoid_: claim supersession, unit overwrite, retraction

**Memory Lookup**:
The Internal Preinstalled read-only progressive navigation tools (`memory_list`, bounded POSIX Extended Regular Expression subset `memory_grep` with cursor pagination, and line-range `memory_read`) an Agent uses in parallel `Tool Batch` calls to inspect authorized Memory Documents.
_Avoid_: Recall (collides with Marketplace Recall), Memory REPL, Journal Query

**Memory Edit**:
The Internal Preinstalled structured editing interface an Agent uses within its authorized Memory Scope (and non-escalating source boundary, serialized per document path) to create, amend, replace sections, mark superseded entries or propose verification in Memory Documents, keeping bounded snapshots and durable host-verified human amendments rather than destructive deletion; humans update Memory Document text through Agents rather than direct editing.
_Avoid_: retain, direct user edit

**Episode Promotion**:
A person's opt-in action to grant a previewed and optionally edited Memory Episode from a Personal Run into the Node or Tenant Memory Scope under a distinct sharing grant, forbidden when the Run read third-party restricted sources and immediately reversible through a host unshare control.
_Avoid_: memory publish, raw journal sharing

**Memory REPL** (superseded by Memory Lookup):
Former single-expression string-parsed interface (`list()`, `keyword()`, `inspect()`) for inspecting Hindsight-based Built-in Memory units.
_Avoid_: Journal Query, REPL (unqualified)

**Memory Semantic Search**:
Optional, default-off embedding search over synthesized Memory Topics, retained provisionally until non-RAG Memory Lookup is benchmarked at tenant scale.

**Derived Fact** (retired):
Former Hindsight concept for reconciled observations and mental models; replaced by synthesized Memory Topics.
_Avoid_: summary fact, inferred fact, consolidated fact

**Deletion Mark** (retired):
Former recursive propagation mark on Hindsight units derived from Runs that recalled a deleted fact; replaced by flattened document-source inheritance, document-revision revocation and regeneration from surviving inputs.
_Avoid_: stale (for this), withdrawn, unverified

**Memory Invalidation** (retired):
Former rule for explicit memory bindings (and pre-document Built-in Memory revocation checks) that stopped an active Run when read memory changed or lost authority; superseded by Read Recheck on document scopes and document-level revocation on source deletion, unshare or access loss.
_Avoid_: stale Run, source changed (unqualified)

**Follow-up Task**:
A new Task created after a Run stopped, carrying only the instructions its requester supplies. It has no parent or dependency link to the stopped Run, so no context, approval or verification from that Run carries over.
_Avoid_: retry Task, continuation

**Journal Query**:
Read-only code an Agent writes to search and read its own Run's Context Journal, or the range a creator handed to a Subnode Task. It sees revoked content as its replacement, cannot call tools, write anything or reach the network, and its output reaches the model as data.
_Avoid_: context_read, history search, REPL (unqualified)

**Compaction Attempt**:
One durable try at reducing a Context Projection. It is recorded before any provider I/O and is either adopted atomically with the Run's save or ends without changing the projection.
_Avoid_: Compaction run, compaction job

**Context Overflow**:
A provider's proof that a request's input exceeded its context window. It enters compact-and-retry within the current recovery episode; payload-size rejections, output truncation, mid-generation window exhaustion and refusals are distinct outcomes.
_Avoid_: Context limit error, too-long error

### Decision layer

**Approval Judge**:
Aidash's built-in judge for Auto Approval Mode. It applies Aidash's fixed risk threshold to a pending approval, within the person's authority and the Tenant's policy.
_Avoid_: Decider (a retired Registry kind), tenant-selected judge

**Decision Attempt**:
One provider call the Approval Judge makes for a pending approval. Its provider-reported cost is kept in the Decision Evidence.
_Avoid_: Inference Attempt, Model Call

**Decision Evidence**:
The record of an Approval Judge decision, including the judge version, input digest, returned probabilities and ruling. It lets the Run replay the ruling without calling the judge again.
_Avoid_: Context Journal, audit entry

### Tool execution

**Concurrency safety**:
The provider-declared fact, part of a tool's contract, that its calls may share a Tool Batch. A tool is Sequential unless its provider declares otherwise; Registry configuration can only lower it. Read-only effect and replay safety never imply it.
_Avoid_: Parallel flag, parallelizable, read-only (as proof of independence)

**Resource Claim**:
A resource identity and access mode, Shared or Exclusive, that a provider derives from a call's validated arguments. A call whose claims cannot be derived runs alone.
_Avoid_: Resource target (authorization only), lock, resource (unqualified)

**Tool Batch**:
A contiguous run of tool calls from one model response, kept in the model's order, that execute together because each has Concurrency safety and no two hold conflicting Resource Claims. Calls are never reordered to form a batch. A batch is admitted durably before any of its calls starts and is adopted into the Context Journal as a whole, in call order; it never claims that its calls observed one consistent snapshot.
_Avoid_: Parallel group, wave, fan-out

**Tool Parallelism**:
The number of one Run's tool calls executing at once. Runs share the process's slots for batched calls. `AIDASH_TOOL_PARALLELISM` sets the process ceiling from 1 to 4 and defaults to 1. The server fixes the internal Run ceiling at 64.
_Avoid_: Concurrency (unqualified), worker slots

**Tool call approval**:
An eligible person's authorization for one exact call of a Tenant's HTTP or MCP tool or of Page reading, which the Run waits for and then makes. It is decided by an Eligible approver and may be given once or as a Run grant. A call to a remote MCP server of an Agent Plugin needs one too; a call to its stdio MCP server does not, because that server is Sandboxed.
_Avoid_: External approval, workbench approval, external write approval

**Read-only operation**:
An operation of a Tenant's HTTP or MCP tool definition that the definition's version declares to change nothing outside Aidash, so its calls need no Tool call approval. What an MCP server says about its own tools never makes one, and it implies no Concurrency safety. A tool of an Agent Plugin's remote MCP server becomes one when the Agent version declares it together with the digest of the input schema it was declared against.
_Avoid_: Read-only hint, safe tool

**Rejected Call**:
A tool call that Aidash refuses or cannot carry out for a reason no change of authority on the Run's own Node could lift: its arguments are wrong, what it names is missing or not visible to the Run, the current state does not allow it, a boundary of the Run stands in the way, or another Node denied it. It comes back to the model as the call's error, saying what to change or that another way is needed, and whether the call may have partly happened, and the Run goes on. A refusal that a change of authority on that Node could lift is never one; that is an Authority Pause. Once #2199 lands, a call is rejected only when none of it has run, and the error states why and any means the Run has, without saying what to do. A refusal for lack of authority over a resource the Agent can see then gives the reason and the kind of permission needed; over one it cannot see, it reads as if the resource did not exist (ADR 0258).
_Avoid_: denied call, forbidden call, authority error (for argument mistakes)

**Failed Call**:
A call of a Tenant's HTTP or MCP tool, or of an Agent Plugin's MCP server, whose service answered with a failure or that certainly never reached the service. It comes back to the model as the call's error, with what the service said, and the Run goes on. When the service failed after it may have started the change, the error says so. Unlike a Rejected Call, the answer comes from the service, not from Aidash. Once #2199 lands, this covers any tool call that was attempted and is known not to have succeeded, and what an outside service said is quoted under its name, apart from Aidash's own words (ADR 0258).
_Avoid_: tool outage, external error

**Uncertain Call**:
A tool call that may have reached its service but whose outcome Aidash never learned, because the worker stopped or the answer was lost after the request was sent. A replay-safe tool is called again under the same idempotency key; any other tool waits for a person to reconcile what the service did, told which of the two happened. Once #2199 lands, Aidash first consults its own records for such a tool, then leaves the check to the Agent when the tool names the Agent as its checker and the Run can read what is in question, and only otherwise waits for a person (ADR 0258).
_Avoid_: unfinished invocation, maybe-completed call

**Unrecorded Call**:
A tool call whose Run ended, or moved on without returning to it, before Aidash recorded its outcome. Nobody reconciles it and it is never made again; when the tool is not replay-safe, the Run's error says the call may have partly happened. Unlike an Uncertain Call, no Run waits on it.
_Avoid_: abandoned call, orphaned invocation, stale invocation

**Time Limit**:
How long a command or Python cell may run, counted from the moment it starts. Preparing its sandbox does not count.
_Avoid_: timeout, deadline (for the duration)

**Command Deadline**:
The moment a running command's Time Limit ends and Aidash stops it. A command that has not started has none.
_Avoid_: kill time, expiry

**Timed-out Command**:
A command or Python cell that Aidash stopped, with the stop confirmed, because it was still running at its Time Limit, whatever exit code it then gave. Its Run goes on. Changes already written to its Scratch Space remain. Unlike an Unconfirmed Command, it is settled.
_Avoid_: killed command, expired command

**Unconfirmed Command**:
A command whose time limit has passed without Aidash being able to confirm that it stopped. Its Run goes on, it can no longer reach outside. Aidash keeps watching and settles it on its own once the stop is confirmed; nobody reconciles it, unlike an Uncertain Call.
_Avoid_: uncertain operation, lost command

**Authority Pause**:
A Run stopped because authority refuses a step: a policy denial or a missing Catalog Approval on its Node, for the Run or for the Agent it delegates to there, an agent setting or capability it lacks, another Node's policy asking for approval, or a Tenant Deletion. It names the tool or stage and the check that refused, and whose authority refused when it is not the Run's own, without the protected content, and resuming lets the step run once a person has changed that authority. A person may instead decline a tool call that certainly did not run, which makes it a Declined Call. A call whose arguments are wrong never causes one; that is a Rejected Call. A refusal that no change of authority could lift within the Run, because its Binding snapshot lacks what the step needs, must never cause one either. Nor may a refusal that names no check: one that no person can lift, such as a read whose source was withdrawn, ends the Run with its reason instead of leaving it paused.
_Avoid_: authorization blocked, execution authority denied (as a reason), Forbidden pause

**Declined Call**:
A tool call stopped by an Authority Pause that a person answers instead of lifting the refusal. It certainly did not run; it comes back to the model as the call's error, saying a person declined it and that another way is needed, and the Run goes on. Declining gives the Run no authority. It covers only that one call, so the same refusal stops the Run again, unless the person declined that tool's same kind of refusal for the rest of the Run; that never reaches other Runs, child Runs included. Unlike a Rejected Call, the refusal could have been lifted and a person chose not to.
_Avoid_: refused by a person, skipped call, cancelled call

**Provider tool**:
A tool that the model provider itself runs inside one model request, such as OpenRouter's web search or Fusion. Aidash neither executes it nor sees what it sends before it is sent. Only a Run whose model is called with the Tenant's Provider Credential for OpenRouter can use one, and no promise about training or retention covers it, so only a call held to No Restriction, after its delegation chain and the Deployment floor, can use one. Its Catalog Approval is the only consent it needs: once approved, a Run's model uses it without asking anyone.
_Avoid_: server tool (collides with MCP server), OpenRouter plugin, web flag, online model

### Approvals

**Approval Mode**:
Who decides, for one person's Runs, an approval they would otherwise wait for: Manual asks a person, Auto uses the Approval Judge, Don't ask refuses it so the Run never waits, and Bypass approves whatever the Tenant's policy lets that person approve. A person has a default and may switch it in any Thread at any time; the Tenant's policy decides which modes each subject may use.
_Avoid_: Permission mode (a permission is what the Tenant's policy allows), autonomy level, approval policy

**Approval Rule**:
One person's allow, ask or deny decision, made in advance, for one kind of approval and one target, such as a Tenant tool, an origin, a page host or a Generation policy. It covers only Runs whose delegation chain starts at that person; a deny holds in every Approval Mode, and an allow never reaches beyond what the Tenant's policy lets that person approve. Its target may be every target of its kind.
_Avoid_: Permission rule, Advance Approval, pre-approval, standing approval, allowlist

**Answer Deadline**:
How long one person's Runs wait for an answer to their model's question before continuing without one, on the model's own judgment. A person sets it for all their Runs, there is none by default, and it never applies to Completion Reviews, failed subtasks, Unassigned Tasks or reconciling an uncertain tool call.
_Avoid_: question timeout, Human Request timeout

**Human Request** (ADRs 0074 and 0213):
A question or request for approval that a Run waits for a person to answer, excluding Tool call approvals and Elicitations. When a Topology Migration transfers a request for information, the successor receives the answer and the question keeps its identity and history.
_Avoid_: human question, prompt, approval card

**Sampling approval**:
An eligible person's authorization for one MCP server of an Agent Plugin to have the Run's model write one completion for it, without any of the Run's context. Like a Tool call approval it is decided by an Eligible approver and may be given once or as a Run grant, but the server's tool call stays open while it waits, and an expired one is refused to the server.
_Avoid_: sampling permission, model access approval, LLM request approval

**Elicitation**:
An MCP server's request, made while one of its tool calls is open, for a person in the Run's Thread to fill in a flat form. It is never an approval: it waits no longer than the shorter of the person's Answer Deadline and the approval expiry, and an unanswered one is declined to the server.
_Avoid_: Human Request, server question, form prompt

**Setting Request**:
A form the Tenant Configurator shows in its Thread for something only a person can do or should type: a secret for a tool, an OAuth consent, a payment, a purge, a choice or a short answer. Aidash checks every answer against the form before using it; a secret goes straight into the setting it names, and the model learns only the setting's name and whether it was saved. A text answer can supply an OAuth Client ID, a secret answer can supply its client secret, and an OAuth button starts the person's consent flow. An unanswered one is handled like a Human Request.
_Avoid_: secret prompt, setup form, Elicitation (an MCP server's form)

**Task Model**:
The model and reasoning effort a Task runs with when its agent leaves the model unset. The person starting the Task picks it; a Task started by a Run inherits the creating Run's or takes the one it names, and a Duty keeps one for the Tasks it starts. Every Run of the Task uses it, and it must be a registered model approved for the whole Tenant.
_Avoid_: model override, default model, Tenant default model

### Web pages

**Web request**:
A Preinstalled tool that sends one HTTP request with any method to a public address and gives the Run the response. GET and HEAD only read; other methods have effects and need approval. It carries no credentials and has no fixed size or time limit.
_Avoid_: HTTP tool (a Tenant's own HTTP definition), outbound_get, fetch

**Page reading**:
A Preinstalled tool that fetches one public Web page, or one part of a long one, and gives the Run its text; a PDF page that carries no text comes back as an image. It only reads, so it needs no approval. Each call fetches the page again, and what it returned is kept only in the Run's Context Journal, like any tool result. Aidash does not check that text a Run publishes cites only pages it read. The Data Protection Level does not govern it.
_Avoid_: Research (former category), Research operation, Web disclosure approval (former name of its Tool call approval), Document snapshot, Source citation, Evidence Revocation, web open

**URL intent**:
A person's request, made by pasting a Web address into a Thread, that the Run read that page. It is recorded with the person's input, apart from its text, so words that look like one are not one. It only asks for a Page reading; the call still needs its own Tool call approval.
_Avoid_: URL approval, open URL, pre-approval

**Eligible approver**:
A person the Tenant's policy currently lets decide a pending capability approval, such as a Tool call approval. When the Run's requester is one, only they decide it, where they watch the Run, and their request never counts as the decision. Otherwise every Eligible approver is offered it and the first decision counts. Who is eligible is judged again whenever the approval is shown or decided, and they need no access to the Thread it came from.
_Avoid_: Designated approver, approver (unqualified), reviewer, approval group

**Run grant**:
An approver's decision to admit a Run's later requests of the same kind to the same destination until it expires. For Page reading the destination is the page's host, so the grant covers later pages and parts on that host the approver has not seen, and it also ends at the Run's next user input. For a call of a Tenant's tool the destination is one operation of the tool, and new user input does not end it. For a Sampling approval the destination is one MCP server of an Agent Plugin, and new user input does not end it either.
_Avoid_: standing approval, allowlist, allow for this Run (the button, not the record)

### Completion

**Completion Review**:
An optional human sign-off step on a Card after Goal judgment and any Fold verification pass, before the Task's changes Fold into the Space Base or publish to a Drive. Approval Modes, Approval Rules, Answer Deadlines, and outside harnesses never answer it automatically.
_Avoid_: merge approval, pre-publish approval, Decision Card

**Working Area** (retired, #1019):
The former file store and Run queue. Nodes now provide Scratch Space for work in progress and Drive for versioned files.

**Scratch Space**:
A disposable place where Agents actually work: they install tools, download data and keep build output there across commands and Tasks. Every Node has one that its Threads, Duties and Subnodes share, and anyone who may give work to the Node can see it; a separate named one can be made in the Node for work that must be kept apart, and a person picks it when starting a Thread. A Card's nested Threads and Subnodes work in the space its top-level Thread picked, and the Conductor cannot change it. Nothing in it is kept as a File version and nothing wipes it on a timer: its content goes only when someone clears it or its Node goes. What should outlive it is published to a Drive.
_Avoid_: shared workspace, scratch (unqualified), temp folder, sandbox, desk (an analogy only)

**Default Scratch Space**:
The Scratch Space available to people who can give work to a Node and to its administrators. It holds the Node's shared files and the working folders for its Threads and Duties.

**Named Scratch Space**:
A Scratch Space on a Node shared by its creator and explicit members. A Thread can select it when it starts.

### Collaboration

**Thread**:
The ordered exchange inside one Workspace where a person requests work, answers questions, decides approvals, receives Deliverables and asks for corrections. Tasks, Runs, approvals and Drive Versions are referred to from it, never copied into it. Each message records its sender: a person, or the Agent whose Run wrote it, never the person who started that Run.
_Avoid_: conversation (starting one creates a Thread), chat, channel

**Thread target**:
The Agent or Node a person addresses when starting a Direct Thread. Work given to a Node starts as an open Root Task. A Conducted Thread has no target, and the Agent target goes at stage 3 of #1271, when a Thread starts from a Playbook instead.
_Avoid_: Cluster (a retired Registry kind), Coordinator (a retired Cluster role)

**Harness Bridge**:
The way an outside agent harness, such as Claude Code, Codex or an ACP client, hands work to an Aidash Agent and follows it in the name of the person who signed the harness in: the Deployment's MCP entrance and the local ACP command that speaks to it. Answers it gives to approvals and questions count as that person's, and record that they came through it. It is neither Federation, which joins Nodes, nor a Host connection, which leaves the Deployment.
_Avoid_: ACP server, MCP server (unqualified), outward adapter, connector

**External harness**:
An agent program, such as Claude Code, Codex or Antigravity, that Aidash drives over the Agent Client Protocol either through tool delegation from an Aidash Agent or directly for an External Agent Participant.
_Avoid_: Harness Bridge, model provider

**External Agent** (ADRs 0187, 0193, 0252 and 0279):
An approved Registry definition that binds one External harness with its optional model and guidance to run directly as a Topology Participant without a wrapper Aidash model, and the work-history actor that performs work through an External harness. Each run executes in a gVisor-isolated ACP Pod that talks to Aidash under Run-scoped authority and uses either an External Agent Profile or an API-key Gateway depending on the Deployment Offering.
_Avoid_: CLI wrapper, host agent, BYOK agent, wrapper agent

**External Agent Profile** (ADRs 0252 and 0279):
The Tenant-scoped boundary of one requester and one External harness that owns sign-in credentials, credential generations, coalesced sign-in or API-key holds, and shared subscription allowance outages, kept separate from per-Run ACP session state. Runs on one profile are serialized until a recorded refresh-token test shows that concurrent runs do not invalidate the stored credentials. How the profile authenticates is fixed by the Deployment Offering and the harness.
_Avoid_: harness account, ACP session, shared profile

**Page Image**:
An image of one PDF page, drawn for the Run's model when it reads that page. It stays in the Run's history like the read's other results.
_Avoid_: screenshot, rendering, scan.

**Provider File**:
A temporary copy of one exact media rendition held by a provider for a single Run under a specific Tenant, credential and route. Its presence alone does not establish Media Delivery.
_Avoid_: attachment, delivered media

**Upload Intent**:
The durable record made before uploading a Provider File that identifies its owner, retention deadline and cleanup authority. It lets Aidash locate and remove the copy even if the provider's reply is lost.
_Avoid_: upload receipt, delivery confirmation

**Media Delivery**:
Confirmed inclusion of a media item in an inference request that produced an Accepted Response. Only a Media Delivery establishes visual or audio evidence for a Run or Work Queue Item, and a later Media Omission of that item in subsequent projections never erases its past Media Delivery record.
_Avoid_: media read, selected media (selection does not establish delivery)

**Media Omission**:
Replacement of a media item at its original history position in a Context Projection with text stating why the model did not receive it in that request: provider size or context limits, lost source access, or an unsupported model modality. An omitted item does not establish a new Media Delivery and does not silently reappear in later inferences.
_Avoid_: dropped media, evicted media, deferred media

**Deferred Media**:
Accepted media—such as human-sent Run Message attachments—queued for delivery in a subsequent inference turn rather than omitted from the Run.
_Avoid_: omitted media, dropped media

**Thread Attachment**:
A file posted with a message in a Thread, including a file a Participant sends to another Participant while their work is underway. Its content belongs to the message, and a Run reads it under its own authority.
_Avoid_: attachment (unqualified), upload, channel attachment

**Image Description**:
A text written for one image in a Thread Attachment, by the person who posted it or, always, by the Agent that posted it. Only its writer changes it. It helps find the image and stands in for the image for a model that cannot read images.
_Avoid_: alt text, caption, generated description

**Tenant Embedding Model**:
The exact Registry embedding version used by a Tenant's Thread indexes, Drive indexes and optional Memory Semantic Search. A new Tenant starts on the built-in default.
_Avoid_: per-Agent embedding role, Thread embedding setting

**Drive indexing confirmation**:
The requester's approval of a Drive indexing estimate or separate consent to a retry that could incur a second charge. While the requester decides, files remain readable and new paid work on that request waits.
_Avoid_: Embedding Switch, Tool call approval

**Embedding Switch**:
A confirmed change to the Tenant Embedding Model after an estimate, with searches using the current model until all replacement indexes are ready. Reference Documents retain the model pinned to their Agent version.
_Avoid_: reindex (same model), migration (schema)

**Embedding Switch retry confirmation**:
A current administrator's separate consent to risk a second charge for part of a switch they have authority to make. An explicit refusal cancels that switch, while an unanswered request keeps new paid work for it on hold.
_Avoid_: Drive indexing confirmation, estimate approval

**Deliverable** (updated for #2075):
A result a Task produces, assigned an immutable identity at generation time and verified by content digest; Drive versions, Fold targets, Completion Message attachments, deliveries and Outside Versions attach to that identity as each stage commits.
_Avoid_: artifact, output, result (unqualified)

**Correction Request**:
A person's request in a Thread to change one Deliverable, naming the exact Drive Versions it concerns. It starts a new Task that records what it corrects; the corrected Drive Versions stay as they were, and nothing the earlier Task did outside Aidash is repeated or approved again without a fresh approval.
_Avoid_: revision (use Drive Version), redo, rerun, retry

**Deliverable Taint** (#2075, #1510):
A confirmed mark in a Task Plan that a specific settled Deliverable (or Drive path) is invalid or superseded, raised by a Correction Request, a Conductor `Replace` with explicit deliverable invalidation, a confirmed Consumer Receipt digest mismatch, or a Conductor confirming a Taint Dispute. Transient unverifiability and ordinary plan-improvement `Replace` never create taint; confirmed taint never mutates the immutable Task Settlement and propagates along recorded consumption links to block downstream dispatch, reuse and parent completion without cancelling running Tasks.
_Avoid_: mutable Deliverable status, corrupted Task

**Taint Dispute** (#2075, #1510):
A downstream Task's typed report that a specific upstream Deliverable it consumed is invalid. It wakes the Conductor for review without blocking sibling work until the Conductor confirms it as Deliverable Taint or explicitly invalidates the producer's deliverable.
_Avoid_: Deliverable Taint, prose complaint

**Taint Waiver** (#2075, #1510):
The Conductor's explicit, reason-bearing decision bound to one specific Deliverable Taint, target, operation kind and input version to accept a Deliverable Taint without re-running the target. Once recorded, that bound taint does not re-block the waived target while leaving every other taint visible, including one raised by the same event.
_Avoid_: silent ignore, override (unqualified)

**Schedule**:
A recurring trigger, a cron expression in a time zone or a fixed interval, that starts a Task for one Agent of its Tenant with a fixed request, each time as a Run whose delegation chain starts at its Registrant. A tick missed while Aidash was down runs once late, unless it is later than the Schedule allows; a tick that comes while the previous Run is unfinished is skipped. A person registers one directly, or an Agent registers one for the person at the root of its Run's chain; a Run started by a Schedule never registers or changes one. There are no Tenant-owned Schedules.
_Avoid_: cron job, routine, recurring task, trigger (unqualified)

**Registrant**:
The person a Schedule acts as. When the Registrant leaves the Tenant or loses access, the Schedule stops; it runs again only after another person takes it over, who then becomes its Registrant.
_Avoid_: owner, schedule creator

**Reference file**:
One document uploaded for Agents to read on demand, placed at a folder path by the Source that binds it. Its text reaches a model only when an Agent reads it, unlike a Reference Document.
_Avoid_: Reference Document (an agent's private knowledge, sent with every request or as a table of contents), attachment (Thread Attachment)

**Page image**:
The visual contents of one numbered document page, slide or printed worksheet page that an Agent can read, including the layout of text, figures and tables. A worksheet's printed page number is relative to that sheet.

**Cell range image**:
The visual contents of a rectangle of cells on one named worksheet, identified by its cell addresses. It includes visible formatting and the parts of charts or drawings within the rectangle.

**Reference set**:
All the Reference files one Agent version can read, across every Source it binds. Its files count against the Tenant's storage like any other; the set itself has no file, size or text limit.
_Avoid_: document set, knowledge

**Source**:
A definition in the Registry that gives the Agent versions binding it something to draw on, such as Workspace retrieval, memory, Skills or Reference files. It is not a Source record, which identifies a candidate Web source.
_Avoid_: Reference Source, Reference Attachment Source

**Supplied key**:
Key Material for a Provider Credential that did not come from Provider Authorization: pasted by a person in the dashboard, or stored through Host Access. Only a Self-hosted Deployment accepts one, because its host already reads the Secret Store. Every Provider Credential records whether its current key was authorized, pasted or stored through Host Access.
_Avoid_: BYOK key, manual key, imported key

**Bootstrap**:
The Host Access step that gives a fresh Self-hosted Deployment its first Tenant and administrators: it names or creates a Tenant, reserves an email address as that Tenant's Tenant Administrator, and grants the address Deployment Administrator, effective at once or at its first sign-in. Running it again never makes a second Tenant. When the Tenant's original administrator subject is unusable, it makes the address a new Tenant Administrator instead of restoring that subject, and it grants Deployment Administrator even when the Tenant cannot be recovered.
_Avoid_: setup wizard, first-run admin, initial operator

**Stint**:
One Agent's unbroken stretch of work on one Task, from waking until it goes to sleep. It ends when the Task enters a wait the Agent cannot move forward itself, such as a person's answer, an outside result or a child Task, so one Task may span many Stints; input that arrives while it is awake and a takeover after a crash stay inside it.
_Avoid_: Run (its former name), session, shift, activation

**Duty**:
A standing responsibility in a Node that one Agent, one Playbook or the Conductor carries out for the person who set it up, with its mission, procedure, triggers, routing, budget, memory and its own Thread. It never completes and has no authority of its own: every Task it starts acts for its requester, and it stops when that person leaves until its named successor takes it over, becoming its requester while it stays stopped. Deleting its Thread stops it too; its requester's next edit or resume opens a new Thread for it, without the old Thread's memory. Its Tasks work in the Node's Scratch Space unless it names one of the Node's named spaces its requester may use (#1274). Deleting that named space stops it, as does its requester no longer being allowed to use it; it resumes only once it names a space its requester may use. A Node may hold any number of Duties.
_Avoid_: post, role, standing task, routine, watcher (one of its parts)

**Duty Seat** (#1659; ADR 0266):
A Duty a Topology holds as part of a team. Aidash creates it when the team starts, for the person the Thread works for, and ends it for good with the Thread. A Topology may also name a standing Duty, one that person already has, which outlives the Thread.
_Avoid_: temporary Duty, setup Task, Duty observation, Participant (a Duty Seat has no place in the team's Threads)

**Root Task**:
The topmost Task of one request, which a person's request in a Thread or a Duty's trigger creates; the Tasks an Agent splits it into hang below it and use the Scratch Space it chose.
_Avoid_: Workspace, goal, project

**Tenant Instructions**:
Standing directions for every Agent of a Tenant, which only its Tenant Administrators change. They rank below human answers and above Node Instructions.
_Avoid_: system prompt, global prompt, company policy (the Tenant's policy decides authority, not instructions)

**Node Instructions**:
Standing directions for every Agent working in one Node, which only that Node's administrators change. They rank below Tenant Instructions and above the Agent definition's instructions.
_Avoid_: system prompt, department prompt, Node goal

**Duty Trigger** (#1656; ADR 0214):
A Duty's subscription to events, narrowed by where they come from, which also says what happens to an event that arrives while the Duty is busy. The sources are a time, a request arriving at its webhook, a Watcher's finding, an event sent in a Node or from another Node, the completion of another Duty's Task, a Delayed Event and committed data changes (`data_change`, #1655; ADR 0247). A `data_change` trigger may carry one search condition evaluated at delivery as the Duty's Requester; a non-matching event is recorded as filtered and starts nothing.
_Avoid_: Schedule (now one kind of Duty Trigger), cron job, hook, subscription (as a thing apart from a Duty)

**Watcher**:
A script of a Duty that looks at an outside service on its own schedule and turns what it finds into events for the Duty.
_Avoid_: poller, monitor, Agent (a Watcher uses no model)

**Router**:
The script of a Duty that decides, for each event no Task has booked, whether to drop it, act on it itself, give it to an open Task or start a new Task; a Duty without one starts a new Task per event.
_Avoid_: dispatcher, filter, rule

**Delayed Event** (#1656; ADR 0214):
An event that carries the time at which it is delivered, once. Sending it again under the same topic and key replaces the one still waiting. Aidash concludes nothing from it: whoever receives it looks at the data then and decides whether something is missing.
_Avoid_: timer, timeout, reminder, expectation, scheduled event (a time is a Duty Trigger)

**Budget**:
An optional spending allowance on a Tenant, Node, Duty or person, per month or in total, with an optional Soft Limit that mails chosen recipients and an optional Hard Limit that stops, or puts to sleep, the work it covers. What an Agent creates draws on its creator's Budget.
_Avoid_: quota, token budget, spend cap

**Drive**:
A Node's collection of versioned files. A person who may give work to the Node can publish directly, and a Task can publish during its work. An open Drive is readable within the Tenant, while a private folder is visible only to its owner and the Node's administrators.
_Avoid_: Cabinet, Library, Archive, shared drive, Google Drive (an outside tool), Reference set (an Agent version's fixed reading material)

**Drive File**:
A file kept at a path in a Drive. A particular Drive Version identifies the bytes at that path. An Agent reads one in place, or copies it into its Scratch Space when everyone who can read that Scratch Space can read the file.
_Avoid_: Working Area File, Thread Attachment, Reference File

**Drive Version**:
The contents of a Drive after one publication, with its author and the Task when one published it. A Deliverable names its Task's Drive Versions and the paths it changed.
_Avoid_: Working Area revision, Outside Version

**Collection** (#1655; ADR 0247):
A named store of versioned JSON Records inside one Node, created with no pre-declared schema and no migration, with optional Collection Rules and an optional version-retention period. Deleting a Collection hides it immediately and removes its content after 30 days, until which a Node Administrator can restore it.
_Avoid_: table, database, Drive, Library, Memory

**Record** (#1655; ADR 0247):
One JSON document inside a Collection, carrying an id, a monotonically increasing version number, who changed it and when, and its Record Versions. Updates apply RFC 7396 JSON Merge Patch checked against an expected version; a deleted Record leaves a `"deleted"` Record Version and can be restored for 90 days.
_Avoid_: row, document, item, Drive File

**Record Version** (#1655; ADR 0247):
An immutable snapshot of a Record after one insert, update, delete or restore, storing its data, changed fields, actor, time, provenance (Run, Tenant App version, Script tool version and causing event) and optional evidence references (a Drive Version, an event or a URL). Readable under the caller's current access; every version of a live Record is kept unless its Collection sets a retention period.
_Avoid_: revision (when referring to the stored snapshot), audit log, Drive Version

**Collection Rule** (#1655; ADR 0247):
An optional constraint on one field path of a Collection: `unique`, `required`, `type` (`text`, `number`, `integer`, `boolean` or `datetime`) or same-Node `reference`. Rules apply to new writes without rewriting existing data; existing violations can be listed, and adding a `unique` rule is refused while duplicates exist.
_Avoid_: schema, migration, SQL constraint, foreign key

**Aidash data** (#1866; ADR 0248):
The eight read-only kinds of data Aidash itself keeps—`tasks`, `runs`, `drive`, `people`, `duties`, `decisions`, `spend` and allowlisted `settings`—exposed through the App API under the acting person's authority, unified Declared Effects and Placement scope, never written by apps or scripts.
_Avoid_: built-in data, platform data

**App API** (#1655, #1866; ADR 0247, ADR 0248):
The single server-owned static GraphQL endpoint (`POST /api/app`) and sibling Drive streaming endpoint (`GET /api/app/drive/content`) through which code acting for a person reaches Aidash: the dashboard's browser session (#1655), a Run command through the Egress gateway (#1657) or a Placement-scoped Viewer Token (#1658). #1655 delivers Record reads, writes, atomic batches, Record Versions, aggregates and `me`; #1866 adds read-only Aidash data, `placementSettings`, `RecordVersion` typed links and viewer-scoped `notify`; #1657 adds Script tools, events, logs, model calls and asking an Agent for work.
_Avoid_: REST data API, dynamic GraphQL schema, internal admin API

**Instruction precedence** (supersedes the earlier entry, #1010):
The order in which a model resolves conflicting directions: the Harness Contract, then human answers, then Tenant Instructions, then Node Instructions, then the Agent definition's instructions and Skills, then a Duty's mission and procedure, then the task and its messages, then Repository rules, then data, which never directs. It shapes only how work is done; runtime authorization alone decides what may execute.
_Avoid_: priority, override order, trust order

**Goal** (ADR 0274):
The completion condition set by a Task's requester, its Duty's procedure or the Agent that created it. For an Item Task it applies to the combined result.
_Avoid_: Completion Condition, Duty Goal, Completion Policy, acceptance criteria

**Goal judge** (ADRs 0161, 0270, 0273 and 0274):
An independent Agent that assesses whether a Goal is met, not yet met or impossible. It can investigate evidence for an ordinary Task or a Work Queue Item without changing the work under review, and considers available observations without treating a missing record as proof of failure.
_Avoid_: Approval Judge, Completion Gate

**Model Family**:
The vendor or model lineage shared by models that inherit the same training blind spots, derived from a catalog identifier or declared on a Keyless endpoint definition. Goal judgment treats variants within one family as non-independent and treats a Keyless endpoint with no declared family as unverified.
_Avoid_: model tier, provider route

**Goal Scope** (ADR 0238):
The typed boundary of what a Goal judge evaluates, either one standalone Task or one Work Queue Item with its own instruction, assigned inputs, and whether its Completion Criteria came from the queue or an item override. A shared queue criterion binds the judge to the target item's own work and never requires sibling items' deliverables.
_Avoid_: bare Goal string, Audience, queue-wide criteria

**Required command** (superseded, ADR 0274):
A command whose latest matching execution once had to succeed for a Goal to be met. Command results now inform the Goal judge.
_Avoid_: Required command (say command result)

**Task Settlement** (#2075):
The immutable terminal record committed once with the terminal transition of each Run attempt, Work Queue Item attempt, or pre-start Task/Item termination, whether or not the model produced prose. Identified by an immutable attempt ID with a subject-coupled terminal disposition, it records any Boundary Failure and failure-time retry classification, produced Deliverable identities and digests settled at that moment, Home-reconciled abandoned Unassigned Tasks, and recovered unrecorded external calls; post-settlement stages (Fold, Drive publication, delivery and consumer verification) attach as subsequent bindings to the same Deliverable identity. An outcome a Goal judge decided names the adopted verdict. Erasure redacts its reasons and titles while IDs, outcome kind and times stay.
_Avoid_: SettlementEnvelope (implementation type), LeasedSettlement (the leased work-queue judgment handoff protocol), Completion Message

**Boundary Failure** (#2075, #1736, ADR 0196):
A nested, origin-indexed failure provenance record for technical failures across Runner, Provider, Goal judge, Tool, Authority, Fold, Drive publication, Placement, Budget, Context and Database boundaries without flattening to bare strings, kept distinct from logical terminal outcomes (`could_not`, `goal_impossible`, `cancelled`). Unknown external codes are represented explicitly as non-retryable, and disclosure follows three tiers (logs, authorized requester or same-Node Conductor, and fixed public code for lists, models and other Nodes).
_Avoid_: external error string, flattened error, bare error message, logical outcome

**Completion Message** (updated for #2075):
The optional Thread message that carries a Task's human-facing final answer prose and attachments, linked to its Task Settlement. Absence of a Completion Message never prevents settlement or an eligible technical retry.
_Avoid_: completion report, Report, artifact, result message, Task Settlement

**Agent-declared outcome**:
The Agent's optional declaration of `done` or `could_not` for its Task. The last declaration applies when the Agent stops. A `could_not` declaration includes a reason and fails the Task without a judge call. The Task lifecycle records Harness failures, Budget stops, and human waits independently of the declaration.
_Avoid_: status, Goal verdict

**Outside Version**:
One exact version of something kept outside Aidash, such as a commit, a document revision or a sent message, that a Deliverable names. Aidash records it without asking the outside system whether it exists.
_Avoid_: Outside Receipt, Delivery Note, external reference, link

**Subnode** (supersedes the earlier entry, #1012):
A group of agents that an agent creates inside its own Node to carry out part of a larger Task, lasting until its creating Agent deletes it from any of its Runs for the same person (`delete_subnode`), the creating Run is cancelled, or the creating Agent is disabled or removed; the creating Run's completion leaves it in place. Subnodes nest, and neither their number nor their members are limited. It is not a Node: it has no identity or address of its own, and its members may use only what the creating Run, the Subnode's allowance and their own definitions all permit.
_Avoid_: team (unqualified), sub-Node, child Node

**Schedule** (superseded, #1011):
No longer a concept of its own: a Duty with a time trigger replaces it. The Schedules of #557 became Duties; their Registrant is the Duty's requester, and the rule that a Run a Schedule started never registers one is gone (#1012).
_Avoid_: Schedule, Registrant (say Duty, time trigger, requester)

The entries from here to **Graph View** record the design of #1271 (ADRs 0173 to 0176), which is built in three stages. Each says from which stage it holds; until then the earlier entry of the same name describes the code.

**Thread** (supersedes the earlier entry, #1271; for Conducted Threads from stage 1, nested Threads from stage 2, every Thread from stage 3):
A board on which its Participants send and receive messages. A top-level Thread records one request, from a person, a Duty or another Node; it holds exactly one Root Task and lives as long as that Root Task. A Thread may hold other Threads, and every link between the Participants of a Subnode is one. Tasks, Runs, approvals and Drive Versions are referred to from a Thread, never copied into it.
_Avoid_: conversation, chat, channel, Connection (a link to an outside service or machine)

**Conducted Thread**:
A top-level Thread that has a Conductor: one started from a request alone. From stage 3 of #1271 every top-level Thread is one.
_Avoid_: managed Thread, orchestrated Thread

**Direct Thread**:
A top-level Thread without a Conductor: one started with an Agent as its Thread target, a Duty's Thread, or the Tenant Configurator's Thread. It keeps the behaviour of ADR 0140, and exists only until stage 3 of #1271.
_Avoid_: legacy Thread, plain Thread

**Participant** (Agents from stage 1; External Agents, people and other Nodes from stage 3; ADR 0192, ADR 0193):
A person, an approved Agent, an approved External Agent, or another Node that takes part in a Thread. A Topology Participant references the definition by identifier and states why it is placed there; Agent instructions, roles, tools, Secrets, and models live on the Registry definition, while work-specific instructions belong to the Task. The Conductor names a model only for an Agent whose definition leaves the model unset.
_Avoid_: member (a Tenant's member), subscriber, Draft Agent

**Conductor** (from stage 1):
The Built-in agent of a top-level Thread that proposes the Goal for the requester to approve, breaks the request into Tasks and decides each Task's Topology and Work Queue declarations. It checks the returned work against the Goal before an independent Judge assesses the final answer. It never does the work itself and never rewrites an Agent definition.
_Avoid_: Architect (its working name), Coordinator, leader, orchestrator

**Root Task** (supersedes the earlier entry, #1271; for Conducted Threads from stage 1, every Thread from stage 3):
The Task representing the request itself in a top-level Thread. Its Conductor coordinates the Tasks into which the request is divided and confirms changes to those Tasks and their dependencies. They share the Scratch Space the Root Task chose.
_Avoid_: Workspace, goal, project

**Subnode** (supersedes the earlier entries, #1271; one Agent in stage 1, Threads between Participants and no leader from stage 2; a Subnode an Agent creates in a Direct Thread follows the earlier entry until stage 3):
The team that carries out a Task, with Participants linked by Threads as its Topology specifies. Under ADR 0177, each Task with its own deliverable and completion criteria can have its own team, including within a larger Root Task. The Conductor stands outside the team and creates or changes it. It has no leader. An Agent Participant uses the capabilities of its Agent version under the authority inherited from the requester. It is not a Node: it has no identity or address of its own.
_Avoid_: team (unqualified), sub-Node, child Node, Crew

**Subnode Journal** (ADR 0197):
The ordered history of one Subnode. It records who joined or left, how work moved and ended, which Topology applied, and which requests the team refused. The Task Plan reads the team's progress from that history.

**Send Hold** (ADR 0197; clarified by ADR 0240):
A pause on a Participant's subsequent sends in one Subnode after repeated identical sends or spending far more than the rest of the team. It does not retroactively cancel the triggering send that already succeeded. The Conductor can replace the Participant or stop the Task; a person can lift the hold to restore send rights without recreating prior requests.

**Topology** (from stage 1 for one Agent; any structure from #1513, ADR 0207):
The structure of one Subnode: its Participants, the Threads that link them, who may ask or pass work to whom, the Back Passes that close its intended cycles, its Entry Points and Exit Points, any Work Queues bound to their members by `load_balancing` declarations, and the Duties the team works with. The Conductor writes it as one document, and the written Threads are the whole structure: it names no shape, and the host validates the whole document without checking it against any shape.
_Avoid_: team structure, Graph View (the picture of it), Cluster Node topology

**Topology Migration** (ADR 0213):
The Conductor's plan for what happens to existing work whenever a running Topology changes, within one Task or across Tasks in the same Root Task. Work keeps its assignment unless the plan explicitly moves or ends it, and all changes take effect together.
_Avoid_: migration (unqualified), Topology Request (the request for a change)

**Topology Migration mode** (ADR 0213):
The Root Task setting that determines when a person must authorize a Topology Migration. Automatic follows the ordinary approval rules, Approval Required calls for a person's decision on each plan, and Fixed keeps the structure in place until a person permits a change.
_Avoid_: Approval Mode (the separate rules for Agent actions)

**Piece of work** (ADR 0213):
An assignment that a Participant holds and owes a result for. It can change hands without changing identity, and several pieces can belong to the same Task.
_Avoid_: Participant (the holder), Task (the whole request or a separately judged part of it)

**Shape** (ADR 0207):
A named example structure (one, chain, star, tree, ring, mesh, board) that the conducting guide offers the Conductor. It is not part of a Topology, and the host never checks whether a Topology matches one; the Conductor departs from them whenever another structure fits the task better.
_Avoid_: team type, archetype

**Back Pass** (ADR 0207):
A pass pair declared as closing an intended cycle in a Topology. Every cycle contains at least one. It may carry a number of rounds, the most times one piece of work can take it; without one the loop is unbounded. It is either fixed, taken with the holder's other passes until its rounds are used up, or break/continue, where the holder's Agent chooses on each pass to go round again or to leave. An unbounded Back Pass is always break/continue, and the Tenant's round limit stops it as an emergency stop.
_Avoid_: back edge, loop (the whole cycle), ring

**Work Queue** (ADRs 0193, 0207 and 0209, #1403):
A named queue of independent Work Queue Items bound to a set of Participants in a Topology. Passes across the boundary identify its upstream Participants, entries and exits. A stopped Subnode's queues close and dispatch nothing new.
_Avoid_: Worker Pool, Batch, Job Queue

**Work Queue Item** (ADR 0209):
One unit of work that runs the queue's internal Topology independently. Its Threads, outstanding Asks, joins and Back Pass rounds belong to that item alone.
_Avoid_: Participant, Run, wave

**Item Task** (ADRs 0209 and 0274):
The child Task responsible for one Work Queue Item's combined result. Its Goal uses the item's written Completion Criteria or the queue's if the item omits them.
_Avoid_: Participant Task, entry Participant

**Item Output Folder** (ADR 0244):
The folder where a Work Queue Item writes its results, `/work/threads/<Item Task's Thread>/queues/<queue>/<item_id>/`. It Folds whole with the item, so the next reader finds the results in the Space Base.
_Avoid_: output prefix, `/work/queues/`

**Breaker Hold** (ADR 0244):
The state of a Work Queue whose first items failed one after another. Pending items wait and failed items keep their Task Layers. A resume retries the held items first; the Conductor may resume a queue twice, and a person decides after that. A failure before the first success is not final until a success, the queue running dry or a close, because a hold may still retry it.
_Avoid_: circuit broken, tripped queue, cancelled queue

**Authority Hold** (ADR 0260):
The state of a Work Queue paused because an Entry Point lost authority to read a confirmed Task Dependency input. Pending items wait untouched while running items remain governed by the Read Recheck, and the queue resumes only when an explicit resume re-verifies authority or a Topology update replaces the Entry Point's Agent or satisfies admission re-verification.
_Avoid_: Breaker Hold, revoked queue, cancelled queue

**Participant Task** (ADR 0209):
The Task of one Participant in a team. Within a Work Queue Item, it belongs to the Item Task and continues across repeated requests to that Participant.
_Avoid_: Run, Item Task

**Judgment Run** (ADR 0273):
The Goal judge's independent investigation of one Goal. It can verify the submitted work and report defects, but cannot repair or publish the work or require judgment of its own.
_Avoid_: correction Run, Participant Run

**Investigation Turn** (ADR 0273):
One step in a Judgment Run in which the judge seeks evidence or returns a verdict. Retrying the same step keeps its identity. Continuing after a tool result starts a new step.
_Avoid_: Inference Attempt, correction round

**Shared Conversation Context** (ADR 0273):
The parts of the working Agent's latest compacted conversation, or those of an item's final submitters, that the Goal judge may use to assess the Goal. Each shared record requires current access for both the judge and the Agent under review.
_Avoid_: shared permissions, agent clone

**Item Evidence** (ADRs 0211 and 0274):
Advisory observations about one Item Task's work and the replies, attachments and deliveries it received. The Goal judge and recipients may consider the records they are authorized to read.
_Avoid_: Decision Evidence, Participant transcript

**Evidence Requirement** (superseded, ADR 0274):
A condition of an Item Task's Goal that Aidash once checked against its records. Written Completion Criteria now define the result, and Item Evidence informs judgment.
_Avoid_: Evidence Requirement (say Completion Criteria or Item Evidence)

**Evidence Wait** (superseded, ADR 0274):
A former pause in Goal judgment while an operation such as Drive publication settled. The wait now belongs to the pending operation.
_Avoid_: Evidence Wait (name the pending operation)

**Judgment Hold** (ADRs 0238, 0273 and 0274):
A pause when Aidash cannot safely run the Goal judge or settle its call, or when a Judgment Run needs approval for more investigation time or dispatches. It covers uncertain settlement with or without revoked authority, context overflow, exhausted judge retries, no distinct judge family under strict policy, and investigation allowance extensions. Recovery ownership matches the affected aggregate: a Run-owned Intervention for a Run, a Journal-owned Item Judgment Hold with Card Writer notification for an Item Task, or a Human Request when a person must decide. An Item Task stays in its open wave without consuming a correction round.
_Avoid_: failed item, Delivery Hold, Send Hold

**Independent Reading** (superseded, ADR 0274):
A private first transcription of a Page Image before a reader saw another reader's work. Parallel readers now work on separate Topology branches that join.
_Avoid_: Independent Reading (say parallel branches)

**Work Queue Wave** (ADR 0209):
A group of Work Queue Items from one submission whose outcomes appear together in one manifest. Two waves can have the same display name and different submitters.
_Avoid_: Batch, concurrency limit

**Work Queue Delivery** (ADRs 0212 and 0274):
One Work Queue Item result delivered by an Exit Participant to one declared downstream recipient. Two recipients of the same result have separate deliveries.
_Avoid_: Item completion, wave manifest

**Ask Evidence** (superseded, ADR 0274):
Confirmation that Aidash accepted a reply to an Ask tied to a delivery. Recipients can now consider Ask history and decide even when no Ask took place.
_Avoid_: Ask Evidence (say Ask history)

**Recipient Decision** (ADRs 0212 and 0274):
A recipient's optional choice to accept, hold or reject one Work Queue Delivery. Only a downstream Goal that explicitly requires acceptance creates a bounded wait for that decision.
_Avoid_: Goal judgment, delivery confirmation

**Delivery Hold** (ADR 0212):
A Recipient Decision that explicitly defers acceptance of a delivered result. The recipient has the result and still needs to decide whether to accept or reject it.
_Avoid_: Send Hold, missing delivery, no decision

**Delivery Follow-up** (ADR 0274):
A bounded Thread request from an authorized Work Queue Delivery recipient to the delivering Agent on the same Node. The recipient can receive a private answer or a new Deliverable linked to the original.
_Avoid_: Correction Request, Item retry, Delivery Hold

**Work Queue Dispatch** (ADR 0215):
The start of one eligible Work Queue Item, including delivery to all its entries. A Work Queue Wave can span several dispatches.
_Avoid_: Work Queue Wave, concurrency limit

**Pilot Gate** (#2075, #1849, ADR 0274):
A Work Queue safeguard that holds bulk dispatch above the cumulative size threshold until a sample has a Consumer Receipt or an explicit waiver. For a sample that must produce files, the receipt must cover the files themselves.
_Avoid_: Breaker Hold (stops after consecutive failures), Send Hold

**Consumer Receipt** (#2075, #1849):
A record proving that the intended consuming role (or a verifier acting under that role's authority) read one delivered result and matched its content digest. It counts only for the exact queue, item, attempt, delivery version, producer, consumer, tool set, destination and configuration it names, and is distinct from the producer's own claim of saving output and from transient unverifiability.
_Avoid_: Ask Evidence, Recipient Decision (an optional acceptance judgment after delivery)

**Work Queue readmission** (ADR 0215):
The return of an existing Item Task to a running slot. Resuming an attempt keeps its identity and takes the same turn as starting a new item.
_Avoid_: new Item Task, resuming placement in a slot already held

**Work Queue concurrency** (ADRs 0193 and 0209):
The number of items running at the same time in one Work Queue. An item with several active Participants counts once.
_Avoid_: Run count, Pod count

**Deadlock** (ADRs 0177, 0209 and 0240):
A cycle of waits in which each party needs another in the cycle to make progress and none can proceed. It is distinct from both a valid wait backed by an external resolver and a non-cyclic wait with a missing progress owner, and can span items, shared Participants, Task Dependencies, and Conductor waits.
_Avoid_: slow response, Back Pass, capacity wait, external approval wait

**Entry Point** (from stage 1, amended by ADR 0260):
A Participant of a Subnode that receives starting work from the Conductor or a Work Queue's declared source. Persistent and Node Entry Points receive work together on handoff, while a queued Entry Point receives starting work and confirmed Task Dependency inputs on each Work Queue Item dispatched to that seat.
_Avoid_: leader, entrypoint

**Exit Point** (from stage 1):
A Participant of a Subnode that returns results to the Conductor.
_Avoid_: leader, exitpoint

**Ask** (from stage 2):
To hand work to a neighbouring Participant and get its result back. Declaring an Ask gives the sender the choice to use it. The host gives each Ask a unique request identity, distinct from a Handoff.
_Avoid_: delegate (a Remote Grant, or a policy subject's delegation), call

**Host Return** (ADRs 0209, 0212 and 0216):
The host's handoff of a Participant's final answer on its behalf when the destination is unambiguous. It answers an Ask only when the host returns the answer to that Ask's requester. After two reminders, a Participant that finishes successfully with a nonempty Completion Message has it sent once per piece of work still held: an Ask goes back to its asker, other work goes to the Conductor from an Exit Point or along the only available Pass route. A Node receiver gets the Message and its attachments pinned. The Conductor still decides whether to confirm a result.
_Avoid_: automatic approval, implicit review

**Pass** (from stage 2):
To hand work on to a neighbouring Participant and be done with it; the receiver carries it towards an Exit Point.
_Avoid_: forward, relay

**Orphaned Work** (ADR 0216):
Work left with a holder whose Run failed or was cancelled, or whose successful end left no final text or no unambiguous Host Return route. The team fails and the host stops the rest of its work. A Run still under Lease Recovery has not ended.

**Stop** (ADR 0221):
The decision to halt a Subnode, Participant, or Work Queue Item, closing its queues so no new work starts and cancelling all open items, live Tasks, and Runs in that scope.
_Avoid_: Finished (requires every Task and Run to have ended), pause

**Settle** (ADRs 0209, 0216 and 0218):
To record the terminal or parked outcome of a Work Queue Item or held piece of work and end the Runs of that attempt.
_Avoid_: Finish, close (closing a queue stops new intake)

**Settle Wait** (#1847, #1848; ADR 0222):
The state of a Run whose Agent has finished but whose Settle has not happened yet. No worker holds it, it accepts no new input and its Terminal Cause is already fixed. It still counts as live: its Task stays open and its work is not orphaned until the Card Writer ends the Run, ends the Task and Settles, all at once.
_Avoid_: finished, settling (as a Run status), pending

**Settle Request** (#1847; ADR 0222):
What a finishing Run leaves for the Card Writer, asking it to Settle the Run's held work. It names who asked and with what authority. If that authority has been withdrawn by the time the Card Writer handles it, the work becomes Orphaned Work. Stops and cancellations inside a Card are requested the same way.
_Avoid_: settlement job, settle event

**Card Writer** (#1847, #1934, #2016; ADRs 0222, 0227 and 0233):
Whoever currently holds the right to change one Card's team state. It handles Settle Requests, stops, Interventions and the application of Work Queue judgment outcomes one at a time (never dispatching external judge models itself). Other changes to the team state wait their turn.
_Avoid_: Conductor (the Agent that plans the Card), leader, owner (unqualified)

**Finished** (ADRs 0197, 0218 and 0240):
The state of a Subnode or Task Plan entry once no work remains, all Work Queue Items are terminal, no Item Task or Participant Task has a live Run, no Participant is waiting for a reply, no blocking Conductor Request or pending resolution delivery belonging to that Subnode or entry remains open, and all requested stops are confirmed.
_Avoid_: Stop (the logical decision to halt), Participant Run (say Participant Task and its Run)

**Conductor Request** (ADR 0240):
A request for a decision by a Card's Conductor. A Participant waits for the decision until its resolution is delivered; a person can submit a structural change through Graph View. Each request keeps its original sender and identifies who currently owes the decision and who is authorized to receive the outcome.
_Avoid_: Escalation (overloaded with human Intervention), request (unqualified)

**Topology Request** (from stage 2; amended by ADR 0240):
A Conductor Request to change a Subnode's Topology or the Root Task's Task Plan, with a reason for the change.
_Avoid_: request (unqualified), change request

**Conductor Question** (ADR 0240):
A Participant's Conductor Request for clarification, guidance, or missing context from the Conductor without requesting a Topology change. The answer is delivered only to the authorized Participant responsible for the work.
_Avoid_: Ask (used only between neighbouring Participants inside a Subnode)

**Playbook** (#1497; ADR 0205):
A reusable way of doing one kind of work, kept in the Registry: several Tasks with their order and dependencies, each with its own team, together with when it suits, the inputs it needs, an example Goal and an instruction for each seat. A person approves each exact version before it can be used. The Conductor either adapts it to the request, departing from it freely while the host records what changed and why, or the host runs it as written. A Duty runs its Playbook as written. A Playbook grants nothing: tools and Secrets come only from the Agent definitions.
_Avoid_: Saved Topology (replaced), template (a Duty template), Cluster, preset, Blueprint, workflow

**Open Seat** (#1497; ADR 0205):
A seat of a Playbook that describes what it does and recommends no one. The Conductor fills it from the Agents approved in the Tenant. A Playbook with an Open Seat cannot be run as written. A Playbook may leave a standing Duty open in the same way; the person who uses the Playbook chooses it.
_Avoid_: empty seat, slot, placeholder, role

**Kanban** (from stage 1):
The view of one Node that shows each top-level Thread a person may read as a Card, in the columns planning, your turn, doing, stuck and ended.
_Avoid_: board (a Thread with three or more Participants), dashboard

**Card** (from stage 1):
One top-level Thread as the Kanban shows it, numbered within its Node as `T-123`. It also presents the human-facing summary of the request's Goal, file changes, verification verdict, spend against its Budget, and rollback target.
_Avoid_: ticket, approval card, decision card

**Graph View** (#1271; from stage 1, its editor from stage 2; ADR 0213):
The live view inside a Card that shows the top-level Thread's Conductor, Tasks and Task Dependencies, with each Task's active Topology revisions inside its region. People can inspect a Work Queue Item, trace work across revisions and propose changes to Tasks, dependencies, Topologies and assignments.
_Avoid_: mesh (its former Node-wide form), topology view, Federation graph, Agent relationship graph (the per-Agent view)

**Replay** (ADRs 0175, 0209 and 0212):
The history of a Card in Graph View, including the Topology, execution state, deliveries and Recipient Decisions of a selected Work Queue Item at a given point in time.
_Avoid_: rerun, retry

### Script tools and Apps

**Script tool** (#1657; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
A versioned Tool written in Python, Shell, or TypeScript (Deno) that runs inside a sandboxed Execution Pod and declares its Declared Effects up front. A Script tool must pass every deterministic example test before registration.
_Avoid_: inline script (a Duty Router or Watcher script restricted to Records), macro, plugin

**Script SDK** (#1657; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
The `aidash` client library (Python, TypeScript, and Shell CLI) inside Execution Pods that calls the App API over `http://api.aidash.internal` using per-command credentials.
_Avoid_: agent SDK, direct database client

**Script Runner** (#1657; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
The model-less built-in agent (`aidash.script-runner`) that executes direct Script tool invocations ("try it" and API runs) under the caller's own authority.
_Avoid_: Configurator, default agent

**Declared Effect** (#1657, #1866; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
An explicit capability declared by a Script tool or App version (`records:read`, `records:write`, `aidash:<kind>:read`, `notify`, `events:emit`, `external:<service>`, `model:<id>@<version>`, `agent:<id>@<version>`, or `agent:generate`). The App API enforces the declared set as an upper bound alongside the caller's permissions and Placement scope.
_Avoid_: permission (permissions belong to People and Roles; Declared Effects bound code), scope (unqualified)

**Data Flow** (#1657, #1868; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
One kind of data from one source outside a Script tool's Node to one destination, declared by an exact version and approved by a Tenant Administrator. It is used only when a Run read that source, and never adds up with another one.
_Avoid_: cross-Node permission, Tenant-wide access

**Generated Agent** (#1657; [ADR 0249](docs/adr/0249-script-tools-and-the-script-sdk.md)):
A transient Agent drafted inside a Tenant's Generation Policy by a Script tool calling `aidash.agent.run` or `start` with a `policyId` and `reason`.
_Avoid_: anonymous agent, subagent

### Reports

**KGI**:
A business result a person sets for a Tenant or a Node, with a target, kept as a Record in that Node's `kgi` Collection (Tenant KGIs live in the Tenant's default Node). Its number comes only from Aidash's records, a Marketplace measurement, a certified script or a person's entry, never from a number a model wrote. A Tenant and each Node hold only as many as the Tenant's limit allows.
_Avoid_: Goal (a Task's completion condition), objective, OKR, metric (unqualified)

**KPI**:
A measure declared for one Duty, by the Agent that created it or by a person, naming the KGI it serves and kept as a Record in its Node's `kpi` Collection. It shows as uncertified until it is Certified, and a number the Agent itself wrote is shown as self-reported.
_Avoid_: metric (unqualified), key result, goal

**Certification**:
A permitted person's label on a KPI or a KGI's measurement saying it measures what it claims, kept as a Record in that Node's `certification` Collection naming the Record Version it certifies. It never blocks anything; changing the measurement or meaning after that version removes it (a target-only change and the certifier leaving keep it).
_Avoid_: approval (a Catalog Approval gates use; Certification only labels), endorsement, verification

**Measurement**:
How one KGI or KPI gets its number: Aidash's own records, a Marketplace measurement, a script, a person's entry, or the Agent's own statement (self-reported). Measured values are kept as Records in each Node's `measurement` Collection.
_Avoid_: data source, connector, integration

**Report**:
A summary built without a model by the built-in Reports app (#1868), reading as the viewer from records they may see when they open it, compared with the previous snapshot: their pending decisions, KGIs, certified KPIs, stopped work, each Duty's finished Tasks, Goal judgments, spend, uncertified KPIs (folded) and Duties that serve no KGI. It never lists tool calls. People follow changes through Report Duties created in the Tenant's default Node—backed by `follow` Records there—that emit bell-only `notify` notices (no mail).
_Avoid_: digest, dashboard, status report (a message an Agent writes)

**Atomic Transaction**:
A set of Thread, Task and Run changes on one or more Nodes that a coordinator Node commits on all of them or on none. The submitter's manifest names every change; only the coordinator holds it.
_Avoid_: distributed transaction (fine in prose), saga, batch

**Visibility Epoch** (#1166, ADR 0153):
A number that moves forward each time an Atomic Transaction commits on a Node. A unit of work remembers the number it started at; if the number has moved when it next touches the database, it discards what it saw and starts again, so it never mixes what it saw before and after one Atomic Transaction.
_Avoid_: read lease, visibility lock, gate lease

**Transaction Share** (#1107, ADR 0151):
What one participant of an Atomic Transaction holds: the transaction header, every participant's Seal and only its own changes. A Task completion in that share carries its Completion Message text. Other participants see the corresponding Claim in the Seal.
_Avoid_: manifest (the coordinator's whole list), slice

**Seal**:
What every participant learns about one participant's changes: a hash that binds them and one Claim per Task completion or Run finalization. All participants agree on the Seals through the transaction digest.
_Avoid_: commitment (fine in prose), fingerprint

**Claim**:
A hash naming one Task whose completion or Run finalization a participant's changes include. A participant checks a paired obligation against its counterpart's Claims without seeing its changes.
_Avoid_: obligation (the pairing rule itself), assertion

**Warm Pod** (#1578):
An Execution Pod held ready in a Scratch Space for the next Task. Its empty volume already counts toward the Space's capacity and becomes the Task Layer allocation on assignment.
_Avoid_: idle Task Pod (already assigned to a Task)

**Task Pod capacity** (revised by #1503 and #1578):
The limits on CPU, memory and storage for one Task. The CPU and memory limits stay fixed while its Execution Pod runs, and the storage ceiling stays with its Task Layer across Pod restarts and restores.
_Avoid_: Scratch Space capacity (the budget for the entire Space), Task Pod reservation, Task Layer allocation

**Task Pod reservation**:
The CPU and memory reserved for one Task's Execution Pod, adjusted with use between a floor and its Task Pod capacity. The starting reservation counts toward the Scratch Space's capacity.
_Avoid_: Task Pod capacity (the ceiling), allocation, request (the Kubernetes field that carries it)

**Task Layer allocation** (#1578, ADR 0278):
The storage a Task Layer's live Execution Pod holds against its Scratch Space's capacity, including unused room on its ephemeral volume. An increase counts while the Layer waits for confirmation, even before the Task can use the extra space.
_Avoid_: Task Pod reservation (CPU and memory), storage ceiling (the upper bound), usage (what the files occupy)

**Capacity wait** (#1384, #1578):
A Task's wait for enough resources to start or run its Execution Pod or expand its Task Layer. A Task waiting for more storage after work begins keeps its Layer and conversation.
_Avoid_: Budget wait (spending), storage ceiling (a limit on one Layer)

**Task Layer** (#1240, ADR 0278):
The part of a Scratch Space where one Task writes its changes, including installed system packages. It starts from its parent's layer or, for a Root Task, from the Space Base. Only that Task can change it. Anyone who can read the Task's Card can inspect the available files. Only completed Tasks Fold their changes. A replacement Participant can continue the previous Task's work when its final state is known (#1384, #1577). A stored copy of what could not be Folded stays until a Thread participant clears it or the Thread is deleted. An Execution Pod that still holds unsaved changes stays until its checkpoint is saved or a person discards the changes. Only an unexpected Pod or Cluster Node loss drops changes made after the last saved checkpoint. Nothing removes a layer on a timer.
_Avoid_: sandbox, overlay, working copy, Working Area (removed), scratch directory

**Task Layer storage reservation** (#1577, ADR 0278):
The amount of a Scratch Space's storage budget set aside for a live Execution Pod's Task Layer volume, including while the Pod waits to save its final checkpoint or for a person to discard unsaved changes.
_Avoid_: Task Pod reservation (CPU and memory), bytes used

**Task Layer checkpoint** (#1577):
A copy of a Task Layer's changes captured for a particular Stint, relative to the Space Base and any inherited version in use at capture. A verified checkpoint may predate the Task's last write.
_Avoid_: Fold, Space Base

**Checkpoint Tree** (#2101, #1903, ADR 0255):
An immutable, content-addressed representation of a Task Layer checkpoint's upper changes, effective file tree, layout and restore footprint, derived once so child Tasks, retries, resumed Task Layers, Folds, Stint Rebases, Stowed reads and inspections need not unpack the archive again.
_Avoid_: materialized checkpoint, inherited version, recovered tree, saved snapshot

**Runner archive** (retired, ADR 0278):
The former Runner-held copy of a Task Layer checkpoint. Checkpoints now stream directly to the Tenant's storage without a Runner-local copy.
_Avoid_: checkpoint (the Tenant's copy), snapshot

**Missing Task Layer volume** (retired, ADR 0278):
The former state of an ended Task's detached volume whose storage claim disappeared. A Task Layer's volume now lives and dies with its Execution Pod.
_Avoid_: lost checkpoint (a capture that can be retried), discarded layer (a person's decision)

**Runner observation** (#1731, ADR 0195, ADR 0217):
Something the Runner saw happen to an Execution Pod, a Task Layer volume or a Cluster Node and reported, such as a Pod that started, a volume that is gone or a copy that finished uploading. It says what happened, never what state follows; the server decides that. A report about an earlier incarnation is dropped.
_Avoid_: Runner fact (a fact is Built-in Memory), Runner state, status update

**Stow** (#1731, ADR 0278):
To stop a waiting Task's Execution Pod and free its ephemeral Task Layer volume after saving a checkpoint. The Task continues from that checkpoint in a new Execution Pod when it runs again.
_Avoid_: Release (final, after the Task ends), offload, reclaim

**Release** (#1731, ADR 0278):
To end an Execution Pod and free its ephemeral Task Layer volume for good after its Task ended, once a final checkpoint is saved or a person discarded the unsaved changes. The saved copy stays until a Thread participant clears it or the Thread is deleted.
_Avoid_: Stow (while the Task waits), prune, delete (the copy stays)

**Space Base** (#1240):
The content of a Scratch Space that every Task in it sees, read-only: what completed Tasks Folded there, on top of the Space's image. A Task sees the version that was current when it started, and takes in newer changes it did not touch itself at the start of each Stint.
_Avoid_: shared directory, base image (the image alone), snapshot (fine in prose)

**Stint Rebase** (#1426):
Taking newer Space Base changes into a Task Layer at the start of a Stint. When it cannot run, the Task stays pinned to its previous Space Base and the Rebase is retried at the next Stint. Fold is the opposite direction: a completed Task's changes going into the Space Base.
_Avoid_: stint fold

**Shared Directory** (#1240):
The directory of a Scratch Space (`/work/shared`) that Tasks choose to write when they mean to share something, such as a common clone or tool. What a Task writes there reaches the Space Base when the Task completes, and the last Task to complete wins; it is never shared while Tasks run.
_Avoid_: shared workspace, `/work/shared` (fine in prose), cache (caches are shared differently)

**Fold** (#1240):
Bringing a completed Task Layer's changes into its parent Task's layer, or into the Space Base for a Task without a parent. Changes another Task made to the same file meanwhile are merged when the file's kind allows it and reported as a conflict otherwise; only the Fold Scope is Folded.
_Avoid_: commit, sync, merge (one step of a Fold), publish (that is the Drive)

**Fold Scope** (#1448):
The places a Fold carries: the Task's Thread or Duty folder, the Shared Directory and Agent Plugin data, minus regenerable trees such as installed dependencies and build output and paths the Thread folder's `.gitignore` excludes. Anything a Task writes elsewhere in the Scratch Space stays in its Task Layer and is not Folded.
_Avoid_: fold paths, publish scope

**Fold Verification**:
An optional serial check on the candidate result of a Fold into a parent Task Layer or a Named Scratch Space Base, using a command, integration criteria judged across combined deliverables, or both. When a check fails, the target layer stays unchanged, the Task Layer keeps all of its produced files, and the Task receives up to two reconciliation Stints before escalating to the Conductor or a person.
_Avoid_: merge train, post-fold wipe, Completion Gate
