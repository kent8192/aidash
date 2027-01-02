---
status: accepted
---

# Keep Run environments rebuildable across Pod replacements

A Run may need tools that the base image lacks. Give internal models and
external ACP harnesses the same ability to install language packages,
download binaries, compile code and install OS packages inside an isolated
environment. Arbitrary code, including package installers, must have no
access to OAuth credentials, even in a Personal Tenant.

Keep Pods replaceable. A Scratch checkpoint preserves the Run's working
files and the information needed to rebuild its dependencies. Saving an
entire installed environment on each checkpoint would repeatedly transfer
files that can be rebuilt.

## Compatibility

Design the execution environment and its storage contracts without
backward compatibility requirements. No legacy reader, migration path
or mixed-version operation is required. Recovery guarantees below apply
to checkpoints written under this design.

## Checkpoints and recovery

Read Git ignore patterns only from `.archiveignore` at the Scratch root.
Ignore nested rule files and give `.aidashignore` no special meaning.
Apply the Agent's rules after these defaults so it can use `!` to retain
dependencies that may be difficult to fetch again.

```gitignore
/env/
node_modules/
.venv/
__pycache__/
.pytest_cache/
.mypy_cache/
.ruff_cache/
.tox/
.gradle/
.cargo/registry/
```

Keep `dist/`, `build/`, `target/` and `.git/` by default because they may
contain deliverables or irreplaceable history. Exclusions affect checkpoint
contents only. They do not restrict file access or search.

Always save the root `.archiveignore` when present. Changes apply to the
next checkpoint and leave older copies intact. Invalid syntax fails the
save and prompts the Agent to correct the file.

Request a checkpoint every 60 seconds by default when files have changed.
Defer capture until writes reach a safe boundary. Never commit a partial
write as a valid recovery point. Checkpoint at lease end and on transitions
into a wait, pause or explicit stop. A periodic save cannot replace a
checkpoint required to commit a step.

Keep the two most recent verified checkpoints with distinct contents.
Reserve separate space for a pending save. If the latest copy is corrupt,
restore the previous verified copy and report the gap.

Limit persistent checkpoint storage separately from temporary Pod disk
usage. If a checkpoint exceeds its quota, fail the save, preserve the
previous verified checkpoint and ask the Agent to reduce the size. Never
silently drop files to fit the quota.

If a save fails during pause or idle release, stop execution. Retry
transient failures with exponential backoff for five minutes by default.
The Deployment can adjust the deadline. Report failures that require
intervention immediately. If the deadline expires, record the unsaved state,
notify the user and release the Pod. Keep the last verified checkpoint.

On resume, give the Agent a short summary and make structured details
available on demand. Report the checkpoint time, Pod reuse or replacement,
base image changes, excluded directories, OS package history, possible
loss of unsaved changes and whether dependencies need rebuilding.

The Agent decides which dependencies to rebuild and when. This avoids
running installers on every restore and accommodates different package
managers. If a dependency is unavailable, the Agent may substitute a
different version or library only when it satisfies the Task and its
reproducibility requirements. Notify the user if substitution would
violate a constraint such as a pinned version.

Aidash records the base image identity and OS package installations, upgrades
and removals, including package names, versions and sources. It gives
the Agent this history for recovery. OS filesystem changes expire with the Pod.

## Execution architecture

Use one Execution Pod platform for internal models and external ACP
harnesses. Share Scratch storage, package management, network policy,
resource limits and recovery across harnesses. Keep Aidash supervision,
Egress enforcement and checkpoint controls outside the Agent's writable
root filesystem.

Start with gVisor and verify OS package installation and privilege
isolation there. Keep runtime selection behind an interface so a MicroVM
runtime can support workloads that require it. Allow resource requests
to describe accelerators without requiring GPU support in this release.

## Execution Pod lifetime

