# Package indexes are built-in External services whose index responses the Egress gateway rewrites

Decided on 2026-10-19 while grilling Live previews. Execution Pods carry Node.js with npm and npx, and uv with uvx, so that agents can build and serve ordinary Web apps. The npm registry and PyPI become Built-in definitions of External services that the Deployment offers and each Tenant approves through Catalog Approval, as Sandboxed tools are (ADR 0034). npm reaches its registry through the Egress gateway with `replace-registry-host`, but PyPI's index names its files by absolute addresses on another host, which uv cannot redirect. For a package index, and only there, the Egress gateway therefore rewrites file addresses in index responses to its own paths, buffering those small responses up to a bound; package files still stream unchanged. `python_install` is removed, because uv through the gateway replaces it.

## Considered Options

- **Let the package indexes pass through a CONNECT tunnel.** No TLS would be intercepted, but methods could not be limited and paths could not be recorded, which weakens ADR 0054's guarantees. Rejected.
- **Run a pull-through package cache in the cluster.** It would solve the rewriting and cache packages, but adds a component to operate. Rejected for now.
- **Let each Tenant define its own package index External services.** Every Tenant would repeat the same definitions, and the rewriting must apply only to definitions Aidash controls. Rejected.
- **Keep `python_install` until Cloud has an Egress gateway (#310).** Two installation paths would coexist with different guarantees, and Cloud is not deployed yet. Rejected.

## Consequences

- uv never downloads a Python interpreter (`UV_PYTHON_DOWNLOADS=never`); the image's Python is the only one.
- Until #310 lands, Cloud and Dedicated Execution Pods cannot install packages.

## Superseded (2026-11-02, #697)

ADR 0111 supersedes this decision. Package registries are ordinary allowed hosts of a Scratch Space, reached through the Egress gateway's HTTPS proxy, so no index response is rewritten and `core.npm` and `core.pypi` are removed.

## Amendment (2027-01-02, ADR 0295)

[ADR 0295](0295-rebuild-run-environments-from-scratch-checkpoints.md) introduces a Tenant-shared cache of upstream-verified public packages (`package_cache_entries`, default 10 GiB per Tenant and 30-day idle expiry) over the gateway's `http://<origin>.packages.aidash.internal/<path>` route, without reintroducing per-registry Built-in External service approvals: package fetches follow the Workspace's existing network policy and the Tenant's dependency policy. Index response rewriting returns solely for PyPI `/simple/` responses (up to 32 MiB, rewriting `https://files.pythonhosted.org/` to `http://files.pythonhosted.org.packages.aidash.internal/` and stripping `ETag`/`Content-Length`), while npm packuments remain unchanged and `uv` uses `proxy-index` so lockfiles never contain `.aidash.internal`.
