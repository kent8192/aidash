# Dependency Policy and Custom OCI Images (ADR 0295)

Aidash enforces a single declarative dependency policy across official Run
images, Tenant custom OCI images, Agent Plugins, Script tool dependencies,
runtime package installs, and Marketplace packages.

## Authorities and Precedence

1. **Deployment minimum**: configured through Host Access (`manage dependency-policy set`).
   Rules listed in `mandatory` cannot be waived by Tenant administrators; only a
   Deployment operator may grant a scoped exception for a mandatory rule.
   `custom_images = false` disables custom OCI image registration and approval
   across the Deployment while allowing existing pinned Runs to finish.
2. **Tenant policy**: managed by Tenant Owners and Administrators through
   Tenant settings, the HTTP API (`/api/tenants/{tenant}/dependency-policy`),
   or the Tenant Configurator (`/policy`). Tenants may only tighten the
   Deployment baseline (source allowlists intersect; bans and flags accumulate).
3. **Scoped exceptions**: require a specific rule, artifact subject, target
   (`digest`, `package`, or `source`), optional Workspace scope, written reason,
   approver, and expiration (1–90 days). Malware, Marketplace recalls, incomplete
   inventories, and stale evidence can never be waived.

## Host Access Commands

### Dependency Policy

```sh
# Inspect Deployment minimum or effective Tenant policy (TOML or JSON)
manage dependency-policy show
manage dependency-policy show --tenant <TENANT_UUID> --format json

# Replace Deployment minimum policy from TOML on stdin
manage dependency-policy set < deployment-policy.toml

# Grant or revoke a Deployment-approved exception (can waive mandatory rules)
manage dependency-policy except \
  --tenant <TENANT_UUID> \
  --rule '{"kind":"license","id":"AGPL-3.0-only"}' \
  --scope '{"subject":"custom_image","target":{"kind":"digest","sha256":"sha256:..."}}' \
  --reason "Approved internal build" \
  --expires-days 30
manage dependency-policy revoke --tenant <TENANT_UUID> --id <EXCEPTION_UUID>

# Offline TOML merge (no database connection required)
manage dependency-policy export deployment.toml tenant.toml
```

Example Deployment policy TOML:

```toml
inspect_before_install = false
require_known_licenses = true
custom_images = true
allowed_sources = ["https://pypi.org", "https://registry.npmjs.org"]
banned_licenses = ["AGPL-3.0-only"]
blocked_advisories = ["CVE-2025-0001"]

[[banned_packages]]
ecosystem = "npm"
name = "example"
semver = "<2.0.0"

[[mandatory]]
kind = "license"
id = "AGPL-3.0-only"
```

Use an exact `version` instead of `semver` for non-SemVer distributions (for
example Debian revisions). Omit both selectors to ban all versions. Source
origins must be canonical lowercase `https://host[:port]` without credentials,
paths, queries, or fragments.

### Image Withdrawal and Lifecycle

```sh
# Routine retirement: blocks new Runs immediately; existing Runs get grace period (default 7 days)
manage image retire sha256:<64-hex> --reason "Superseded base image" [--grace-days 7] [--successor sha256:...]

# Emergency revocation: immediately stops active Runs, cuts Egress, and discards Pods
manage image revoke sha256:<64-hex> --reason "Critical RCE" [--successor sha256:...]

# Malware revocation: immediately stops Runs, quarantines checkpoints, permanently blocks auto-resume & reinstate
manage image revoke sha256:<64-hex> --reason "Malware detected" --malware

# Reinstate a retired or emergency-revoked digest (always refused for malware)
manage image reinstate sha256:<64-hex>

# List all Deployment image withdrawals
manage image list
```

## Inspection, Evidence, and Audit

- **Public vs. private isolation**: Anonymous pulls mark an image `is_public = true`
  and share policy-free SBOM/scan evidence in `public_image_inspections`; each
  Tenant still evaluates its own policy separately. Authenticated pulls keep
  evidence strictly inside `tenant_image_inspections`.
- **Freshness**: Stored evidence blocks new use after 24 hours. The Server
  refresher re-matches stored SBOMs against updated advisory feeds without
  re-fetching image bytes, and re-scans stored Deployment registry bytes only
  when malware rules update. Dormant images unused for 30 days pause background
  monitoring and re-evaluate before reuse.
- **Audit trail**: Policy updates, exceptions, and image lifecycle actions are
  written atomically to the append-only `tenant_audit_events` table, viewable by
  Tenant administrators at `/t/{tenant}/audit` and `GET /api/tenants/{tenant}/audit`.