An Execution Pod belongs to one Run. Only the current execution generation
may use it. Reuse within that Run avoids repeated installations while
allowing idle capacity to return to the pool before the Run ends.

When a lease ends, revoke its execution and network access and terminate
all processes from that generation, including background jobs. Keep only
filesystem state for reuse. If termination cannot be confirmed, discard
the Pod. Validate the next generation's authority before allowing reuse.

During an ordinary wait, release the Worker Slot. Keep the idle Execution
Pod for a five-minute grace period by default. The Deployment can adjust
this interval. Under resource pressure, release the Pod earlier after a
successful checkpoint. On an explicit pause, release it immediately after
a successful checkpoint. When the Run ends, discard its Pod immediately.

## Base images

Offer a common Base image with Python, Node.js, uv, npm, Git and build
tools. Provide Office, Browser and Data Science variants with preinstalled
tools to reduce setup time. All variants support additional packages.

Use the Agent definition's default image unless the Task creator overrides
it. Fall back to Base if neither specifies an image. Pin the resolved
digest for the Run. Only replace it if the digest is revoked for a serious
security reason. Report the change to the Agent.

## Dependency policy

Use one declarative policy model for official and custom base images,
Agent Plugin dependencies, runtime packages and packages acquired through
the Marketplace. Evaluate advisories, banned packages and versions,
licenses and permitted sources. The same rules apply across these
sources. The runtime installation policy determines whether inspection
must finish before installation.

Keep the typed policy as the source of truth. Support editing through
the administration UI and the Tenant Configurator within the caller's
authority, with TOML import and export. The Deployment sets minimum
requirements. Tenants may tighten them.

Require a specific scope, reason, approver, expiration and audit record
for every exception. Tenant administrators cannot waive rules the
Deployment marks as mandatory.

## Custom images

Cloud, Self-hosted and Enterprise use the same registration model.
A Deployment can disable custom images. When enabled, Tenant Owners and
Tenant Administrators can register prebuilt OCI images in the Tenant
Registry. Image authors build them outside Aidash. Aidash manages import,
pins each version by digest and checks for malware, vulnerabilities and
license restrictions.

Store custom images in the Tenant Registry. Leave room for future
Marketplace distribution without offering it in this release. For private
registries, use existing Connections and Tenant secrets. Only the import
process may use registry credentials. Keep them out of Agents and
Execution Pods.

Registration grants no access to a Workspace. A Tenant Owner or Tenant
Administrator with access to the Workspace must approve the exact digest
for that Workspace. A new digest requires fresh approval. Shared Tenants
allow the registrant to approve by default and can require a different
approver. In a Personal Tenant the Owner can register and approve in one
action with the same checks.

### Image checks and revocation

Inspect each new image digest at import and retain its software bill of
materials (SBOM). When advisories change, match affected components
against stored inventories. Reevaluate policy changes against retained
evidence. Check freshness and missed updates every 24 hours. Routine
reevaluation requires no image download or extraction.

Package metadata alone cannot establish that files are free of malware.
Repeat file inspection when changed detection rules or incomplete
evidence require it. Apply these defaults to the findings.

| Finding                     | Decision                                                                                                              |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| Malware                     | Reject registration. Immediately stop execution and network access for affected Runs on detection after registration. |
| Critical vulnerability      | Block use.                                                                                                            |
| High vulnerability          | Warn and require explicit approval.                                                                                   |
| Medium or lower severity    | Display the finding.                                                                                                  |
| Prohibited license          | Block use under the applicable policy.                                                                                |
| Failed or incomplete checks | Block use.                                                                                                            |

A Deployment administrator can revoke an image. Block new Runs on
revoked or retired digests immediately. For routine retirement, give
existing Runs a seven-day grace period by default. The Deployment can
adjust this period.

For emergency revocation, stop execution and network access immediately.
Resume automatically only if an approved successor exists and recovery
is confirmed safe. If malware was detected, never restore automatically.
The Run's Scratch Space may also be affected.

