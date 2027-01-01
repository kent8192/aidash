# Reevaluate dependency evidence

Use a trusted inventory and findings report from your inspection provider.
The command performs an offline policy evaluation. It does not fetch images,
authenticate reports, modify approvals or authorize execution.

```sh
manage dependency-policy export deployment.toml tenant.toml
manage dependency-policy check deployment.toml tenant.toml evidence.json
```

The first command prints the effective TOML. Source allowlists intersect.
Bans accumulate. Either authority can require inspection before installation.
Use an empty TOML document to add no rules.

```toml
inspect_before_install = true
allowed_sources = ["https://registry.npmjs.org"]
banned_licenses = ["LicenseRef-Prohibited"]
blocked_advisories = ["example-advisory"]

[[banned_packages]]
ecosystem = "npm"
name = "example"
semver = "<2.0.0"
```

Use an exact `version` instead of `semver` for versions such as Debian
revisions. Omit both selectors for a ban on all versions. Provide canonical
package names and individual license identifiers. Names, sources and
license identifiers are matched exactly. Never include credentials in sources.

The following report illustrates the schema. Replace the example hash and
timestamp with actual evidence. `evaluated_at` is the UTC time when the
provider last evaluated the inventory. Evidence expires after 24 hours.

```json
{
  "subject": "runtime_package",
  "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "evaluated_at": "2026-12-01T12:00:00Z",
  "complete": true,
  "malware": false,
  "packages": [
    {
      "ecosystem": "npm",
      "name": "example",
      "version": "2.1.0",
      "source": "https://registry.npmjs.org",
      "licenses": ["MIT"],
      "advisories": [{ "id": "example-advisory", "severity": "high" }]
    }
  ]
}
```

Valid subjects are `official_image`, `custom_image`, `agent_plugin`,
`runtime_package` and `marketplace`. The command prints findings with
zero-based package indices. Only `allow` exits successfully. High severity
requires approval. Critical severity, explicit bans and incomplete evidence
block use. Malware takes precedence over every other finding.