Ordinary deletion removes the image from selection. Retain the bytes
until no Run or recovery point references them. Retention never overrides
revocation.

### Inspection capacity and reuse

Use a common inspection interface with an open-source default that can
operate independently. Each Deployment can select a different provider.

Share inspection evidence across Tenants only for public images with
the same digest. Keep private image evidence within its Tenant and
evaluate each Tenant's policy separately even for public images.

Pause ongoing monitoring after 30 days without use unless a running Run
or a Run awaiting recovery references the image. Require a successful
evaluation with current information before using a dormant image again.

Limit monthly inspection volume, new digest registrations and concurrent
inspections per Tenant. Hold new registrations when a limit is reached.
Reserve separate capacity for emergency review of existing images.

### Isolation and usage

A custom image supplies only the Agent's root filesystem. Aidash retains
control of the supervisor, Egress, OAuth broker, checkpoint machinery and
Pod security settings. Apply the same isolation rules as for official
images.

Support Linux on amd64 and arm64. Check runtime compatibility at
registration. Allow different distributions and package managers.

Count images against the Tenant's storage quota. Charge ordinary storage,
network and execution usage without a separate custom image fee.

## Installation and caching

Allow root-equivalent installation privileges only inside the isolated
execution environment. They confer no additional privileges on the host.
Package downloads follow the Workspace's existing network policy through
the Egress gateway. Permit package lifecycle scripts and native builds
under the same isolation, network and resource limits as Agent commands.
Account for installation using ordinary execution time, network and
storage usage.

By default, allow runtime installation under isolation and network
controls. Tenants may require inspection before installation. Enforcing
that policy must cover downloads outside ordinary package managers too.

Runs in the same Tenant may reuse verified downloads of public packages.
Record the source, version and content hash. Verify integrity again on
reuse. Keep unverifiable downloads private to the requesting Run.
Check the requesting Workspace's current permission to fetch the package
even on a cache hit. Deny reuse if that Workspace cannot fetch it.
Keep installed environments and execution results private to each Run.
Enforce a capacity limit per Tenant and evict least recently used entries
first. By default, entries expire 30 days after their last use. Recovery
must tolerate an empty cache. A Run that needs a particular binary
after recovery can explicitly keep it in its checkpoint.

## OAuth isolation

Choose the isolation mechanism per harness. Prefer an external OAuth
broker so the harness can use native tools inside the Sandbox. If the
harness requires local credentials, keep it in a separate authentication
environment and delegate commands to the Sandbox
([ADR 0298](0298-delegate-sandbox-execution-for-local-credential-harnesses.md)).
Disable configurations where neither approach isolates credentials from
arbitrary code.
Check isolation when registering the Agent and again at Run start to
account for changes to the harness or Deployment.

## Run Monitoring

Show the base image, Pod state and replacement count, OS package changes,
temporary disk and persistent storage usage, latest checkpoint and
recovery status in Run Monitoring. Surface failed saves and unsaved
changes there so users can tell how much work is recoverable.

## Audit

Use the existing audit trail for image registration, updates, approvals,
revocation and deletion, inspection results and policy decisions. Record
each Run's image digest, package downloads and installations, checkpoint
creation, recovery and failures, and the reasons for Pod reuse or disposal.
Exclude credentials and unnecessary command arguments.

## Acceptance

Exercise the normal execution path for each supported configuration of
internal models, Claude Code, Antigravity and Codex. Verify that each can
install packages with npm, uv and apt, compile and run native code, create
a Japanese PowerPoint deck, render it with LibreOffice and inspect the
rendered slides visually.

Verify reuse across execution generations of one Run, forced Pod loss
and recovery on another node, and checkpoint selection by `.archiveignore`.
Check OAuth isolation, Egress enforcement and Tenant separation. Exercise
idle release, scale to zero and recovery from failed saves, quota limits
and corrupt checkpoints.
