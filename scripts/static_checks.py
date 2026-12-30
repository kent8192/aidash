#!/usr/bin/env python3
"""Static checks that need no build and no database (#1200).

Each check turns a correction agents kept needing into a rule CI enforces.
The first CI job (`scope`) runs `all` before any heavy job starts, so a
failure here stops the run within seconds.

Usage: python3 scripts/static_checks.py [all|gateway-grants|journal-replay|journal-outer-edges|auxiliary-audit|event-writers|lock-order|lock-waits|runtime-table-dml|transaction-ownership|outside-tx-roots|no-access-suspend|conductor-queue-writes|conductor-task-sql|conductor-effect-applier|conductor-entry-points|run-input-admission|provenance-projection|message-publish|run-input-writes|old-visibility-calls|work-queue-audiences|external-agent-tokens|runner-codes|runner-identity|runner-proof-boundary|shared-manifests|runner-docker-manifests|observation-kinds|runner-task-pod-state|lifecycle-seam|runner-outside-locks|task-isolation|blocking-io|flattened-errors|agent-results|terminal-writes|migrations|boundaries|da-revocation|lent-lease|model-fields|orm-queries|mod-rs|route-middleware|clippy-alignment|markers|registry-policies|runner-refusals|runner-image-sources|runner-python-imports|runner-fixtures|runner-routes|held-blob-io] [--root DIR] [--jobs N]
"""

import argparse
import ast
import collections
import fnmatch
import functools
import hashlib
import json
import pathlib
import re
import subprocess
import sys
import tomllib
from concurrent.futures import ProcessPoolExecutor
from http import HTTPStatus
from itertools import repeat

ROOT = pathlib.Path(__file__).resolve().parent.parent

NEW = re.compile(r'Migration::new\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*,?\s*\)')
DEPENDENCY = re.compile(r'\.add_dependency\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*,?\s*\)')
STATE_ONLY = re.compile(r"\.state_only\(\s*true\s*\)")
# Reinhardt reads these expressions from disk without evaluating Rust functions.
MIGRATION_HELPER = re.compile(r"(?m)^[ \t]*(?:\.add_operation\(|column:)\s*([a-z_]\w*)\s*\(")
MIGRATIONS_TEST = "server/src/apps/execution/tests/migrations.rs"


def migration_graph(root):
    """Reads server/migrations/<app>/<name>.rs into {(app, name): (deps, state_only)}."""
    graph, errors = {}, []
    for path in sorted((root / "server" / "migrations").glob("*/*.rs")):
        text = path.read_text()
        found = NEW.search(text)
        if found is None:
            errors.append(f"{path.relative_to(root)}: no Migration::new(name, app)")
            continue
        for helper in sorted(set(MIGRATION_HELPER.findall(text))):
            errors.append(
                f"{path.relative_to(root)}: FilesystemSource cannot evaluate {helper}(). "
                "Inline the operation or column definition."
            )
        name, app = found.groups()
        if (path.parent.name, path.stem) != (app, name):
            errors.append(
                f"{path.relative_to(root)}: declares {app}/{name}; the file must be "
                f"server/migrations/{app}/{name}.rs"
            )
        key = (app, name)
        if key in graph:
            errors.append(f"{app}/{name} is declared twice")
        graph[key] = (set(DEPENDENCY.findall(text)), bool(STATE_ONLY.search(text)))
    return graph, errors


def ancestors_of(graph):
    """Returns {key: every migration it depends on, through any app}."""
    memo = {}

    def visit(key, path):
        if key in memo:
            return memo[key]
        if key in path:
            raise ValueError(" -> ".join("/".join(k) for k in [*path, key]))
        seen = set()
        for dependency in graph.get(key, (set(), False))[0]:
            seen.add(dependency)
            seen |= visit(dependency, path + [key])
        memo[key] = seen
        return seen

    for key in graph:
        visit(key, [])
    return memo


def heads(graph, ancestors):
    """Same rule as the migrations test: an app's migrations no later migration of that app reaches."""
    result = {}
    for app in sorted({app for app, _ in graph}):
        own = [key for key in graph if key[0] == app]
        result[app] = sorted(
            key[1] for key in own if not any(key in ancestors[later] for later in own if later != key)
        )
    return result


def check_migrations(root):
    graph, errors = migration_graph(root)
    for key, (dependencies, _) in sorted(graph.items()):
        for dependency in sorted(dependencies - graph.keys()):
            errors.append(f"{'/'.join(key)} depends on {'/'.join(dependency)}, which does not exist")
    try:
        ancestors = ancestors_of(graph)
    except ValueError as cycle:
        return errors + [f"migration dependency cycle: {cycle}"]
    by_app = heads(graph, ancestors)
    for app, names in by_app.items():
        if len(names) != 1:
            errors.append(
                f"{app} has {len(names)} heads ({', '.join(names)}): two branches added migrations "
                "on the same parent. Renumber the later one onto the other's head."
            )
    errors += check_state_only_migrations(root, graph)
    errors += check_migrations_test(root, graph, by_app)
    errors += check_tenant_references(root)
    errors += check_migration_sql_comments(root)
    errors += check_migration_sources_are_literal(root)
    errors += check_migration_retired_extensions(root)
    return errors


RETIRED_POSTGRES_EXTENSION_TOKEN = re.compile(
    r"\b(?:pg_jsonschema|jsonschema_is_valid|jsonb_matches_schema|json_matches_schema|jsonschema_validation_errors|pgroonga(?:_\w+)?)\b",
    re.IGNORECASE,
)


def check_migration_retired_extensions(root):
    """Reject retired custom PostgreSQL extensions in migrations and SQL assets (ADR 0277)."""
    errors = []
    migrations = root / "server" / "migrations"
    for path in sorted(migrations.glob("*/*.rs")):
        code = _scan_rust_lex(path.read_text())[1]
        for number, line in enumerate(code.splitlines(), 1):
            match = RETIRED_POSTGRES_EXTENSION_TOKEN.search(line)
            if match:
                errors.append(
                    f"{path.relative_to(root)}:{number}: retired PostgreSQL extension token "
                    f"`{match.group(0)}` is forbidden on Cloud SQL PostgreSQL 17 (ADR 0277)"
                )
    for path in sorted(migrations.glob("*/sql/**/*.sql")):
        for number, line in enumerate(path.read_text().splitlines(), 1):
            stripped = line.split("--", 1)[0]
            match = RETIRED_POSTGRES_EXTENSION_TOKEN.search(stripped)
            if match:
                errors.append(
                    f"{path.relative_to(root)}:{number}: retired PostgreSQL extension token "
                    f"`{match.group(0)}` is forbidden on Cloud SQL PostgreSQL 17 (ADR 0277)"
                )
    return errors


# Historical state-only migration predating the naming convention (ADR 0265).
LEGACY_STATE_ONLY_NAMES = frozenset({
    ("identity", "0009_desktop_sessions"),
})
STATE_ONLY_SUFFIXES = ("_state", "_merge", "_relation", "_relations")


def check_state_only_migrations(root, graph):
    """Enforce naming and no-RunSQL discipline on .state_only(true) migrations (ADR 0265)."""
    errors = []
    for (app, name), (_, is_state_only) in sorted(graph.items()):
        if not is_state_only:
            continue
        if (app, name) not in LEGACY_STATE_ONLY_NAMES and not name.endswith(STATE_ONLY_SUFFIXES):
            errors.append(
                f"server/migrations/{app}/{name}.rs: .state_only(true) migration must end with "
                f"{', '.join(STATE_ONLY_SUFFIXES)} (ADR 0265)"
            )
        path = root / "server" / "migrations" / app / f"{name}.rs"
        if path.exists() and re.search(r"\bOperation\s*::\s*RunSQL\b", _scan_rust_lex(path.read_text())[1]):
            errors.append(
                f"server/migrations/{app}/{name}.rs: .state_only(true) migration must not contain "
                "Operation::RunSQL (ADR 0265)"
            )
    return errors


MIGRATION_SOURCE_HEADER = "// reinhardt-migration-source:"
MIGRATION_HELPER_FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?fn\s+(\w+)", re.MULTILINE)


def check_migration_sources_are_literal(root):
    """A filesystem migration source is parsed, not run: only `migration()` may be defined, and
    every value must be written out in it. A helper function fails the whole graph to load."""
    errors = []
    for path in sorted((root / "server" / "migrations").glob("*/*.rs")):
        text = path.read_text()
        if not text.startswith(MIGRATION_SOURCE_HEADER):
            continue
        for match in MIGRATION_HELPER_FN.finditer(text):
            if match.group(1) != "migration":
                line = text.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{path.relative_to(root)}:{line}: migration sources are parsed, not executed; "
                    f"inline `{match.group(1)}` into migration()"
                )
    return errors


def check_migration_sql_comments(root):
    """Reject C-style '//' comments in migration SQL assets, which PostgreSQL rejects."""
    errors = []
    for path in sorted((root / "server" / "migrations").glob("*/sql/**/*.sql")):
        for number, line in enumerate(path.read_text().splitlines(), 1):
            if line.lstrip().startswith("//"):
                errors.append(
                    f"{path.relative_to(root)}:{number}: PostgreSQL rejects '//' comments in SQL; use '--'"
                )
    return errors


def check_tenant_references(root):
    """Catch missing declarations before the startup suite checks the live catalog."""
    classification = root / "server/src/database/classification.rs"
    if not classification.exists():
        return []
    text = classification.read_text()
    owned = set(re.findall(r'table\(\s*"\w+",\s*"(\w+)",\s*TenantOwned\b', text))
    owned.update(re.findall(r'(?:audit|tombstone)\(\s*"\w+",\s*"(\w+)"', text))
    rooted = set()
    migrations = root / "server/migrations"
    for path in sorted(migrations.glob("*/*.rs")):
        source = path.read_text()
        if STATE_ONLY.search(source):
            continue
        for operation in source.split("Operation::")[1:]:
            rename = re.match(r'RenameTable\s*\{\s*old_name:\s*"(\w+)"[^,]*,\s*new_name:\s*"(\w+)"', operation)
            if rename and rename[1] in rooted:
                rooted.add(rename[2])
            table = re.match(r'(?:CreateTable\s*\{\s*name|AddConstraintDefinition\s*\{\s*table):\s*"(\w+)"', operation)
            if not table:
                continue
            for key in re.findall(r"Constraint::ForeignKey\s*\{([^}]+)\}", operation):
                if (
                    re.search(r'\bcolumns:\s*vec!\[\s*"tenant"\.(?:into|to_owned)\(\),?\s*\]', key)
                    and re.search(r'referenced_table:\s*"tenants"', key)
                    and re.search(r'referenced_columns:\s*vec!\[\s*"name"\.(?:into|to_owned)\(\),?\s*\]', key)
                ):
                    rooted.add(table[1])
    # Historical migrations also supplied foreign keys as forward SQL assets.
    for path in migrations.glob("*/sql/forward/*.sql"):
        rooted.update(re.findall(
            r"ALTER TABLE (?:public\.)?(\w+)\s+ADD CONSTRAINT \w+ FOREIGN KEY \(tenant\) REFERENCES (?:public\.)?tenants\(name\)",
            path.read_text(),
        ))
    return [f"{name}: missing tenant foreign key to tenants(name)" for name in sorted(owned - rooted)]


def check_migrations_test(root, graph, by_app):
    """Reject merge-colliding global literal pins in migrations.rs (ADR 0265)."""
    path = root / MIGRATIONS_TEST
    if not path.exists():
        return []
    text, errors = path.read_text(), []
    for app, name in re.findall(r'assert_eq!\(head\("(\w+)"\),\s*\["([^"]+)"\]\);', text):
        errors.append(
            f'{MIGRATIONS_TEST}: do not pin literal head("{app}") == "{name}"; '
            "assert single linear heads per app structurally (ADR 0265)"
        )
    for count in re.findall(
        r"assert_eq!\(\s*migrations\s*\.iter\(\)\s*\.filter\(\|migration\| migration\.state_only\)\s*\.count\(\),\s*(\d+)\s*,?\s*\)",
        text,
    ):
        errors.append(
            f"{MIGRATIONS_TEST}: do not pin an exact state_only count ({count}); "
            "use a floor (>=) and structural migration invariants (ADR 0265)"
        )
    for probe in re.findall(r'get_migration\("execution",\s*"(\d{4})_policy_probe"\)', text):
        errors.append(
            f"{MIGRATIONS_TEST}: do not hardcode {probe}_policy_probe; "
            "derive the next execution migration number dynamically (ADR 0265)"
        )
    for probe in re.findall(r'migrations/marketplace/(\d{4})_reversible_probe\.rs', text):
        errors.append(
            f"{MIGRATIONS_TEST}: do not hardcode {probe}_reversible_probe; "
            "derive the next marketplace migration number dynamically (ADR 0265)"
        )
    return errors


# Pre-existing duplicate ADR filenames predating ADR 0264 (frozen; no new collisions allowed).
LEGACY_DUPLICATE_ADR_FILES = frozenset({
    "0010-loaded-capabilities-are-native-tools.md",
    "0010-staged-context-recovery.md",
    "0010-tool-batches-share-one-authority-lease.md",
    "0014-inference-progress-is-stored-apart-from-the-event-journal.md",
    "0014-load-state-source-follows-exposure-policy.md",
    "0021-gcip-auth-helper-proxied-at-the-edge.md",
    "0021-tenant-administrators-are-a-policy-permission.md",
    "0083-aidash-accounts-share-authentication-while-product-authority-stays-local.md",
    "0083-chatgpt-native-turns-do-not-retain-provider-reasoning.md",
    "0083-home-recovery-ledger-loss-preserves-the-never-rewind-guarantee.md",
    "0083-node-deletion-is-recoverable-and-releases-capacity-before-purge.md",
    "0083-research-journals-retain-content-addressed-references-and-purges-remove-the-owned-bytes.md",
    "0084-default-compaction-bindings-cut-over-with-the-undeployed-schema.md",
    "0084-linked-sign-in-methods-retain-their-own-authority.md",
    "0084-normal-deployment-key-rollover-is-proven-by-the-currently-trusted-key.md",
    "0085-live-preview-pods-use-the-execution-pod-time-meter-until-they-stop.md",
    "0085-product-sessions-have-local-logout-and-online-revocation-checks.md",
    "0085-shadow-approval-observation-is-independent-of-auto-enforcement.md",
    "0086-context-selection-uses-bounded-noul-candidates-and-explicit-enforcement.md",
    "0086-identity-links-and-upstream-disablement-have-separate-scopes.md",
    "0095-catalog-approval-restrictions-name-the-direct-user-and-never-deny.md",
    "0095-cloud-tenant-secret-calls-pass-an-in-cluster-gateway-and-a-separate-broker-identity.md",
    "0095-referenced-file-versions-are-retained-by-hold-not-copied.md",
    "0096-a-catalog-approval-request-grants-its-requester-nothing.md",
    "0096-on-cloud-a-tenant-secrets-hosts-are-sealed-with-its-value.md",
    "0102-a-deployment-administrators-role-grants-no-tenant-content-authority.md",
    "0102-a-run-starts-only-once-its-compaction-decider-is-approved.md",
    "0108-image-retrieval-uses-versioned-pointers.md",
    "0108-thread-attachments-reach-a-model-only-when-its-agent-selects-them.md",
    "0137-a-scratch-space-reaches-its-external-services-through-its-proxy.md",
    "0137-the-data-protection-level-is-what-aidash-asks-of-openrouter.md",
    "0151-each-transaction-participant-receives-only-its-own-part.md",
    "0151-the-tenant-configurator-acts-with-its-tenant-administrators-full-authority.md",
    "0152-oauth-connections-for-external-services-and-http-tools.md",
    "0152-tenant-work-shares-database-connections-during-a-shortage.md",
    "0169-agents-can-read-worksheets-by-cell-range-or-printed-page.md",
    "0169-reply-room-and-provider-output.md",
    "0187-aidash-agents-call-external-harnesses-over-acp.md",
    "0187-preinstalled-tools-reach-outside-and-only-their-effects-need-approval.md",
    "0188-a-preinstalled-tool-asks-for-sign-in-only-when-a-call-is-refused.md",
    "0188-exposure-changes-are-appended-in-the-conversation-not-in-the-request-head.md",
    "0195-a-waiting-conductor-wakes-only-for-its-tasks.md",
    "0195-space-base-staging-counts-as-a-runner-observation.md",
    "0195-telemetry-leaves-through-otlp.md",
    "0196-built-in-memory-learns-from-versioned-sources-and-shares-facts-within-a-node.md",
    "0196-outside-failures-are-typed-not-flattened.md",
    "0201-scope-conductor-discovery-to-the-searching-run.md",
    "0201-the-server-receives-plan-connection-callbacks-on-its-own-loopback.md",
    "0202-native-keeps-the-run-message-summary-after-history.md",
    "0202-system-declarations-follow-the-running-build.md",
})


def check_adr_numbers(root):
    """Forbid new duplicate 4-digit ADR numbers across docs/adr/ (ADR 0264)."""
    adr_dir = root / "docs" / "adr"
    if not adr_dir.is_dir():
        return []
    by_number = {}
    for entry in sorted(adr_dir.glob("*.md")):
        match = re.match(r"^(\d{4})-", entry.name)
        if match:
            by_number.setdefault(match.group(1), []).append(entry.name)
    errors = []
    for number, names in sorted(by_number.items()):
        if len(names) > 1 and not all(name in LEGACY_DUPLICATE_ADR_FILES for name in names):
            errors.append(
                f"docs/adr/: duplicate ADR number {number} ({', '.join(names)}); "
                "allocate a unique 4-digit ADR number"
            )
    return errors


# AGENTS.md: domain, application and harness must not depend on runtime,
# integrations, server, Reinhardt, Axum, SQLx, SeaORM or reqwest; application
# and domain must not depend on harness.
OUTER = ("aidash-runtime", "aidash-integrations", "aidash-server")
FRAMEWORKS = ("reinhardt", "axum", "sqlx", "sea-orm", "sea_orm", "reqwest")
FORBIDDEN = {
    "aidash-domain": OUTER + ("aidash-harness",),
    "aidash-application": OUTER + ("aidash-harness",),
    "aidash-harness": OUTER,
}
# ADR 0236: the crates the server and the Runner share stay small.
RUNNER_SHARED_DEPENDENCIES = {
    "aidash-runner-protocol": {"serde", "serde_json", "uuid", "thiserror"},
    "aidash-runner-proof": {"aidash-runner-protocol", "sha2", "hmac", "serde_json"},
}


def _manifest_dependencies(data):
    """The names a manifest needs in every build. Optional and dev ones may be left out of another workspace's lock."""
    tables = [data.get(kind, {}) for kind in ("dependencies", "build-dependencies")]
    for target in data.get("target", {}).values():
        tables += [target.get(kind, {}) for kind in ("dependencies", "build-dependencies")]
    return {
        (key, isinstance(spec, dict) and bool(spec.get("workspace")), spec.get("package") if isinstance(spec, dict) else None)
        for table in tables
        for key, spec in table.items()
        if not (isinstance(spec, dict) and spec.get("optional"))
    }


def check_cargo_locks(root):
    """A crate that several workspaces build by path needs its dependencies in the lock file of each one."""
    manifests = {}
    for name in tracked(root, "*Cargo.toml"):
        data = tomllib.loads((root / name).read_text())
        if package := data.get("package", {}).get("name"):
            manifests.setdefault(package, []).append((name, data))
    errors = []
    for lock in tracked(root, "*Cargo.lock"):
        for package in tomllib.loads((root / lock).read_text()).get("package", []):
            found = manifests.get(package["name"], [])
            if "source" in package or len(found) != 1:
                continue
            [(name, data)] = found
            locked = {entry.split()[0] for entry in package.get("dependencies", [])}
            aliases = {}
            directory = (root / name).parent
            workspace = data["package"].get("workspace")
            # Cargo uses an explicit package.workspace before walking up from
            # the manifest's own directory (which may itself be a workspace).
            if workspace is not None:
                candidates = ((directory / workspace).resolve(),)
            else:
                candidates = (directory, *directory.parents)
            for parent in candidates:
                # Resolve both sides: the root may itself be reached through a symlink.
                if not parent.resolve().is_relative_to(root.resolve()):
                    break
                shared = parent / "Cargo.toml"
                if shared.exists() and "workspace" in (table := tomllib.loads(shared.read_text())):
                    aliases = table["workspace"].get("dependencies", {})
                    break
            for key, inherited, real in sorted(_manifest_dependencies(data), key=lambda entry: entry[0]):
                if inherited and isinstance(aliases.get(key), dict):
                    real = aliases[key].get("package")
                if (real or key) not in locked:
                    errors.append(
                        f"{lock}: {package['name']} needs {real or key} ({name}); run `cargo metadata` in "
                        f"{pathlib.PurePath(lock).parent} and commit the lock file"
                    )
    return errors


def dependencies_of(manifest, workspace):
    """Every package a manifest names, across normal, dev, build and target tables."""
    data = tomllib.loads(manifest.read_text())
    tables = [data.get(kind, {}) for kind in ("dependencies", "dev-dependencies", "build-dependencies")]
    for target in data.get("target", {}).values():
        tables += [target.get(kind, {}) for kind in ("dependencies", "dev-dependencies", "build-dependencies")]
    names = set()
    for table in tables:
        for key, spec in table.items():
            if isinstance(spec, dict) and spec.get("workspace"):
                spec = workspace.get(key, spec)
            names.add(spec.get("package", key) if isinstance(spec, dict) else key)
    return data.get("package", {}).get("name"), names


def forbidden(package, banned, frameworks):
    return package in banned or any(
        package == framework or package.startswith(framework + "-") for framework in frameworks
    )


def check_boundaries(root):
    root_manifest = root / "Cargo.toml"
    root_data = tomllib.loads(root_manifest.read_text()) if root_manifest.exists() else {}
    workspace = root_data.get("workspace", {}).get("dependencies", {})
    graph = {}
    for manifest in [*sorted((root / "crates").glob("*/Cargo.toml")), root / "server" / "Cargo.toml"]:
        if manifest.exists():
            name, names = dependencies_of(manifest, workspace)
            graph[name] = names
    errors = []
    for crate, allowed in RUNNER_SHARED_DEPENDENCIES.items():
        for dependency in sorted(graph.get(crate, set()) - allowed):
            errors.append(f"{crate} must not depend on {dependency} (ADR 0236)")
    rules = {name: (banned, FRAMEWORKS) for name, banned in FORBIDDEN.items()}
    runner = root / "runner"
    manifest = runner / "Cargo.toml"
    data = tomllib.loads(manifest.read_text()) if manifest.exists() else {}
    shared = data.get("workspace", {}).get("dependencies", {})
    restricted = {
        "aidash-pod-helper": ("kube", "k8s-openapi", "axum", "hyper", "reqwest"),
        "aidash-node-guard": ("axum", "kube"),
    }
    for manifest in sorted((runner / "crates").glob("*/Cargo.toml")):
        name, names = dependencies_of(manifest, shared)
        if name in graph:
            errors.append(f"{manifest}: duplicate workspace package {name}")
            continue
        graph[name] = names
        rules[name] = (
            OUTER + ("aidash-domain", "aidash-application", "aidash-harness"),
            ("reinhardt", "sqlx", "sea-orm", "sea_orm") + restricted.get(name, ()),
        )
    for crate, (banned, frameworks) in rules.items():
        # Walk the workspace crates this one reaches, so a path through
        # another workspace crate counts too.
        stack, seen = [(crate, [crate])], {crate}
        while stack:
            current, path = stack.pop()
            for dependency in sorted(graph.get(current, ())):
                if forbidden(dependency, banned, frameworks):
                    errors.append(
                        f"{crate} must not depend on {dependency} (AGENTS.md crate boundaries): "
                        + " -> ".join([*path, dependency])
                    )
                elif dependency in graph and dependency not in seen:
                    seen.add(dependency)
                    stack.append((dependency, [*path, dependency]))
    return errors


def tracked(root, *pathspecs):
    output = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "--", *pathspecs], check=True, capture_output=True
    ).stdout
    return [name for name in output.decode().split("\0") if name]


MODEL = re.compile(r"^\s*#\[(?:reinhardt::)?model(?:_config)?\b")
MODEL_FIELD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?((?:r#)?\w+)\s*:(?!:)")


def check_model_fields(root):
    """Require explicit Reinhardt attributes, including on private and nullable fields."""
    errors = []
    for name in tracked(root, "server/src/*.rs", "enterprise/*/src/*.rs", "crates/*/src/*.rs"):
        source = (root / name).read_text()
        if "model" not in source:
            continue
        in_model = annotated = False
        for number, line in enumerate(source.splitlines(), 1):
            if MODEL.match(line):
                in_model, annotated = True, False
            elif in_model:
                if line.strip().startswith("}"):
                    in_model = False
                elif re.match(r"^\s*#\[(?:field|rel)\b", line):
                    annotated = True
                elif field := MODEL_FIELD.match(line):
                    if field[1].removeprefix("r#") == "build":
                        errors.append(f"{name}:{number}: {field[1]} conflicts with the generated build() method")
                    if not annotated:
                        errors.append(f"{name}:{number}: annotate {field[1]} with #[field] or #[rel]")
                    annotated = False
    return errors


def check_mod_rs(root):
    return [
        f"{name}: use module.rs with a sibling module/ directory, not module/mod.rs (AGENTS.md)"
        for name in tracked(root)
        if name.endswith(".rs") and name.rsplit("/", 1)[-1] == "mod.rs"
    ]


ROUTE_FILE = "server/src/apps/workspaces/urls.rs"
ENDPOINT = re.compile(r"^\s*\.endpoint\((.*)\)\s*$")
GUARD = re.compile(r"^\s*\.with_route_middleware\(")


def check_route_middleware(root):
    """Every workspaces route carries the boundary its neighbours carry.

    `ServerRouter::with_route_middleware` attaches to the last registered route
    only, so inserting a new `.endpoint(...)` before an existing middleware line
    silently leaves the earlier route without a boundary.
    """
    path = root / ROUTE_FILE
    if not path.exists():
        return []
    errors, pending = [], None
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if GUARD.match(line):
            pending = None
        elif found := ENDPOINT.match(line):
            if pending:
                errors.append(
                    f"{ROUTE_FILE}:{pending[0]}: {pending[1]} has no "
                    f".with_route_middleware before {found.group(1)}; the builder guards only the last route"
                )
            pending = (number, found.group(1))
    if pending:
        errors.append(
            f"{ROUTE_FILE}:{pending[0]}: {pending[1]} has no .with_route_middleware; the builder guards only the last route"
        )
    return errors


def check_clippy_alignment(root):
    community, enterprise = root / "clippy.toml", root / "enterprise" / "clippy.toml"
    if not enterprise.exists() or community.read_bytes() == enterprise.read_bytes():
        return []
    return ["enterprise/clippy.toml differs from clippy.toml; both workspaces share one clippy policy"]


MARKER = re.compile(r"\b(TODO|FIXME|HACK|WORKAROUND|XXX)\b")
ISSUE = re.compile(r"#\d+")
# Prose, generated or vendored files, and this checker's own definitions.
MARKER_EXCLUDES = [
    ":!*.md",
    ":!**/generated/**",
    ":!openapi/**",
    ":!third_party/**",
    ":!**/vendor/**",
    ":!**/*.lock",
    ":!**/package-lock.json",
    ":!scripts/static_checks.py",
    ":!scripts/test_static_checks.py",
]


def check_markers(root):
    result = subprocess.run(
        ["git", "-C", str(root), "grep", "-I", "-n", "-w", "-E", MARKER.pattern.replace(r"\b", ""), "--", ".", *MARKER_EXCLUDES],
        capture_output=True,
        text=True,
    )
    if result.returncode not in (0, 1):
        raise SystemExit(result.stderr)
    return [
        f"{line}\n    a {MARKER.search(line.split(':', 2)[-1]).group(1)} marker needs an Issue number on the same line, such as TODO(#123)"
        for line in result.stdout.splitlines()
        if MARKER.search(line.split(":", 2)[-1]) and not ISSUE.search(line.split(":", 2)[-1])
    ]


def check_runner_codes(root):
    """Every Runner refusal must have a typed wire mapping (ADR 0236)."""
    contract = root / "crates/aidash-runner-protocol/src/error.rs"
    mapping = dict(re.findall(r'"([a-z_0-9]+)"\s*=> Self::(\w+)', contract.read_text()))
    errors = []
    source = root / "runner/crates/aidash-runner/src"
    for path in sorted(source.rglob("*.rs")):
        text = path.read_text()
        for match in re.finditer(r'\bfail\(\s*"([^"]+)"', text):
            if match[1] not in mapping:
                line = text.count("\n", 0, match.start()) + 1
                errors.append(f"{path.relative_to(root)}:{line}: classify the Runner code {match[1]}")
        for match in re.finditer(r'\b(?:Code|ExecutionPodErrorCode)::(\w+)', text):
            variant = match[1]
            if variant not in mapping.values():
                line = text.count("\n", 0, match.start()) + 1
                errors.append(f"{path.relative_to(root)}:{line}: classify the Runner code {variant}")
    return errors


# `Failure` turns a status and a code into a reply. The Space Base transfer speaks
# tus 1.0, which defines its own statuses and whose client reads no body.
RUNNER_REFUSAL_MODULE = "refusal.rs"
RUNNER_TUS_TRANSFER = ("base_transfer.rs", re.compile(r"\bfn\s+transfer\b[^{]*"))
RUNNER_REFUSAL_STATUS = re.compile(r"(?:(\w+)\(\s*)?(?<!\w)StatusCode::([A-Z_]+|from_u16|try_from)\b")
RUNNER_REFUSAL_BUILDERS = {"refusal", "new", "access_refused"}
# Python and `http` name some 4xx differently, so whatever is not one of these is an error.
SUCCESS_STATUSES = {status.name for status in HTTPStatus if status < 400}


def check_runner_refusals(root):
    """A Runner 4xx or 5xx is a refusal with a code; the server reads nothing else (#2197)."""
    def tus(name, code):
        """The span of the tus transfer in this file, which may answer a bare status."""
        found = RUNNER_TUS_TRANSFER[1].search(code) if name == f"{RUNNER_SOURCES}/{RUNNER_TUS_TRANSFER[0]}" else None
        return range(found.start(), _bracketed(code, found.end())[0]) if found else range(0)

    return [
        f"{name}:{code.count(chr(10), 0, match.start()) + 1}: "
        f"answer {match[2]} through refusal(status, code, message), so that the server can read why"
        for name, _, code in _runner_production_sources(root) if name != f"{RUNNER_SOURCES}/{RUNNER_REFUSAL_MODULE}"
        for allowed in [tus(name, code)]
        for match in RUNNER_REFUSAL_STATUS.finditer(code)
        if match.start() not in allowed and match[2] not in SUCCESS_STATUSES and match[1] not in RUNNER_REFUSAL_BUILDERS
    ]


OBSERVATIONS = "crates/aidash-domain/src/scratch/lifecycle/observation.rs"


RUNNER_SOURCES = "runner/crates/aidash-runner/src"
OBSERVATION_EVENT = re.compile(r"(?<!->)(?<!->\s)(?<!for\s)(?<!impl\s)(?<!struct\s)\bObservationEvent\s*\{")
OBSERVATION_EVENT_KIND = re.compile(r'\bkind\s*:\s*(?:String::from\(\s*)?"([^"]*)"')
# The alternative consumes a quote in a character literal, so it opens no string.
RUST_STRING = re.compile(r"""'"'|"((?:[^"\\]|\\.)*)\"""", re.S)


def _runner_production_sources(root):
    """(path, source, source without strings) of the Runner, without comments and test items."""
    for name, path in rust_files_under(root, RUNNER_SOURCES):
        if not is_test_rs(name):
            yield (name, *_strip_test_items(*_scan_rust_lex(path.read_text())))


def check_observation_kinds(root):
    """Every Runner observation kind has a row in the server's transition table (ADR 0217)."""
    source = (root / OBSERVATIONS).read_text()
    listed = re.search(r"OBSERVATION_KINDS: &\[&str\] = &\[(.*?)\];", source, re.S)
    known = set(re.findall(r'"([a-z_]+)"', listed.group(1))) if listed else set()
    errors, events = [], 0
    for name, text, code in _runner_production_sources(root):
        for match in OBSERVATION_EVENT.finditer(code):
            events += 1
            depth, end = 1, match.end()
            while end < len(code) and depth:
                depth += {"{": 1, "}": -1}.get(code[end], 0)
                end += 1
            where = f"{name}:{code.count(chr(10), 0, match.start()) + 1}"
            kind = OBSERVATION_EVENT_KIND.search(text, match.end(), end)
            if kind is None:
                errors.append(f"{where}: write the observation kind as a string literal, so this check can read it")
            elif kind[1] not in known:
                errors.append(
                    f"{where}: add the observation kind {kind[1]!r} to OBSERVATION_KINDS "
                    f"and the transition table in {OBSERVATIONS}"
                )
    if not events:
        errors.append(f"{RUNNER_SOURCES}: no ObservationEvent found; update this check to where the Runner emits them")
    return errors


# The Runner is stateless for Task Pods and Task Layers (ADR 0217): its journal
# keeps no placement, claim, incarnation, storage binding, purge record or base
# update deadline. The server sends the placement; Kubernetes holds the rest.
TASK_POD_STATE = {
    "placement.json", "storage.json", "claim.json", "retired.json", "incarnation",
    "waiting-release", "base_deadline", "base_update_uid", "base_update_since",
}
# The execution controller keeps the stop proof of a sandbox here. The Task Pod
# modules must not read it as the state of a Task Pod or a Task Layer.
EXECUTION_STATE = "execution-v2-spaces"
TASK_POD_MODULES = re.compile(rf"{RUNNER_SOURCES}/task_pods(?:\.rs|/.*)")


def check_runner_task_pod_state(root):
    """The Runner journal holds operations only; no Task Pod or Task Layer state (ADR 0217)."""
    errors = []
    for name, text, _ in _runner_production_sources(root):
        forbidden = TASK_POD_STATE | ({EXECUTION_STATE} if TASK_POD_MODULES.fullmatch(name) else set())
        for match in RUST_STRING.finditer(text):
            for found in sorted(forbidden.intersection((match[1] or "").split("/"))):
                errors.append(
                    f"{name}:{text.count(chr(10), 0, match.start()) + 1}: do not keep {found!r} in the Runner journal; "
                    "report a Runner observation or read the server's values and the Kubernetes labels (ADR 0217)"
                )
    return errors


RUNNER_ROUTER = f"{RUNNER_SOURCES}/lib.rs"
AXUM_ROUTE = re.compile(r"\.\s*(route|nest|nest_service|route_service)\s*\(")
AXUM_METHOD = re.compile(r"\b(any|get|post|put|patch|delete|head|options|trace|connect)\s*\(")
METHOD_FILTER = re.compile(r"\bMethodFilter::(\w+)")
AXUM_FALLBACK = re.compile(r"\.\s*(fallback\w*|method_not_allowed_fallback)\s*\((?!\s*dispatch\b)\s*(\|\|)?")
CHAINED_CALL = re.compile(r"\s*\.\s*(\w+)\s*\(")


def _bracketed(code, start):
    """The end of the bracket that opens at `start`, and the offsets of its top-level commas."""
    depth, commas = 0, []
    for at in range(start, len(code)):
        if code[at] in "([{":
            depth += 1
        elif code[at] in ")]}":
            depth -= 1
            if not depth:
                return at, commas
        elif code[at] == "," and depth == 1:
            commas.append(at)
    return len(code), commas


def _definition(code, name):
    """The `let`, `fn` or macro called `name`, or an empty string."""
    found = re.search(rf"\blet\s+{name}\s*=[^;]*|\b(?:fn\s+|macro_rules!\s*){name}\b[^{{]*", code)
    if not found:
        return ""
    if found[0].startswith("let"):
        return found[0]
    return code[found.start():_bracketed(code, found.end())[0]]


def _route_paths(text, code, start, end):
    """The paths of a route: a literal, or the literals the enclosing loop runs over."""
    literal = RUST_STRING.fullmatch(text[start:end].strip())
    if literal:
        return [literal[1]]
    name = re.escape(code[start:end].strip())
    loops = list(re.finditer(rf"\bfor\s+{name}\s+in\s+\[", code[:start])) if name else []
    if not loops:
        return []
    first = loops[-1].end() - 1
    return [found[1] for found in RUST_STRING.finditer(text[first:_bracketed(code, first)[0]])]


def _chained_methods(code, start):
    """The methods chained to the call whose bracket opens at `start`, with repetitions."""
    methods, at = [], _bracketed(code, start)[0] + 1
    while call := CHAINED_CALL.match(code, at):
        if AXUM_METHOD.match(code, call.start(1)):
            methods.append(call[1])
        at = _bracketed(code, call.end() - 1)[0] + 1
    return methods


def _route_methods(code, handler):
    """The methods a method router serves, with repetitions: axum merges them without a word."""
    call = re.match(r"(\w+)\s*!?\s*\(", handler)
    if not call:
        return []
    chained = _chained_methods(handler, call.end() - 1)
    if AXUM_METHOD.match(handler):
        return [call[1], *chained]
    if call[1] == "on":
        end = _bracketed(handler, call.end() - 1)[0]
        filters = METHOD_FILTER.findall(handler[:end])
        if not filters:
            argument = re.match(r"on\s*\(\s*(\w+)", handler)
            filters = METHOD_FILTER.findall(_definition(code, argument[1])) if argument else []
        return [*(name.lower() for name in filters), *chained]
    # A helper such as `task_call!(stop)` names its methods in its definition.
    definition = _definition(code, call[1])
    found = AXUM_METHOD.search(definition)
    return [found[1], *_chained_methods(definition, found.end() - 1), *chained] if found else []


def check_runner_routes(root):
    """Every Runner route is typed and names its path, and each method and path is registered once (#2119).

    A catch-all route answers for a path that no handler knows, and an untyped
    `dispatch` behind it reads the request by hand. Neither may come back.
    axum merges `any` with a specific method on one path without a word, so a
    second registration replaced the 6 MiB body limit of /v2/document-jobs."""
    errors, served = [], {}
    for name, text, code in _runner_production_sources(root):
        # Other modules may name a function of their own `dispatch`.
        if name == RUNNER_ROUTER or AXUM_ROUTE.search(code):
            for match in re.finditer(r"\bdispatch\b", code):
                errors.append(f"{name}:{code.count(chr(10), 0, match.start()) + 1}: "
                              "give the route a typed handler instead of an untyped dispatch (#2119)")
        for match in AXUM_FALLBACK.finditer(code):
            if match[1] != "fallback" or not match[2]:
                errors.append(f"{name}:{code.count(chr(10), 0, match.start()) + 1}: "
                              "a fallback reads no request: give the path a route with a typed handler (#2119)")
        for match in AXUM_ROUTE.finditer(code):
            where = f"{name}:{code.count(chr(10), 0, match.start()) + 1}"
            end, commas = _bracketed(code, match.end() - 1)
            paths = _route_paths(text, code, match.end(), commas[0]) if commas else []
            methods = _route_methods(code, code[commas[0] + 1:end].strip()) if commas else []
            if match[1] != "route" or not paths or not methods:
                errors.append(f"{where}: register with .route(\"/path\", method(handler)), so this check can read it")
                continue
            for path in paths:
                shape = re.sub(r"\{\w+\}", "{}", path)
                if "{*" in path:
                    errors.append(f"{where}: name each path instead of the catch-all {path} (#2119)")
                known = served.setdefault(shape, {})
                for method in sorted(methods):
                    first = known.get(method) or known.get("any") or (method == "any" and next(iter(known.values()), None))
                    if first:
                        errors.append(f"{where}: {method} {path} is already registered at {first}")
                    known.setdefault(method, where)
    if not served:
        errors.append(f"{RUNNER_SOURCES}: no route found; update this check to where the Runner registers them")
    return errors


# The server writes Task Layer, Task Pod and checkpoint state only through the
# seam that runs the domain machines (ADR 0217): it loads the slot, calls
# `lifecycle::next` and stores the result with the commands in one
# transaction. A write anywhere else bypasses the machine's guards.
LIFECYCLE_SEAM = "server/src/apps/execution/repositories/task_pods/lifecycle.rs"
TASK_POD_REPOSITORY = "server/src/apps/execution/repositories/task_pods"
STATE_TABLES = ("execution_task_layers", "execution_task_pods", "execution_layer_checkpoints")
STATE_COLUMNS = (
    "state", "purpose", "outcome", "task_ended", "discarded", "thread_deleted", "has_volume", "claim_uid",
    "lost", "restore", "phase", "phase_since", "warned", "storage_phase", "storage_target", "storage_held",
    "storage_clear_since", "generation", "retiring", "ready", "ready_since", "lease_expires_at", "stop_at",
    "ensured_at", "requested", "retry_at",
    # Checkpoint Tree materialization (ADR 0255 §3a): every transition goes
    # through `lifecycle::next`. The checkpoint's `retained_bytes` is left out
    # because a Task Layer column shares the name; it is only ever written
    # with the output versions listed here.
    "materialization_state", "materialization_attempts", "materialization_error_kind",
    "materialization_error_detail", "materialization_requested_at", "materialization_updated_at",
    "output_upper_manifest_version_id", "output_effective_work_version_id",
    "output_inherited_layout_version_id", "restore_uncompressed_bytes",
)
# Rows of the three models are named like this in the repository; a field of
# another struct (the storage sampler's `self.generation`) is not a row.
STATE_ASSIGNMENT = re.compile(
    r"\b(?:layer|pod|row|checkpoint|old|current|found|rows\.layer|current\.layer|found\.layer)"
    rf"\.({'|'.join(STATE_COLUMNS)})\s*=(?![=>])"
)
STATE_UPDATE_VALUE = re.compile(rf'\.value\(\s*(?:Alias::new\(\s*)?"({"|".join(STATE_COLUMNS)})"')
STATE_SQL = re.compile(
    rf"\bUPDATE\s+(?:public\.)?({'|'.join(STATE_TABLES)})\b[^;]*?\bSET\b[^;]*?\b({'|'.join(STATE_COLUMNS)})\s*=",
    re.I | re.S,
)


def _without_test_module(text):
    """Keep production items following inline or external test modules."""
    if "#[" not in text or "test" not in text:
        return text
    return _strip_test_items(*_scan_rust_lex(text))[0]


def _is_test_path(name):
    parts = pathlib.PurePosixPath(name).parts
    return "tests" in parts or name.endswith("/tests.rs")


def check_lifecycle_seam(root):
    """Only the lifecycle seam writes Task Layer, Task Pod and checkpoint state (ADR 0217)."""
    if not (root / LIFECYCLE_SEAM).is_file():
        return []
    errors = []
    hint = f"apply an Event through {LIFECYCLE_SEAM} instead (ADR 0217)"
    for name in tracked(root, "server/src/*.rs"):
        if name == LIFECYCLE_SEAM or _is_test_path(name):
            continue
        text = _without_test_module((root / name).read_text())
        if name.startswith(TASK_POD_REPOSITORY):
            for match in STATE_ASSIGNMENT.finditer(text):
                line = text.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{name}:{line}: do not set `{match.group(1)}` on a Task Layer, Task Pod or "
                    f"checkpoint row here; {hint}"
                )
        for table in STATE_TABLES:
            for match in re.finditer(rf'\.table\(\s*(?:Alias::new\(\s*)?"{table}"', text):
                # A Reinhardt Query update names its table and then its values.
                window = text[match.end() : match.end() + 1200].split(".to_string(", 1)[0]
                for value in STATE_UPDATE_VALUE.finditer(window):
                    line = text.count("\n", 0, match.end() + value.start()) + 1
                    errors.append(f"{name}:{line}: do not update `{table}.{value.group(1)}` here; {hint}")
        for match in STATE_SQL.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            errors.append(f"{name}:{line}: do not update `{match.group(1)}.{match.group(2)}` in SQL; {hint}")
    return errors


def _rust_function(text, name):
    """The whole of a rustfmt-formatted function, or an empty string."""
    found = re.search(rf"(?ms)^([ \t]*)[^\n]*?\bfn {name}\b.*?^\1}}", text)
    return found[0] if found else ""


RUNNER_PROTOCOL = "crates/aidash-runner-protocol"
RUNNER_PROOF = "crates/aidash-runner-proof"


def check_runner_identity(root):
    """Rotated proxy credentials must not cause command conflicts on resend (#1822), and every
    signer and verifier shares one proof over the canonical wire (#2117)."""
    errors = []
    contract = f"{RUNNER_PROTOCOL}/src/canonical.rs"
    text = (root / contract).read_text()
    if not re.search(r'excluding\(\s*\w+,\s*"proxy_credential",\s*true\s*\)', _rust_function(text, "request_wire")):
        errors.append(f"{contract}: exclude proxy_credential from request_wire (#1822)")
    proof = f"{RUNNER_PROOF}/src/lib.rs"
    text = (root / proof).read_text()
    for function, called in (
        ("request_identity", "request_wire"),
        ("allocation_digest", "allocation_wire"),
        ("receipt_proof", "receipt_wire"),
        ("sign_receipt", "receipt_proof"),
        ("verify_receipt", "receipt_proof"),
    ):
        if not re.search(rf"\b{called}\(", _rust_function(text, function)):
            errors.append(f"{proof}: compute {function} over {called} (#1822, #2117)")
    runner, helper = "runner/crates/aidash-runner/src", "runner/crates/aidash-pod-helper/src"
    for name, function, shared, call in (
        (f"{runner}/execution_pod.rs", "accept_command", "request_identity", r"let\s+\w+\s*=\s*request_identity\("),
        (f"{runner}/execution_pod.rs", "proof", "verify_receipt", r"\bverify_receipt\("),
        (f"{runner}/guest.rs", "python_cell", "request_identity", r"let\s+\w+\s*=\s*request_identity\("),
        (f"{helper}/supervise.rs", "sign", "sign_receipt", r"\bsign_receipt\("),
    ):
        text = (root / name).read_text()
        imported = re.search(rf"\buse aidash_runner_proof::(?:{{[^}}]*\b)?{shared}\b", text)
        if not imported or not re.search(call, _rust_function(text, function)):
            errors.append(f"{name}: use aidash_runner_proof::{shared} in {function} (#1822, #2117)")
    return errors


PROOF_FUNCTION = re.compile(r"\bfn\s+(sign_receipt|verify_receipt|hmac_sha256|allocation_digest|request_identity)\s*[<(]")


def check_runner_proof_boundary(root):
    """Receipt proofs and wire digests have one implementation (#2117); re-exports are fine."""
    errors = []
    for name in tracked(root, "*.rs"):
        if name.startswith(f"{RUNNER_PROOF}/src/"):
            continue
        text = (root / name).read_text()
        if not PROOF_FUNCTION.search(text):
            continue
        for found in PROOF_FUNCTION.finditer(_scan_rust_lex(text)[1]):
            line = text.count("\n", 0, found.start()) + 1
            errors.append(f"{name}:{line}: call aidash_runner_proof::{found[1]} instead of defining it again (ADR 0236)"
                          if found[1] != "hmac_sha256" else
                          f"{name}:{line}: sign and verify through aidash_runner_proof, not a hand-written HMAC (ADR 0236)")
    return errors


def check_shared_manifests(root):
    """Crates that several workspaces and images build by path cannot inherit from one of them (#2117)."""
    errors = []
    for crate in (RUNNER_PROTOCOL, RUNNER_PROOF):
        name = f"{crate}/Cargo.toml"
        stack = [((), tomllib.loads((root / name).read_text()))]
        while stack:
            path, table = stack.pop()
            for key, value in table.items():
                if key == "workspace":
                    where = ".".join(path) or "the top level"
                    errors.append(f"{name}: write the value out instead of using `workspace` at {where} (ADR 0236)")
                elif isinstance(value, dict):
                    stack.append(((*path, key), value))
    return errors


RUNNER_DOCKERFILES = ("runner/Dockerfile", "runner/control.Dockerfile", "runner/acp.Dockerfile")


def _docker_stages(text):
    """Yield each build stage as its (instruction, arguments) pairs, without comments."""
    lines = [line for line in text.splitlines() if not line.lstrip().startswith("#")]
    stage = []
    for line in "\n".join(lines).replace("\\\n", " ").splitlines():
        instruction, _, arguments = line.strip().partition(" ")
        if instruction.upper() == "FROM" and stage:
            yield stage
            stage = []
        if instruction:
            stage.append((instruction.upper(), arguments.strip()))
    if stage:
        yield stage


def _context_sources(arguments):
    """The build-context paths a COPY or ADD names, or none when it copies from another stage."""
    # Brackets are the JSON form only around quoted paths; elsewhere they are a glob.
    words = (re.sub(r'[\[\]",]', " ", arguments) if '["' in arguments else arguments).split()
    if any(word.startswith("--from=") for word in words):
        return []
    return [pathlib.PurePosixPath(word.lstrip("/")).as_posix() for word in words if not word.startswith("--")][:-1]


def check_runner_docker_manifests(root):
    """Runner images build from the Runner workspace and its shared crates, not the server manifest (#2117)."""
    errors = []
    for name in RUNNER_DOCKERFILES:
        for number, stage in enumerate(_docker_stages((root / name).read_text()), 1):
            sources = [
                source for instruction, arguments in stage if instruction in ("COPY", "ADD")
                for source in _context_sources(arguments)
            ]
            runs = [arguments for instruction, arguments in stage if instruction == "RUN"]
            # `.` and globs such as `Cargo.*` bring the root manifest along too.
            if any(source == "." or fnmatch.fnmatch("Cargo.toml", source) for source in sources):
                errors.append(f"{name}: stage {number} must not copy the root Cargo.toml (ADR 0236)")
            if any(re.search(r"\bsed\b.*\bCargo\.toml\b|(?:>|\btee\b)\s*\S*\bCargo\.toml\b", run) for run in runs):
                errors.append(f"{name}: stage {number} must not generate a Cargo.toml (ADR 0236)")
            if any(re.search(r"\bcargo\b", run) for run in runs) and (
                any("runner/Cargo.toml" in run for run in runs)
                or not {"runner", "runner/Cargo.toml"}.isdisjoint(sources)
            ):
                for crate in (RUNNER_PROTOCOL, RUNNER_PROOF):
                    if crate not in sources:
                        errors.append(f"{name}: stage {number} builds runner/Cargo.toml and must copy {crate}/")
    return errors


SERVER_DOCKERFILES = ("Dockerfile", "enterprise/Dockerfile")


def check_server_image_apps(root):
    """Every image that starts the server carries the built-in apps, without which it creates no Tenant."""
    errors = []
    for name in SERVER_DOCKERFILES:
        servers = [
            stage for stage in _docker_stages((root / name).read_text()) if ("ENTRYPOINT", '["aidash"]') in stage
        ]
        if not servers:
            errors.append(f"{name}: no stage starts `aidash`; update SERVER_DOCKERFILES")
        for stage in servers:
            if ("COPY", "apps /app/apps") not in stage:
                errors.append(f"{name}: `{' '.join(stage[0])}` starts the server and must `COPY apps /app/apps`")
    return errors


# The admission probe has one of two names, by the age of the selected sandbox source.
PROBE_SOURCE = "runner/[ap]*robe.py"
PROBE_NAMES = {"probe.py", "admission_probe.py"}
CONTROL_SOURCES = {"runner/gvisor.json", "runner/workload_enrol.py"}
CONTROL_LINES = (
    ("COPY", "--from=control-build /build/runner/target/release/aidash-node-guard /opt/aidash/aidash-node-guard"),
    ("COPY", "--from=control-build /build/runner/target/release/aidash-runner /opt/aidash/aidash-runner"),
    ("RUN", '/opt/aidash/aidash-node-guard gvisor-installer bundle "${TARGETARCH}"'),
    ("ENTRYPOINT", '["/opt/aidash/aidash-runner"]'),
)
POD_BASE_LINES = [
    ("COPY", "--from=helper-builder /aidash-pod-helper /opt/aidash/aidash-pod-helper"),
    ("ENTRYPOINT", '["/opt/aidash/aidash-pod-helper"]'),
]


def check_runner_image_sources(root):
    """Images take existing files of the Runner and its shared crates; trusted images take no more (#2119)."""
    errors = []
    for name in ("runner/Dockerfile", "runner/control.Dockerfile"):
        for stage in _docker_stages((root / name).read_text()):
            for instruction, arguments in stage:
                if instruction not in ("COPY", "ADD"):
                    continue
                for source in _context_sources(arguments):
                    if source not in (RUNNER_PROTOCOL, RUNNER_PROOF) and source.split("/")[0] != "runner":
                        errors.append(f"{name}: do not copy {source}; use runner/ or a shared Runner crate")
                    found = {path.name for path in root.glob(source)}
                    if not found:
                        errors.append(f"{name}: {source} does not exist")
                    if source == PROBE_SOURCE and not found <= PROBE_NAMES:
                        errors.append(f"{name}: {source} also matches {sorted(found - PROBE_NAMES)}")
    name = "runner/control.Dockerfile"
    stages = {}
    for stage in _docker_stages((root / name).read_text()):
        base, _, alias = stage[0][1].partition(" AS ")
        stages[alias] = stage[1:]
        if base != "scratch" and not re.search(r"@sha256:[0-9a-f]{64}$", base):
            errors.append(f"{name}: pin the base image {base} by digest")
        if alias == "pod-base" and base != "scratch":
            errors.append(f"{name}: build pod-base from scratch")
    if stages.get("pod-base") != POD_BASE_LINES:
        errors.append(f"{name}: pod-base must hold only the static aidash-pod-helper (ADR 0235)")
    control = stages.get("control", [])
    sources = {source for instruction, arguments in control if instruction in ("COPY", "ADD")
               for source in _context_sources(arguments)}
    if sources != CONTROL_SOURCES:
        errors.append(f"{name}: control must copy exactly {sorted(CONTROL_SOURCES)} from the context, "
                      f"found {sorted(sources)} (ADR 0236)")
    for line in CONTROL_LINES:
        if line not in control:
            errors.append(f"{name}: control needs `{' '.join(line)}`")
    return errors


# The Rust Runner, Pod helper and sandbox tools replaced these Python modules.
REMOVED_RUNNER_MODULES = {
    "control", "ctl", "helper_launcher", "helper_protocol", "helper_transport", "layer_checkpoint", "mcp_bridge",
    "mcp_session", "network_canary", "network_probe", "pod_base", "prepare_helpers", "session", "system_changes",
    "task_layer", "task_pod_watch", "task_pods", "user_probe",
}
WORKFLOW_IMPORT = re.compile(r"\bfrom[ \t]+(\w+)[\w.]*[ \t]+import\b|(?<![\w.])import[ \t]+(\w[\w., \t]*)")


def check_runner_python_imports(root):
    """No Python under runner/ and no workflow step imports a module the Rust Runner replaced (#2119)."""
    found = []
    for name in tracked(root, "runner/*.py"):
        path = root / name
        if not path.is_file():
            continue
        for node in ast.walk(ast.parse(path.read_text())):
            if isinstance(node, ast.Import):
                found += [(name, node.lineno, alias.name) for alias in node.names]
            elif isinstance(node, ast.ImportFrom) and node.module:
                found.append((name, node.lineno, node.module))
    for name in tracked(root, ".github/workflows/*.yml"):
        for number, line in enumerate((root / name).read_text().splitlines(), 1):
            for match in WORKFLOW_IMPORT.finditer(line):
                modules = [match[1]] if match[1] else [part.split()[0] for part in match[2].split(",") if part.strip()]
                found += [(name, number, module) for module in modules]
    return [
        f"{name}:{line}: {module} was removed with the Python Runner; test the Rust binary instead (#2119)"
        for name, line, module in found if module.split(".")[0] in REMOVED_RUNNER_MODULES
    ]


RUNNER_FIXTURES = tuple(
    f"runner/fixtures/{name}.json" for name in ("server-requests", "runner-responses", "runner-refusals")
)
RUNNER_TESTS = "runner/crates/aidash-runner/tests"
FIXTURE_LIST = r"\b(?:requests|responses)\(\)"
# Anything but a string key, or a method that takes a position.
POSITION = r'\s*(?:\[\s*(?!")|\.\s*(?:get|get_mut|nth|remove|swap_remove)\(\s*\d)'
# Several entries share a path, so a match on it still depends on their order.
FIXTURE_BY_PATH = re.compile(r'\.\s*(?:find|filter|position)\(\s*\|[^|]*\|\s*\w+\["path"\]\s*==')
FIXTURE_BINDING = re.compile(rf"\blet\s+(?:mut\s+)?(\w+)(?:\s*:[^=;]+)?\s*=\s*&?(?:\w+::)*{FIXTURE_LIST}\s*;")


def check_runner_fixtures(root):
    """Contract fixtures are addressed by scenario ID, because a position moves when one is added (#2119)."""
    errors = []
    for name in RUNNER_FIXTURES:
        seen = set()
        for number, case in enumerate(json.loads((root / name).read_text())):
            scenario = case.get("scenario")
            if not isinstance(scenario, str) or not scenario.strip():
                errors.append(f"{name}: entry {number} ({case.get('path')}) needs a scenario ID")
            elif scenario in seen:
                errors.append(f"{name}: scenario {scenario} is not unique")
            seen.add(scenario)
    for path in sorted((root / RUNNER_TESTS).rglob("*.rs")):
        text = path.read_text()
        found = [match.start() for match in re.finditer(FIXTURE_LIST + POSITION, text)]
        for binding in FIXTURE_BINDING.finditer(text):
            # rustfmt closes the enclosing function with a brace in the first column.
            end = text.find("\n}", binding.end())
            scope = re.compile(rf"\b{binding[1]}\b{POSITION}")
            found += [match.start() for match in scope.finditer(text, binding.end(), len(text) if end < 0 else end)]
        for start in sorted(set(found)):
            line = text.count("\n", 0, start) + 1
            errors.append(f"{path.relative_to(root)}:{line}: look the fixture up by scenario ID, not by position (#2119)")
    for name in tracked(root, "*.rs"):
        text = (root / name).read_text()
        if any(fixture in text for fixture in RUNNER_FIXTURES):
            errors += [
                f"{name}:{text.count(chr(10), 0, match.start()) + 1}: "
                "look the fixture up by scenario ID, not by path (#2119)"
                for match in FIXTURE_BY_PATH.finditer(text)
            ]
    return errors


FLATTENED = re.compile(r"^\s*External\(\s*String\s*\)\s*,")


def check_flattened_errors(root):
    """An error variant that holds only text loses where a failure came from (ADR 0196)."""
    errors = []
    for name in tracked(root, "*.rs"):
        for number, line in enumerate((root / name).read_text().splitlines(), 1):
            if FLATTENED.match(line):
                errors.append(
                    f"{name}:{number}: do not add External(String); use Upstream, Internal or "
                    "Unavailable with the original error kept (ADR 0196)"
                )
    return errors


INSERT_VALUES = re.compile(r"\bvalues(?:_panic)?\(")
INSERT_EXPRESSION = re.compile(r"\bExpr::(?!value\b|val\b)(\w+)")


def check_insert_values(root):
    """`values` and `values_panic` take plain values and panic on any other expression."""
    errors = []
    for name in tracked(root, "*.rs"):
        code = (root / name).read_text()
        if "values" not in code:
            continue
        for call in INSERT_VALUES.finditer(code):
            end, _ = _bracketed(code, call.end() - 1)
            for found in INSERT_EXPRESSION.finditer(code, call.end(), end):
                number = code.count("\n", 0, found.start()) + 1
                errors.append(
                    f"{name}:{number}: `Expr::{found[1]}` panics as an insert value; "
                    "select the row with `from_subquery(Query::select().expr(..))`"
                )
    return errors


PROVENANCE = "server/src/apps/identity/repositories/visibility/provenance.rs"


def check_provenance_projection(root):
    """Both read adapters walk producer Runs for metadata only (#1603)."""
    source = (root / PROVENANCE).read_text()
    errors = []
    for match in re.finditer(r"\bRun\s*::\s*read_in\s*\(", source):
        line = source.count("\n", 0, match.start()) + 1
        errors.append(
            f"{PROVENANCE}:{line}: use the shared Run metadata query for provenance checks. "
            "Loading full Run histories can time out human answers."
        )
    return errors


DRIVE_AUTHORITY = "server/src/apps/identity/services/access/drive.rs"
DECISION_WRITER = "server/src/apps/identity/models/authorization_decisions.rs"


def check_auxiliary_audit(root):
    """Raw lease evaluations need a typed audit path and increments share the Tenant cursor."""
    errors = []
    for name in tracked(root, "server/src/*.rs", "enterprise/*/src/*.rs", "crates/*/src/*.rs"):
        source = (root / name).read_text()
        if name != DRIVE_AUTHORITY and "evaluate" in source and re.search(
            r"\blease\s*::\s*(?:\{[^}]*\b)?evaluate\b", source
        ):
            errors.append(
                f"{name}: lease::evaluate bypasses decision recording. Use lease::decide "
                "or the typed Drive check that records every refusal."
            )
        if (name != DECISION_WRITER and "authorization_decisions_sequence_seq" in source
                and re.search(r'\b(?:nextval|setval)\s*[("]', source, re.IGNORECASE)):
            errors.append(f"{name}: allocate audit positions only under the Tenant cursor lock in {DECISION_WRITER}")
    return errors


EVENT_OWNER = "server/src/apps/execution/models/event_records"
EVENT_WRITE = re.compile(
    r'\.\s*into_table\s*\(\s*(?:(?:\w+::)*Alias::new\s*\(\s*)?'
    r'(?:(?:\(\s*"public"\s*,\s*)?"(?:public\.)?events"|(?:Event|EventRecord)::table_name\s*\()'
    r'|\b(?:(?:insert|merge)\s+into|copy)\s+(?:"?public"?\.)?"?events\b'
    r"""|\bpg_get_serial_sequence\s*\(\s*'(?:"?public"?\.)?"?events"?'\s*,\s*'sequence'"""
    r'|\bupdate\s+(?:"?public"?\.)?"?events"?\s+set\s+"?sequence"?\s*='
    r'|\.table\s*\(\s*(?:Alias::new\s*\(\s*)?"events"\s*\)[^;{}]{0,500}'
    r'\.value(?:_expr)?\s*\(\s*(?:Alias::new\s*\(\s*)?"sequence"'
    r'|\b(?:Event|EventRecord)::objects\s*\(\s*\)\s*\.\s*(?:bulk_)?(?:insert|create|save|upsert)\w*\s*\('
    r'|\b7_?1_?0_?0_?3_?2_?0_?1(?:_?i(?:32|64))?\b|\bevents_sequence_seq\b'
    r'|\baidash_pending_events\b|\baidash\.event_publication\b'
    r'|\bcompletion_sequence"?\s*=\s*(?![=\s]|None\b)'
    r'|\bcompletion_sequence\s*:\s*(?:Some|Option::Some)\s*\('
    r'|\[\s*\(\s*(?:Event|EventRecord)::field_sequence\s*\(\s*\)\s*,'
    r'|\.completion_sequence\s*\(\s*(?!None\b|\s)'
    r'|\.value(?:_expr)?\s*\(\s*(?:Alias::new\s*\(\s*)?"completion_sequence"'
    r'|\bfield_completion_sequence\s*\(\s*\)\s*,',
    re.IGNORECASE,
)


def check_event_writers(root):
    """One physical owner orders all shared event writes, including activation (#1673)."""
    errors = []
    for name in tracked(root, "server/src/*.rs", "enterprise/*/src/*.rs", "crates/*/src/*.rs"):
        if name == EVENT_OWNER + "/publication.rs":
            continue
        if "/tests/" in name or name.endswith("/tests.rs"):
            continue
        source = (root / name).read_text()
        for match in EVENT_WRITE.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(
                f"{name}:{line}: publish through event_records on the caller's transaction "
                "to preserve commit order (#1673)"
            )
    return errors


# Independent sweeps and protected placement (#1734, #1746). Include complete
# modules where possible. For shared adapters check only the named functions.
APPS = "server/src/apps"
PODS = f"{APPS}/execution/repositories/task_pods"
ACTIVATION = f"{APPS}/execution/activation/repositories"
CONDUCTOR = f"{APPS}/identity/services/execution/conductor"
SWEEP_FILES = (
    *(f"{PODS}/{name}.rs" for name in (
        "events", "observations", "outbox", "lifecycle", "locked", "preservation",
        "unsaved", "pool", "wait_release", "waits", "storage/reconcile",
        "locks", "wipe", "wait_release/placement",
    )),
    f"{APPS}/execution/repositories/work_queue_signals.rs",
    f"{APPS}/execution/repositories/store/finalization.rs",
    f"{ACTIVATION}.rs", f"{ACTIVATION}/durable.rs", f"{ACTIVATION}/scheduling.rs",
    f"{CONDUCTOR}/work_queues.rs", f"{CONDUCTOR}/work_queues/judge.rs",
    f"{CONDUCTOR}/work_queues/outbox.rs", f"{CONDUCTOR}/work_queues/admission.rs",
)
SWEEP_FUNCTIONS = {
    f"{PODS}.rs": ("lock_generation", "place_locked", "retire_provisioning"),
    f"{PODS}/storage.rs": ("history",),
    f"{PODS}/stint.rs": ("pending", "pending_for", "park_pending", "start_locked"),
    f"{PODS}/fold.rs": ("complete", "complete_pending", "attempt", "record", "locked_source"),
    f"{PODS}/bases.rs": ("swap", "collect_versions"),
    f"{PODS}/inspection.rs": ("task_info",),
    f"{APPS}/execution/models/input_ledger.rs": ("locked_run", "queue_receiver", "locked_run_with"),
    f"{APPS}/identity/repositories/subnodes.rs": ("lock", "lock_for_queue", "lock_pair"),
    f"{APPS}/execution/repositories/operations/pods.rs": ("context",),
    f"{APPS}/execution/repositories/store/run_state.rs": ("claim_failure_delivery",),
    f"{APPS}/execution/repositories/store.rs": ("lease_run", "lease_run_in"),
    f"{APPS}/execution/capabilities/services/operations.rs": ("task_layer_checkpoints",),
    f"{APPS}/workspaces/repositories/scratch.rs": ("load_with_lock",),
    f"{CONDUCTOR}/teams.rs": ("lock_open_root", "root_available"),
}

# Keep offsets while separating SQL literals from Rust and comments. Match
# the behavior on this very builder, never another lock in the same statement.
RUST_TOKEN = re.compile(r'//[^\n]*|/\*.*?\*/|r(#+)".*?"\1|"(?:\\.|[^"\\])*"', re.S)
ROW_LOCK = re.compile(
    r"\.\s*(?P<orm>(?:select_)?for_update|lock_exclusive|lock_shared)\s*\(\s*\)"
    r"|\.\s*lock\s*\(\s*(?P<query>(?:[\w:]+::)?LockType\s*::\s*\w+|lock)\s*,?\s*\)"
    r"|\block_space\s*\("
)
BEHAVIOR = re.compile(
    r"\s*(?:\.\s*lock_tables\s*\([^;]*?\)\s*)?"
    r"\.\s*lock_behavior\s*\(\s*(?:[\w:]+::)?LockBehavior\s*::\s*(?:SkipLocked|Nowait)\s*,?\s*\)"
)
SQL_LOCK = re.compile(
    r"\bpg_advisory_(?:xact_)?lock(?:_shared)?\s*\("
    r"|\bFOR\s+(?:NO\s+KEY\s+UPDATE|UPDATE|KEY\s+SHARE|SHARE)\b", re.I,
)
SQL_BEHAVIOR = re.compile(
    r'(?:\s+OF\s+[\w."]+(?:\s*,\s*[\w."]+)*)?\s+(?:NOWAIT|SKIP\s+LOCKED)\b', re.I,
)


def lock_wait_errors(path, source, first_line=1):
    skipped = []
    notes = set()

    def mask(token):
        text = token.group()
        if re.fullmatch(r"// lock-wait: \S.*", text):
            notes.add(source.count("\n", 0, token.start()) + 2)
        if not text.startswith("/"):
            for match in SQL_LOCK.finditer(text):
                if not SQL_BEHAVIOR.match(text, match.end()):
                    skipped.append(token.start() + match.start())
        return re.sub(r"[^\n]", " ", text)

    rust = RUST_TOKEN.sub(mask, source)
    for match in ROW_LOCK.finditer(rust):
        if match["orm"] and re.match(r"\s*\.\s*(nowait|skip_locked)\s*\(\s*\)", rust[match.end():]):
            continue
        if match["query"] and BEHAVIOR.match(rust, match.end()):
            continue
        skipped.append(match.start())
    errors = []
    for offset in sorted(skipped):
        line = source.count("\n", 0, offset) + 1
        if line in notes:
            notes.remove(line)
            continue
        errors.append(
            f"{path}:{first_line + line - 1}: unclassified blocking lock in a sweep. "
            "Use NOWAIT for required rows, SKIP LOCKED for independent claims, "
            "or explain an intentional wait immediately above with // lock-wait: <reason>."
        )
    return errors


def check_lock_waits(root):
    paths = set(SWEEP_FILES)
    for path in (root / CONDUCTOR / "work_queues").rglob("*.rs"):
        if path.name != "receiver_contention.rs":  # test fixture that deliberately holds a lock
            paths.add(str(path.relative_to(root)))
    errors = []
    for path in sorted(paths | SWEEP_FUNCTIONS.keys()):
        if not (root / path).is_file():
            errors.append(f"{path}: update the lock-waits inventory after moving a sweep")
            continue
        source = (root / path).read_text()
        if path in paths:
            errors.extend(lock_wait_errors(path, source))
            continue
        for name in SWEEP_FUNCTIONS[path]:
            # Rustfmt aligns a function's closing brace with its declaration.
            function = re.search(
                rf"^([ \t]*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn {name}\b.*?^\1}}",
                source, re.M | re.S,
            )
            if function is None:
                errors.append(f"{path}: update lock-waits for missing {name}()")
                continue
            line = source.count("\n", 0, function.start()) + 1
            errors.extend(lock_wait_errors(path, function.group(), line))
    return errors


# A lexical guard for application code. Indirect calls (including trait
# implementations) are checked by Bounded::admit during borrowed callbacks.
CHECKOUT = re.compile(
    r"\.\s*(?:begin(?:_serializable)?|in_scope|connection(?=\s*\(\s*\))|driver|"
    r"scoped(?!\s*\(\s*\))|atomic(?:_write)?(?!\s*\(\s*async\b))\s*\("
    r"|\b(?:NativeAccess|Access|Pool|Lease)\s*::\s*begin\w*\s*\("
    r"|\bstore\s*\.\s*run\s*\("
)
CALLBACK = re.compile(
    r"(?:\.\s*(?:scoped|atomic(?:_write|_in_cell)?)\s*\(|\btransaction!\s*\()"
    r"[^;{}]*?\basync\s*(?:move\s*)?\|[^|]*\|\s*\{"
    r"|\bborrowed\s*\(\s*async\s*(?:move\s*)?\{"
)
FUNCTION = re.compile(r"\bfn\s+(\w+)\b[^;{}]*?\([^;{}]*?\)[^;{}]*?\{")
BORROW = re.compile(
    r":\s*&\s*(?:'\w+\s+)?(?:mut\s+)?(?:dyn\s+)?(?:\w+::)*"
    r"(?:TransactionExecutor|Transaction|AccessTransaction|AtomicTransaction|NativeAccess|Access|Lease)\b"
)
INDEPENDENT = re.compile(
    r"\b(begin_under_lease|begin_audit|begin_in_cell|serializable_in_cell|in_other_cell|commit_read_membership)\s*\("
)
# One protocol per owner. Keep independently committed audit and lease
# checkouts out of arbitrary application repositories.
PROTOCOLS = {
    "identity/services/access/auxiliary.rs": {"commit_batch": {"begin_audit"}},
    "identity/services/access.rs": {
        "under_lease_on": {"begin_under_lease"},
        "scoped_on_under_lease": {"begin_under_lease"},
        "scoped_subject_under_lease": {"begin_under_lease"},
        "commit_read_membership": {"begin_audit"},
        "record_registry_reads": {"commit_read_membership"},
        "write_alone": {"begin_audit"},
    },
    "identity/repositories/visibility/journals.rs": {
        "record_sources": {"commit_read_membership"},
        "record_registry_reads": {"commit_read_membership"},
    },
    "execution/repositories/context_journal.rs": {"read_journal": {"commit_read_membership"}},
    "identity/services/peer/reads.rs": {"track_discovery": {"commit_read_membership"}},
    "identity/models/tenant_administration.rs": {"record_denial": {"begin_audit"}},
    "identity/services/identity.rs": {"lock_on_copy": {"begin_in_cell", "in_other_cell"}},
    "marketplace/services/management.rs": {"record_denial": {"begin_audit"}},
    "identity/services/node_purge/copy.rs": {"check": {"serializable_in_cell", "begin_in_cell", "in_other_cell"}},
    "identity/services/node_purge/copy/shared.rs": {"subscribe": {"begin_in_cell"}, "refresh_in": {"serializable_in_cell"}, "refresh_under_claim": {"serializable_in_cell"}},
    "execution/repositories/egress/attachment.rs": {"authorize": {"begin_in_cell"}},
}
NON_CODE = re.compile(r'//[^\n]*|/\*[\s\S]*?\*/|r(#+)"[\s\S]*?"\1|"(?:[^"\\]|\\.)*"|\'[{}]\'')
TEST_ITEM = re.compile(r"#\[\s*(?:cfg\(test\)|(?:tokio::)?test|(?:rstest::)?rstest)\s*\][^;{}]*\{")
OWNER = re.compile(
    r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*(?:(?:\w+\s*\.\s*)+begin(?:_serializable)?"
    r"|(?:NativeAccess|Access|Lease)\s*::\s*begin\w*)\s*\([^;{}]*?;"
)


def check_transaction_ownership(root):
    """Catch pool acquisition under a loan and unreviewed independent owners (#1746)."""
    errors = []
    apps = "server/src/apps/"
    for name in tracked(root, apps + "*.rs"):
        relative = name.removeprefix(apps)
        if "tests" in pathlib.Path(relative).parts or relative.endswith(("tests.rs", "_test.rs")):
            continue
        source = (root / name).read_text()
        if not CHECKOUT.search(source) and not INDEPENDENT.search(source):
            continue
        code = NON_CODE.sub(lambda m: " " * len(m[0]), source)
        ends, stack = {}, []
        for brace in re.finditer(r"[{}]", code):
            if brace[0] == "{":
                stack.append(brace.start())
            elif stack:
                ends[stack.pop()] = brace.start()
        for test in TEST_ITEM.finditer(code):
            end = ends.get(test.end() - 1, test.end()) + 1
            code = code[:test.start()] + " " * (end - test.start()) + code[end:]

        def report(offset, message, *, source=source, name=name):
            line = source.count("\n", 0, offset) + 1
            errors.append(f"{name}:{line}: {message}")

        for match in [*FUNCTION.finditer(code), *CALLBACK.finditer(code)]:
            start = match.end()
            end = ends.get(start - 1, start)
            if match.re is CALLBACK or BORROW.search(match[0]):
                for call in CHECKOUT.finditer(code, start, end):
                    report(call.start(), "borrow the active transaction instead of acquiring another connection")
            if match.re is CALLBACK:
                continue
            permitted = PROTOCOLS.get(relative, {}).get(match[1], set())
            for call in INDEPENDENT.finditer(code, start, end):
                if call[1] not in permitted:
                    report(call.start(), f"{call[1]} requires an explicit ownership protocol")
            for owner in OWNER.finditer(code, start, end):
                # The restoration claim is a dedicated lease held through retirement (ADR 0061).
                if (relative == "identity/services/tenant_deletions.rs" and match[1] == "restore"
                        and ".restoration_pool." in owner[0]):
                    continue
                tail = code[owner.end():end]
                call = CHECKOUT.search(tail)
                if not call:
                    continue
                var = re.escape(owner[1])
                close = rf"\b{var}\s*\.\s*(?:commit|rollback|finish|suspend)\s*\(|\bdrop\(\s*{var}\s*\)"
                if not re.search(close, tail[:call.start()]) and re.search(close, tail[call.end():]):
                    report(owner.end() + call.start(), f"finish {owner[1]} before another checkout")
    return errors


CONDUCTOR_DIR = "server/src/apps/identity/services/execution/conductor"
EFFECT_APPLIER = "journal/effects.rs"

QUEUE_WRITE = re.compile(
    r"\.(?:state\.items|executions)\s*(?:\.\s*(?:get_mut|insert|remove|clear|retain|values_mut|iter_mut|entry)\s*\(|=(?!=))"
    r"|&\s*mut\s+[\w.()\[\]]*\.(?:state\.items|executions)\b"
    r"|\.(?:state\.(?:close|enqueue_entries|set_source_task)|on_item_settled)\s*\("
    r"|\.phase\s*=(?!=)"
    r"|\.judge_(?:until|generation|not_yet_attempts)\s*(?:[+-]=|=(?!=))"
    r"|\.status\s*=\s*(?:[a-z_][a-z0-9_]*::)*(?:QueueItemStatus|ItemParticipantStatus)::"
)
JUDGE_INLINE_DISPATCH = re.compile(r"\bdispatch_queue_batch(?:_at|_inner)?\s*\(")
TASK_SQL_BUILDER_UPDATE = re.compile(
    r"\.table\s*\(\s*(?:Alias::new\s*\(\s*)?\"tasks\"[^;]*?\.value(?:_expr)?\s*\(\s*(?:Alias::new\s*\(\s*)?\"status\"",
    re.DOTALL,
)
TASK_SQL_RAW_UPDATE = re.compile(
    r"\bUPDATE\s+(?:[\"`]?public[\"`]?\.)?[\"`]?tasks[\"`]?\b[^;]*\bSET\b[^;]*\bstatus\b\s*=",
    re.IGNORECASE | re.DOTALL,
)
TRANSITION_ITEM_TASK = re.compile(r"\.transition_item_task_in\s*\(")
RUN_CONTROL_IN = re.compile(r"\.control_in\s*\(")
# Catch direct calls at review time. The Stream also checks the actual
# decision before persisting a receipt, including commands passed by value.
STORELESS_EFFECT_CHANGE = re.compile(
    r"\.(?:change|append)\s*\(\s*[^,;()]+,\s*(?:\w+::)*(?:JournalChange|Change)::"
    r"(?:MemberTaskEnded|Settled|Stopped|QueuesClosed|NodeStopRequested)\s*\{"
)
# Member-seat lifecycle transitions in teams.rs (`apply_team`, `complete_returned_members`,
# late-registering member run on a stopped team) are not Work Queue / Journal effects.
CONTROL_IN_ALLOWED = {EFFECT_APPLIER, "teams.rs"}


def _strip_comments(source):
    """Strip Rust // and /* ... */ comments outside string literals, preserving newlines."""
    out = []
    i, n = 0, len(source)
    block_depth = 0
    in_string = False
    while i < n:
        ch = source[i]
        if block_depth:
            if source.startswith("/*", i):
                block_depth += 1
                i += 2
            elif source.startswith("*/", i):
                block_depth -= 1
                i += 2
            else:
                if ch == "\n":
                    out.append("\n")
                i += 1
            continue
        if in_string:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(source[i + 1])
                i += 2
                continue
            if ch == '"':
                in_string = False
            i += 1
            continue
        if source.startswith("//", i):
            end = source.find("\n", i)
            if end == -1:
                break
            out.append("\n")
            i = end + 1
        elif source.startswith("/*", i):
            block_depth = 1
            i += 2
        else:
            if ch == '"':
                in_string = True
            out.append(ch)
            i += 1
    return "".join(out)


def _strip_cfg_test_items(source):
    """Blank out #[cfg(test)] items while preserving exact line numbers."""
    lines = source.splitlines(keepends=True)
    out = []
    i, n = 0, len(lines)
    while i < n:
        if re.match(r"^\s*#\[cfg\(test\)\]\s*$", lines[i]):
            out.append("\n")
            j, depth, saw_brace = i + 1, 0, False
            while j < n:
                line = lines[j]
                if not saw_brace and depth == 0 and line.lstrip().startswith("#["):
                    out.append("\n")
                    j += 1
                    continue
                for ch in line:
                    if ch == "{":
                        depth += 1
                        saw_brace = True
                    elif ch == "}":
                        depth -= 1
                out.append("\n")
                j += 1
                if saw_brace and depth <= 0:
                    break
                if not saw_brace and ";" in line:
                    break
            i = j
        else:
            out.append(lines[i])
            i += 1
    return "".join(out)


def _conductor_production_sources(root):
    """Yield (relative_posix_path, comment_and_test_stripped_text) under conductor/."""
    base = root / CONDUCTOR_DIR
    if not base.exists():
        return
    for path in sorted(base.rglob("*.rs")):
        rel = path.relative_to(base).as_posix()
        if "tests" in path.relative_to(base).parts[:-1]:
            continue
        cleaned = _strip_cfg_test_items(_strip_comments(path.read_text()))
        yield rel, cleaned


def check_conductor_queue_writes(root):
    """Queue items and executions are written only by domain decide(), never host code (#1732)."""
    errors = []
    for rel, cleaned in _conductor_production_sources(root):
        if rel == "work_queues/judge.rs" or rel.startswith("work_queues/judge/"):
            for match in JUDGE_INLINE_DISPATCH.finditer(cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{CONDUCTOR_DIR}/{rel}:{line}: commit settlement before admission. "
                    "Use continue_pending after the transaction owner returns (#1673)"
                )
        for match in QUEUE_WRITE.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{CONDUCTOR_DIR}/{rel}:{line}: do not write queue items or executions directly "
                "under conductor/; mutate queue state only through Journal commands (decide) (#1732)"
            )
    return errors


# A write of the team wait key: an object field, an indexed assignment, or a map edit.
# Reading it (`receipt.get("team_wait")`, `receipt["team_wait"] == false`) is allowed.
HOST_RECEIPT_TEAM_WAIT = re.compile(
    r'"team_wait"\s*:(?!:)'
    r'|\[\s*"team_wait"\s*\]\s*=(?![=>])'
    r'|\.\s*(?:insert|entry|remove)\s*\(\s*"team_wait"'
)


def check_host_receipt_continuations(root):
    """Host tool receipts announce a team wait only through typed domain outcomes (ADR 0240 §4).

    A raw `"team_wait"` key in a conductor receipt builder let a handler
    contradict itself (`team_wait: false` with `wait_seconds: 3600`) and park a
    Participant that still had work (defects #7, #8). Receipts must come from
    `ToolOutcome::receipt` / `write_receipt`. Reading a receipt stays allowed.

    Only `team_wait` is checked: no tool takes it as an argument, so a write of
    it is always a receipt. `wait_seconds` is a receipt field and an argument
    (an operation poll) alike, and telling them apart needs the callee's type,
    not a variable name. There the type is the guard: `ToolContinuation` writes
    it and the Run reads it, and a team receipt without `team_wait` never parks.
    """
    sources = [(f"{CONDUCTOR_DIR}/{rel}", cleaned) for rel, cleaned in _conductor_production_sources(root)]
    parent = root / f"{CONDUCTOR_DIR}.rs"
    if parent.exists():
        sources.append((f"{CONDUCTOR_DIR}.rs", _strip_cfg_test_items(_strip_comments(parent.read_text()))))
    errors = []
    for name, cleaned in sources:
        if name.endswith("_tests.rs") or "/tests/" in name:
            continue
        for match in HOST_RECEIPT_TEAM_WAIT.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f'{name}:{line}: do not write "team_wait" into a host tool receipt; derive it '
                "from a typed aidash_domain::ToolOutcome (receipt / write_receipt) (ADR 0240 §4)"
            )
    return errors


WORK_QUEUE_REQUEST_OP = re.compile(r'"(?:topology_request|conductor_ask)"')
WORK_QUEUE_REQUEST_BYPASS = re.compile(
    r"\b(?:notify_run_caused|notify_run|relay_run_text|deliver_notice_in|deliver_notice|deliver_local"
    r"|publish_message|RunInput::\w+)\s*\("
)
WORK_QUEUE_REQUEST_INTAKE = "intake::participant_request("


def check_work_queue_request_intake(root):
    """Work Queue item requests reach the Conductor only through the shared intake (ADR 0240 §1).

    A Work Queue `topology_request` once sent an untyped notice straight to the
    Conductor: no Subnode Journal route, no Card ledger request, and nothing
    ever woke the asking item Participant (defect #1). Every Work Queue branch
    that handles `topology_request` or `conductor_ask` must call
    `requests::intake::participant_request` before any direct notice or inbox
    write. The intake also relays the plain Topology Request of a Card under an
    older contract (ADR 0240 §8), so a branch for it here is a bypass too.
    """
    errors = []
    for rel, cleaned in _conductor_production_sources(root):
        if rel != "work_queues.rs" and not rel.startswith("work_queues/"):
            continue
        for match in WORK_QUEUE_REQUEST_OP.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            open_brace = cleaned.find("{", match.end())
            body = cleaned[open_brace : _closing_brace(cleaned, open_brace)] if open_brace != -1 else ""
            intake = body.find(WORK_QUEUE_REQUEST_INTAKE)
            bypass = WORK_QUEUE_REQUEST_BYPASS.search(body)
            if intake == -1 or (bypass is not None and bypass.start() < intake):
                errors.append(
                    f"{CONDUCTOR_DIR}/{rel}:{line}: route Work Queue {match.group()} through "
                    "requests::intake::participant_request (Subnode Journal + Card Writer), never a "
                    "direct Conductor notice (ADR 0240 §1)"
                )
    return errors


def check_conductor_task_sql(root):
    """Task status under conductor/ must not be updated via raw SQL or SeaQuery (#1732)."""
    errors = []
    for rel, cleaned in _conductor_production_sources(root):
        for pattern in (TASK_SQL_BUILDER_UPDATE, TASK_SQL_RAW_UPDATE):
            for match in pattern.finditer(cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{CONDUCTOR_DIR}/{rel}:{line}: do not update tasks.status via raw SQL under "
                    "conductor/; emit Journal effects handled by conductor/journal/effects.rs (#1732)"
                )
    return errors


def check_conductor_effect_applier(root):
    """Item/Participant Task status and Journal-effect Run control belong only in effects.rs (#1732)."""
    errors = []
    for rel, cleaned in _conductor_production_sources(root):
        if rel == EFFECT_APPLIER:
            continue
        for match in STORELESS_EFFECT_CHANGE.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{CONDUCTOR_DIR}/{rel}:{line}: use change_in or append_in with a Store "
                "for Journal commands that can emit effects (#1732)"
            )
        for match in TRANSITION_ITEM_TASK.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{CONDUCTOR_DIR}/{rel}:{line}: call transition_item_task_in only in "
                f"{CONDUCTOR_DIR}/{EFFECT_APPLIER} (#1732)"
            )
        if rel not in CONTROL_IN_ALLOWED:
            for match in RUN_CONTROL_IN.finditer(cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{CONDUCTOR_DIR}/{rel}:{line}: call control_in for Journal effects only in "
                    f"{CONDUCTOR_DIR}/{EFFECT_APPLIER} (#1732)"
                )
    return errors


ENTRY_POINT_IDS = re.compile(r"\.\s*entry_points\b")
RUNTIME_MEMBERS = re.compile(r"\bruntime\s*\.\s*members\b")
RUN_INPUT_ADMISSION = re.compile(
    r"\bRunInput\s*::\s*(?:team_message|admit\w*)\s*\(|\badmit_(?:notice|to_run)\s*\("
)
BESIDE_CALL = re.compile(r"\bbeside\s*\(")


def check_conductor_entry_points(root):
    """An Entry Point ID is not always a persistent member (#2116, ADR 0260)."""
    errors = []
    base = root / CONDUCTOR_DIR
    for path in sorted(base.rglob("*.rs")) if base.exists() else []:
        with_strings, code = _strip_test_items(*_scan_rust_lex(path.read_text()))
        for name, line, _, _, body in _iter_rust_functions(with_strings, code):
            if ENTRY_POINT_IDS.search(body) and RUNTIME_MEMBERS.search(body):
                errors.append(
                    f"{path.relative_to(root).as_posix()}:{line}: {name} must not look up "
                    "document.entry_points in runtime.members. A Work Queue member or a Node has "
                    "no member Task. Match every EntryPoint of classified_entry_points() (#2116)"
                )
    return errors


def check_run_input_admission(root):
    """RunInput admission reads through the transaction that writes the input (ADR 0260)."""
    errors = []
    base = root / "server/src"
    for path in sorted(base.rglob("*.rs")) if base.exists() else []:
        raw = path.read_text()
        if not BESIDE_CALL.search(raw):
            continue
        with_strings, code = _strip_test_items(*_scan_rust_lex(raw))
        for name, line, _, _, body in _iter_rust_functions(with_strings, code):
            if BESIDE_CALL.search(body) and (
                name == "admit_notice" or RUN_INPUT_ADMISSION.search(body)
            ):
                errors.append(
                    f"{path.relative_to(root).as_posix()}:{line}: {name} admits a RunInput, so it "
                    "must not open native::beside. A second connection cannot read the Run this "
                    "transaction created. Read through the borrowed executor (ADR 0260)"
                )
    return errors


RUNNER_OUTSIDE_LOCKS_SCAN_ROOTS = ("server/src", "crates")
RUNNER_OUTSIDE_LOCKS_PORT_TRAITS = (
    (
        "crates/aidash-application/src/ports/capabilities/reclamation.rs",
        "ReclamationScope",
    ),
    (
        "crates/aidash-application/src/ports/capabilities/reconciliation.rs",
        "OperationReconciliationScope",
    ),
)
RUNNER_OUTSIDE_LOCKS_KNOWN_EXCEPTIONS: frozenset[tuple[str, str]] = frozenset()
RUNNER_CLIENT_TYPES = re.compile(r"\b(?:RunnerTransport|RunnerHttp)\b")
# A judge's evidence snapshot contains data only.
RUNNER_PARAM_TYPES = re.compile(r"\b(?:RunnerTransport|RunnerHttp|(?<!\bevidence::)Snapshot)\b")
# Policy snapshots contain data only. Resolve their common imports so a
# policy helper under a transaction is not mistaken for a Layer archive read.
POLICY_SNAPSHOT = re.compile(
    r"\buse\s+[^;]*?authorization\s*::\s*(?:\{[^;{}]*)?\bSnapshot\b(?!\s+as\b)"
    r"|\buse\s+super::\{Authorization,\s*Snapshot\}"
)
RUST_STRUCT_FIELDS = re.compile(
    r"\bstruct\s+(\w+)\s*(?:<[^;{}]*?>\s*)?(?:where\s+[^;{}]*)?"
    r"(?:\{([^{}]*)\}|\(([^;{}]*)\)\s*;)"
)
LOCK_TAKE_CALLS = re.compile(
    r"\bLocked\s*::|\.\s*select_for_update\b|\.\s*lock\s*\(\s*(?:\w+::)*LockType::|(?i:\bFOR\s+(?:NO\s+KEY\s+)?UPDATE\b)|\bpg_advisory_xact_lock\b"
)
LOCK_PARAM_TYPES = re.compile(r"\b(?:Access|AccessTransaction|Locked|Transaction|TransactionExecutor)\b")
RUNNER_CALL_TOKENS = re.compile(
    r"\boperation_runner\b|\bbound_runner\b|\bRunnerHttp\b|\bSnapshot\s*::\s*(?:of_layer|archive)\b"
    r"|\bsnapshot_stream\b"
    r"|\b(?:thread_wipe_probe|wipe_thread_layer)\s*\("
    r"|\bquiesce_layer\b|\.\s*request\s*\(|\bRunnerTransport\s*::\s*request\b"
)
RUNNER_FORBIDDEN_PORT_METHOD = re.compile(r"\bfn\s+(request|health)\b")
# ADR 0224 (#1823): no model or embedding provider call while a transaction is
# open. A function that takes a transaction, a lease or a memory scope, or
# takes a lock, may call a provider only between leaving the database and
# coming back.
PROVIDER_CALL_TOKENS = re.compile(
    r"\bmodels\s*\.\s*(?:extract|consolidate|derive|rerank|reflect|closing)\s*\("
    r"|\.\s*(?:embed|embed_thread_index)\s*\("
    r"|\bobservation\s*\.\s*infer\s*\("
)
PROVIDER_LOCK_PARAM_TYPES = re.compile(
    r"\b(?:Access|AccessTransaction|Locked|Transaction|TransactionExecutor|Lease|MemoryScope"
    r"|SemanticRetrievalSession|SemanticIndexingSession)\b"
)
PROVIDER_HELD_TOKENS = re.compile(r"\bself\s*\.\s*lease\b|\blease\s*\.\s*tx\s*\(")
PROVIDER_LEAVE = re.compile(r"\.\s*(?:leave|go_away)\s*\(")
PROVIDER_REENTER = re.compile(r"\.\s*(?:reenter|come_back)\s*\(")
# Paths allowed to call a provider inside their transaction. #1823's second
# PR moved every listed path out, so it is empty; a new entry needs an ADR
# 0224 known exception and the runtime marker in
# server/src/database/provider_io.rs.
PROVIDER_IO_KNOWN_EXCEPTIONS: frozenset[tuple[str, str]] = frozenset()
RUST_FN_HEADER = re.compile(
    r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+)*fn\s+([a-zA-Z_]\w*)"
)


RUST_NOT_NEWLINE = re.compile(r"[^\n]")
# The start of whatever the lexer blanks. A quote that starts no literal is a lifetime.
RUST_LEX_TOKEN = re.compile(
    r"""
    (?P<line>//[^\n]*)
    | (?P<block>/\*)
    | b?r(?P<hashes>\#*)"
    | (?P<string>"(?:[^"\\]|\\.|\\\Z)*(?:"|\Z))
    | (?P<char>'(?:\\(?:[^'\n\\]|\\.|\\\Z)*'|[^\n\\]'))
    """,
    re.X | re.S,
)
RUST_BLOCK_COMMENT_EDGE = re.compile(r"/\*|\*/")


def _blank_preserving_newlines(chunk):
    return RUST_NOT_NEWLINE.sub(" ", chunk)


def _block_comment_end(source, start):
    """End of the block comment, which may nest, that opens at `start`."""
    depth = 0
    for edge in RUST_BLOCK_COMMENT_EDGE.finditer(source, start):
        depth += 1 if edge.group() == "/*" else -1
        if depth == 0:
            return edge.end()
    return len(source)


def _scan_rust_lex(source):
    """Return equal-length (with_strings, without_strings) with comments stripped."""
    with_strings = []
    without_strings = []
    at = 0
    while token := RUST_LEX_TOKEN.search(source, at):
        start, end = token.span()
        if token["block"]:
            end = _block_comment_end(source, start)
        elif token["hashes"] is not None:
            closing = source.find('"' + token["hashes"], end)
            end = len(source) if closing == -1 else closing + 1 + len(token["hashes"])
        code, literal = source[at:start], source[start:end]
        blank = _blank_preserving_newlines(literal)
        with_strings += code, blank if token["line"] or token["block"] else literal
        without_strings += code, blank
        at = end
    with_strings.append(source[at:])
    without_strings.append(source[at:])
    return "".join(with_strings), "".join(without_strings)


def _iter_test_item_spans(without_strings):
    """Yield (start, end) spans for #[cfg(test)], #[test], and #[...::test] items."""
    text = without_strings
    n = len(text)
    i = 0
    attr_re = re.compile(r"#\[([^\]]+)\]")
    test_attr_re = re.compile(r"^\s*(?:cfg\s*\(\s*test\s*\)|(?:[\w:]+::)?test(?:\s*\([^)]*\))?)\s*$")
    while True:
        m = attr_re.search(text, i)
        if not m:
            break
        if not test_attr_re.match(m.group(1)):
            i = m.end()
            continue
        # Advance past consecutive outer attributes to item body or semicolon.
        j = m.end()
        while j < n:
            while j < n and text[j].isspace():
                j += 1
            if text[j : j + 2] == "#[":
                close = text.find("]", j + 2)
                if close == -1:
                    j = n
                    break
                j = close + 1
                continue
            break
        # Find balanced {...} item or terminating ';'.
        paren = 0
        brace = None
        semi = None
        k = j
        while k < n:
            c = text[k]
            if c == "(":
                paren += 1
            elif c == ")":
                paren -= 1
            elif c == ";" and paren <= 0:
                semi = k + 1
                break
            elif c == "{" and paren <= 0:
                brace = k
                break
            k += 1
        end = semi
        if brace is not None:
            depth = 0
            k = brace
            while k < n:
                if text[k] == "{":
                    depth += 1
                elif text[k] == "}":
                    depth -= 1
                    if depth == 0:
                        end = k + 1
                        break
                k += 1
        if end is None:
            end = n
        yield m.start(), end
        i = end


def _strip_test_items(with_strings, without_strings):
    """Mask #[cfg(test)], #[test], and #[...::test] items while keeping offsets aligned."""
    ws = list(with_strings)
    wo = list(without_strings)
    for start, end in _iter_test_item_spans(without_strings):
        for idx in range(start, end):
            if ws[idx] != "\n":
                ws[idx] = " "
            if wo[idx] != "\n":
                wo[idx] = " "
    return "".join(ws), "".join(wo)


def _iter_rust_functions(with_strings, without_strings):
    text = without_strings
    n = len(text)
    for m in RUST_FN_HEADER.finditer(text):
        name = m.group(1)
        start_line = text[: m.start()].count("\n") + 1
        paren = 0
        brace = None
        i = m.end()
        while i < n:
            c = text[i]
            if c == "(":
                paren += 1
            elif c == ")":
                paren -= 1
            elif c == "{" and paren <= 0:
                brace = i
                break
            elif c == ";" and paren <= 0:
                break
            i += 1
        if brace is None:
            continue
        depth = 0
        j = brace
        while j < n:
            if text[j] == "{":
                depth += 1
            elif text[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        yield (
            name,
            start_line,
            without_strings[m.start() : brace],
            with_strings[brace:j],
            without_strings[brace:j],
        )


LEASE_FORK = re.compile(
    r"(?:\blet\s+(?:mut\s+)?(?P<var>\w+)\s*(?::[^=]+)?=\s*)?"
    r"\bAccess\s*::\s*under_lease(?:_on|_with)?\s*\("
)
LEASE_FORK_CLOSE_METHOD = r"\.\s*(?:finish|commit|rollback|abandon)\s*\("
LEASE_FORK_END = re.compile(LEASE_FORK_CLOSE_METHOD)
OUTSIDE_TOKEN_USE = re.compile(r"(?<![.\w])outside\b(?!\s*:)")


def _matching_paren(text, open_paren):
    depth = 0
    for index in range(open_paren, len(text)):
        ch = text[index]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return index + 1
    return len(text)


def _outside_uses_in_lease_forks(clean):
    """Offsets where the token is used between a lease fork and its end.

    `Access::under_lease` borrows the lease, not the token, so the compiler
    does not refuse this. Track the bound fork variable's consuming close call
    and include its eager arguments until that call returns. A fork moved into
    another function has no end here and is not judged.
    """
    for fork in LEASE_FORK.finditer(clean):
        depth = 0
        end = fork.end()
        while end < len(clean) and depth >= 0:
            depth += {"{": 1, "}": -1}.get(clean[end], 0)
            end += 1
        var = fork.group("var")
        if var:
            pattern = re.compile(rf"\b{re.escape(var)}\s*{LEASE_FORK_CLOSE_METHOD}")
        else:
            pattern = LEASE_FORK_END
        closed = pattern.search(clean, fork.end(), end)
        if closed is None:
            continue
        open_paren = clean.find("(", closed.start(), closed.end())
        close_end = _matching_paren(clean, open_paren) if open_paren != -1 else closed.end()
        # Rust evaluates closing-call arguments eagerly while the fork is still open.
        use = OUTSIDE_TOKEN_USE.search(clean, fork.end(), close_end)
        if use:
            yield use.start()


def check_runner_outside_locks(
    root,
    known_exceptions=RUNNER_OUTSIDE_LOCKS_KNOWN_EXCEPTIONS,
    provider_exceptions=None,
):
    errors = []
    for scan_rel in RUNNER_OUTSIDE_LOCKS_SCAN_ROOTS:
        scan_dir = root / scan_rel
        if not scan_dir.exists():
            continue
        for path in sorted(scan_dir.rglob("*.rs")):
            rel_path = path.relative_to(root)
            if "tests" in rel_path.parts[:-1] or rel_path.name == "tests.rs" or rel_path.name.endswith("_tests.rs"):
                continue
            rel = rel_path.as_posix()
            raw = path.read_text()
            forks = LEASE_FORK.search(raw)
            if not (forks or RUNNER_CALL_TOKENS.search(raw) or RUNNER_PARAM_TYPES.search(raw)):
                continue
            with_strings, without_strings = _strip_test_items(*_scan_rust_lex(raw))
            if forks:
                for offset in _outside_uses_in_lease_forks(without_strings):
                    line = without_strings.count("\n", 0, offset) + 1
                    errors.append(
                        f"{rel}:{line}: a fork of the Run's lease is open here; finish it and "
                        "release the lease before work outside the database (ADR 0224, ADR 0255)"
                    )
            for item in RUST_STRUCT_FIELDS.finditer(without_strings):
                fields = item[2] or item[3] or ""
                if LOCK_PARAM_TYPES.search(fields) and RUNNER_CLIENT_TYPES.search(fields):
                    line = without_strings.count("\n", 0, item.start()) + 1
                    errors.append(f"{rel}:{line}: {item[1]} must not hold both a transaction and a Runner client")
            functions = list(_iter_rust_functions(with_strings, without_strings))
            policy = POLICY_SNAPSHOT.search(without_strings)
            params = RUNNER_PARAM_TYPES
            if policy:
                # A qualified Layer reader can coexist with a policy import.
                params = re.compile(r"\b(?:RunnerTransport|RunnerHttp|snapshot\s*::\s*Snapshot)\b")
            helpers = {
                name for name, _, sig, _, _ in functions
                if params.search(sig.partition("->")[0])
            }
            helper_call = (
                re.compile(r"\b(?:" + "|".join(sorted(helpers)) + r")\s*(?:::\s*<[^;{}]*>)?\s*\(")
                if helpers else None
            )
            for fn_name, start_line, sig, body_ws, body_wo in functions:
                if (rel, fn_name) in known_exceptions:
                    continue
                if not (LOCK_PARAM_TYPES.search(sig) or LOCK_TAKE_CALLS.search(body_ws)):
                    continue
                runner_match = RUNNER_CALL_TOKENS.search(body_wo)
                if not runner_match and helper_call:
                    runner_match = helper_call.search(body_wo)
                if runner_match:
                    errors.append(
                        f"{rel}:{start_line}: {fn_name} must not call Runner ({runner_match.group(0)}) while holding lock or transaction"
                    )
    for rel_port, trait_name in RUNNER_OUTSIDE_LOCKS_PORT_TRAITS:
        port_path = root / rel_port
        if not port_path.exists():
            continue
        _, clean = _strip_test_items(*_scan_rust_lex(port_path.read_text()))
        trait_match = re.search(rf"\btrait\s+{re.escape(trait_name)}\b[^{{]*\{{", clean)
        if not trait_match:
            continue
        depth = 0
        j = trait_match.end() - 1
        while j < len(clean):
            if clean[j] == "{":
                depth += 1
            elif clean[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        trait_body = clean[trait_match.end() - 1 : j]
        for bad in RUNNER_FORBIDDEN_PORT_METHOD.finditer(trait_body):
            if (rel_port, f"{trait_name}.{bad.group(1)}") in known_exceptions:
                continue
            errors.append(
                f"{rel_port}: {trait_name} must not declare `{bad.group(1)}` on lock/reconciliation port"
            )
    errors.extend(
        check_provider_io_outside_transactions(
            root,
            PROVIDER_IO_KNOWN_EXCEPTIONS if provider_exceptions is None else provider_exceptions,
        )
    )
    return errors


ROOT_CALL = re.compile(r"(?<!\w)(?:run_root|test_root)\s*\(")
LENT_TOKEN = re.compile(r":\s*&\s*(?:'\w+\s+)?mut\s+(?:\w+::)*OutsideTx\b")
OWN_TASK_CALL = re.compile(r"\b(?:try_)?(?:isolated_\w+|spawn\w*)\s*\(")
# Functions that lend their root to no one while they open another: each hands
# the futures it builds to tasks of their own.
ROOTS_ON_OTHER_TASKS = {
    ("server/src/apps/identity/services/plan_connections.rs", "start"),
    ("server/src/apps/identity/services/credential_cells.rs", "authenticate"),
    ("server/src/apps/identity/services/credential_cells.rs", "open_revocation"),
    ("server/src/apps/execution/repositories/operations/read_recheck.rs", "maintain_read_recheck_targets"),
    ("server/src/database/cells.rs", "refresh"),
    ("server/src/database/cells.rs", "thread"),
}


def _split_top_level_args(text, open_paren, close_paren):
    """Yield (start, end) spans for top-level comma-separated call arguments."""
    start = open_paren + 1
    end = close_paren - 1
    if end <= start:
        return
    depth_paren = depth_brace = depth_bracket = 0
    arg_start = start
    for idx in range(start, end):
        ch = text[idx]
        if ch == "(":
            depth_paren += 1
        elif ch == ")":
            depth_paren -= 1
        elif ch == "{":
            depth_brace += 1
        elif ch == "}":
            depth_brace -= 1
        elif ch == "[":
            depth_bracket += 1
        elif ch == "]":
            depth_bracket -= 1
        elif ch == "," and depth_paren == 0 and depth_brace == 0 and depth_bracket == 0:
            yield (arg_start, idx)
            arg_start = idx + 1
    yield (arg_start, end)


DEFERRED_CLOSURE_START = re.compile(r"(?:async\s+)?(?:move\s+)?\|")
DEFERRED_ASYNC_BLOCK_START = re.compile(r"async\s+(?:move\s+)?\{")
DEFERRED_ROOT_CALL_START = re.compile(
    r"(?:[\w]+\s*::\s*)*(?:run_root|test_root)\s*(?:::\s*<[^;{}()]*>\s*)?\("
)


def _deferred_task_arg_spans(body, call_pattern):
    """Yield spans of deferred closure/async-block/lazy-root arguments only.

    Eagerly evaluated arguments (such as `{ run_root(...).await; async {} }` or
    `run_root(...).await`) run on the calling task before the spawn happens and
    must never be masked.
    """
    for call in call_pattern.finditer(body):
        open_paren = call.end() - 1
        close_paren = _matching_paren(body, open_paren)
        for arg_start, arg_end in _split_top_level_args(body, open_paren, close_paren):
            if body[arg_start:arg_end].lstrip().startswith("{"):
                # The block runs before the spawn. Only the future it ends with is handed over.
                arg_start, arg_end = _last_expression(body, body.index("{", arg_start) + 1)
            s = arg_start
            while s < arg_end and body[s].isspace():
                s += 1
            if s >= arg_end:
                continue
            head = body[s:arg_end]
            if DEFERRED_CLOSURE_START.match(head) or DEFERRED_ASYNC_BLOCK_START.match(head):
                yield (s, arg_end)
                continue
            direct_root = DEFERRED_ROOT_CALL_START.match(head)
            if direct_root:
                inner_close = _matching_paren(body, s + direct_root.end() - 1)
                if inner_close <= arg_end and not body[inner_close:arg_end].strip():
                    yield (s, arg_end)


def _without_own_tasks(body):
    """Blank only deferred child bodies handed to a task of their own."""
    chars = list(body)
    for start, end in _deferred_task_arg_spans(body, OWN_TASK_CALL):
        for idx in range(start, end):
            if chars[idx] != "\n":
                chars[idx] = " "
    return "".join(chars)


RUST_IMPL_HEADER = re.compile(
    r"\bimpl\b(?:\s*<[^>{}]*>)?\s+(?:[\w:]+(?:\s*<[^>{}]*>)?\s+for\s+)?([A-Z_]\w*)(?:\s*<[^>{}]*>)?[^{;]*\{"
)


def _impl_type_spans(text):
    spans = []
    n = len(text)
    for m in RUST_IMPL_HEADER.finditer(text):
        brace = m.end() - 1
        depth = 0
        j = brace
        while j < n:
            if text[j] == "{":
                depth += 1
            elif text[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        spans.append((brace, j, m.group(1)))
    return spans


def _enclosing_impl_type(impl_spans, offset):
    best = None
    for start, end, type_name in impl_spans:
        if start < offset < end and (best is None or (end - start) < best[1]):
            best = (type_name, end - start)
    return best[0] if best else None


def _helper_call_pattern(caller_impl, helper_impl, name, has_self):
    escaped = re.escape(name)
    turbofish = r"(?:\s*::\s*<[^;{}()]*>)?"
    if helper_impl is None:
        return re.compile(rf"(?<![\w.:])(?:self\s*::\s*)?{escaped}{turbofish}\s*\(")
    ty = re.escape(helper_impl)
    same_impl = caller_impl == helper_impl
    parts = [rf"(?<![\w.:]){ty}{turbofish}\s*::\s*{escaped}{turbofish}\s*\("]
    if same_impl:
        if has_self:
            parts.append(rf"\bself\s*\.\s*{escaped}{turbofish}\s*\(")
            parts.append(rf"(?<![\w.:])Self\s*::\s*{escaped}{turbofish}\s*\(")
        else:
            parts.append(rf"(?<![\w.:])(?:Self\s*::\s*)?{escaped}{turbofish}\s*\(")
    return re.compile("|".join(parts))


def check_one_root_per_task(root, other_tasks=frozenset(ROOTS_ON_OTHER_TASKS)):
    """ADR 0234: a task has one `OutsideTx` root, so a function that takes the
    token opens no other one, itself or through a helper of its file. The second
    root panics when the function runs; the compiler does not see it.
    """
    errors = []
    for base in ("server/src", "enterprise/server/src"):
        for path in sorted((root / base).rglob("*.rs")):
            rel = path.relative_to(root)
            raw = path.read_text()
            if is_test_rs(rel.as_posix()) or "OutsideTx" not in raw or not ROOT_CALL.search(raw):
                continue
            with_strings, without_strings = _strip_test_items(*_scan_rust_lex(raw))
            impl_spans = _impl_type_spans(without_strings)
            fn_spans = _function_spans(without_strings)
            fn_offsets = {(span[0], without_strings[: span[1]].count("\n") + 1): span[1] for span in fn_spans}
            functions = []
            for name, line, signature, _, body in _iter_rust_functions(with_strings, without_strings):
                params = signature.partition("->")[0]
                offset = fn_offsets.get((name, line))
                impl_type = _enclosing_impl_type(impl_spans, offset) if offset is not None else None
                has_self = bool(re.search(r"\(\s*(?:&\s*(?:'\w+\s+)?(?:mut\s+)?|mut\s+)?self\b", params))
                functions.append((
                    impl_type,
                    name,
                    line,
                    bool(LENT_TOKEN.search(params)),
                    has_self,
                    _without_own_tasks(body),
                ))
            taken = {(impl_type, name) for impl_type, name, _, lent, _, _ in functions if lent}
            helpers = [
                (impl_type, name, has_self)
                for impl_type, name, _, lent, has_self, body in functions
                if not lent and ROOT_CALL.search(body) and (impl_type, name) not in taken
            ]
            for impl_type, name, line, lent, _, body in functions:
                if not lent or (rel.as_posix(), name) in other_tasks:
                    continue
                found = ROOT_CALL.search(body)
                if not found:
                    for helper_impl, helper_name, helper_has_self in helpers:
                        found = _helper_call_pattern(
                            impl_type, helper_impl, helper_name, helper_has_self
                        ).search(body)
                        if found:
                            break
                if found:
                    errors.append(
                        f"{rel.as_posix()}:{line}: {name} takes the token and opens another root "
                        f"({found[0].rstrip('( ')}); pass the token on, or give the work a task of its own (ADR 0234)"
                    )
    return errors


# Test support that production never compiles, outside the paths `is_test_rs` knows.
FIXTURE_OPENER_FILES = frozenset(
    {
        "server/src/database/fixture.rs",
        "server/src/apps/identity/services/execution/testing.rs",
        "server/src/apps/identity/services/execution/conductor/work_queues/receiver_contention.rs",
        # `#[cfg(test)] mod contention;` in `server/src/apps/knowledge/repositories.rs`.
        "server/src/apps/knowledge/repositories/contention.rs",
    }
)
FIXTURE_METHOD_DEF_FILES = frozenset({"server/src/database/native.rs"})
FIXTURE_METHOD_OPENER = re.compile(r"\b(?:begin_elsewhere|fixture_driver)\b")
FIXTURE_OPENER = re.compile(
    r"\b(?:PoolFixture|AccessFixture|fixture\s*::\s*\*|database\s*::\s*fixture"
    r"|begin_elsewhere|fixture_driver)\b"
)


def check_fixture_openers(root):
    """ADR 0234: production code opens no transaction without the token, so it
    does not import the tests' openers or call Pool's debug-only fixture
    methods (`begin_elsewhere`, `fixture_driver`). A debug build compiles them,
    so only a release build would refuse them.
    """
    errors = []
    for base in ("server/src", "enterprise"):
        for path in sorted((root / base).rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if is_test_rs(rel) or rel in FIXTURE_OPENER_FILES or "target/" in rel:
                continue
            raw = path.read_text()
            if not FIXTURE_OPENER.search(raw):
                continue
            _, code = _strip_test_items(*_scan_rust_lex(raw))
            for match in FIXTURE_OPENER.finditer(code):
                if rel in FIXTURE_METHOD_DEF_FILES and FIXTURE_METHOD_OPENER.fullmatch(match[0]):
                    continue
                errors.append(
                    f"{rel}:{code.count(chr(10), 0, match.start()) + 1}: {match[0]} opens a transaction without the "
                    f"token; production code opens with `begin_with` or `scoped_with` (ADR 0234)"
                )
    return errors


def _away_at(body, position):
    """Whether `position` lies after a leave with no return to the database since."""
    left = max((m.start() for m in PROVIDER_LEAVE.finditer(body, 0, position)), default=-1)
    back = max((m.start() for m in PROVIDER_REENTER.finditer(body, 0, position)), default=-1)
    return left > back


def check_provider_io_outside_transactions(root, known_exceptions=PROVIDER_IO_KNOWN_EXCEPTIONS):
    """ADR 0224: a function holding a transaction calls no provider.

    A call counts when the function takes a transaction, lease or memory scope,
    takes a lock, or uses its scope's lease, unless the function left the
    database (`leave`) before the call and has not come back since. Calling a
    local helper that makes such a call unbracketed counts as a call.
    """
    errors = []
    for scan_rel in RUNNER_OUTSIDE_LOCKS_SCAN_ROOTS:
        scan_dir = root / scan_rel
        if not scan_dir.exists():
            continue
        for path in sorted(scan_dir.rglob("*.rs")):
            rel_path = path.relative_to(root)
            if "tests" in rel_path.parts[:-1] or rel_path.name == "tests.rs" or rel_path.name.endswith("_tests.rs"):
                continue
            raw = path.read_text()
            if not PROVIDER_CALL_TOKENS.search(raw):
                continue
            rel = rel_path.as_posix()
            with_strings, without_strings = _strip_test_items(*_scan_rust_lex(raw))
            functions = list(_iter_rust_functions(with_strings, without_strings))
            helpers = {
                name
                for name, _, _, _, body in functions
                if any(not _away_at(body, m.start()) for m in PROVIDER_CALL_TOKENS.finditer(body))
            }
            helper_call = (
                re.compile(r"(?<![\w:])(?:self\s*\.\s*)?(?:" + "|".join(sorted(helpers)) + r")\s*\(")
                if helpers else None
            )
            for fn_name, start_line, sig, body_ws, body_wo in functions:
                if (rel, fn_name) in known_exceptions:
                    continue
                holds = (
                    PROVIDER_LOCK_PARAM_TYPES.search(sig.partition("->")[0])
                    or LOCK_TAKE_CALLS.search(body_ws)
                    or PROVIDER_HELD_TOKENS.search(body_wo)
                )
                if not holds:
                    continue
                calls = list(PROVIDER_CALL_TOKENS.finditer(body_wo))
                if helper_call:
                    calls += [
                        m for m in helper_call.finditer(body_wo)
                        if not re.match(r"\s*fn\b", body_wo[max(0, m.start() - 4):m.start()])
                    ]
                for call in sorted(calls, key=lambda m: m.start()):
                    if _away_at(body_wo, call.start()):
                        continue
                    token = re.sub(r"\s+", "", call.group(0))
                    errors.append(
                        f"{rel}:{start_line}: {fn_name} must not call a provider ({token}) while holding a transaction; leave the database first (ADR 0224)"
                    )
                    break
    return errors


def strip_rust_comments(source):
    """Blank out // and /* */ Rust comments with spaces while keeping newlines and string literals."""
    out = []
    i, n = 0, len(source)
    while i < n:
        ch = source[i]
        # Raw string literals: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_prefix = 0
        if ch == "r" and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
            raw_prefix = 1
        elif ch in ("b", "c") and i + 1 < n and source[i + 1] == "r" and (
            i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")
        ):
            raw_prefix = 2
        if raw_prefix:
            j = i + raw_prefix
            hashes = 0
            while j < n and source[j] == "#":
                hashes += 1
                j += 1
            if j < n and source[j] == '"':
                end_delim = '"' + ("#" * hashes)
                end = source.find(end_delim, j + 1)
                if end == -1:
                    out.append(source[i:])
                    break
                end += len(end_delim)
                out.append(source[i:end])
                i = end
                continue
        # Normal string literals: "...", b"...", c"..."
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < n
            and source[i + 1] == '"'
            and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_"))
        ):
            start = i
            i += 2 if ch in ("b", "c") else 1
            while i < n:
                if source[i] == "\\":
                    i += 2
                    continue
                if source[i] == '"':
                    i += 1
                    break
                i += 1
            out.append(source[start:i])
            continue
        # Char / byte literals (avoid eating lifetimes like 'a or 'static)
        if ch == "'":
            if i + 1 < n and source[i + 1] == "\\":
                j = i + 3
                while j < n and source[j] not in ("'", "\n"):
                    j += 1
                if j < n and source[j] == "'":
                    j += 1
                    out.append(source[i:j])
                    i = j
                    continue
            elif i + 2 < n and source[i + 1] not in ("'", "\n") and source[i + 2] == "'":
                out.append(source[i : i + 3])
                i += 3
                continue
        # Line comments
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            end = source.find("\n", i + 2)
            if end == -1:
                out.append(" " * (n - i))
                break
            out.append(" " * (end - i))
            i = end
            continue
        # Block comments (nested)
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if source[i] == "/" and i + 1 < n and source[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif source[i] == "*" and i + 1 < n and source[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                elif source[i] == "\n":
                    out.append("\n")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def is_test_rs(rel):
    parts = pathlib.PurePosixPath(rel).parts
    return (
        any(part == "tests" or part.endswith("_tests") for part in parts[:-1])
        or parts[-1] == "tests.rs"
        or parts[-1].endswith("_tests.rs")
    )


def rust_files_under(root, *subdirs):
    files = []
    for sub in subdirs:
        base = root / sub
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if "target" in pathlib.PurePosixPath(rel).parts:
                continue
            files.append((rel, path))
    return files


CFG_TEST = re.compile(r"#\[cfg\(test\)\]")


def strip_cfg_test_items(cleaned):
    """Blank every item marked `#[cfg(test)]`, keeping line numbers. Test fixtures may write rows
    the production writer never would, such as a legacy row with no publication."""
    out = list(cleaned)
    for match in CFG_TEST.finditer(cleaned):
        i = match.end()
        brace = cleaned.find("{", i)
        semi = cleaned.find(";", i)
        if brace == -1 or (semi != -1 and semi < brace):
            continue
        depth = 0
        j = brace
        while j < len(cleaned):
            if cleaned[j] == "{":
                depth += 1
            elif cleaned[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        for k in range(match.start(), min(j + 1, len(cleaned))):
            if out[k] != "\n":
                out[k] = " "
    return "".join(out)


MESSAGE_APPEND = re.compile(
    r"\bMessage(?:Record)?\s*::\s*(append(?:_in|_keyed|_caused|_completion)?)\s*(?:::<[^>]*>\s*)?\("
)
MESSAGE_CREATE = re.compile(
    r"\bMessage(?:Record)?\s*::\s*objects\s*\(\s*\)\s*\.\s*(?:bulk_)?create(?:_with_executor)?\s*\("
)
MESSAGES_WRITER = "server/src/apps/workspaces/models/messages.rs"
# `use ...::models::Message as M;`, `use ...::models::{Message as M}` and
# `type M = ...::Message;` would otherwise hide the model from the checks.
MESSAGE_ALIAS = re.compile(
    r"\bMessage(?:Record)?\s+as\s+(\w+)|\btype\s+(\w+)\s*=\s*(?:[\w:]*::)?Message(?:Record)?\s*;"
)
# Wire types share the model's name but cannot write rows.
MESSAGE_CONTRACT_ALIASES = {"MessageContract"}


def message_aliases(cleaned):
    """Local names that may stand for the Message model in one file."""
    names = {"Message", "MessageRecord"}
    for match in MESSAGE_ALIAS.finditer(cleaned):
        name = match.group(1) or match.group(2)
        if name not in MESSAGE_CONTRACT_ALIASES:
            names.add(name)
    return names


def check_message_publish(root):
    """All message writes go through Message::publish_message (ADR 0221)."""
    errors = []
    for rel, path in rust_files_under(root, "server/src"):
        if rel == MESSAGES_WRITER or is_test_rs(rel):
            continue
        cleaned = strip_cfg_test_items(strip_rust_comments(path.read_text()))
        for match in MESSAGE_APPEND.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: call Message::publish_message instead of "
                f"Message::{match.group(1)} (ADR 0221)"
            )
        for match in MESSAGE_CREATE.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(f"{rel}:{line}: use Message::publish_message (ADR 0221)")
        aliases = sorted(message_aliases(cleaned) - {"Message", "MessageRecord"})
        if aliases:
            names = "|".join(map(re.escape, aliases))
            alias_create = re.compile(
                r"\b(?:" + names + r")\s*::\s*objects\s*\(\s*\)\s*\.\s*(?:bulk_)?create(?:_with_executor)?\s*\("
            )
            for match in alias_create.finditer(cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(f"{rel}:{line}: use Message::publish_message (ADR 0221)")
            alias_table = re.compile(r"\b(?:" + names + r")\s*::\s*table_name\s*\(")
            for match in INTO_TABLE_CALL.finditer(cleaned):
                arg = balanced_paren_arg(cleaned, match.end() - 1)
                if alias_table.search(arg):
                    line = cleaned.count("\n", 0, match.start()) + 1
                    errors.append(
                        f"{rel}:{line}: do not insert into messages outside {MESSAGES_WRITER} (ADR 0221)"
                    )
        for line, table in protected_inserts(cleaned):
            if table == "messages":
                errors.append(
                    f"{rel}:{line}: do not insert into messages outside {MESSAGES_WRITER} (ADR 0221)"
                )
    return errors


RUN_INPUT_TABLES = (
    "authorization_run_reads",
    "authorization_run_outputs",
    "authorization_run_inputs",
    "authorization_publications",
    "drive_run_reads",
)
RUN_INPUT_MODELS = {
    "AuthorizationRunRead": "authorization_run_reads",
    "AuthorizationRunOutput": "authorization_run_outputs",
    "AuthorizationRunInput": "authorization_run_inputs",
    "AuthorizationPublication": "authorization_publications",
    "DriveRunReadsRow": "drive_run_reads",
}
RUN_INPUTS_WRITER = "server/src/apps/identity/services/run_inputs.rs"
READ_DEPENDENCIES = "server/src/apps/identity/models/read_dependencies.rs"
DRIVE_READS_WRITER = "server/src/apps/drives/repository.rs"
# Files that write one of these tables next to the Run Inputs it needs.
RUN_INPUT_TABLE_WRITERS = {
    READ_DEPENDENCIES: {"authorization_run_reads"},
    DRIVE_READS_WRITER: {"drive_run_reads"},
}
PROTECTED_TABLES = (*RUN_INPUT_TABLES, "messages")
PROTECTED_MODELS = {**RUN_INPUT_MODELS, "Message": "messages", "MessageRecord": "messages"}
RAW_INSERT = re.compile(
    r'\bINSERT\s+INTO\s+(?:(?:\\?"?public\\?"?)\s*\.\s*)?(?:\\?")?('
    + "|".join(PROTECTED_TABLES)
    + r')\b',
    re.IGNORECASE,
)
INTO_TABLE_CALL = re.compile(r"\.\s*into_table\s*\(")
INTO_TABLE_LITERAL = re.compile(r'"(' + "|".join(PROTECTED_TABLES) + r')"')
INTO_TABLE_MODEL = re.compile(
    r"\b(" + "|".join(PROTECTED_MODELS) + r")\s*::\s*table_name\s*\("
)
INTO_TABLE_SELF = re.compile(r"\bSelf\s*::\s*table_name\s*\(")
IMPL_HEADER = re.compile(
    r"\bimpl\s*(?:<[^>]*>\s*)?(?:[A-Za-z0-9_:]+\s+for\s+)?([A-Za-z0-9_]+)\s*(?:<[^>]*>\s*)?(?:where\b[^{]*)?\{"
)


def balanced_paren_arg(source, open_paren_index):
    depth, i, n = 0, open_paren_index, len(source)
    while i < n:
        ch = source[i]
        if ch == '"':
            i += 1
            while i < n:
                if source[i] == "\\":
                    i += 2
                    continue
                if source[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return source[open_paren_index + 1 : i]
        i += 1
    return source[open_paren_index + 1 :]


def enclosing_impl_type(cleaned, pos):
    last = None
    for match in IMPL_HEADER.finditer(cleaned, 0, pos):
        last = match.group(1)
    return last


def protected_inserts(cleaned):
    """Yield the line and target of SQL and Reinhardt Query inserts."""
    for match in RAW_INSERT.finditer(cleaned):
        yield cleaned.count("\n", 0, match.start()) + 1, match.group(1).lower()
    for match in INTO_TABLE_CALL.finditer(cleaned):
        arg = balanced_paren_arg(cleaned, match.end() - 1)
        tables = list(INTO_TABLE_LITERAL.findall(arg))
        tables.extend(PROTECTED_MODELS[model] for model in INTO_TABLE_MODEL.findall(arg))
        if INTO_TABLE_SELF.search(arg):
            impl_type = enclosing_impl_type(cleaned, match.start())
            if impl_type in PROTECTED_MODELS:
                tables.append(PROTECTED_MODELS[impl_type])
        for table in dict.fromkeys(tables):
            yield cleaned.count("\n", 0, match.start()) + 1, table


def check_run_input_writes(root):
    """Only run_inputs.rs writes publications, run inputs, and run outputs; read_dependencies.rs writes reads only, and drives/repository.rs Drive reads only (ADR 0221)."""
    errors = []
    for rel, path in rust_files_under(root, "server/src"):
        if rel == RUN_INPUTS_WRITER or is_test_rs(rel):
            continue
        allowed_tables = RUN_INPUT_TABLE_WRITERS.get(rel, set())
        cleaned = strip_cfg_test_items(strip_rust_comments(path.read_text()))
        for line, table in protected_inserts(cleaned):
            if table in RUN_INPUT_TABLES and table not in allowed_tables:
                writer = DRIVE_READS_WRITER if table == "drive_run_reads" else RUN_INPUTS_WRITER
                errors.append(f"{rel}:{line}: do not insert into {table} outside {writer} (ADR 0221)")
    return errors


OLD_VISIBILITY_CALL = re.compile(
    r"\b(message_delivery_visible|exchange_visible|undelivered_exchanges|walk_exchange_delivered|producers_to_check)\s*(?:::<[^>]*>\s*)?\("
)


def check_old_visibility_calls(root):
    """Deleted per-path visibility helpers must not reappear on Run paths (ADR 0221)."""
    errors = []
    for rel, path in rust_files_under(root, "crates", "server/src"):
        cleaned = strip_rust_comments(path.read_text())
        for match in OLD_VISIBILITY_CALL.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not call {match.group(1)}; Run visibility follows Run Inputs via provenance::Recheck (ADR 0221)"
            )
    return errors


WORK_QUEUES_PREFIX = "server/src/apps/identity/services/execution/conductor/work_queues"
AUDIENCE_THREAD = re.compile(r"\bAudience\s*::\s*Thread\s*\(")
# A started Work Queue item always has a child Task; a missing one is an error, not a Thread.
ITEM_FALLBACK = re.compile(r"\bAudience\s*::\s*Item\s*\)\s*\.\s*unwrap_or")


def check_work_queue_audiences(root):
    """Work Queue item paths must use Audience::Item or Audience::Run, never Audience::Thread (ADR 0221)."""
    targets = []
    top = root / f"{WORK_QUEUES_PREFIX}.rs"
    if top.is_file():
        targets.append((f"{WORK_QUEUES_PREFIX}.rs", top))
    sub = root / WORK_QUEUES_PREFIX
    if sub.is_dir():
        for path in sorted(sub.rglob("*.rs")):
            targets.append((path.relative_to(root).as_posix(), path))
    errors = []
    for rel, path in targets:
        cleaned = strip_rust_comments(path.read_text())
        for match in AUDIENCE_THREAD.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not use Audience::Thread in work_queues; item paths use Audience::Item or Audience::Run, and a post on a Card link uses teams::card_link_audience (ADR 0221)"
            )
    for path in sorted((root / "server" / "src").rglob("*.rs")):
        cleaned = strip_rust_comments(path.read_text())
        for match in ITEM_FALLBACK.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{path.relative_to(root).as_posix()}:{line}: an Item Audience never falls back; return an error when the item has no child Task (ADR 0221)"
            )
    return errors


EXTERNAL_AGENT_FORBIDDEN_TOKENS = re.compile(
    r"\b(?:EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED|EXTERNAL_AGENT_UNKNOWN_DISCONNECT"
    r"|SIGN_IN_TOKEN|ALLOWANCE_TOKEN|DISCONNECT_TOKEN)\b"
)
# `EXTERNAL_AGENT_SIGN_IN` is also the kind of a human request, which stays. What must not
# return is reading a failure from it: a substring call, a comparison with an error text, or
# an error whose text is the token.
SIGN_IN_TEXT = r'(?:"EXTERNAL_AGENT_SIGN_IN(?::[^"]*)?"|(?:\w+\s*::\s*)*SIGN_IN_REQUEST_KIND\b)'
FAILURE_NAME = r"\b\w*(?:error|err|failure|reason|message|detail)(?:\s*\.\s*\w+(?:\(\))?)*"
EXTERNAL_AGENT_SIGN_IN_AS_FAILURE = re.compile(
    rf"\.\s*(?:contains|starts_with|ends_with|find|matches|strip_prefix|split_once)\s*\(\s*&?{SIGN_IN_TEXT}"
    rf"|{FAILURE_NAME}\s*[!=]=\s*&?{SIGN_IN_TEXT}"
    rf"|{SIGN_IN_TEXT}\s*[!=]=\s*&?{FAILURE_NAME}"
    rf"|\bError\s*::\s*\w+\s*\(\s*{SIGN_IN_TEXT}"
)
EXTERNAL_AGENT_PLACEHOLDER_PROFILE = re.compile(
    r'requester\s*:\s*"requester"[\s\S]{0,120}harness\s*:\s*"external_agent"'
)
EXTERNAL_AGENT_PLACEHOLDER_PAIR = re.compile(
    r'"requester"(?:\s*\.\s*\w+\(\))*\s*,\s*"external_agent"'
)
# `AcpProfileKey::new` refuses the pair, and its test names it.
EXTERNAL_AGENT_PROFILE_KEY = "crates/aidash-domain/src/external_agent.rs"
EXTERNAL_AGENT_WORDS = re.compile(
    r'EXTERNAL_AGENT_|SIGN_IN_|ALLOWANCE_TOKEN|DISCONNECT_TOKEN|"external_agent"'
)


def check_external_agent_tokens(root):
    """Deleted External Agent string tokens and placeholder profiles must not return (ADR 0252)."""
    errors = []
    for rel, path in rust_files_under(root, "crates", "server/src"):
        text = path.read_text()
        if not EXTERNAL_AGENT_WORDS.search(text):
            continue
        cleaned = strip_rust_comments(text)
        for match in EXTERNAL_AGENT_FORBIDDEN_TOKENS.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not reintroduce {match.group(0)}; use typed "
                "ExternalAgentSignal values instead (ADR 0252)"
            )
        for match in EXTERNAL_AGENT_SIGN_IN_AS_FAILURE.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not read a failure from the text EXTERNAL_AGENT_SIGN_IN; "
                "match ExternalAgentSignal::SignInRequired instead (ADR 0252)"
            )
        placeholders = [EXTERNAL_AGENT_PLACEHOLDER_PROFILE]
        if rel != EXTERNAL_AGENT_PROFILE_KEY:
            placeholders.append(EXTERNAL_AGENT_PLACEHOLDER_PAIR)
        for match in (m for pattern in placeholders for m in pattern.finditer(cleaned)):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not construct placeholder AcpProfileKey "
                '("requester", "external_agent"); pass a real AcpProfileKey (ADR 0252)'
            )
    return errors


JOURNAL = "server/src/apps/identity/services/execution/conductor/journal.rs"


def check_journal_replay(root):
    """Replay owns its state. Only live writes need rollback on refusal (#1671)."""
    source = (root / JOURNAL).read_text()
    errors = []
    for match in re.finditer(r"(?<!\.)\bstate\s*\.\s*apply\s*\(", source):
        line = source.count("\n", 0, match.start()) + 1
        errors.append(
            f"{JOURNAL}:{line}: use journal::fold or State::appended during replay "
            "to avoid cloning the entire state for every event."
        )
    return errors


OUTSIDE_TX_ROOT_DEF = "crates/aidash-application/src/outside_tx.rs"
OUTSIDE_TX_RUN_ROOT_DEF = "server/src/database/provider_io.rs"
OUTSIDE_TX_SCAN_ROOTS = (
    "server/src",
    "crates/aidash-application/src",
    "crates/aidash-harness/src",
    "crates/aidash-runtime/src",
    "crates/aidash-integrations/src",
)
OUTSIDE_TX_REEXPORTS = {
    "crates/aidash-application/src/lib.rs": 1,
}
OUTSIDE_TX_WITH_ROOT_SITES = {
    ("crates/aidash-application/src/task_group.rs", "lend_root"): 1,
    ("server/src/database/provider_io.rs", "run_root"): 1,
    ("crates/aidash-application/src/outside_tx.rs", "test_root"): 1,
    ("enterprise/crates/aidash-broker/src/lib.rs", "broker_root"): 1,
}
OUTSIDE_TX_RUN_ROOT_REEXPORTS = {
    "server/src/database.rs": 1,
}
OUTSIDE_TX_RUN_ROOT_SITES = {
    ("server/src/apps/execution/views/acp_control.rs", "run_outside"): 1,
    ("server/src/apps/tenant_apps/pod_runtime.rs", "run"): 1,
    ("server/src/apps/collections/app_api_script/model.rs", "generate_with_model"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "admit_app_api"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "app_api_active"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "app"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "app_events"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "app_touch"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "next"): 1,
    ("server/src/apps/tenant_apps/tools.rs", "execute"): 1,
    ("server/src/apps/tenant_apps/views.rs", "rooted"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "effects"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "tests"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "invocations"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "data_flows"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "decide_data_flow"): 1,
    ("server/src/apps/registry/views/script_tools.rs", "try_script"): 1,
    ("enterprise/server/src/billing/service.rs", "change_tier"): 1,
    ("enterprise/server/src/billing/service.rs", "consent"): 1,
    ("enterprise/server/src/billing/views.rs", "account_usage"): 1,
    ("enterprise/server/src/billing/views.rs", "accounts"): 1,
    ("enterprise/server/src/billing/views.rs", "administrator_consent"): 1,
    ("enterprise/server/src/billing/views.rs", "change_tier"): 1,
    ("enterprise/server/src/billing/views.rs", "create_account"): 1,
    ("enterprise/server/src/billing/views.rs", "owner_consent"): 1,
    ("enterprise/server/src/billing/views.rs", "tiers"): 1,
    ("enterprise/server/src/billing/views.rs", "usage"): 1,
    ("enterprise/server/src/billing/views.rs", "usage_csv"): 1,
    ("enterprise/server/src/gcip/views.rs", "exchange"): 1,
    ("enterprise/server/src/gcip/views.rs", "transaction"): 1,
    ("server/src/apps/collections/drive_content.rs", "drive_content"): 1,
    ("server/src/apps/collections/graphql.rs", "turn"): 1,
    ("server/src/apps/drives/index.rs", "run_plan"): 1,
    ("server/src/apps/drives/views.rs", "browse_inner"): 1,
    ("server/src/apps/drives/views.rs", "download"): 1,
    ("server/src/apps/drives/views.rs", "mutation"): 1,
    ("server/src/apps/drives/views.rs", "upload"): 1,
    ("server/src/apps/execution/capabilities/services/federation_previews.rs", "inspect"): 1,
    ("server/src/apps/execution/capabilities/services/federation_previews.rs", "issue"): 1,
    ("server/src/apps/execution/capabilities/services/operations.rs", "read_recheck_maintenance"): 2,
    ("server/src/apps/execution/capabilities/services/reclamation.rs", "join_isolated_under"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "allocations"): 1,
    ("server/src/apps/execution/views/management.rs", "decide_completion_review"): 1,
    ("server/src/apps/workspaces/views/management.rs", "completion_reviews"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "list"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "outages"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "remove_tenant"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "set_deployment"): 1,
    ("server/src/apps/execution/capabilities/views/capacity.rs", "set_tenant"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "handover_ticket"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "live_preview"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "live_preview_stop"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "live_ticket"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "preview_limits"): 1,
    ("server/src/apps/execution/capabilities/views/live_previews.rs", "set_preview_limits"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "apply_patch"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "approval_decide"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "approval_list"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "approval_revoke"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "area_for_run"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "areas"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "command_output_download"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "configure_agent"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "file_read"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "file_search"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "grant_revoke"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "operation_history"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "outbound_get"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "outbound_history"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "python"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "python_cancel"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "python_poll"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_create"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_download"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_inspect"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_list"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_revocation"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "reference_revoke"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "session"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "shell"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "shell_cancel"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "shell_poll"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "skill_import"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "steer"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "thread_delete"): 1,
    ("server/src/apps/execution/capabilities/views/management.rs", "thread_run"): 1,
    ("server/src/apps/execution/capabilities/views/previews.rs", "remote_inspect"): 1,
    ("server/src/apps/execution/capabilities/views/previews.rs", "remote_ticket"): 1,
    ("server/src/apps/execution/generation/services/foreign.rs", "prepare_at"): 1,
    ("server/src/apps/execution/generation/views/foreign.rs", "cancel"): 1,
    ("server/src/apps/execution/generation/views/foreign.rs", "request"): 1,
    ("server/src/apps/execution/generation/views/peer.rs", "cancel_generation"): 1,
    ("server/src/apps/execution/generation/views/peer.rs", "describe_generation"): 1,
    ("server/src/apps/execution/generation/views/peer.rs", "finalize_usage"): 1,
    ("server/src/apps/execution/generation/views/peer.rs", "reserve_usage"): 1,
    ("server/src/apps/execution/generation/views/peer.rs", "verify_usage"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "assign"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "control"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "history"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "policies"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "requests"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "set_policy"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "spec"): 1,
    ("server/src/apps/execution/generation/views/requests.rs", "usage"): 1,
    ("server/src/apps/execution/repositories/context_journal/archive.rs", "run_journal_maintenance"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "admit"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "admit_agent_call"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "check_active"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "external_agent_gateway_active"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "finish"): 1,
    ("server/src/apps/execution/repositories/egress.rs", "record_and_recheck"): 1,
    ("server/src/apps/execution/repositories/egress/attachment.rs", "authorize"): 1,
    ("server/src/apps/execution/repositories/inference.rs", "close_orphaned_inference"): 1,
    ("server/src/apps/execution/repositories/operations/read_recheck.rs", "maintain_read_recheck_targets"): 2,
    ("server/src/apps/execution/repositories/previews.rs", "exchange"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "live"): 1,
    ("server/src/apps/execution/repositories/previews.rs", "served"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "admit_connection"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "charge"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "check_active"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "debit"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "initialize"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "notify_many_hosts"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "record"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "record_refusals"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "refund_usage"): 1,
    ("server/src/apps/execution/repositories/scope_egress.rs", "report_forwarded"): 1,
    ("server/src/apps/execution/repositories/scope_egress/authority.rs", "authenticate"): 1,
    ("server/src/apps/execution/repositories/scope_egress/authority.rs", "current"): 1,
    ("server/src/apps/execution/repositories/settle.rs", "start"): 1,
    ("server/src/apps/execution/repositories/settle.rs", "sweep"): 2,
    ("server/src/apps/execution/repositories/settle.rs", "wake_interventions"): 1,
    ("server/src/apps/execution/repositories/task_pods/storage/reconcile.rs", "tick"): 1,
    ("server/src/apps/execution/repositories/tools/configurator.rs", "perform"): 1,
    ("server/src/apps/execution/repositories/tools/configurator.rs", "scratch_space"): 1,
    ("server/src/apps/execution/services/execution_pod_command.rs", "try_place"): 2,
    ("server/src/apps/execution/services/management.rs", "events"): 1,
    ("server/src/apps/execution/services/management.rs", "human_answer"): 1,
    ("server/src/apps/execution/services/management.rs", "run_media_message"): 1,
    ("server/src/apps/execution/services/management.rs", "run_message"): 1,
    ("server/src/apps/execution/services/management.rs", "setting_answer"): 1,
    ("server/src/apps/execution/services/management.rs", "state"): 1,
    ("server/src/apps/execution/services/metrics.rs", "sample_outages"): 1,
    ("server/src/apps/execution/services/metrics.rs", "sample_runner"): 1,
    ("server/src/apps/execution/services/runtime.rs", "deliver_terminal_messages_until"): 1,
    ("server/src/apps/execution/services/runtime.rs", "run_worker_with_settings"): 1,
    ("server/src/apps/execution/services/runtime.rs", "step_once"): 1,
    ("server/src/apps/execution/services/worker.rs", "run"): 1,
    ("server/src/apps/execution/views/external_agent_history.rs", "get"): 1,
    ("server/src/apps/execution/views/external_agent_history.rs", "list"): 1,
    ("server/src/apps/execution/views/external_agent_history.rs", "put"): 1,
    ("server/src/apps/execution/views/external_agent_sign_in.rs", "callback"): 1,
    ("server/src/apps/execution/views/external_agent_sign_in.rs", "challenge"): 1,
    ("server/src/apps/execution/views/lifecycle.rs", "ready"): 1,
    ("server/src/apps/execution/views/management.rs", "health"): 1,
    ("server/src/apps/execution/views/management.rs", "human_requests"): 1,
    ("server/src/apps/execution/views/management.rs", "run_control"): 1,
    ("server/src/apps/execution/views/management.rs", "run_inference_stream"): 1,
    ("server/src/apps/execution/views/management.rs", "run_subnodes"): 1,
    ("server/src/apps/execution/views/management.rs", "stream"): 1,
    ("server/src/apps/execution/views/management.rs", "subnode_dissolve"): 1,
    ("server/src/apps/execution/views/management.rs", "task_runs"): 1,
    ("server/src/apps/execution/views/management.rs", "thread_runs"): 1,
    ("server/src/apps/federation/peer/views/management.rs", "discover"): 1,
    ("server/src/apps/federation/remote/services/local.rs", "rooted"): 1,
    ("server/src/apps/federation/remote/views/management.rs", "task_delegate"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "abort"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "authority_ticket"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "decision"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "details"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "finish"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "participants"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "prepare"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "read_access"): 1,
    ("server/src/apps/federation/transactions/views/protocol.rs", "reserve"): 1,
    ("server/src/apps/identity/services/bootstrap_command.rs", "execute"): 1,
    ("server/src/apps/identity/services/boundary.rs", "process"): 3,
    ("server/src/apps/identity/services/credential_cells.rs", "authenticate"): 1,
    ("server/src/apps/identity/services/credential_cells.rs", "search_owners"): 1,
    ("server/src/apps/identity/services/demo_data.rs", "execute"): 1,
    ("server/src/apps/identity/services/deployment_administrator_token.rs", "execute"): 1,
    ("server/src/apps/identity/services/embedding_settings_command.rs", "execute"): 1,
    ("server/src/apps/identity/services/execution.rs", "claim"): 1,
    ("server/src/apps/identity/services/execution.rs", "live_preview_start"): 1,
    ("server/src/apps/identity/services/execution.rs", "operation_may_act"): 1,
    ("server/src/apps/identity/services/execution.rs", "retained_after_read"): 1,
    ("server/src/apps/identity/services/execution.rs", "sampling_approval"): 1,
    ("server/src/apps/identity/services/execution.rs", "suspension_paused"): 1,
    ("server/src/apps/identity/services/execution.rs", "use_recheck_blocks"): 1,
    ("server/src/apps/identity/services/execution/conductor/migration/nodes.rs", "handle_apply_decision"): 1,
    ("server/src/apps/identity/services/execution/conductor/migration/nodes.rs", "handle_prepare"): 1,
    ("server/src/apps/identity/services/execution/conductor/migration/nodes.rs", "handle_reread"): 1,
    ("server/src/apps/identity/services/execution/conductor/work_queues.rs", "evaluation_pass_at"): 1,
    ("server/src/apps/identity/services/execution/conductor/work_queues/judge/command.rs", "execute"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "under_tool_lease"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "delegate_external"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "message_limit_in_transaction"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "recheck_admitting_run"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "replace_projected_topology"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "stage_queue_correction"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "start_conducted_handoff"): 1,
    ("server/src/apps/identity/services/execution/testing.rs", "work_queue_settle_ready_items"): 1,
    ("server/src/apps/identity/services/node_purge/copy.rs", "execute"): 1,
    ("server/src/apps/identity/services/peer.rs", "discover_for"): 1,
    ("server/src/apps/identity/services/peer.rs", "task_models_for"): 1,
    ("server/src/apps/identity/services/peer.rs", "tools_discover_for"): 1,
    ("server/src/apps/identity/services/peer/dependencies.rs", "verify"): 1,
    ("server/src/apps/identity/services/peer/execution.rs", "inspect"): 1,
    ("server/src/apps/identity/services/peer/reads.rs", "verify"): 1,
    ("server/src/apps/identity/services/plan_connections.rs", "start"): 1,
    ("server/src/apps/identity/services/policies.rs", "create_request"): 1,
    ("server/src/apps/identity/services/provider_credential_command.rs", "execute"): 1,
    ("server/src/apps/identity/services/remote.rs", "snapshot"): 1,
    ("server/src/apps/identity/services/remote.rs", "verify"): 1,
    ("server/src/apps/identity/services/remote/execution/commands.rs", "allow_attachment"): 1,
    ("server/src/apps/identity/services/remote/execution/commands.rs", "handle_once"): 1,
    ("server/src/apps/identity/services/secret_store_recovery.rs", "execute"): 1,
    ("server/src/apps/identity/services/subject_credential_command.rs", "execute"): 1,
    ("server/src/apps/identity/views/admissions.rs", "admit"): 1,
    ("server/src/apps/identity/views/admissions.rs", "verify"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "add_rule"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "decider"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "delete_rule"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "preferences"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "rules"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "set_thread_mode"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "settings_of"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "thread_mode"): 1,
    ("server/src/apps/identity/views/approval_preferences.rs", "update_preferences"): 1,
    ("server/src/apps/identity/views/budgets.rs", "create"): 1,
    ("server/src/apps/identity/views/budgets.rs", "list"): 1,
    ("server/src/apps/identity/views/budgets.rs", "remove"): 1,
    ("server/src/apps/identity/views/budgets.rs", "update"): 1,
    ("server/src/apps/identity/views/data_protection.rs", "get_policy"): 1,
    ("server/src/apps/identity/views/data_protection.rs", "impact"): 1,
    ("server/src/apps/identity/views/data_protection.rs", "impact_preview"): 1,
    ("server/src/apps/identity/views/data_protection.rs", "update_policy"): 1,
    ("server/src/apps/identity/views/desktop.rs", "authorize"): 1,
    ("server/src/apps/identity/views/desktop.rs", "consent"): 1,
    ("server/src/apps/identity/views/desktop.rs", "exchange"): 1,
    ("server/src/apps/identity/views/desktop.rs", "refresh"): 1,
    ("server/src/apps/identity/views/desktop.rs", "revoke"): 1,
    ("server/src/apps/identity/views/desktop.rs", "start"): 1,
    ("server/src/apps/identity/views/embedding_settings.rs", "get"): 1,
    ("server/src/apps/identity/views/embedding_settings.rs", "update"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "conductor_get"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "conductor_update"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "configurator_thread"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "get"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "judge_get"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "judge_update"): 1,
    ("server/src/apps/identity/views/execution_settings.rs", "update"): 1,
    ("server/src/apps/identity/views/invitations.rs", "inspect"): 1,
    ("server/src/apps/identity/views/invitations.rs", "issue"): 1,
    ("server/src/apps/identity/views/invitations.rs", "list"): 1,
    ("server/src/apps/identity/views/invitations.rs", "redeem"): 1,
    ("server/src/apps/identity/views/invitations.rs", "revoke"): 1,
    ("server/src/apps/identity/views/manual_keys.rs", "registration_change"): 1,
    ("server/src/apps/identity/views/manual_keys.rs", "registration_status"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "authorize"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "consent"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "consent_page"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "entrance_get"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "entrance_post"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "list_clients"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "revoke"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "revoke_client"): 1,
    ("server/src/apps/identity/views/mcp_oauth.rs", "token"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "answer_tool_ask"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "history"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "list"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "remote_tools"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "set"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "set_tool_lists"): 1,
    ("server/src/apps/identity/views/node_registrations.rs", "tool_asks"): 1,
    ("server/src/apps/identity/views/nodes.rs", "create"): 1,
    ("server/src/apps/identity/views/nodes.rs", "delete"): 1,
    ("server/src/apps/identity/views/nodes.rs", "list"): 1,
    ("server/src/apps/identity/views/nodes.rs", "make_default"): 1,
    ("server/src/apps/identity/views/nodes.rs", "purge"): 1,
    ("server/src/apps/identity/views/nodes.rs", "relabel"): 1,
    ("server/src/apps/identity/views/nodes.rs", "restore"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "ceiling"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "delete_ceiling"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "delete_record"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "get_record"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "list"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "put_ceiling"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "put_collection"): 1,
    ("server/src/apps/identity/views/oauth_clients.rs", "put_record"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "callback"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "disconnect"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "force_disconnect"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "list"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "members"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "probe"): 1,
    ("server/src/apps/identity/views/oauth_connections.rs", "start"): 1,
    ("server/src/apps/identity/views/org_chart.rs", "chart"): 1,
    ("server/src/apps/identity/views/org_chart.rs", "stop_flow"): 1,
    ("server/src/apps/identity/views/peer_execution.rs", "activate"): 1,
    ("server/src/apps/identity/views/peer_execution.rs", "control"): 1,
    ("server/src/apps/identity/views/peer_execution.rs", "decline_call"): 1,
    ("server/src/apps/identity/views/peer_execution.rs", "message"): 1,
    ("server/src/apps/identity/views/peer_execution.rs", "status"): 1,
    ("server/src/apps/identity/views/peer_mappings.rs", "history"): 1,
    ("server/src/apps/identity/views/peer_mappings.rs", "list"): 1,
    ("server/src/apps/identity/views/peer_mappings.rs", "set"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "complete"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "disconnect"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "models"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "received"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "start"): 1,
    ("server/src/apps/identity/views/plan_connections.rs", "status"): 1,
    ("server/src/apps/identity/views/policies.rs", "approve_catalog"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_impact"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_mail_preference"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_requests_mine"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_requests_pending"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_requests_pending_count"): 1,
    ("server/src/apps/identity/views/policies.rs", "catalog_review"): 1,
    ("server/src/apps/identity/views/policies.rs", "create_catalog_request"): 1,
    ("server/src/apps/identity/views/policies.rs", "credentials"): 1,
    ("server/src/apps/identity/views/policies.rs", "decisions"): 1,
    ("server/src/apps/identity/views/policies.rs", "decline_catalog_request"): 1,
    ("server/src/apps/identity/views/policies.rs", "evaluate"): 1,
    ("server/src/apps/identity/views/policies.rs", "issue_credential"): 1,
    ("server/src/apps/identity/views/policies.rs", "replace"): 1,
    ("server/src/apps/identity/views/policies.rs", "revisions"): 1,
    ("server/src/apps/identity/views/policies.rs", "revoke_credential"): 1,
    ("server/src/apps/identity/views/policies.rs", "safety_stops"): 1,
    ("server/src/apps/identity/views/policies.rs", "set_catalog"): 1,
    ("server/src/apps/identity/views/policies.rs", "set_catalog_mail_preference"): 1,
    ("server/src/apps/identity/views/policies.rs", "simulate"): 1,
    ("server/src/apps/identity/views/policies.rs", "snapshot"): 1,
    ("server/src/apps/identity/views/policies.rs", "submit_catalog_review"): 1,
    ("server/src/apps/identity/views/policies.rs", "transaction_revocations"): 1,
    ("server/src/apps/identity/views/policies.rs", "withdraw_catalog_request"): 1,
    ("server/src/apps/identity/views/provider_authorizations.rs", "callback"): 1,
    ("server/src/apps/identity/views/provider_authorizations.rs", "start"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "delete_record"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "get_binding"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "get_record"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "list"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "list_bindings"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "revoke"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "supply"): 1,
    ("server/src/apps/identity/views/provider_credentials.rs", "update_binding"): 1,
    ("server/src/apps/identity/views/remote_commands.rs", "delivery_chunk"): 1,
    ("server/src/apps/identity/views/remote_commands.rs", "delivery_commit"): 1,
    ("server/src/apps/identity/views/remote_commands.rs", "delivery_prepare"): 1,
    ("server/src/apps/identity/views/remote_execution.rs", "activate"): 1,
    ("server/src/apps/identity/views/remote_execution.rs", "activation_binding"): 1,
    ("server/src/apps/identity/views/remote_execution.rs", "control"): 1,
    ("server/src/apps/identity/views/remote_execution.rs", "decline_call"): 1,
    ("server/src/apps/identity/views/remote_execution.rs", "message"): 1,
    ("server/src/apps/identity/views/remote_grants.rs", "agent_inspection"): 1,
    ("server/src/apps/identity/views/remote_grants.rs", "describe"): 1,
    ("server/src/apps/identity/views/remote_grants.rs", "prepare"): 1,
    ("server/src/apps/identity/views/remote_grants.rs", "revoke"): 1,
    ("server/src/apps/identity/views/remote_grants.rs", "task_models"): 1,
    ("server/src/apps/identity/views/sessions.rs", "activity"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_approve"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_disable_mapping"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_erase_display"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_identities"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_identity"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_mappings"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_registrations"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_reject"): 1,
    ("server/src/apps/identity/views/sessions.rs", "admin_restore_identity"): 1,
    ("server/src/apps/identity/views/sessions.rs", "backchannel_logout"): 1,
    ("server/src/apps/identity/views/sessions.rs", "callback"): 1,
    ("server/src/apps/identity/views/sessions.rs", "deployment_administrator_grant"): 1,
    ("server/src/apps/identity/views/sessions.rs", "deployment_administrator_grants"): 1,
    ("server/src/apps/identity/views/sessions.rs", "login"): 1,
    ("server/src/apps/identity/views/sessions.rs", "login_discovery"): 1,
    ("server/src/apps/identity/views/sessions.rs", "logout"): 1,
    ("server/src/apps/identity/views/sessions.rs", "logout_all"): 1,
    ("server/src/apps/identity/views/sessions.rs", "registration_create"): 1,
    ("server/src/apps/identity/views/sessions.rs", "registration_status"): 1,
    ("server/src/apps/identity/views/sessions.rs", "session_info"): 1,
    ("server/src/apps/identity/views/site_signins.rs", "administer"): 1,
    ("server/src/apps/identity/views/site_signins.rs", "delete_mine"): 1,
    ("server/src/apps/identity/views/site_signins.rs", "mine"): 1,
    ("server/src/apps/identity/views/standing_instructions.rs", "node"): 1,
    ("server/src/apps/identity/views/standing_instructions.rs", "node_update"): 1,
    ("server/src/apps/identity/views/standing_instructions.rs", "tenant"): 1,
    ("server/src/apps/identity/views/standing_instructions.rs", "tenant_update"): 1,
    ("server/src/apps/identity/views/state_management.rs", "control"): 1,
    ("server/src/apps/identity/views/state_management.rs", "get"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "approve"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "cache_diagnostics"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "credential_maximum"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "disable_mapping"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "invitation_approvals"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "leave"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "mappings"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "overview"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "registrations"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "reject"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "set_credential_maximum"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "set_subnode_limits"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "subnode_limits"): 1,
    ("server/src/apps/identity/views/tenant_administration.rs", "update_memberships"): 1,
    ("server/src/apps/identity/views/tenant_secrets.rs", "delete_record"): 1,
    ("server/src/apps/identity/views/tenant_secrets.rs", "get_record"): 1,
    ("server/src/apps/identity/views/tenant_secrets.rs", "list"): 1,
    ("server/src/apps/identity/views/tenant_secrets.rs", "put_record"): 1,
    ("server/src/apps/identity/views/tenants.rs", "create"): 1,
    ("server/src/apps/identity/views/tenants.rs", "delete"): 1,
    ("server/src/apps/identity/views/tenants.rs", "list"): 1,
    ("server/src/apps/identity/views/tenants.rs", "purge"): 1,
    ("server/src/apps/identity/views/tenants.rs", "recreate_personal"): 1,
    ("server/src/apps/identity/views/tenants.rs", "relabel"): 1,
    ("server/src/apps/identity/views/tenants.rs", "restore"): 1,
    ("server/src/apps/identity/views/time_zones.rs", "mine"): 1,
    ("server/src/apps/identity/views/time_zones.rs", "set_mine"): 1,
    ("server/src/apps/identity/views/time_zones.rs", "set_tenant_default"): 1,
    ("server/src/apps/knowledge/services/service.rs", "search"): 1,
    ("server/src/apps/knowledge/services/worker.rs", "run"): 1,
    ("server/src/apps/knowledge/services/worker.rs", "run_reembedding"): 1,
    ("server/src/apps/knowledge/services/worker.rs", "sweep"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "cleanup"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "configure"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "delete"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "entries"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "history"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "index"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "put"): 1,
    ("server/src/apps/knowledge/views/entries.rs", "reindex"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "assign"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "assignment"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "grant_unshare"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "grants_list"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "learning"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "participant"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "participants"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "promotion_create"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "promotion_preview"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "reconciliation_counter_evidence_acknowledge"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "reconciliation_counter_evidence_list"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "reconciliation_pin_clear"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "reconciliation_supersession_undo"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "reconciliation_supersessions_list"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "update_learning"): 1,
    ("server/src/apps/knowledge/views/memory.rs", "upgrade"): 1,
    ("server/src/apps/knowledge/views/peer.rs", "query"): 1,
    ("server/src/apps/knowledge/views/peer.rs", "verify"): 1,
    ("server/src/apps/knowledge/views/provenance.rs", "run_receipt"): 1,
    ("server/src/apps/marketplace/services/duty_templates.rs", "draft"): 1,
    ("server/src/apps/marketplace/services/duty_templates.rs", "install"): 1,
    ("server/src/apps/marketplace/services/duty_templates.rs", "publish"): 1,
    ("server/src/apps/marketplace/services/duty_templates.rs", "update"): 1,
    ("server/src/apps/marketplace/services/management.rs", "activate"): 1,
    ("server/src/apps/marketplace/services/management.rs", "administration"): 1,
    ("server/src/apps/marketplace/services/management.rs", "approve_set"): 1,
    ("server/src/apps/marketplace/services/management.rs", "browse"): 1,
    ("server/src/apps/marketplace/services/management.rs", "change_audience"): 1,
    ("server/src/apps/marketplace/services/management.rs", "configure"): 1,
    ("server/src/apps/marketplace/services/management.rs", "detail"): 1,
    ("server/src/apps/marketplace/services/management.rs", "install"): 1,
    ("server/src/apps/marketplace/services/management.rs", "installation"): 1,
    ("server/src/apps/marketplace/services/management.rs", "list_installations"): 1,
    ("server/src/apps/marketplace/services/management.rs", "publication_access"): 1,
    ("server/src/apps/marketplace/services/management.rs", "publish"): 1,
    ("server/src/apps/marketplace/services/management.rs", "read_consent"): 1,
    ("server/src/apps/marketplace/services/management.rs", "recall"): 1,
    ("server/src/apps/marketplace/services/management.rs", "secret_readiness"): 1,
    ("server/src/apps/marketplace/services/management.rs", "sources"): 1,
    ("server/src/apps/registry/services/agent_plugin_import.rs", "import"): 1,
    ("server/src/apps/registry/services/agent_plugin_import.rs", "list_tools"): 1,
    ("server/src/apps/registry/services/knowledge.rs", "cancel_document"): 1,
    ("server/src/apps/registry/services/knowledge.rs", "create"): 1,
    ("server/src/apps/registry/services/knowledge.rs", "documents"): 1,
    ("server/src/apps/registry/services/knowledge.rs", "retry_document"): 1,
    ("server/src/apps/registry/services/management.rs", "import_playbook"): 1,
    ("server/src/apps/registry/services/management.rs", "mcp_tool_hint"): 1,
    ("server/src/apps/registry/services/management.rs", "registry_create"): 1,
    ("server/src/apps/registry/services/management.rs", "registry_get"): 1,
    ("server/src/apps/registry/services/management.rs", "registry_list"): 1,
    ("server/src/apps/registry/services/management.rs", "registry_versions"): 1,
    ("server/src/apps/registry/services/management.rs", "secret_readiness"): 1,
    ("server/src/apps/registry/services/management.rs", "skill_import"): 1,
    ("server/src/apps/registry/services/management.rs", "source_revocations"): 1,
    ("server/src/apps/registry/services/reference_documents.rs", "validate_claim_tenant"): 1,
    ("server/src/apps/registry/workbench/services/test.rs", "start"): 3,
    ("server/src/apps/registry/workbench/views/audit.rs", "audit"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "archive"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "create"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "duplicate"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "get"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "list"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "register"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "save"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "share"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "shares"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "transfer"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "validate"): 1,
    ("server/src/apps/registry/workbench/views/drafts.rs", "versions"): 1,
    ("server/src/apps/registry/workbench/views/incident.rs", "create"): 1,
    ("server/src/apps/registry/workbench/views/incident.rs", "events"): 1,
    ("server/src/apps/registry/workbench/views/incident.rs", "get"): 1,
    ("server/src/apps/registry/workbench/views/incident.rs", "list"): 1,
    ("server/src/apps/registry/workbench/views/incident.rs", "update"): 1,
    ("server/src/apps/registry/workbench/views/profile.rs", "administered"): 1,
    ("server/src/apps/registry/workbench/views/profile.rs", "list"): 1,
    ("server/src/apps/registry/workbench/views/profile.rs", "put"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "answer_approval"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "get_limits"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "sessions"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "set_limits"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "stop"): 1,
    ("server/src/apps/registry/workbench/views/test.rs", "tenant_limits"): 1,
    ("server/src/apps/registry/workbench/views/trust.rs", "inspect"): 1,
    ("server/src/apps/registry/workbench/views/trust.rs", "permission_context"): 1,
    ("server/src/apps/registry/workbench/views/trust.rs", "report"): 1,
    ("server/src/apps/uploads/views.rs", "append"): 1,
    ("server/src/apps/uploads/views.rs", "create"): 1,
    ("server/src/apps/uploads/views.rs", "status"): 1,
    ("server/src/apps/uploads/views.rs", "terminate"): 1,
    ("server/src/apps/workspaces/repositories/scratch.rs", "wipe_pending_thread"): 1,
    ("server/src/apps/workspaces/services/channels.rs", "describe"): 1,
    ("server/src/apps/workspaces/services/channels.rs", "download"): 1,
    ("server/src/apps/workspaces/services/channels.rs", "history"): 1,
    ("server/src/apps/workspaces/services/channels.rs", "post_message"): 1,
    ("server/src/apps/workspaces/services/duties.rs", "execute_inner"): 1,
    ("server/src/apps/workspaces/services/duty_events.rs", "execute_inner"): 1,
    ("server/src/apps/workspaces/services/duty_events.rs", "receive"): 1,
    ("server/src/apps/workspaces/services/management.rs", "kanban"): 1,
    ("server/src/apps/workspaces/services/management.rs", "lift_send_hold"): 1,
    ("server/src/apps/workspaces/services/management.rs", "queue_breaker"): 1,
    ("server/src/apps/workspaces/services/management.rs", "queue_limit"): 1,
    ("server/src/apps/workspaces/services/management.rs", "queue_pilot"): 1,
    ("server/src/apps/workspaces/services/management.rs", "save_playbook_draft"): 1,
    ("server/src/apps/workspaces/services/management.rs", "save_topology"): 1,
    ("server/src/apps/workspaces/services/management.rs", "set_thread_visibility"): 1,
    ("server/src/apps/workspaces/services/management.rs", "task_abandon"): 1,
    ("server/src/apps/workspaces/services/management.rs", "task_call_acknowledge"): 1,
    ("server/src/apps/workspaces/services/management.rs", "task_create"): 1,
    ("server/src/apps/workspaces/services/management.rs", "task_goal"): 1,
    ("server/src/apps/workspaces/services/management.rs", "task_list"): 1,
    ("server/src/apps/workspaces/services/management.rs", "thread_correct"): 1,
    ("server/src/apps/workspaces/services/management.rs", "thread_create"): 2,
    ("server/src/apps/workspaces/services/management.rs", "thread_get"): 1,
    ("server/src/apps/workspaces/services/management.rs", "thread_update"): 1,
    ("server/src/apps/workspaces/services/management.rs", "topology"): 1,
    ("server/src/apps/workspaces/services/management.rs", "topology_history"): 1,
    ("server/src/apps/workspaces/services/management.rs", "topology_request"): 1,
    ("server/src/apps/workspaces/services/scratch.rs", "allocation"): 1,
    ("server/src/apps/workspaces/services/scratch.rs", "changes"): 1,
    ("server/src/apps/workspaces/services/scratch.rs", "execute_inner"): 1,
    ("server/src/apps/workspaces/services/scratch.rs", "reset_system"): 1,
    ("server/src/apps/workspaces/views/channels.rs", "channel_attachment_upload"): 1,
    ("server/src/apps/workspaces/views/duty_events.rs", "node_event"): 1,
    ("server/src/apps/workspaces/views/management.rs", "reports"): 1,
    ("server/src/apps/workspaces/views/management.rs", "thread_list"): 1,
    ("server/src/bin/local-dev-db.rs", "main"): 1,
    ("server/src/bootstrap.rs", "initialize_as"): 4,
    ("server/src/bootstrap.rs", "spawn_activation_service"): 1,
    ("server/src/bootstrap.rs", "spawn_activation_workers"): 1,
    ("server/src/bootstrap.rs", "start"): 19,
    ("server/src/bootstrap/management.rs", "run"): 1,
    ("server/src/bootstrap/workload/attachment.rs", "handle"): 2,
    ("server/src/database/cells.rs", "follow"): 1,
    ("server/src/database/cells.rs", "refresh"): 1,
    ("server/src/database/cells.rs", "thread"): 1,
    ("server/src/database/contention.rs", "sample_holder"): 1,
    ("server/src/database/provider_io.rs", "test_root"): 1,
}
OUTSIDE_TX_HINT_TOKENS = (
    "with_root",
    "test_root",
    "run_root",
    "OutsideTx",
    "outside_tx",
    "provider_io",
    "aidash_application",
)
OUTSIDE_TX_WITH_ROOT = re.compile(r"(?:\br#)?\bwith_root\b")
OUTSIDE_TX_RUN_ROOT = re.compile(r"(?:\br#)?\brun_root\b")
OUTSIDE_TX_TEST_ROOT = re.compile(r"(?:\br#)?\btest_root\b")
OUTSIDE_TX_TEST_ROOT_CALL = re.compile(r"\btest_root(?=\s*\()")
OUTSIDE_TX_PUB_USE = re.compile(r"\bpub(?:\s*\([^)]*\))?\s+use\s+([^;]+);")
OUTSIDE_TX_REEXPORT_TOKEN = re.compile(r"\b(?:OutsideTx|outside_tx)\b")
OUTSIDE_TX_RUN_ROOT_REEXPORT_TOKEN = re.compile(r"\b(?:run_root|provider_io)\b")
OUTSIDE_TX_GLOB_OUTSIDE = re.compile(r"\b(?:aidash_application|outside_tx)\s*::\s*\*")
OUTSIDE_TX_GLOB_RUN_ROOT = re.compile(r"\b(?:database|provider_io)\s*::\s*\*")
OUTSIDE_TX_QUALIFIED_WITH_ROOT = re.compile(r"\bOutsideTx\s*::\s*(?:<[^;{}]*>\s*::\s*)?$")
OUTSIDE_TX_FN_PREFIX = re.compile(r"\bfn\s+$")


def _outside_tx_scan_roots(root):
    roots = list(OUTSIDE_TX_SCAN_ROOTS)
    enterprise = root / "enterprise"
    if enterprise.is_dir():
        for path in sorted(enterprise.rglob("src")):
            if path.is_dir():
                rel = path.relative_to(root).as_posix()
                if "target" not in pathlib.PurePosixPath(rel).parts:
                    roots.append(rel)
    return tuple(dict.fromkeys(roots))


RUST_BRACE = re.compile(r"[{}]")
RUST_HEADER_EDGE = re.compile(r"[(){;]")


def _function_spans(text):
    """Return [(name, start, end)] for every Rust fn item body in lex-cleaned text."""
    ends, opened = {}, []
    for brace in RUST_BRACE.finditer(text):
        if brace.group() == "{":
            opened.append(brace.start())
        elif opened:
            ends[opened.pop()] = brace.end()
    spans = []
    for header in RUST_FN_HEADER.finditer(text):
        paren = 0
        for edge in RUST_HEADER_EDGE.finditer(text, header.end()):
            if edge.group() in "()":
                paren += 1 if edge.group() == "(" else -1
            elif paren <= 0:
                if edge.start() in ends:
                    spans.append((header.group(1), edge.start(), ends[edge.start()]))
                break
    return spans


def _enclosing_fn(spans, offset):
    best = None
    for name, start, end in spans:
        if start <= offset < end and (best is None or (end - start) < best[1]):
            best = (name, end - start)
    return best[0] if best else None


OUTSIDE_TX_LENT = re.compile(r"&\s*(?:'\w+\s+)?mut\s+(?:[\w]+\s*::\s*)*OutsideTx\b")
OUTSIDE_TX_OTHER_TASK = re.compile(
    r"\b(?:\w*spawn\w*|\w*isolated\w*|block_on)\s*(?:::\s*<[^;{}()]*>\s*)?\("
)


# A `TaskGroup` gives its children an owner and takes the caller's token first. The future of
# any other `spawn` comes first, and its task has no owner.
OUTSIDE_TX_BARE_SPAWN = re.compile(r"\bspawn(?:_local|_on)?\s*\(")
OUTSIDE_TX_ROOT_ENTRY = re.compile(r"\b(?:run_root|with_root)\s*\(")
OUTSIDE_TX_OWNER_CALL = re.compile(r"\b(?:run_owner|with_owner)\s*\(")


def _paren_end(text, start):
    depth = 0
    for match in RUST_PAREN.finditer(text, start):
        depth += 1 if match.group() == "(" else -1
        if depth == 0:
            return match.end()
    return len(text)


def _borrows_token(clean, start):
    """Whether the function whose body starts at `start` takes the token of its caller."""
    header = max(clean.rfind("}", 0, start), clean.rfind(";", 0, start), clean.rfind("{", 0, start))
    # `impl AsyncFnOnce(&mut OutsideTx)` lends to the closure, not to this body.
    parameters = re.sub(r"\bFn\w*\s*\([^)]*\)|\bAsyncFn\w*\s*\([^)]*\)", "", clean[header + 1 : start])
    return OUTSIDE_TX_LENT.search(parameters) is not None


# Fixtures of another crate. Their roots open on the task of the test that calls them.
OUTSIDE_TX_FIXTURE_ROOTS = ("crates/aidash-server-test-support/src",)
OUTSIDE_TX_ENTRIES = frozenset({"test_root", "run_root"})
OUTSIDE_TX_ENTRY_CALL = re.compile(r"\b(?:test_root|run_root)\s*\(")
OUTSIDE_TX_LENDING_CLOSURE = re.compile(r"\|\s*(?:mut\s+)?_?outside\w*\s*(?::[^|]*)?\|")
RUST_PAREN = re.compile(r"[()]")
RUST_TEST_ATTRIBUTE = re.compile(r"#\[(?:cfg\s*\(\s*test|(?:\w+::)*test)\b")
RUST_FN_NAME = re.compile(r"\bfn\s+(\w+)")
RUST_CALL = re.compile(r"\b(?<!fn )([a-z_]\w*)\s*(?:::\s*<[^;{}()]*>\s*)?\(")
RUST_CALL_QUALIFIER = re.compile(r"(?:(\.)|\b(\w+)\s*::)\s*$")


def _helper_roots(sources, lex):
    """`{path: {(offset, paren, name)}}`: calls in test code of helpers that enter a root on their
    caller's task, however many helpers lie between.

    The name decides: the only function of that name in the module that the call names, or else
    in the tree. A helper that takes the caller's token, or enters the root on a task of its
    own, is none.
    """
    defined = {rel: collections.Counter(RUST_FN_NAME.findall(raw)) for rel, raw in sources.items()}
    homes, modules = collections.defaultdict(list), collections.defaultdict(list)
    for rel, names in defined.items():
        for name in names:
            homes[name].append(rel)
            modules[pathlib.PurePosixPath(rel).stem, name].append(rel)

    functions = {}
    for rel, raw in sources.items():
        if is_test_rs(rel) or rel.startswith(OUTSIDE_TX_FIXTURE_ROOTS):
            items = [(0, len(raw))]
        elif RUST_TEST_ATTRIBUTE.search(raw):
            items = list(_iter_test_item_spans(lex(rel)[1]))
        else:
            continue
        functions[rel] = [
            (start, end, name)
            for name, start, end in _function_spans(lex(rel)[1])
            if any(first <= start < last for first, last in items)
        ]
    candidates = OUTSIDE_TX_ENTRIES.union(name for spans in functions.values() for _, _, name in spans)
    calls = {
        rel: [(m.start(), m.end() - 1, m[1]) for m in RUST_CALL.finditer(lex(rel)[1]) if m[1] in candidates]
        for rel in functions
    }
    entering, found = {}, collections.defaultdict(set)

    @functools.cache
    def elsewhere(rel):
        return list(_deferred_task_arg_spans(lex(rel)[1], OUTSIDE_TX_OTHER_TASK))

    def is_helper(clean, offset, name):
        qualifier = RUST_CALL_QUALIFIER.search(clean, max(0, offset - 80), offset)
        method, module = qualifier.groups() if qualifier else (None, None)
        files = modules.get((module, name)) or homes[name]
        # A method is called on a value, and a function is not.
        return (
            len(files) == 1
            and defined[files[0]][name] == 1
            and entering.get((files[0], name)) == bool(method)
        )

    fresh = OUTSIDE_TX_ENTRIES
    while fresh:
        names, fresh = fresh, set()
        for rel, named in calls.items():
            clean = lex(rel)[1]
            for offset, paren, name in named:
                if name not in names:
                    continue
                around = [span for span in functions[rel] if span[0] < offset < span[1]]
                if not around:
                    continue
                if name not in OUTSIDE_TX_ENTRIES:
                    if not is_helper(clean, offset, name):
                        continue
                    found[rel].add((offset, paren, name))
                start, _, owner = max(around)
                if (
                    (rel, owner) in entering
                    or defined[rel][owner] != 1
                    or _borrows_token(clean, start)
                    or any(start < first <= offset < last for first, last in elsewhere(rel))
                ):
                    continue
                signature = clean[clean.rfind("fn", 0, start) : start].partition(")")[0]
                entering[rel, owner] = re.search(r"\bself\b", signature) is not None
                fresh.add(owner)
    return found


def _unowned_roots(clean):
    """Offsets of the roots that a spawned task enters with no owner to lend them."""
    owned = [(m.start(), _paren_end(clean, m.end() - 1)) for m in OUTSIDE_TX_OWNER_CALL.finditer(clean)]
    tasks = list(_deferred_task_arg_spans(clean, OUTSIDE_TX_OTHER_TASK))
    found = []
    for call in OUTSIDE_TX_BARE_SPAWN.finditer(clean):
        paren = call.end() - 1
        start, end = next(_split_top_level_args(clean, paren, _paren_end(clean, paren)), (paren, paren))
        start = end - len(clean[start:end].lstrip())
        for root in OUTSIDE_TX_ROOT_ENTRY.finditer(clean, start, end):
            offset = root.start()
            lent = any(start <= first < offset < last for first, last in owned)
            nested = any(start < first <= offset < last for first, last in tasks)
            if not (lent or nested):
                found.append(offset)
    return found


def _nested_test_roots(clean, helpers=()):
    """`(offset, helper)` of roots entered on a task that already holds a token.

    `helper` names the test helper that enters the root, and is None for a `test_root` call.
    """
    calls = [(m.start(), m.end(), None) for m in OUTSIDE_TX_TEST_ROOT_CALL.finditer(clean)]
    calls += sorted(helpers)
    if not calls:
        return []
    lent = [(m.start(), _paren_end(clean, m.end() - 1)) for m in OUTSIDE_TX_ENTRY_CALL.finditer(clean)]
    for _, paren, _ in helpers:
        end = _paren_end(clean, paren)
        if OUTSIDE_TX_LENDING_CLOSURE.search(clean, paren, end):
            lent.append((paren, end))
    lent += [(start, end) for _, start, end in _function_spans(clean) if _borrows_token(clean, start)]
    elsewhere = list(_deferred_task_arg_spans(clean, OUTSIDE_TX_OTHER_TASK))
    return [
        (offset, name)
        for offset, _, name in calls
        if any(
            start < offset < end and not any(start < s <= offset < e for s, e in elsewhere)
            for start, end in lent
        )
    ]


# A fixture call that opens a transaction on the task of its caller. SQLx's own `begin()`
# takes no argument and is not counted. `begin_elsewhere` counts for another task.
OUTSIDE_TX_FIXTURE_OPENER = (
    r"\.\s*begin(?:_serializable|_read_only)?\s*\(\s*(?=[^\s)])|\bAccess\s*::\s*begin\w*\s*\("
)
# Helpers of the test database that return the open transaction itself.
OUTSIDE_TX_FIXTURE_HELPERS = frozenset({"begin_in", "begin_fixture"})
OUTSIDE_TX_BINDING = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;{}]*)?=(?!=)")
OUTSIDE_TX_OPEN_RESULT = re.compile(r"(?<![&\w])(?:Transaction|ReadOnlyTx|Access)\b")
OUTSIDE_TX_REFUSED = re.compile(r"\.\s*(?:err|unwrap_err|expect_err|is_err)\s*\(")
OUTSIDE_TX_UNWRAPPED = re.compile(r"(?:\?|\.\s*(?:unwrap|expect)\s*\()")
RUST_BRACKET_OR_END = re.compile(r"[()\[\]{};]")


def _statement_end(text, start):
    """Offset of the `;` that ends a statement, or of the bracket that closes its block."""
    depth = 0
    for match in RUST_BRACKET_OR_END.finditer(text, start):
        if match.group() in "([{":
            depth += 1
        elif match.group() in ")]}":
            if depth == 0:
                return match.start()
            depth -= 1
        elif depth == 0:
            return match.start()
    return len(text)


def _last_expression(text, start):
    """`(start, end)` of the expression that ends the block around `start`."""
    end = _statement_end(text, start)
    while end < len(text) and text[end] == ";":
        start = end + 1
        end = _statement_end(text, start)
    return start, end


def _outer_match(pattern, value):
    """The first match that no bracket of `value` encloses."""
    for match in pattern.finditer(value):
        before = value[: match.start()]
        if all(before.count(a) <= before.count(b) for a, b in ("()", "[]", "{}")):
            return match
    return None


def _test_roots_beside_transactions(clean, helpers=()):
    """`(root, helper, binding)` where a task enters a root with its transaction open.

    Reads one function at a time: a transaction bound by a pattern, kept in a struct or
    returned by a helper of another file stays unseen.
    """
    roots = [(m.start(), None) for m in OUTSIDE_TX_TEST_ROOT_CALL.finditer(clean)]
    roots += [(at, name) for at, _, name in sorted(helpers)]
    if not roots:
        return []

    def opener(helpers):
        named = "|".join(map(re.escape, sorted(helpers)))
        return re.compile(rf"{OUTSIDE_TX_FIXTURE_OPENER}|(?<!fn )\b({named})\s*\(")

    opens = opener(OUTSIDE_TX_FIXTURE_HELPERS)
    helpers = set(OUTSIDE_TX_FIXTURE_HELPERS)
    for name, start, end in _function_spans(clean):
        _, arrow, returned = clean[clean.rfind("fn", 0, start) : start].rpartition("->")
        if arrow and OUTSIDE_TX_OPEN_RESULT.search(returned) and opens.search(clean, start, end):
            helpers.add(name)
    opens = opener(helpers)
    elsewhere = list(_deferred_task_arg_spans(clean, OUTSIDE_TX_OTHER_TASK))
    found = []
    for binding in OUTSIDE_TX_BINDING.finditer(clean):
        end = _statement_end(clean, binding.end())
        value = clean[binding.end() : end]
        opened = _outer_match(opens, value)
        if opened is None or _outer_match(OUTSIDE_TX_REFUSED, value):
            continue
        name, block = binding.group(1), _last_expression(clean, end)[1]
        # A `Result` that nothing unwraps is the refusal that the test expects.
        if not (
            opened.group(1)
            or OUTSIDE_TX_UNWRAPPED.search(value, opened.end())
            or re.compile(rf"\b{name}\s*{OUTSIDE_TX_UNWRAPPED.pattern}").search(clean, end, block)
        ):
            continue
        ended = re.compile(
            rf"\b{name}\b(?:\s*\.\s*(?:unwrap|expect)\s*\([^()]*\))?"
            r"\s*\.\s*(?:commit|rollback|finish|close|into_)\w*\s*\("
            rf"|(?:[({{,]|(?<!:):)\s*{name}\s*[,)}}]"
        ).search(clean, end, block)
        held = ended.start() if ended else block
        found.extend(
            (call, helper, binding.start())
            for call, helper in roots
            if end < call < held and not any(end < s <= call < e for s, e in elsewhere)
        )
    return found


def check_outside_tx_roots(
    root,
    *,
    with_root_sites=None,
    run_root_sites=None,
    outside_tx_reexports=None,
    run_root_reexports=None,
    check_stale=None,
):
    """Restrict OutsideTx root issuance and re-exports to approved sites (ADR 0234)."""
    if with_root_sites is None:
        with_root_sites = OUTSIDE_TX_WITH_ROOT_SITES
    if run_root_sites is None:
        run_root_sites = OUTSIDE_TX_RUN_ROOT_SITES
    if outside_tx_reexports is None:
        outside_tx_reexports = OUTSIDE_TX_REEXPORTS
    if run_root_reexports is None:
        run_root_reexports = OUTSIDE_TX_RUN_ROOT_REEXPORTS
    if check_stale is None:
        check_stale = (root / OUTSIDE_TX_ROOT_DEF).is_file()

    errors = []
    seen_with_root = {}
    seen_run_root = {}
    seen_outside_tx_reexports = {}
    seen_run_root_reexports = {}
    seen_with_root_def = 0
    seen_run_root_def = 0

    sources = {
        rel: path.read_text()
        for rel, path in rust_files_under(root, *_outside_tx_scan_roots(root), *OUTSIDE_TX_FIXTURE_ROOTS)
    }
    lex = functools.cache(lambda rel: _scan_rust_lex(sources[rel]))
    helper_roots = _helper_roots(sources, lex)
    for rel, raw in sources.items():
        helpers = helper_roots.get(rel, ())
        if helpers or "test_root" in raw:
            _, lexed = lex(rel)
            for offset, helper in _nested_test_roots(lexed, helpers):
                line = lexed.count("\n", 0, offset) + 1
                second = (
                    f"the root that `{helper}` enters panics; call it outside the first root"
                    if helper
                    else "a second root panics; use the lent token"
                )
                errors.append(f"{rel}:{line}: this task already holds an OutsideTx, so {second} (ADR 0234)")
            for offset, helper, opened in _test_roots_beside_transactions(lexed, helpers):
                line = lexed.count("\n", 0, offset) + 1
                entered = f"the root that `{helper}` enters" if helper else "the root"
                errors.append(
                    f"{rel}:{line}: this task still holds the transaction of line "
                    f"{lexed.count(chr(10), 0, opened) + 1}, so {entered} panics; end it first or open "
                    "it with begin_elsewhere (ADR 0234)"
                )
        if rel.startswith(OUTSIDE_TX_FIXTURE_ROOTS):
            continue
        if is_test_rs(rel):
            continue
        if not (
            any(token in raw for token in OUTSIDE_TX_HINT_TOKENS)
            or ("database" in raw and "*" in raw and "use " in raw)
        ):
            continue
        _, clean = _strip_test_items(*lex(rel))
        spans = _function_spans(clean)
        run_root_reexport_spans = []

        for offset in _unowned_roots(clean):
            errors.append(
                f"{rel}:{clean.count(chr(10), 0, offset) + 1}: this task was spawned and has no owner, so "
                "its root panics; wrap it in run_owner (ADR 0234)"
            )

        for pub_use in OUTSIDE_TX_PUB_USE.finditer(clean):
            tree = pub_use.group(1)
            line = clean.count("\n", 0, pub_use.start()) + 1
            if OUTSIDE_TX_WITH_ROOT.search(tree):
                errors.append(
                    f"{rel}:{line}: do not re-export with_root; OutsideTx issuance is restricted "
                    "to approved roots (ADR 0234)"
                )
            if OUTSIDE_TX_REEXPORT_TOKEN.search(tree) or OUTSIDE_TX_GLOB_OUTSIDE.search(tree):
                if rel in outside_tx_reexports and not OUTSIDE_TX_GLOB_OUTSIDE.search(tree):
                    seen_outside_tx_reexports[rel] = seen_outside_tx_reexports.get(rel, 0) + 1
                else:
                    errors.append(
                        f"{rel}:{line}: unauthorized OutsideTx re-export; only approved crate roots "
                        "may re-export OutsideTx (ADR 0234)"
                    )
            if OUTSIDE_TX_RUN_ROOT_REEXPORT_TOKEN.search(tree) or OUTSIDE_TX_GLOB_RUN_ROOT.search(tree):
                aliased = re.search(r"\brun_root\s+as\b", tree) is not None
                run_root_reexport_spans.append((pub_use.start(), pub_use.end()))
                if (
                    rel in run_root_reexports
                    and not OUTSIDE_TX_GLOB_RUN_ROOT.search(tree)
                    and not aliased
                ):
                    seen_run_root_reexports[rel] = seen_run_root_reexports.get(rel, 0) + 1
                else:
                    errors.append(
                        f"{rel}:{line}: unauthorized run_root/provider_io re-export; only approved "
                        "module roots may re-export run_root (ADR 0234)"
                    )

        # Fixtures behind the `test-support` feature or in a hidden module, which
        # `_strip_test_items` does not see.
        fixtures = raw.find('#[cfg(any(test, feature = "test-support"))]')
        if rel.endswith(("/testing.rs", "/test_support.rs")):
            fixtures = 0
        for match in OUTSIDE_TX_TEST_ROOT.finditer(clean):
            defined = rel in (OUTSIDE_TX_ROOT_DEF, OUTSIDE_TX_RUN_ROOT_DEF) and (
                OUTSIDE_TX_FN_PREFIX.search(clean[max(0, match.start() - 20) : match.start()])
            )
            reexported = rel in run_root_reexports and any(
                start <= match.start() < end for start, end in run_root_reexport_spans
            )
            if not (defined or reexported or 0 <= fixtures <= match.start()):
                line = clean.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: test_root is for tests; take the caller's OutsideTx (ADR 0234)"
                )

        for match in OUTSIDE_TX_WITH_ROOT.finditer(clean):
            line = clean.count("\n", 0, match.start()) + 1
            prefix = clean[max(0, match.start() - 20) : match.start()]
            if OUTSIDE_TX_FN_PREFIX.search(prefix):
                if rel == OUTSIDE_TX_ROOT_DEF and seen_with_root_def == 0:
                    seen_with_root_def += 1
                else:
                    errors.append(
                        f"{rel}:{line}: unexpected with_root definition outside {OUTSIDE_TX_ROOT_DEF} (ADR 0234)"
                    )
                continue
            fn_name = _enclosing_fn(spans, match.start())
            key = (rel, fn_name)
            qualified = OUTSIDE_TX_QUALIFIED_WITH_ROOT.search(clean[: match.start()]) is not None
            if key in with_root_sites and qualified:
                seen_with_root[key] = seen_with_root.get(key, 0) + 1
            else:
                errors.append(
                    f"{rel}:{line}: OutsideTx::with_root is restricted to approved root sites; "
                    "comments cannot authorize a new root (ADR 0234)"
                )

        for match in OUTSIDE_TX_RUN_ROOT.finditer(clean):
            if any(start <= match.start() < end for start, end in run_root_reexport_spans):
                continue
            line = clean.count("\n", 0, match.start()) + 1
            prefix = clean[max(0, match.start() - 20) : match.start()]
            if OUTSIDE_TX_FN_PREFIX.search(prefix):
                if rel == OUTSIDE_TX_RUN_ROOT_DEF and seen_run_root_def == 0:
                    seen_run_root_def += 1
                else:
                    errors.append(
                        f"{rel}:{line}: unexpected run_root definition outside {OUTSIDE_TX_RUN_ROOT_DEF} (ADR 0234)"
                    )
                continue
            fn_name = _enclosing_fn(spans, match.start())
            key = (rel, fn_name)
            if key in run_root_sites:
                seen_run_root[key] = seen_run_root.get(key, 0) + 1
            else:
                errors.append(
                    f"{rel}:{line}: run_root is restricted to approved task-root sites; "
                    "do not issue a second OutsideTx loan (ADR 0234)"
                )

    if check_stale:
        for table_name, expected, seen in (
            ("OUTSIDE_TX_REEXPORTS", outside_tx_reexports, seen_outside_tx_reexports),
            ("OUTSIDE_TX_WITH_ROOT_SITES", with_root_sites, seen_with_root),
            ("OUTSIDE_TX_RUN_ROOT_REEXPORTS", run_root_reexports, seen_run_root_reexports),
            ("OUTSIDE_TX_RUN_ROOT_SITES", run_root_sites, seen_run_root),
        ):
            for key, count in sorted(expected.items()):
                actual = seen.get(key, 0)
                if actual != count:
                    errors.append(
                        f"scripts/static_checks.py: stale {table_name} entry {key!r}: "
                        f"expected {count}, observed {actual} (ADR 0234)"
                    )
    return errors


# Object content I/O of the server that does not go through a read or write proving that no
# transaction is open (`StoredBlob`, `AttachmentBytes`, `FencedBlobs` with an
# `OutsideTx`). The lists only shrink: a new site belongs outside its
# transaction, and a site that is gone must leave its list.
HELD_BLOB_IO_ROOTS = ("server/src", "enterprise")
HELD_BLOB_IO_CALL = re.compile(
    r"\bblob_io_beside_siblings\s*(?:::\s*<[^;{}()]*>\s*)?\("
    r"|\.\s*(?:put_held|store_verified_held|begin_object|begin_object_converting)\s*\("
    r"|\b(?:blobs|blob_store)\s*\(\s*\)(?:\s*\.\s*await)?\s*\??\s*\.\s*"
    r"(?:get|exists|put_if_absent|put_stream|delete|delete_tenant)\s*\("
    r"|\bcapabilities\s*\.\s*(?:read|read_range|read_chunk)\s*\("
    r"|\bspace_base\s*::\s*read_manifest\s*\("
)
# A name bound to the store, whatever it is called: `let x = ….blob_store()…`
# or a parameter or field `x: &dyn BlobStore`.
HELD_BLOB_IO_BINDING = re.compile(
    r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*[^;{}]*?\bblob_store\s*\(\s*\)"
    r"|\b(\w+)\s*:\s*(?:&\s*(?:'\w+\s+)?)?(?:(?:std::sync::)?Arc\s*<\s*)?dyn\s+(?:\w+\s*::\s*)*BlobStore\b"
)
HELD_BLOB_IO_SITES = {
    "asserts that no transaction is open; typed with the BlobStore seal (#2101, #1903)": {
        ("server/src/apps/drives/jobs/reconcile.rs", "resolve", "get"): 1,
        ("server/src/apps/federation/remote/services/home_files.rs", "deliver_completion_attachments", "get"): 1,
        ("server/src/apps/identity/services/execution/conductor/work_queues/pilot/reader.rs", "hash", "get"): 1,
        ("server/src/apps/identity/services/execution/conductor/work_queues/pilot/reader.rs", "manifest", "read_manifest"): 1,
        ("server/src/apps/execution/repositories/task_pods/fold.rs", "load_base_with", "read_manifest"): 1,
        ("server/src/apps/execution/repositories/task_pods/fold.rs", "blob_with", "get"): 1,
        ("server/src/apps/execution/repositories/task_pods/snapshot.rs", "stream_verified_blob", "get"): 1,
        ("server/src/apps/execution/repositories/task_pods/snapshot.rs", "spool_reserved_blob", "get"): 1,
    },
    "after its last transaction, on the owner's OutsideTx; typed with the BlobStore seal (#2101, #1903)": {
        ("server/src/apps/identity/services/tenant_purge.rs", "release_objects", "delete_tenant"): 1,
    },
    "on a task of its own beside a transaction (ADR 0255)": {
        ("server/src/apps/execution/repositories/task_pods/outbox.rs", "abandon_isolated", "blob_io_beside_siblings"): 1,
        ("server/src/apps/execution/repositories/task_pods/outbox.rs", "inspect_copy", "blob_io_beside_siblings"): 1,
        ("server/src/apps/execution/repositories/task_pods/outbox.rs", "stage_snapshot", "blob_io_beside_siblings"): 1,
        ("server/src/apps/identity/services/node_purge/objects.rs", "erase", "blob_io_beside_siblings"): 1,
    },
    "inside the transaction that reads their row (#2267)": {
        ("server/src/apps/identity/services/execution/conductor/work_queues.rs", "resolve_manifest_path", "get"): 1,
        ("server/src/apps/identity/services/execution/conductor/work_queues.rs", "load_space_manifest", "read_manifest"): 1,
        ("server/src/apps/execution/repositories/approvals.rs", "read", "read"): 1,
        ("server/src/apps/execution/repositories/capability_projection.rs", "read", "read"): 1,
        ("server/src/apps/execution/repositories/goal_evidence.rs", "shell_observation", "read_range"): 2,
    },
    "between the writes of one transaction (#2267)": {
        ("server/src/apps/execution/repositories/capability_objects.rs", "begin_object", "begin_object_converting"): 1,
        ("server/src/apps/execution/repositories/capability_objects.rs", "put", "begin_object"): 1,
        ("server/src/apps/execution/repositories/capability_objects.rs", "seal_verified_in", "store_verified_held"): 1,
        ("server/src/apps/execution/repositories/capability_objects.rs", "store_verified_held", "blob_io_beside_siblings"): 1,
        ("server/src/apps/execution/repositories/capability_objects/transfer.rs", "put_held", "store_verified_held"): 1,
        ("server/src/apps/execution/repositories/transfer.rs", "put_staging", "begin_object_converting"): 1,
        ("server/src/apps/execution/repositories/transfer.rs", "read_file", "read"): 1,
        ("server/src/apps/execution/repositories/skills.rs", "read_skill_file", "read"): 1,
        ("server/src/apps/identity/services/remote/execution/deliveries.rs", "post_message", "begin_object_converting"): 1,
        ("server/src/apps/identity/services/remote/execution/deliveries.rs", "post_message", "read"): 1,
        ("server/src/apps/identity/services/remote/execution/deliveries.rs", "stage_completion", "begin_object_converting"): 1,
        ("server/src/apps/identity/services/remote/execution/deliveries.rs", "stage_completion", "read"): 1,
        ("server/src/apps/uploads/service.rs", "transfer", "put_held"): 1,
        ("server/src/apps/uploads/service.rs", "receive_attachment", "blob_io_beside_siblings"): 1,
        ("server/src/apps/workspaces/services/attachments.rs", "read_upload", "get"): 1,
    },
    "the untyped reads the entries above go through (#2267)": {
        ("server/src/apps/execution/repositories/capability_objects.rs", "open_object", "get"): 1,
        ("server/src/apps/execution/repositories/capability_objects.rs", "read_range", "get"): 1,
    },
}


def _held_blob_io_calls(clean):
    """Every HELD_BLOB_IO_CALL and every untyped call on a name bound to the store."""
    found = {match.start(): match.group(0) for match in HELD_BLOB_IO_CALL.finditer(clean)}
    names = {a or b for a, b in HELD_BLOB_IO_BINDING.findall(clean)}
    if names:
        bound = re.compile(
            rf"\b(?:{'|'.join(sorted(names))})\s*(?:\.\s*as_ref\s*\(\s*\)\s*)?\.\s*"
            r"(?:get|exists|put_if_absent|put_stream|delete|delete_tenant)\s*\("
        )
        found.update((match.start(), match.group(0)) for match in bound.finditer(clean))
    return sorted(found.items())


def _held_blob_io_name(call):
    """The method or function a HELD_BLOB_IO_CALL match calls."""
    return re.search(r"(\w+)\s*(?:::\s*<.*>\s*)?\($", call, re.S).group(1)


def check_held_blob_io(root, *, sites=None, check_stale=None):
    """Keep object content I/O outside database transactions (ADR 0234, ADR 0255)."""
    if sites is None:
        sites = HELD_BLOB_IO_SITES
    if check_stale is None:
        check_stale = (root / OUTSIDE_TX_ROOT_DEF).is_file()
    expected = {
        key: (count, reason) for reason, group in sites.items() for key, count in group.items()
    }
    seen = {}
    for rel, path in rust_files_under(root, *HELD_BLOB_IO_ROOTS):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if HELD_BLOB_IO_CALL.search(raw) is None and HELD_BLOB_IO_BINDING.search(raw) is None:
            continue
        _, clean = _strip_test_items(*_scan_rust_lex(raw))
        calls = _held_blob_io_calls(clean)
        spans = _function_spans(clean) if calls else []
        for start, call in calls:
            key = (rel, _enclosing_fn(spans, start), _held_blob_io_name(call))
            seen.setdefault(key, []).append(clean.count("\n", 0, start) + 1)
    errors = []
    for key, lines in sorted(seen.items(), key=str):
        count = expected.get(key, (0, None))[0]
        for line in lines[count:]:
            errors.append(
                f"{key[0]}:{line}: `{key[2]}` moves object bytes without proving that no "
                "transaction is open; end the transaction first and use StoredBlob, "
                "AttachmentBytes or FencedBlobs with an OutsideTx (ADR 0234)"
            )
    if check_stale:
        for key, (count, reason) in sorted(expected.items(), key=str):
            actual = len(seen.get(key, ()))
            if actual < count:
                errors.append(
                    f"scripts/static_checks.py: stale HELD_BLOB_IO_SITES[{reason!r}] entry {key!r}: "
                    f"expected {count}, observed {actual}; lower it"
                )
    return errors


TASK_ISOLATION_ALLOWLIST_FILE = "scripts/task_isolation_allowlist.json"
TASK_ISOLATION_KINDS = frozenset(
    {"mux", "raw-spawn", "outside-tx-root", "independent-root", "tx-owner"}
)
TASK_ISOLATION_PREFILTER = re.compile(
    r"select|join|FuturesUnordered|FuturesOrdered|buffered|buffer_unordered"
    r"|for_each_concurrent|spawn|JoinSet|Handle|with_root|begin|serializable_in_cell|allow-same-task-mux"
    # What `TASK_TX_OWNER_RE` matches without one of the words above.
    r"|unlent|run_atomic|scoped_disposing|Opening|detach|into_unheld"
    r"|fixture_driver|opening_in_other_cell|opening_under_lease|scoped_beside|atomic_beside"
)
TASK_MUX_RE = re.compile(
    r"\btokio\s*::\s*(?:select|join|try_join)\s*!"
    r"|(?<![:\w])(?:select|join|try_join)\s*!"
    r"|\bfutures_util\s*::\s*future\s*::\s*(?:join_all|try_join_all|select_all|join|try_join|select)\b"
    r"|\bfuture\s*::\s*(?:join_all|try_join_all|select_all|join|try_join|select)\b"
    r"|(?<![:\w.])(?:join_all|try_join_all|select_all)\s*\("
    r"|\.\s*(?:buffered|buffer_unordered|for_each_concurrent|try_for_each_concurrent)\s*\("
)
# What follows a function's path when it is called: its arguments, or the start
# of its type arguments when it is passed on. Those of a call are blanked before
# any pattern runs: see `_blank_type_args`.
_TASK_CALL_RE = r"\s*(?:\(|::\s*<)"
_TASK_SPAWN_NAME_RE = r"spawn(?:_local)?(?:_on)?"
_TASK_SPAWN_RE = _TASK_SPAWN_NAME_RE + _TASK_CALL_RE
# `JoinSet` and `Handle` stand for every local name of the two types: see
# `_task_type_re`.
TASK_RAW_SPAWN_RE = (
    r"\btokio\s*::\s*(?:task\s*::\s*)?" + _TASK_SPAWN_RE
    + r"|\b(?:tokio\s*::\s*runtime\s*::\s*)?Handle\s*::\s*(?:(?:try_)?current\s*\(\s*\)\s*\.\s*)?"
    + _TASK_SPAWN_RE
    + r"|\bJoinSet\s*::\s*" + _TASK_SPAWN_RE
)
_TASK_BORROW_RE = r"(?:&\s*(?:'\w+\s+)?(?:mut\s+)?)?"
_TASK_LOCK_WRAPPER_RE = (
    r"(?:(?:[\w:]+::)?(?:Arc|Mutex|RwLock|RefCell|Box|Option)\s*<\s*)*"
)
_TASK_LOCK_NEW_RE = (
    r"(?:(?:[\w:]+::)?(?:Arc|Mutex|RwLock|RefCell|Box)\s*::\s*new\s*\(\s*)*"
)
_TASK_GUARD_STEP_RE = (
    r"\s*(?:"
    r"\.\s*(?:lock|read|write|try_lock|try_read|try_write|borrow|borrow_mut|as_mut|as_ref|ok)\s*\(\s*\)"
    r"|\.\s*(?:unwrap|unwrap_unchecked)\s*\(\s*\)"
    r"|\.\s*expect\s*\((?:[^()]|\([^()]*\))*\)"
    r"|\.\s*await\b"
    r"|\?"
    r")"
)
_TASK_PATH_RE = r"(?:\w+\s*::\s*)*"
TASK_JOINSET_BIND_RE = (
    r"\blet\s+(?:mut\s+)?([a-zA-Z_]\w*)\s*(?::[^=;]*)?=\s*"
    + _TASK_LOCK_NEW_RE
    + _TASK_PATH_RE
    + r"JoinSet\s*::"
    r"|\b([a-zA-Z_]\w*)\s*:\s*"
    + _TASK_BORROW_RE
    + _TASK_LOCK_WRAPPER_RE
    + _TASK_BORROW_RE
    + _TASK_PATH_RE
    + r"JoinSet\b"
)
TASK_HANDLE_BIND_RE = (
    r"\blet\s+(?:mut\s+)?([a-zA-Z_]\w*)\s*(?::[^=;]*)?=\s*"
    + _TASK_LOCK_NEW_RE
    + r"(?:tokio\s*::\s*runtime\s*::\s*)?Handle\s*::\s*(?:try_)?current\s*\("
    r"|\blet\s+Ok\s*\(\s*([a-zA-Z_]\w*)\s*\)\s*=\s*(?:tokio\s*::\s*runtime\s*::\s*)?Handle\s*::\s*try_current\s*\("
    r"|\b([a-zA-Z_]\w*)\s*:\s*"
    + _TASK_BORROW_RE
    + _TASK_LOCK_WRAPPER_RE
    + _TASK_BORROW_RE
    + r"(?:tokio\s*::\s*runtime\s*::\s*)?Handle\b"
)
TASK_TYPE_ALIAS_RE = re.compile(
    r"\btype\s+(\w+)\s*(?:<[^=;]*>)?\s*=\s*" + _TASK_PATH_RE + r"(JoinSet|Handle)\b"
)
TASK_OUTSIDE_TX_ROOT_RE = re.compile(r"\bOutsideTx\s*::\s*with_root\b")
# Every mention but its definition: a call may carry type arguments, or the
# function may be passed on as a value.
_TASK_INDEPENDENT_NAME_RE = r"try_spawn_(?:independent|detached)(?:_root)?"
TASK_INDEPENDENT_ROOT_RE = re.compile(r"(?<!fn\s)\b" + _TASK_INDEPENDENT_NAME_RE + r"\b")
# Names that only a pool or a connection has: they open a transaction whatever
# the receiver is called. The bare `begin` is also the name of ports, progress
# reports and uploads, so it needs a receiver known to be a pool.
#
# Text matching knows a receiver by its name, or by how this file binds it. It
# cannot see a pool that comes from another file under another name (a function,
# a struct field, a closure parameter without a type), nor one that a macro
# builds. `Pool::scoped`, `atomic` and `atomic_in_cell` close what they open and
# are not owners.
_TASK_BEGIN_NAMES_RE = (
    r"(?:begin_serializable|begin_with_isolation|begin_audit|begin_under_lease"
    r"|begin_in_cell|serializable_in_cell"
    # The private steps under them, which open without a token of their own.
    r"|open_unlent|open_read_only_unlent|scoped_disposing|run_atomic|run_atomic_write)"
)
_TASK_BEGIN_RE = r"\s*\.\s*begin\s*\("
_TASK_TX_OWNER_HELPER_RE = (
    r"(?:begin_elsewhere|fixture_driver"
    r"|opening_in_other_cell|opening_under_lease|scoped_beside|atomic_beside)"
)
TASK_TX_OWNER_RE = re.compile(
    r"\b(?:[a-zA-Z_]\w*_pool|pool|connection|conn)\s*\.\s*begin\s*\("
    r"|(?:\b\w+\s*)?\.\s*" + _TASK_BEGIN_NAMES_RE + r"\s*\("
    r"|\bself\s*\.\s*begin\s*\((?:[^,()]|\([^()]*\))*\)"
    r"|\.\s*connection\s*\(\s*\)\s*\.\s*begin\s*\("
    r"|\b(?:NativeAccess|Access|Lease|Pool)\s*::\s*begin\w*\s*\("
    # Leave to open, made up instead of taken from the token.
    r"|\bOpening\s*::\s*(?:lent|fixture)\s*\("
    # Debug-only fixture openers on Pool (ADR 0234).
    r"|\.\s*(?:begin_elsewhere|fixture_driver)\s*\("
    r"|(?<![.\w])(?<!fn\s)(?:begin_elsewhere|fixture_driver)\b(?!\s*:)"
    # Generic exceptional opener helpers (ADR 0234): restrict call sites, not just definitions.
    r"|\.\s*(?:scoped_beside|atomic_beside)\s*\("
    r"|(?<![.\w])(?<!fn\s)(?:opening_in_other_cell|opening_under_lease|scoped_beside|atomic_beside)\b"
    # The transaction outlives the loan of the token that opened it.
    r"|\.\s*(?:detach|into_unheld)\s*\(\s*\)|\b(?:Open\s*::\s*detach|Held\s*::\s*into_unheld)\b"
)
# A pool under another name: a local bound to a pool or to `Pool::...(...)`, or a
# `Pool` parameter or field.
TASK_POOL_BIND_RE = re.compile(
    r"\blet\s+(?:mut\s+)?([a-zA-Z_]\w*)\s*(?::[^=;]*)?=\s*&?\s*(?:mut\s+)?[\w.]*\b(?:\w+_)?pool"
    r"(?:\s*\(\s*\))?(?:\s*\.\s*(?:await|clone\s*\(\s*\))|\s*\?)*\s*;"
    r"|\blet\s+(?:mut\s+)?([a-zA-Z_]\w*)\s*(?::[^=;]*)?=\s*" + _TASK_PATH_RE + r"Pool\s*::\s*\w+\s*\("
    r"|\b([a-zA-Z_]\w*)\s*:\s*(?:&\s*(?:'\w+\s+)?(?:mut\s+)?)?" + _TASK_PATH_RE + r"Pool\b"
)
# A function or closure of this file that returns a pool: its name.
TASK_POOL_FN_RE = re.compile(
    r"(?:\bfn\s+(\w+)\s*(?:<[^(){}]*>)?\s*\([^{};]*\)"
    r"|\blet\s+(\w+)\s*=\s*(?:async\s+)?(?:move\s+)?\|[^|]*\|)"
    r"\s*->\s*(?:" + _TASK_PATH_RE + r"(?:Result|Option)\s*<\s*)?" + _TASK_PATH_RE + r"Pool\b"
)
# One step of a method chain up to its arguments, if it has any.
_TASK_CHAIN_STEP_RE = re.compile(r"\s*(?:\?|\.\s*await\b|\.\s*(\w+)\s*(?=\())")
_TASK_TURBOFISH_RE = re.compile(r"::\s*(?=<)")
# What makes the type arguments before it those of a call or of a path segment. A
# comment in between is blank by now, and can be of any length.
_TASK_PATH_GOES_ON_RE = re.compile(r"\s*(?:\(|::)")
_TASK_CLOSING = {"(": ")", "[": "]", "{": "}", "<": ">"}
TASK_USE_RE = re.compile(r"\b(pub(?:\s*\([^)]*\))?\s+)?use\s+(?:::\s*)?([^;]+);")
TASK_MUX_MACROS = frozenset({"select", "join", "try_join"})
TASK_MUX_FUNCTIONS = frozenset(
    {"join_all", "try_join_all", "select_all", "join", "try_join", "select"}
)
TASK_MUX_TYPES = frozenset({"FuturesUnordered", "FuturesOrdered"})
# Also inside type arguments, as in `collect::<FuturesUnordered<_>>()`.
TASK_MUX_TYPE_RE = re.compile(r"\b(?:" + "|".join(sorted(TASK_MUX_TYPES)) + r")\b")
TASK_ALLOW_MARKER_RE = re.compile(r"//\s*allow-same-task-mux\b(.*)$")


def _task_isolation_scan_roots(root):
    roots = [
        "server/src",
        "crates/aidash-application/src",
        "crates/aidash-harness/src",
        "crates/aidash-runtime/src",
        "crates/aidash-integrations/src",
    ]
    enterprise = root / "enterprise"
    if enterprise.is_dir():
        for src in sorted(enterprise.rglob("src")):
            if src.is_dir() and "target" not in src.parts and any(src.rglob("*.rs")):
                roots.append(src.relative_to(root).as_posix())
    return roots


def _strip_rust_attributes(header):
    i, n = 0, len(header)
    while i < n:
        while i < n and header[i].isspace():
            i += 1
        if i + 1 < n and header[i] == "#" and (header[i + 1] == "[" or (header[i + 1] == "!" and i + 2 < n and header[i + 2] == "[")):
            bracket = header.index("[", i)
            depth = 1
            j = bracket + 1
            while j < n and depth > 0:
                if header[j] == "[":
                    depth += 1
                elif header[j] == "]":
                    depth -= 1
                j += 1
            i = j
            continue
        break
    return header[i:].strip()


def _strip_angle_generics(text):
    out = []
    depth = 0
    for ch in text:
        if ch == "<":
            depth += 1
        elif ch == ">" and depth > 0:
            depth -= 1
        elif depth == 0:
            out.append(ch)
    return "".join(out)


_ITEM_FN_RE = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:(?:async|unsafe|const)\s+)*(?:extern\s+(?:\"[^\"]*\"\s+)?)?fn\s+([a-zA-Z_]\w*)\b"
)
_ITEM_MOD_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+([a-zA-Z_]\w*)\b")
_ITEM_TRAIT_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([a-zA-Z_]\w*)\b")
_ITEM_IMPL_RE = re.compile(r"^(?:unsafe\s+)?impl\b(.*)$", re.DOTALL)


def _classify_scope_header(raw_header):
    header = _strip_rust_attributes(raw_header)
    if not header:
        return None
    m = _ITEM_FN_RE.match(header)
    if m:
        return m.group(1)
    m = _ITEM_MOD_RE.match(header)
    if m:
        return f"mod {m.group(1)}"
    m = _ITEM_TRAIT_RE.match(header)
    if m:
        return f"trait {m.group(1)}"
    m = _ITEM_IMPL_RE.match(header)
    if m:
        body = _strip_angle_generics(m.group(1))
        body = re.split(r"\bwhere\b", body, maxsplit=1)[0]
        body = re.sub(r"\s+", " ", body).strip()
        if body:
            return f"impl {body}"
    return None


def _item_scope_spans(wo):
    """Return [(site, start, end)] for every named mod/trait/impl/fn body in lex-cleaned Rust."""
    spans = []
    stack = []
    seg_start = 0
    for i, ch in enumerate(wo):
        if ch == ";":
            seg_start = i + 1
        elif ch == "{":
            label = _classify_scope_header(wo[seg_start:i])
            parent_labels = [entry[0] for entry in stack if entry[0] is not None]
            full_label = "::".join([*parent_labels, label]) if label else None
            stack.append((label, full_label, i))
            seg_start = i + 1
        elif ch == "}":
            if stack:
                _, full_label, start = stack.pop()
                if full_label is not None:
                    spans.append((full_label, start, i + 1))
            seg_start = i + 1
    return spans


def _enclosing_site(spans, offset):
    best = None
    for site, start, end in spans:
        if start <= offset < end and (best is None or (end - start) < best[1]):
            best = (site, end - start)
    return best[0] if best else "<module>"


def _load_task_isolation_allowlist(root):
    path = root / TASK_ISOLATION_ALLOWLIST_FILE
    if not path.is_file():
        return {}, []
    data = json.loads(path.read_text())
    errors = []
    entries = {}
    for idx, item in enumerate(data.get("entries", [])):
        rel = item.get("path")
        site = item.get("site")
        kind = item.get("kind")
        count = item.get("count")
        stage = item.get("stage")
        reason = item.get("reason")
        if not isinstance(rel, str) or not rel.strip():
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: entry {idx} missing valid path")
            continue
        if not isinstance(site, str) or not site.strip():
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: {rel}: missing site")
            continue
        if kind not in TASK_ISOLATION_KINDS:
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: {rel} ({site}): invalid kind {kind!r}")
            continue
        if not isinstance(count, int) or isinstance(count, bool) or count < 1:
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: {rel} ({site}, {kind}): count must be >= 1")
            continue
        if not isinstance(stage, str) or not stage.strip():
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: {rel} ({site}, {kind}): missing stage")
            continue
        if not isinstance(reason, str) or not reason.strip():
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: {rel} ({site}, {kind}): missing reason")
            continue
        key = (rel, site, kind)
        if key in entries:
            errors.append(f"{TASK_ISOLATION_ALLOWLIST_FILE}: duplicate entry for {rel} ({site}, {kind})")
            continue
        entries[key] = item
    return entries, errors


def _line_comments_outside_tests(raw, wo_unstripped):
    """Return (line_number, comment_text) for // comments outside string literals and test items."""
    test_spans = list(_iter_test_item_spans(wo_unstripped))
    span_idx = 0

    def in_test(offset):
        nonlocal span_idx
        while span_idx < len(test_spans) and test_spans[span_idx][1] <= offset:
            span_idx += 1
        return span_idx < len(test_spans) and test_spans[span_idx][0] <= offset < test_spans[span_idx][1]

    comments = []
    i, n = 0, len(raw)
    line = 1
    while i < n:
        ch = raw[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch == "/" and i + 1 < n and raw[i + 1] == "/":
            end = raw.find("\n", i + 2)
            if end == -1:
                end = n
            if not in_test(i):
                comments.append((line, raw[i:end]))
            i = end
            continue
        if ch == "/" and i + 1 < n and raw[i + 1] == "*":
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if raw[j : j + 2] == "/*":
                    depth += 1
                    j += 2
                elif raw[j : j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    if raw[j] == "\n":
                        line += 1
                    j += 1
            i = j
            continue
        if ch == "r" or (ch == "b" and i + 1 < n and raw[i + 1] == "r"):
            k = i + (2 if ch == "b" else 1)
            hashes = 0
            while k < n and raw[k] == "#":
                hashes += 1
                k += 1
            if k < n and raw[k] == '"':
                closing = '"' + ("#" * hashes)
                end = raw.find(closing, k + 1)
                j = n if end == -1 else end + len(closing)
                line += raw.count("\n", i, j)
                i = j
                continue
        if ch == '"':
            j = i + 1
            while j < n:
                if raw[j] == "\\" and j + 1 < n:
                    if raw[j + 1] == "\n":
                        line += 1
                    j += 2
                elif raw[j] == '"':
                    j += 1
                    break
                else:
                    if raw[j] == "\n":
                        line += 1
                    j += 1
            i = j
            continue
        i += 1
    return comments


def _bracket_end(text, start):
    """Return the offset after the bracket that closes the one at `start`, or None.

    `<` and `>` are brackets only in types. In a block or the length of an array
    they compare or shift, and `->` belongs to a function type.
    """
    # Each open bracket with whether what it holds is a type.
    stack = [(_TASK_CLOSING[text[start]], text[start] == "<")]
    i = start + 1
    while i < len(text):
        ch = text[i]
        in_type = stack[-1][1]
        if ch == "-" and text[i + 1 : i + 2] == ">":
            i += 2
            continue
        if ch in "([{" or (ch == "<" and in_type):
            stack.append((_TASK_CLOSING[ch], in_type and ch != "{"))
        elif ch in ")]}" or (ch == ">" and in_type):
            if stack.pop()[0] != ch:
                return None
            if not stack:
                return i + 1
        elif ch == ";" and in_type and stack[-1][0] == "]":
            stack[-1] = ("]", False)
        i += 1
    return None


def _blank_type_args(text):
    """Replace the `::<...>` before a call or a further path segment with spaces.

    `JoinSet::<[u8; 4]>::spawn(` and `open::<Postgres>(` then read like the plain
    forms, however deep the types nest. Offsets and lines stay. A pattern for a
    type has to run on `text` itself, because this hides the types.
    """
    out, at = [], 0
    for match in _TASK_TURBOFISH_RE.finditer(text):
        if match.start() < at:
            continue
        end = _bracket_end(text, match.end())
        if end is None or not _TASK_PATH_GOES_ON_RE.match(text, end):
            continue
        out.append(text[at : match.start()])
        out.append(re.sub(r"[^\n]", " ", text[match.start() : end]))
        at = end
    return "".join(out) + text[at:]


def _task_begin_chain_end(text, at):
    """Follow a call's arguments at `at` and its method chain to a `.begin(`.

    Return the offset after that `(`, or None when the chain has no `begin`.
    """
    while text[at : at + 1].isspace():
        at += 1
    if text[at : at + 1] != "(":
        return None
    at = _bracket_end(text, at)
    while at is not None:
        step = _TASK_CHAIN_STEP_RE.match(text, at)
        if not step:
            return None
        at = step.end()
        if step.group(1) == "begin":
            return at + 1
        if step.group(1):
            at = _bracket_end(text, at)
    return None


def _task_isolation_import_hits(wo):
    """Return (extra hits, `use` spans): names that an import renames or shortens.

    `use tokio::spawn;` and `use tokio::select as race;` leave no path at the
    call for the plain patterns to match. An alias or a re-export of the
    independent root is refused where it is declared, because later uses would
    not name it. An alias that another file re-exports is not followed.
    """
    hits, use_spans = [], []
    macros, functions, spawns, spawn_modules = set(), set(), set(), set()
    for statement in TASK_USE_RE.finditer(wo):
        use_spans.append(statement.span())
        for path, local in _expand_use_tree(statement.group(2)):
            item = path[-1]
            if re.fullmatch(_TASK_INDEPENDENT_NAME_RE, item) and (
                statement.group(1) or local != item
            ):
                hits.append(("independent-root", statement.start(), f"use {item} as {local}"))
            if re.fullmatch(_TASK_TX_OWNER_HELPER_RE, item) and (
                local != item or (statement.group(1) and tuple(path) != ("ownership", item))
            ):
                hits.append(("tx-owner", statement.start(), f"use {item} as {local}"))
            if path[0] == "tokio" and re.fullmatch(_TASK_SPAWN_NAME_RE, item):
                spawns.add(local)
            elif path == ("tokio", "task") or (path == ("tokio",) and local != "tokio"):
                spawn_modules.add(local)
            elif path[0] in ("tokio", "futures", "futures_util") and local != item:
                if item in TASK_MUX_TYPES:
                    hits.append(("mux", statement.start(), f"use {item} as {local}"))
                elif item in TASK_MUX_MACROS and len(path) == 2:
                    macros.add(local)
                elif item in TASK_MUX_FUNCTIONS:
                    functions.add(local)
    for kind, names, pattern in (
        ("mux", macros, r"(?<![:\w])(?:{})\s*!"),
        ("mux", functions, r"(?<![:\w.])(?:{})" + _TASK_CALL_RE),
        ("raw-spawn", spawns, r"(?<![:\w.])(?<!fn\s)(?:{})" + _TASK_CALL_RE),
        ("raw-spawn", spawn_modules, r"(?<![:\w.])(?:{})\s*::\s*" + _TASK_SPAWN_RE),
    ):
        if names:
            call = re.compile(pattern.replace("{}", "|".join(sorted(map(re.escape, names))), 1))
            for match in call.finditer(wo):
                hits.append((kind, match.start(), re.sub(r"\s+", " ", match.group(0))))
    return hits, use_spans


def _task_type_re(pattern, wo):
    """Compile `pattern` with `JoinSet` and `Handle` matching their local names too.

    A name comes from an import alias or a `type` alias of this file.
    """
    names = {"JoinSet": {"JoinSet"}, "Handle": {"Handle"}}
    for statement in TASK_USE_RE.finditer(wo):
        for path, local in _expand_use_tree(statement.group(2)):
            if path[0] == "tokio" and path[-1] in names and local != "_":
                names[path[-1]].add(local)
    for alias in TASK_TYPE_ALIAS_RE.finditer(wo):
        names[alias.group(2)].add(alias.group(1))
    return re.compile(
        re.sub(
            "JoinSet|Handle",
            lambda name: "(?:" + "|".join(sorted(map(re.escape, names[name.group(0)]))) + ")",
            pattern,
        )
    )


def _scan_task_isolation_hits(wo):
    """Return {(site, kind): [(line, snippet), ...]} for one test-stripped Rust file."""
    mux_types = list(TASK_MUX_TYPE_RE.finditer(wo))
    wo = _blank_type_args(wo)
    raw_hits, use_spans = _task_isolation_import_hits(wo)
    for match in [*mux_types, *TASK_MUX_RE.finditer(wo)]:
        raw_hits.append(("mux", match.start(), re.sub(r"\s+", " ", match.group(0))))
    spawn_ends = set()
    for match in _task_type_re(TASK_RAW_SPAWN_RE, wo).finditer(wo):
        spawn_ends.add(match.end())
        raw_hits.append(("raw-spawn", match.start(), re.sub(r"\s+", " ", match.group(0))))
    bound_vars = {
        m.group(1) or m.group(2)
        for m in _task_type_re(TASK_JOINSET_BIND_RE, wo).finditer(wo)
        if (m.group(1) or m.group(2))
    }
    bound_vars |= {
        next(g for g in m.groups() if g)
        for m in _task_type_re(TASK_HANDLE_BIND_RE, wo).finditer(wo)
    }
    if bound_vars:
        # Handle `var.spawn(...)`, `self.field.spawn(...)`, and locked/borrowed
        # accessor chains like `self.tasks.lock().unwrap().spawn(...)`.
        var_re = re.compile(
            r"\b(?:self\s*\.\s*)?(?:"
            + "|".join(sorted(map(re.escape, bound_vars)))
            + r")(?:"
            + _TASK_GUARD_STEP_RE
            + r")*\s*\.\s*"
            + _TASK_SPAWN_RE
        )
        for match in var_re.finditer(wo):
            if match.end() not in spawn_ends:
                spawn_ends.add(match.end())
                raw_hits.append(("raw-spawn", match.start(), re.sub(r"\s+", " ", match.group(0))))
    for match in TASK_OUTSIDE_TX_ROOT_RE.finditer(wo):
        raw_hits.append(("outside-tx-root", match.start(), match.group(0)))
    for match in TASK_INDEPENDENT_ROOT_RE.finditer(wo):
        if not any(start <= match.start() < end for start, end in use_spans):
            raw_hits.append(("independent-root", match.start(), match.group(0)))
    begin_ends = set()
    for match in TASK_TX_OWNER_RE.finditer(wo):
        if any(start <= match.start() < end for start, end in use_spans):
            continue
        begin_ends.add(match.end())
        raw_hits.append(("tx-owner", match.start(), re.sub(r"\s+", " ", match.group(0))))
    pools = {next(g for g in m.groups() if g) for m in TASK_POOL_BIND_RE.finditer(wo)}
    pool_fns = {m.group(1) or m.group(2) for m in TASK_POOL_FN_RE.finditer(wo)}
    if pool_fns:
        from_fn = re.compile(
            r"\blet\s+(?:mut\s+)?([a-zA-Z_]\w*)\s*(?::[^=;]*)?=\s*[\w.:\s]*\b(?:"
            + "|".join(sorted(map(re.escape, pool_fns)))
            + r")\s*\("
        )
        pools |= {m.group(1) for m in from_fn.finditer(wo)}
    # A pool that the chain which opens it never names.
    heads = [re.escape(name) for name in sorted(pool_fns)] + [r"Pool\s*::\s*\w+"]
    for match in re.finditer(r"\b(?:" + "|".join(heads) + r")\b", wo):
        end = _task_begin_chain_end(wo, match.end())
        if end is not None and end not in begin_ends:
            begin_ends.add(end)
            raw_hits.append(("tx-owner", match.start(), re.sub(r"\s+", " ", wo[match.start() : end])))
    if pools:
        begin_re = re.compile(
            r"\b(?:self\s*\.\s*)?(?:" + "|".join(sorted(map(re.escape, pools))) + r")" + _TASK_BEGIN_RE
        )
        for match in begin_re.finditer(wo):
            if match.end() not in begin_ends:
                raw_hits.append(("tx-owner", match.start(), re.sub(r"\s+", " ", match.group(0))))

    if not raw_hits:
        return {}
    spans = _item_scope_spans(wo)
    hits = collections.defaultdict(list)
    for kind, offset, snippet in sorted(raw_hits, key=lambda item: (item[1], item[0])):
        site = _enclosing_site(spans, offset)
        line = wo.count("\n", 0, offset) + 1
        hits[(site, kind)].append((line, snippet))
    return hits


def _next_code_line(code_lines, start_line):
    for line_no in range(start_line, len(code_lines) + 1):
        if code_lines[line_no - 1].strip():
            return line_no
    return None


def check_task_isolation(root, allowlist=None):
    """Enforce ADR 0234 task-isolation, spawn, root, and transaction-owner rules."""
    errors = []
    if allowlist is None:
        allowlist, load_errors = _load_task_isolation_allowlist(root)
        errors.extend(load_errors)
    matched = set()
    for rel, path in rust_files_under(root, *_task_isolation_scan_roots(root)):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if not TASK_ISOLATION_PREFILTER.search(raw):
            continue
        ws_unstripped, wo_unstripped = _scan_rust_lex(raw)
        _, wo = _strip_test_items(ws_unstripped, wo_unstripped)
        hits = _scan_task_isolation_hits(wo)
        by_line = collections.defaultdict(list)
        for (site, kind), items in hits.items():
            for line, snippet in items:
                by_line[line].append((site, kind, snippet))

        if "allow-same-task-mux" in raw:
            code_lines = wo.splitlines()
            for comment_line, comment in _line_comments_outside_tests(raw, wo_unstripped):
                marker = TASK_ALLOW_MARKER_RE.match(comment.strip())
                if not marker:
                    continue
                tail = marker.group(1)
                if not tail.startswith(":") or not tail[1:].strip():
                    errors.append(
                        f"{rel}:{comment_line}: allow-same-task-mux requires a non-empty justification "
                        "('// allow-same-task-mux: <reason>') (ADR 0234)"
                    )
                    continue
                target_line = (
                    comment_line
                    if comment_line in by_line
                    else _next_code_line(code_lines, comment_line + 1)
                )
                target_hits = by_line.get(target_line, []) if target_line is not None else []
                if not target_hits:
                    errors.append(
                        f"{rel}:{comment_line}: stale allow-same-task-mux marker has no flagged "
                        "operation on the same or next code line (ADR 0234)"
                    )
                    continue
                non_mux = [kind for _, kind, _ in target_hits if kind != "mux"]
                if non_mux:
                    errors.append(
                        f"{rel}:{comment_line}: allow-same-task-mux kind mismatch; marker cannot "
                        f"approve {', '.join(sorted(set(non_mux)))} (ADR 0234)"
                    )
                    continue
                unapproved_sites = [site for site, kind, _ in target_hits if kind == "mux" and (rel, site, "mux") not in allowlist]
                if unapproved_sites:
                    errors.append(
                        f"{rel}:{comment_line}: allow-same-task-mux comment alone cannot approve "
                        f"unallowlisted mux site at {', '.join(sorted(set(unapproved_sites)))}; "
                        f"add an explicit entry to {TASK_ISOLATION_ALLOWLIST_FILE} (ADR 0234)"
                    )

        for (site, kind), items in sorted(hits.items()):
            key = (rel, site, kind)
            entry = allowlist.get(key)
            if entry is None:
                for line, snippet in items:
                    errors.append(
                        f"{rel}:{line}: forbidden {kind} ({snippet}) at {site} outside approved sites (ADR 0234)"
                    )
                continue
            matched.add(key)
            allowed_count = entry["count"]
            if len(items) > allowed_count:
                locations = ", ".join(f"L{line} ({snippet})" for line, snippet in items[:8])
                errors.append(
                    f"{rel}: new {kind} violation at {site} (allowed {allowed_count}, found {len(items)}): "
                    f"{locations} (ADR 0234)"
                )
            elif len(items) < allowed_count:
                errors.append(
                    f"{rel}: stale allowlist entry for {kind} at {site} (allowed {allowed_count}, found {len(items)}); "
                    f"tighten {TASK_ISOLATION_ALLOWLIST_FILE} (ADR 0234)"
                )

    for (rel, site, kind), entry in sorted(allowlist.items()):
        if (rel, site, kind) not in matched:
            errors.append(
                f"{rel}: stale allowlist entry for {kind} at {site} (allowed {entry['count']}, found 0); "
                f"remove from {TASK_ISOLATION_ALLOWLIST_FILE} (ADR 0234)"
            )
    return errors


DRIVE_INDEX_SINGLE_SEND_DEF = "crates/aidash-application/src/outside_tx/drive_index.rs"
DRIVE_INDEX_SINGLE_SEND_ALLOWED = {
    "server/src/database/provider_io.rs": 1,
}
DRIVE_PERSONAL_INDEX_SEND_DEF = "server/src/database/provider_io.rs"
DRIVE_PERSONAL_INDEX_SEND_ALLOWED = {
    "server/src/apps/drives/index.rs": 1,
}
DRIVE_INDEX_SINGLE_SEND_CALL = re.compile(r"\bwith_single_send\b")
DRIVE_PERSONAL_INDEX_SEND_CALL = re.compile(r"\bwith_drive_personal_index_send\b")


def check_drive_index_single_send_sole_callers(root):
    """ADR 0234 / #1908: restrict the single-use Drive index exception token to its sole path."""
    errors = []
    seen_single = {}
    seen_wrapper = {}
    for scan_rel in _outside_tx_scan_roots(root):
        scan_dir = root / scan_rel
        if not scan_dir.exists():
            continue
        for path in sorted(scan_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            parts = path.relative_to(root).parts
            if "tests" in parts[:-1] or path.name == "tests.rs" or path.name.endswith("_tests.rs"):
                continue
            raw = path.read_text()
            if "with_single_send" not in raw and "with_drive_personal_index_send" not in raw:
                continue
            _, without_strings = _strip_test_items(*_scan_rust_lex(raw))
            if rel != DRIVE_INDEX_SINGLE_SEND_DEF:
                count = len(DRIVE_INDEX_SINGLE_SEND_CALL.findall(without_strings))
                if count:
                    if rel not in DRIVE_INDEX_SINGLE_SEND_ALLOWED:
                        errors.append(
                            f"{rel}: with_single_send is restricted to {next(iter(DRIVE_INDEX_SINGLE_SEND_ALLOWED))} (#1908, ADR 0234)"
                        )
                    else:
                        seen_single[rel] = seen_single.get(rel, 0) + count
            if rel != DRIVE_PERSONAL_INDEX_SEND_DEF:
                count = len(DRIVE_PERSONAL_INDEX_SEND_CALL.findall(without_strings))
                if count:
                    if rel not in DRIVE_PERSONAL_INDEX_SEND_ALLOWED:
                        errors.append(
                            f"{rel}: with_drive_personal_index_send is restricted to {next(iter(DRIVE_PERSONAL_INDEX_SEND_ALLOWED))} (#1908, ADR 0234)"
                        )
                    else:
                        seen_wrapper[rel] = seen_wrapper.get(rel, 0) + count
    for rel, allowed in DRIVE_INDEX_SINGLE_SEND_ALLOWED.items():
        found = seen_single.get(rel, 0)
        if found != allowed:
            errors.append(
                f"{rel}: expected {allowed} non-test with_single_send call(s), found {found} (#1908, ADR 0234)"
            )
    for rel, allowed in DRIVE_PERSONAL_INDEX_SEND_ALLOWED.items():
        found = seen_wrapper.get(rel, 0)
        if found != allowed:
            errors.append(
                f"{rel}: expected {allowed} non-test with_drive_personal_index_send call(s), found {found} (#1908, ADR 0234)"
            )
    return errors


ACCESS_FILE = "server/src/apps/identity/services/access.rs"
ACCESS_SUSPEND_CALL = re.compile(
    r"\b(?:Access|NativeAccess)\s*::\s*suspend\b"
    r"|\b(?:access|outer|lease|guard|scope|repository)\s*\.\s*suspend\s*\("
)
ACCESS_SUSPENDED_ERROR = "authorization transaction is suspended"
ACCESS_TRANSACTION_STRUCT = re.compile(r"\bstruct\s+AccessTransaction\b")
ACCESS_TRANSACTION_OPTIONAL = re.compile(
    r"\btransaction\s*:\s*(?:(?:::\s*)?(?:std|core)\s*::\s*option\s*::\s*)?Option\s*<"
)
NO_SUSPEND_PORT_FILES = (
    "crates/aidash-application/src/ports/authorization/tools.rs",
    "crates/aidash-application/src/ports/semantic/run_context.rs",
    "crates/aidash-application/src/ports/execution/admission.rs",
)
EXECUTION_PORT_FILE = "crates/aidash-application/src/ports/execution.rs"
EXECUTION_AUTHORITY_TRAIT = re.compile(r"\btrait\s+ExecutionAuthority\b")
FN_SUSPEND_DEF = re.compile(r"\bfn\s+suspend\s*[(<]")


def _braced_block(text, pattern):
    match = pattern.search(text)
    if match is None:
        return None
    brace = text.find("{", match.end())
    semi = text.find(";", match.end())
    if brace == -1 or (semi != -1 and semi < brace):
        return None
    depth = 0
    for idx in range(brace, len(text)):
        ch = text[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return (brace, idx + 1)
    return None


def check_no_access_suspend(root):
    """ADR 0234 / #2015: forbid reintroducing Access::suspend or optional AccessTransaction."""
    errors = []
    access_path = root / ACCESS_FILE
    if access_path.is_file():
        with_strings, without_strings = _strip_test_items(*_scan_rust_lex(access_path.read_text()))
        for match in FN_SUSPEND_DEF.finditer(without_strings):
            line = without_strings.count("\n", 0, match.start()) + 1
            errors.append(
                f"{ACCESS_FILE}:{line}: fn suspend must not return to access.rs (#2015, ADR 0234)"
            )
        block = _braced_block(without_strings, ACCESS_TRANSACTION_STRUCT)
        if block is not None:
            start, end = block
            for match in ACCESS_TRANSACTION_OPTIONAL.finditer(without_strings, start, end):
                line = without_strings.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{ACCESS_FILE}:{line}: AccessTransaction.transaction must be non-optional (#2015, ADR 0234)"
                )
        idx = with_strings.find(ACCESS_SUSPENDED_ERROR)
        if idx != -1:
            line = with_strings.count("\n", 0, idx) + 1
            errors.append(
                f"{ACCESS_FILE}:{line}: suspended Access error must not return (#2015, ADR 0234)"
            )

    for rel in NO_SUSPEND_PORT_FILES:
        path = root / rel
        if not path.is_file():
            continue
        _, without_strings = _strip_test_items(*_scan_rust_lex(path.read_text()))
        for match in FN_SUSPEND_DEF.finditer(without_strings):
            line = without_strings.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: port trait must not declare fn suspend (#2015, ADR 0234)"
            )

    exec_port = root / EXECUTION_PORT_FILE
    if exec_port.is_file():
        _, without_strings = _strip_test_items(*_scan_rust_lex(exec_port.read_text()))
        block = _braced_block(without_strings, EXECUTION_AUTHORITY_TRAIT)
        if block is not None:
            start, end = block
            for match in FN_SUSPEND_DEF.finditer(without_strings, start, end):
                line = without_strings.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{EXECUTION_PORT_FILE}:{line}: ExecutionAuthority must use release, not suspend (#2015, ADR 0234)"
                )

    for scan_rel in _outside_tx_scan_roots(root):
        scan_dir = root / scan_rel
        if not scan_dir.exists():
            continue
        for path in sorted(scan_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if is_test_rs(rel):
                continue
            raw = path.read_text()
            if "suspend" not in raw:
                continue
            with_strings, without_strings = _strip_test_items(*_scan_rust_lex(raw))
            for match in ACCESS_SUSPEND_CALL.finditer(without_strings):
                line = without_strings.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: do not call {match.group(0).strip()}; use consuming finish or ToolBatchLease::release (#2015, ADR 0234)"
                )
            idx = with_strings.find(ACCESS_SUSPENDED_ERROR)
            if idx != -1 and rel != ACCESS_FILE:
                line = with_strings.count("\n", 0, idx) + 1
                errors.append(
                    f"{rel}:{line}: suspended Access error must not return (#2015, ADR 0234)"
                )

    return errors


TIMEOUT_CALL = re.compile(r"\btimeout(?:_at)?\s*\(")
OUTSIDE_ARGUMENT = re.compile(r"\b\w*outside\b")
# A closure or future that opens a root of its own drops that root with it.
OWN_ROOT_CALL = re.compile(r"\b(?:run_owner|run_root|with_owner)\s*\(")


def check_outside_deadlines(root):
    """A dropped future poisons the OutsideTx it borrowed (#2015, ADR 0234)."""
    errors = []
    for rel, path in rust_files_under(root, *_outside_tx_scan_roots(root)):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if "timeout" not in raw or "outside" not in raw:
            continue
        _, clean = _strip_test_items(*_scan_rust_lex(raw))
        for match in TIMEOUT_CALL.finditer(clean):
            depth, end = 0, match.end() - 1
            for end in range(match.end() - 1, len(clean)):
                depth += {"(": 1, ")": -1}.get(clean[end], 0)
                if depth == 0:
                    break
            arguments = clean[match.end() : end]
            if OUTSIDE_ARGUMENT.search(arguments) and not OWN_ROOT_CALL.search(arguments):
                line = clean.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: a timeout around borrowed OutsideTx work poisons it; use OutsideTx::deadline(limit).run(..) (#2015, ADR 0234)"
                )
    return errors


STOP_SIGNAL = re.compile(r"\bwatch::Receiver\s*<\s*bool\s*>")
WAITING_LOOP = re.compile(r"\b(?:loop|while\b[^{;]*)\s*\{")
# Recognize a propagated error or an explicit return on a refused token.
# This is a conservative syntactic check, not a proof of every control-flow path.
TOKEN_REFUSAL = re.compile(
    r"\.\s*(?:require_disposed|continue_after)\s*\([^;{}]*\)\s*\?"
    r"|\bif\s*!\s*\w+\s*\.\s*is_usable\s*\(\s*\)\s*\{\s*return\b"
)
STOP_ARGUMENT = re.compile(r"\b\w*(?:stopping|shutdown)\b")
# These start their loops over themselves.
RESTARTS = re.compile(r"\b(?:run_loop_under_drain_slot|run_worker)\s*\(")
ASSERT_CURRENT_TASK = re.compile(r"\.\s*assert_current_task\s*\(")
FALLIBLE_RETURN = re.compile(r"->\s*[^{;]*\b\w*Result\s*<")
DRAIN_ERROR_RETURN = re.compile(r"->\s*[^{;]*\bDrainError\b")
DISPOSED_CHECK = re.compile(r"\b(?:require_disposed|settle)\s*\(")


def _service_loop_bodies(body, uses_stop_signal):
    """Yield outermost repeated passes, not checks made before or after them."""
    covered = -1
    for match in WAITING_LOOP.finditer(body):
        if match.start() < covered:
            continue
        depth = 0
        for end in range(match.end() - 1, len(body)):
            depth += {"{": 1, "}": -1}.get(body[end], 0)
            if depth == 0:
                break
        if depth != 0:
            continue
        if not uses_stop_signal or STOP_ARGUMENT.search(body[match.start() : end]):
            covered = end + 1
            yield body[match.end() : end]


def check_service_loops(root):
    """A process-long loop does not outlive its refused OutsideTx (#2015, ADR 0234)."""
    errors = []
    for rel, path in rust_files_under(root, *_outside_tx_scan_roots(root)):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if "OutsideTx" not in raw and "run_root" not in raw:
            continue
        _, clean = _strip_test_items(*_scan_rust_lex(raw))
        for name, start, end in _function_spans(clean):
            header = clean[clean.rfind(f"fn {name}", 0, start) : start]
            body = clean[start:end]
            if (
                rel != OUTSIDE_TX_ROOT_DEF
                and ASSERT_CURRENT_TASK.search(body)
                and FALLIBLE_RETURN.search(header)
                and not DRAIN_ERROR_RETURN.search(header)
                and not DISPOSED_CHECK.search(body)
            ):
                line = clean.count("\n", 0, start) + 1
                errors.append(
                    f"{rel}:{line}: {name} is fallible and calls assert_current_task without require_disposed, "
                    "which panics after an unconfirmed disposal (#2015, ADR 0234)"
                )
            uses_stop_signal = bool(STOP_SIGNAL.search(header))
            if "OutsideTx" not in header or not (uses_stop_signal or "Passes::new" in body):
                continue
            passes = _service_loop_bodies(body, uses_stop_signal)
            if any(not TOKEN_REFUSAL.search(pass_body) for pass_body in passes):
                line = clean.count("\n", 0, start) + 1
                errors.append(
                    f"{rel}:{line}: {name} has a repeated pass without a recognizable propagated OutsideTx refusal check; "
                    'end the pass with outside.require_disposed("the next pass")? (#2015, ADR 0234)'
                )
        for match in OUTSIDE_TX_RUN_ROOT.finditer(clean):
            depth, end = 0, match.end()
            for end in range(clean.index("(", match.start()), len(clean)):
                depth += {"(": 1, ")": -1}.get(clean[end], 0)
                if depth == 0:
                    break
            work = clean[match.end() : end]
            if STOP_ARGUMENT.search(work) and not RESTARTS.search(work):
                line = clean.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: a service on one root ends the process when a database session is lost; "
                    "use provider_io::run_service (#2015, ADR 0234)"
                )
    return errors


DA_MUTATING_ROUTE_CHECKS = {
    ("server/src/apps/identity/urls.rs", "super::views::tenant_administration::approve"): (
        "rejects-da",
        "server/src/apps/identity/services/tenant_administration.rs",
        "impl TenantAdministrations::administrator",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenant_administration::reject"): (
        "rejects-da",
        "server/src/apps/identity/services/tenant_administration.rs",
        "impl TenantAdministrations::administrator",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenant_administration::disable_mapping"): (
        "rejects-da",
        "server/src/apps/identity/services/tenant_administration.rs",
        "impl TenantAdministrations::administrator",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::time_zones::set_tenant_default"): (
        "rejects-da",
        "server/src/apps/identity/services/time_zones.rs",
        "impl TimeZoneSettings::set_tenant_default",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenants::relabel"): (
        "rejects-da",
        "server/src/apps/identity/services/tenants.rs",
        "impl Tenants::relabel",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenants::delete"): (
        "checks-da",
        "server/src/apps/identity/services/tenant_deletions.rs",
        "impl Steward::authorize",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenants::purge"): (
        "checks-da",
        "server/src/apps/identity/services/tenant_deletions.rs",
        "impl Steward::authorize",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::nodes::purge"): (
        "checks-da",
        "server/src/apps/identity/services/nodes.rs",
        "impl Nodes::change",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::invitations::issue"): (
        "checks-da",
        "server/src/apps/identity/services/invitations.rs",
        "impl Issuer::authorize",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::invitations::revoke"): (
        "checks-da",
        "server/src/apps/identity/services/invitations.rs",
        "impl Issuer::authorize",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::state_management::control"): (
        "checks-da",
        "server/src/apps/identity/services/execution/safety_stop.rs",
        "stop",
    ),
    ("server/src/apps/identity/urls.rs", "policies::replace"): (
        "checks-da",
        "server/src/apps/identity/services/policies.rs",
        "impl PolicyAdministration::replace",
    ),
    ("server/src/apps/identity/urls.rs", "policies::evaluate"): (
        "checks-da",
        "server/src/apps/identity/services/policies.rs",
        "impl PolicyAdministration::evaluate",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::admin_restore_identity"): (
        "checks-da",
        "server/src/apps/identity/services/oidc.rs",
        "impl DashboardSessions::admin_restore_identity",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::admin_erase_display"): (
        "checks-da",
        "server/src/apps/identity/models/dashboard_administration.rs",
        "impl DashboardIdentity::erase_display",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::admin_approve"): (
        "checks-da",
        "server/src/apps/identity/models/dashboard_administration.rs",
        "impl DashboardRegistrationRequest::approve",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::admin_reject"): (
        "checks-da",
        "server/src/apps/identity/models/dashboard_administration.rs",
        "impl DashboardRegistrationRequest::reject",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::deployment_administrator_grant"): (
        "checks-da",
        "server/src/apps/identity/models/dashboard_administration.rs",
        "impl DashboardDeploymentAdministratorGrant::change_enabled",
    ),
    ("server/src/apps/identity/urls.rs", "sessions::admin_disable_mapping"): (
        "checks-da",
        "server/src/apps/identity/models/dashboard_administration.rs",
        "impl DashboardMapping::disable",
    ),
    ("server/src/apps/execution/capabilities/urls.rs", "super::views::capacity::set_deployment"): (
        "checks-da",
        "server/src/apps/execution/repositories/capacity_limits.rs",
        "set",
    ),
    ("server/src/apps/execution/capabilities/urls.rs", "super::views::capacity::set_tenant"): (
        "checks-da",
        "server/src/apps/execution/repositories/capacity_limits.rs",
        "set",
    ),
    ("server/src/apps/execution/capabilities/urls.rs", "super::views::capacity::remove_tenant"): (
        "checks-da",
        "server/src/apps/execution/repositories/capacity_limits.rs",
        "remove",
    ),
    ("server/src/apps/marketplace/urls.rs", "management::recall"): (
        "checks-da",
        "server/src/apps/marketplace/services/storage.rs",
        "with_deployment_administrator",
    ),
}

DA_PUBLIC_MUTATING_ROUTE_CHECKS = {
    ("server/src/apps/identity/urls.rs", "super::views::tenants::create"): (
        "checks-da",
        "server/src/apps/identity/services/tenants.rs",
        "impl Tenants::create",
    ),
    ("server/src/apps/identity/urls.rs", "super::views::tenants::restore"): (
        "checks-da",
        "server/src/apps/identity/services/tenant_deletions.rs",
        "impl Steward::authorize",
    ),
}

_DA_ENDPOINT_RE = re.compile(
    r"\.endpoint\(\s*([a-zA-Z0-9_:]+)\s*\)\s*"
    r"\.with_route_middleware\(\s*AccessBoundary::(deployment_administrator|administered)\s*\(",
    re.DOTALL,
)
_HTTP_ROUTE_ATTR_RE = re.compile(
    r"#\[(?:[a-zA-Z0-9_]+::)*(get|head|options|post|put|patch|delete)\s*\(",
    re.DOTALL,
)
_DA_CHECK_CALL_RE = re.compile(
    r"\.\s*(?:require|prove)_deployment_administrator\s*\("
)


def _resolve_endpoint_method(root, router_rel, endpoint):
    fn_name = endpoint.rsplit("::", 1)[-1]
    mod_parts = endpoint.split("::")[:-1]
    router_path = root / router_rel
    base = router_path.parent
    candidates = []
    if not mod_parts:
        candidates.append(router_path)
    elif mod_parts[0] == "super":
        candidates.append(base / ("/".join(mod_parts[1:]) + ".rs"))
    else:
        candidates.append(base / "views" / ("/".join(mod_parts) + ".rs"))
        candidates.append(base / ("/".join(mod_parts) + ".rs"))
    fn_re = re.compile(
        rf"(?:pub(?:\([^)]*\))?\s+)?async\s+fn\s+{re.escape(fn_name)}\b"
    )
    for candidate in candidates:
        if not candidate.is_file():
            continue
        text = candidate.read_text()
        fm = fn_re.search(text)
        if not fm:
            continue
        window = text[max(0, fm.start() - 500) : fm.start()]
        attrs = list(_HTTP_ROUTE_ATTR_RE.finditer(window))
        if attrs:
            return attrs[-1].group(1).upper()
    return None


def _function_body_text(root, rel, site):
    path = root / rel
    if not path.is_file():
        return None
    ws, wo = _strip_test_items(*_scan_rust_lex(path.read_text()))
    for label, start, end in _item_scope_spans(wo):
        if label == site or label.endswith(f"::{site}"):
            return wo[start:end]
    return None


LENT_LEASE = re.compile(r"\b(?:lend_lease|LentLease\s*::\s*new)\s*\(")
LENT_LEASE_FILES = {
    "server/src/database/provider_io.rs",
    "server/src/apps/identity/services/execution/lease.rs",
}


def check_lent_lease(root):
    """Only the worker's authority lends its lease to children (ADR 0010, ADR 0234).

    A lent lease lets children start while their parent holds a transaction, so
    anywhere else it would switch the open-transaction check off.
    """
    errors = []
    for rel, path in rust_files_under(root, *_task_isolation_scan_roots(root)):
        if rel in LENT_LEASE_FILES or is_test_rs(rel):
            continue
        source = path.read_text()
        if "lend_lease" not in source and "LentLease" not in source:
            continue
        _, cleaned = _strip_test_items(*_scan_rust_lex(source))
        for match in LENT_LEASE.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: only the worker's authority lends its lease; "
                "start children with no transaction open (ADR 0234)"
            )
    return errors


# The code that works for a step on the token of its task, and the calls that may
# take that token there. A step that calls tools holds its authority lease (ADR
# 0010), so a call that opens a transaction on the token is refused at run time.
# `beside` and `ask` open beside the lease, and the others go through the
# authority that holds it.
STEP_TOOL_CALLS = frozenset(
    {
        "beside",
        "owner",
        # Another method of the same tool operations.
        "message",
        "tenant_secret_for",
        # Work on the lease itself, or in a transaction under it.
        "ask_lost_call",
        "ask_participant",
        "assign",
        "authorize_delegation",
        "call_record",
        "conduct_from_tool",
        "filter_exposure_specifications",
        "read_subnode_record_chunk",
        "receiving_card",
        "subnode_command",
        "subnode_coordination",
        "subnode_create",
        # Give the lease up themselves and take it back.
        "copy_thread_attachment",
        "delegate_selected",
        "direct_skill_file",
        "direct_skills",
        "message_files_to_home",
        "message_with_files",
        "note_receiver_version",
        "thread_search",
        "without_lease",
        # Run after the step gave the lease up (`dispatches_without_lease`):
        # Node and Journal Query tools, and what a call to an external service
        # needs.
        "agent_tool",
        "connection",
        "execute",
        "run_secret",
        # A Run with no tool authority holds no lease.
        "record_outside_version",
        "tenancy",
    }
)
STEP_FILE_CALLS = frozenset(
    {
        "call",
        "outside_lease",
        "retake",
        "run_without_pod_file_authority",
        "without_pod_file_authority",
        "write_stream",
        "yield_for_authority_change",
    }
)
STEP_LEASE_SITES = (
    (
        "server/src/apps/execution/repositories/agent.rs",
        "impl ExecutionStore for RunStore",
        frozenset({"beside"}),
    ),
    (
        "server/src/apps/execution/repositories/agent.rs",
        "impl ExecutionHome for NativeHome",
        frozenset(
            {
                "ask",
                "complete",
                "complete_prepared",
                "conductor_context",
                "handoff_answer",
                "judgment_target",
                "observation",
                "observation_fitted",
                "pending_playbook_omissions",
                "plan_wake",
                "task",
            }
        ),
    ),
    (
        "server/src/apps/execution/repositories/tools.rs",
        "impl ToolOperations for Operations",
        STEP_TOOL_CALLS,
    ),
    (
        "server/src/apps/execution/repositories/worker.rs",
        "async fn invoke",
        frozenset({"advance", "open_stint"}),
    ),
    # File calls take the lease first; their visibility check reads beside it.
    (
        "server/src/apps/identity/services/execution.rs",
        "async fn copy_thread_attachment",
        STEP_FILE_CALLS,
    ),
    (
        "server/src/apps/identity/services/execution.rs",
        "async fn pod_file_tool",
        STEP_FILE_CALLS,
    ),
)
STEP_TOKEN_CLOSURE = re.compile(r"\|[^|;{}]*\boutside\|\s*\{")
STEP_TOKEN_USE = re.compile(r"\boutside\b(?!\s*:)")
STEP_TOKEN_CALLEE = re.compile(r"(\w+)\((?:[^()]*,)?\s*(?:&mut\s*\*\s*)?\Z")


def check_step_lease(root, *, sites=STEP_LEASE_SITES):
    """A step's own database work opens beside its authority lease (ADR 0010, ADR 0234)."""
    errors = []
    for rel, header, takers in sites:
        path = root / rel
        if not path.is_file():
            continue
        clean = _strip_test_items(*_scan_rust_lex(path.read_text()))[1]
        start = clean.find(header)
        if start < 0:
            errors.append(f"scripts/static_checks.py: stale STEP_LEASE_SITES entry {rel}: `{header}`")
            continue
        brace = clean.index("{", start)
        end = _balanced_end(clean, brace, "{", "}")
        at = brace
        while use := STEP_TOKEN_USE.search(clean, at, end):
            closure = STEP_TOKEN_CLOSURE.search(clean, at, end)
            if closure and closure.start() < use.start():
                # The closure's `outside` is the token of the child it runs in.
                at = _balanced_end(clean, closure.end() - 1, "{", "}")
                continue
            at = use.end()
            callee = STEP_TOKEN_CALLEE.search(clean[brace : use.start()])
            if callee and callee.group(1) in takers:
                continue
            if clean[: use.start()].endswith("let _ = "):
                continue
            line = clean.count("\n", 0, use.start()) + 1
            errors.append(
                f"{rel}:{line}: the step can hold its authority lease here, so its token opens "
                "no transaction; run the work with `beside_step` (ADR 0010, ADR 0234)"
            )
    return errors


def check_da_revocation(root, route_checks=None, public_checks=None):
    """Ensure every mutating DA/administered route checks DA revocation inside its tx (ADR 0234)."""
    errors = []
    if route_checks is None:
        route_checks = DA_MUTATING_ROUTE_CHECKS
    if public_checks is None:
        public_checks = DA_PUBLIC_MUTATING_ROUTE_CHECKS
    seen = set()
    scan_dirs = [root / "server/src", root / "enterprise/server/src"]
    for scan_dir in scan_dirs:
        if not scan_dir.is_dir():
            continue
        for path in sorted(scan_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if is_test_rs(rel):
                continue
            raw = path.read_text()
            if "AccessBoundary::" not in raw:
                continue
            _, wo = _strip_test_items(*_scan_rust_lex(raw))
            for m in _DA_ENDPOINT_RE.finditer(wo):
                endpoint, boundary = m.group(1), m.group(2)
                method = _resolve_endpoint_method(root, rel, endpoint)
                if method is None:
                    errors.append(
                        f"{rel}: cannot resolve HTTP method for {boundary} endpoint {endpoint} (ADR 0234)"
                    )
                    continue
                if method in {"GET", "HEAD", "OPTIONS"}:
                    continue
                key = (rel, endpoint)
                seen.add(key)
                if key not in route_checks:
                    errors.append(
                        f"{rel}: mutating {boundary} route {method} {endpoint} has no entry in DA_MUTATING_ROUTE_CHECKS (ADR 0234)"
                    )
    for key in sorted(set(route_checks) - seen):
        errors.append(
            f"scripts/static_checks.py: stale DA_MUTATING_ROUTE_CHECKS entry {key!r} (ADR 0234)"
        )
    for key, (mode, target_rel, site) in sorted({**route_checks, **public_checks}.items()):
        body = _function_body_text(root, target_rel, site)
        if body is None:
            errors.append(
                f"{target_rel}: DA revocation target {site} for {key!r} not found (ADR 0234)"
            )
            continue
        if mode == "checks-da":
            if not _DA_CHECK_CALL_RE.search(body):
                errors.append(
                    f"{target_rel}: {site} for {key!r} no longer calls require_deployment_administrator/prove_deployment_administrator (ADR 0234)"
                )
        elif mode == "rejects-da":
            rejects_non_subject = (
                "Actor::Subject(" in body or "DeploymentAdministrator" in body
            )
            if not rejects_non_subject or "Forbidden" not in body:
                errors.append(
                    f"{target_rel}: {site} for {key!r} no longer rejects DeploymentAdministrator with Forbidden (ADR 0234)"
                )
        else:
            errors.append(f"scripts/static_checks.py: unknown DA check mode {mode!r} for {key!r}")
    return errors


BLOCKING_IO_ALLOWLIST_FILE = "scripts/blocking_io_allowlist.json"
BLOCKING_IO_PREFILTER = re.compile(r"\bfs\b|\btempfile\b")
BLOCKING_IO_CATEGORIES = frozenset({"startup", "legacy-followup"})
# Paths that must isolate all blocking file I/O structurally; the allowlist
# may never approve a site here (ADR 0255).
BLOCKING_IO_NO_ALLOWLIST = (
    "server/src/apps/execution/repositories/task_pods.rs",
    "server/src/apps/execution/repositories/task_pods/",
    "crates/aidash-harness/src/execution.rs",
    "crates/aidash-harness/src/execution/",
)
# Synchronous filesystem entry points by origin. A call through any of these
# names inside an async context blocks a runtime worker thread (ADR 0255).
BLOCKING_IO_TYPES = {
    ("std", "fs"): frozenset({"File", "OpenOptions", "DirBuilder"}),
    ("tempfile",): frozenset({"NamedTempFile", "TempDir", "Builder", "SpooledTempFile"}),
}
BLOCKING_IO_FUNCTIONS = {
    ("std", "fs"): None,  # every free function in std::fs performs I/O
    ("tempfile",): frozenset({"tempfile", "tempfile_in", "tempdir", "tempdir_in", "spooled_tempfile"}),
}
BLOCKING_IO_USE = re.compile(r"\buse\s+(::\s*)?([^;]+);")
BLOCKING_IO_ASYNC_BLOCK = re.compile(r"\basync(?:\s+move)?\s*$")
BLOCKING_IO_ASYNC_CLOSURE = re.compile(r"\basync\s+(?:move\s+)?\|[^|]*\|\s*(?:->[^{]*)?$")
BLOCKING_IO_FN_HEADER = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(async\s+)?(?:unsafe\s+)?"
    r"(?:extern\s+(?:\"[^\"]*\"\s+)?)?fn\s+[a-zA-Z_]\w*\b"
)
BLOCKING_WRAPPER_CALL = re.compile(r"(?<![\w.])(?:tokio\s*::\s*task\s*::\s*|task\s*::\s*)?spawn_blocking\s*\(")

# The private blocking archive engine (ADR 0255 section 4): synchronous tar
# parsing and positioned spool I/O live only in BLOCKING_ARCHIVE_MODULES and
# are reachable only through closures handed to spawn_blocking (or a named
# offload helper that itself calls spawn_blocking) in the wrapper module.
BLOCKING_ARCHIVE_DIR = "server/src/apps/execution/repositories/task_pods/snapshot"
BLOCKING_ARCHIVE_PARENT = "server/src/apps/execution/repositories/task_pods/snapshot.rs"
BLOCKING_ARCHIVE_MODULES = ("archive", "spool")
BLOCKING_ARCHIVE_WRAPPER = f"{BLOCKING_ARCHIVE_DIR}/offload.rs"
BLOCKING_ARCHIVE_HELPERS = ("offload",)


def _expand_use_tree(tree, prefix=()):
    """Yield (path_tuple, local_name) pairs for one Rust use tree."""
    tree = tree.strip()
    depth = 0
    for index, ch in enumerate(tree):
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        elif ch == ":" and depth == 0 and tree[index : index + 2] == "::":
            head = tree[:index].strip()
            rest = tree[index + 2 :].strip()
            yield from _expand_use_tree(rest, prefix + ((head,) if head else ()))
            return
    if tree.startswith("{") and tree.endswith("}"):
        inner = tree[1:-1]
        depth = 0
        start = 0
        for index, ch in enumerate(inner):
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
            elif ch == "," and depth == 0:
                yield from _expand_use_tree(inner[start:index], prefix)
                start = index + 1
        if inner[start:].strip():
            yield from _expand_use_tree(inner[start:], prefix)
        return
    alias = re.match(r"^(\w+|\*)(?:\s+as\s+(\w+))?$", tree)
    if not alias:
        return
    name, local = alias.group(1), alias.group(2)
    if name == "self":
        if prefix:
            yield prefix, local or prefix[-1]
        return
    if name == "*":
        yield prefix + ("*",), "*"
        return
    yield prefix + (name,), local or name


def _blocking_io_names(code):
    """Map local names to the blocking std::fs / tempfile items they import."""
    modules, types, functions = set(), set(), set()
    for match in BLOCKING_IO_USE.finditer(code):
        for path, local in _expand_use_tree(match.group(2)):
            if path and path[0] in ("crate", "self", "super"):
                continue
            for origin in BLOCKING_IO_TYPES:
                width = len(origin)
                if tuple(path[:width]) != origin:
                    continue
                if len(path) == width:
                    modules.add(local)
                elif len(path) == width + 1:
                    item = path[width]
                    if item in BLOCKING_IO_TYPES[origin]:
                        types.add(local)
                    elif item == "*":
                        types.update(BLOCKING_IO_TYPES[origin])
                        if BLOCKING_IO_FUNCTIONS[origin]:
                            functions.update(BLOCKING_IO_FUNCTIONS[origin])
                    elif item[:1].islower() and (
                        BLOCKING_IO_FUNCTIONS[origin] is None or item in BLOCKING_IO_FUNCTIONS[origin]
                    ):
                        functions.add(local)
    return modules, types, functions


def _blocking_io_call_re(code):
    modules, types, functions = _blocking_io_names(code)
    std_types = "|".join(sorted(BLOCKING_IO_TYPES[("std", "fs")]))
    temp_types = "|".join(sorted(BLOCKING_IO_TYPES[("tempfile",)]))
    temp_functions = "|".join(sorted(BLOCKING_IO_FUNCTIONS[("tempfile",)]))
    alternatives = [
        rf"(?<![\w:])(?:::\s*)?std\s*::\s*fs\s*::\s*(?:[a-z_]\w*\s*\(|(?:{std_types})\s*::\s*[a-z_]\w*\s*\()",
        rf"(?<![\w:])(?:::\s*)?tempfile\s*::\s*(?:(?:{temp_functions})\s*\(|(?:{temp_types})\s*::\s*[a-z_]\w*\s*\()",
    ]
    if modules - {"tempfile"}:
        names = "|".join(sorted(map(re.escape, modules - {"tempfile"})))
        alternatives.append(
            rf"(?<![\w:])(?:{names})\s*::\s*(?:[a-z_]\w*\s*\(|[A-Z]\w*\s*::\s*[a-z_]\w*\s*\()"
        )
    if types:
        names = "|".join(sorted(map(re.escape, types)))
        alternatives.append(rf"(?<![\w:])(?:{names})\s*::\s*[a-z_]\w*\s*\(")
    if functions:
        names = "|".join(sorted(map(re.escape, functions)))
        alternatives.append(rf"(?<![\w:.])(?:{names})\s*\(")
    return re.compile("|".join(alternatives))


def _balanced_end(text, open_index, opener, closer):
    depth = 0
    for index in range(open_index, len(text)):
        if text[index] == opener:
            depth += 1
        elif text[index] == closer:
            depth -= 1
            if depth == 0:
                return index + 1
    return len(text)


# A closure, or the plain path of a function.
BLOCKING_DEFERRED_ARGUMENT = re.compile(r"\s*(?:(?:move\s*)?\||(?:\w+\s*::\s*)*\w+\s*\Z)")


def _call_arguments(text, open_paren):
    """Yield the (start, end) of every argument of the call that opens at `open_paren`."""
    close = _balanced_end(text, open_paren, "(", ")") - 1
    depth, start, index = 0, open_paren + 1, open_paren + 1
    while index < close:
        ch = text[index]
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "|" and depth == 0 and not text[start:index].replace("move", "").strip():
            # Commas between closure parameters do not end the argument.
            index = text.find("|", index + 1, close)
            if index == -1:
                break
        elif ch == "," and depth == 0:
            yield start, index
            start = index + 1
        index += 1
    if text[start:close].strip():
        yield start, close


def _execution_context_spans(wo, wrapper_calls=BLOCKING_WRAPPER_CALL):
    """Return [(kind, start, end)] where kind is async, sync or blocking.

    `async fn` bodies, `async` blocks and async closures run on a runtime
    worker; plain `fn` bodies do not. Of the arguments of `spawn_blocking(` (and
    approved offload helpers) only a closure, or a function passed by name, runs
    on the blocking pool: every other argument is evaluated by the caller.
    """
    spans = []
    segment_start = 0
    for index, ch in enumerate(wo):
        if ch in ";}":
            segment_start = index + 1
        elif ch == "{":
            header = _strip_rust_attributes(wo[segment_start:index])
            kind = None
            fn = BLOCKING_IO_FN_HEADER.match(header)
            if fn:
                kind = "async" if fn.group(1) else "sync"
            elif BLOCKING_IO_ASYNC_BLOCK.search(header) or BLOCKING_IO_ASYNC_CLOSURE.search(header):
                kind = "async"
            if kind:
                spans.append((kind, index, _balanced_end(wo, index, "{", "}")))
            segment_start = index + 1
    for match in wrapper_calls.finditer(wo):
        open_paren = match.end() - 1
        for start, end in _call_arguments(wo, open_paren):
            if BLOCKING_DEFERRED_ARGUMENT.match(wo, start, end):
                spans.append(("blocking", start, end))
    return spans


def _innermost_kind(spans, offset):
    best = None
    for kind, start, end in spans:
        if start <= offset < end and (best is None or end - start < best[1]):
            best = (kind, end - start)
    return best[0] if best else None


def _load_blocking_io_allowlist(root):
    path = root / BLOCKING_IO_ALLOWLIST_FILE
    if not path.is_file():
        return {}, []
    data = json.loads(path.read_text())
    errors = []
    entries = {}
    for idx, item in enumerate(data.get("entries", [])):
        rel, site, count, category, reason = (
            item.get(key) for key in ("path", "site", "count", "category", "reason")
        )
        if not isinstance(rel, str) or not rel.strip():
            errors.append(f"{BLOCKING_IO_ALLOWLIST_FILE}: entry {idx} missing valid path")
            continue
        if any(rel == prefix or (prefix.endswith("/") and rel.startswith(prefix)) for prefix in BLOCKING_IO_NO_ALLOWLIST):
            errors.append(
                f"{BLOCKING_IO_ALLOWLIST_FILE}: {rel} cannot be allowlisted; isolate its blocking I/O "
                "behind spawn_blocking (ADR 0255)"
            )
            continue
        if category not in BLOCKING_IO_CATEGORIES:
            errors.append(
                f"{BLOCKING_IO_ALLOWLIST_FILE}: {rel} ({site}): category must be one of "
                f"{', '.join(sorted(BLOCKING_IO_CATEGORIES))}"
            )
            continue
        if not isinstance(site, str) or not site.strip():
            errors.append(f"{BLOCKING_IO_ALLOWLIST_FILE}: {rel}: missing site")
            continue
        if not isinstance(count, int) or isinstance(count, bool) or count < 1:
            errors.append(f"{BLOCKING_IO_ALLOWLIST_FILE}: {rel} ({site}): count must be >= 1")
            continue
        if not isinstance(reason, str) or not reason.strip():
            errors.append(f"{BLOCKING_IO_ALLOWLIST_FILE}: {rel} ({site}): missing reason")
            continue
        if (rel, site) in entries:
            errors.append(f"{BLOCKING_IO_ALLOWLIST_FILE}: duplicate entry for {rel} ({site})")
            continue
        entries[(rel, site)] = item
    return entries, errors


def _scan_blocking_io_hits(wo):
    """Return {site: [(line, snippet)]} for synchronous file I/O in async contexts."""
    pattern = _blocking_io_call_re(wo)
    raw = list(pattern.finditer(wo))
    if not raw:
        return {}
    contexts = _execution_context_spans(wo)
    scopes = _item_scope_spans(wo)
    hits = collections.defaultdict(list)
    for match in raw:
        if _innermost_kind(contexts, match.start()) != "async":
            continue
        site = _enclosing_site(scopes, match.start())
        line = wo.count("\n", 0, match.start()) + 1
        hits[site].append((line, re.sub(r"\s+", " ", match.group(0))))
    return hits


def _check_blocking_archive_boundary(root):
    """Keep blocking archive helpers private and offloaded (ADR 0255 section 4)."""
    errors = []
    module_re = "|".join(BLOCKING_ARCHIVE_MODULES)
    parent = root / BLOCKING_ARCHIVE_PARENT
    module_files = {
        f"{BLOCKING_ARCHIVE_DIR}/{name}.rs": root / BLOCKING_ARCHIVE_DIR / f"{name}.rs"
        for name in BLOCKING_ARCHIVE_MODULES
    }
    if not any(path.is_file() for path in module_files.values()):
        return errors

    def code_of(path):
        ws, wo = _scan_rust_lex(path.read_text())
        return _strip_test_items(ws, wo)[1]

    if parent.is_file():
        parent_code = code_of(parent)
        for match in re.finditer(rf"\bpub(?:\s*\([^)]*\))?\s+mod\s+({module_re})\b", parent_code):
            line = parent_code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{BLOCKING_ARCHIVE_PARENT}:{line}: blocking module {match.group(1)} must stay private "
                "(ADR 0255)"
            )
    for rel, path in module_files.items():
        if not path.is_file():
            continue
        code = code_of(path)
        for match in re.finditer(r"\basync\b|\.\s*await\b", code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: blocking archive module must stay synchronous; "
                "put async wrappers in the offload module (ADR 0255)"
            )
        for match in re.finditer(r"\bpub\s*(?:\(\s*(?:crate|in\b[^)]*)\s*\))?\s+(?:fn|mod|use|static|struct|enum|trait|type|const)\b", code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: blocking archive item must be private or pub(super) (ADR 0255)"
            )
        scopes = _item_scope_spans(code)
        for match in re.finditer(r"\bpub\s*(?:\([^)]*\))?\s+(?:(?:const|unsafe)\s+)*fn\b", code):
            if _enclosing_site(scopes, match.start()).split("::")[-1].startswith("impl "):
                line = code.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: blocking archive operations must be free functions, not methods, "
                    "so every call site stays visible to this check (ADR 0255)"
                )

    path_re = re.compile(rf"(?<![\w])(?:(?:self|super)\s*::\s*)*({module_re})\s*::\s*([A-Za-z_]\w*)")
    # Importing the module itself is fine; importing its items or renaming it
    # would hide calls from this check.
    use_re = re.compile(rf"\buse\s+[^;]*\b(?:{module_re})\s*(?:::|as\b)[^;]*;")
    wrapper_re = re.compile(
        r"(?<![\w.])(?:(?:tokio\s*::\s*)?task\s*::\s*)?(?:spawn_blocking|"
        + "|".join(BLOCKING_ARCHIVE_HELPERS)
        + r")\s*\("
    )
    for rel, path in rust_files_under(root, "server/src/apps/execution/repositories/task_pods"):
        if rel in module_files or is_test_rs(rel):
            continue
        code = code_of(path)
        in_subtree = rel == BLOCKING_ARCHIVE_PARENT or rel.startswith(BLOCKING_ARCHIVE_DIR + "/")
        if not in_subtree:
            for match in re.finditer(rf"\bsnapshot\s*::\s*({module_re})\b", code):
                line = code.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: snapshot::{match.group(1)} is the private blocking archive engine; "
                    "use the async Snapshot API (ADR 0255)"
                )
            continue
        for match in use_re.finditer(code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: import from a blocking archive module; call it by qualified path "
                "inside spawn_blocking so this check can see the call (ADR 0255)"
            )
        spans = (
            _execution_context_spans(code, wrapper_re) if rel == BLOCKING_ARCHIVE_WRAPPER else []
        )
        for match in path_re.finditer(code):
            module, item = match.group(1), match.group(2)
            line = code.count("\n", 0, match.start()) + 1
            if rel != BLOCKING_ARCHIVE_WRAPPER:
                errors.append(
                    f"{rel}:{line}: {module}::{item} is reachable only from {BLOCKING_ARCHIVE_WRAPPER} "
                    "(ADR 0255)"
                )
            elif item[:1].islower() and _innermost_kind(spans, match.start()) != "blocking":
                errors.append(
                    f"{rel}:{line}: {module}::{item} runs outside spawn_blocking; wrap it in "
                    f"spawn_blocking or {', '.join(BLOCKING_ARCHIVE_HELPERS)} (ADR 0255)"
                )
        if rel == BLOCKING_ARCHIVE_WRAPPER:
            for helper in BLOCKING_ARCHIVE_HELPERS:
                definition = re.search(rf"\bfn\s+{helper}\b[^{{;]*\{{", code)
                if not definition:
                    errors.append(f"{rel}: approved offload helper {helper} is not defined here (ADR 0255)")
                    continue
                body = code[definition.end() - 1 : _balanced_end(code, definition.end() - 1, "{", "}")]
                if not BLOCKING_WRAPPER_CALL.search(body):
                    errors.append(
                        f"{rel}: approved offload helper {helper} must run its work in spawn_blocking (ADR 0255)"
                    )
    return errors


def check_blocking_io(root, allowlist=None):
    """Forbid synchronous file I/O on async runtime workers (ADR 0255 section 4)."""
    errors = _check_blocking_archive_boundary(root)
    if allowlist is None:
        allowlist, load_errors = _load_blocking_io_allowlist(root)
        errors.extend(load_errors)
    matched = set()
    for rel, path in rust_files_under(root, *_task_isolation_scan_roots(root)):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if not BLOCKING_IO_PREFILTER.search(raw):
            continue
        ws, wo = _scan_rust_lex(raw)
        _, wo = _strip_test_items(ws, wo)
        for site, items in sorted(_scan_blocking_io_hits(wo).items()):
            entry = allowlist.get((rel, site))
            if entry is None:
                for line, snippet in items:
                    errors.append(
                        f"{rel}:{line}: synchronous file I/O ({snippet}) inside async code at {site}; "
                        "move it into tokio::task::spawn_blocking or use tokio::fs (ADR 0255)"
                    )
                continue
            matched.add((rel, site))
            if len(items) != entry["count"]:
                locations = ", ".join(f"L{line} ({snippet})" for line, snippet in items[:8])
                verdict = "new" if len(items) > entry["count"] else "stale"
                errors.append(
                    f"{rel}: {verdict} blocking-io allowlist count at {site} (allowed {entry['count']}, "
                    f"found {len(items)}): {locations}; update {BLOCKING_IO_ALLOWLIST_FILE} (ADR 0255)"
                )
    for (rel, site), entry in sorted(allowlist.items()):
        if (rel, site) not in matched:
            errors.append(
                f"{rel}: stale blocking-io allowlist entry at {site} (allowed {entry['count']}, found 0); "
                f"remove it from {BLOCKING_IO_ALLOWLIST_FILE} (ADR 0255)"
            )
    return errors




def check_no_completion_message_retry(root):
    """Task Goal resume must read immutable Task Settlements, never last_completion_message (#1621)."""
    targets = [
        "server/src/apps/workspaces/repositories/goals.rs",
        "server/src/apps/workspaces/repositories/goals/resume.rs",
        "server/src/apps/identity/services/interaction.rs",
    ]
    errors = []
    for rel in targets:
        path = root / rel
        if not path.is_file():
            continue
        cleaned = strip_rust_comments(path.read_text())
        for match in re.finditer(r"\blast_completion_message\b", cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: resume must use Task Settlement / AuthorizedResume, not last_completion_message (#1621)"
            )
    return errors


def check_boundary_mapper_wildcards(root):
    """Boundary error mappers name every variant: no arm takes whatever is left (ADR 0253).

    `_ =>`, `_ if .. =>` and a bare binding such as `other =>` all do."""
    rel = "crates/aidash-application/src/settlement_mappers.rs"
    path = root / rel
    if not path.is_file():
        return []
    source = path.read_text()
    tokens = RustTokens(source)
    errors = []
    for opener, text in enumerate(tokens.text):
        if text != "{":
            continue
        for start, end, _ in tokens.arms(opener):
            if end - start == 1 and re.fullmatch(r"_|[a-z_][a-z0-9_]*", tokens.at(start)):
                line = source.count("\n", 0, tokens.offset[start]) + 1
                errors.append(
                    f"{rel}:{line}: the arm `{tokens.at(start)} =>` takes every variant that is left; "
                    "a boundary mapper names each one (ADR 0253)"
                )
    return errors


# Error variants whose payload is a typed cause with a mapper of its own. An
# arm that writes `Runner(_)` still names the variant, so the check above passes
# it, but the code of the Runner is gone. Only the mapper file is checked:
# elsewhere such an arm mostly decides what to do next and keeps the error.
TYPED_CAUSES = {
    "Boundary",
    "Context",
    "Domain",
    "ForbiddenBecause",
    "Plan",
    "Port",
    "RemoteSemantic",
    "Runner",
    "Semantic",
    "TerminalResponse",
    "Upstream",
}


def check_boundary_mapper_causes(root):
    """An arm of a boundary mapper binds the typed cause it was given (#2075, ADR 0253)."""
    rel = "crates/aidash-application/src/settlement_mappers.rs"
    path = root / rel
    if not path.is_file():
        return []
    source = path.read_text()
    tokens = RustTokens(source)
    errors = []
    for opener, text in enumerate(tokens.text):
        if text != "{":
            continue
        for start, end, _ in tokens.arms(opener):
            for index in range(start, end):
                if tokens.at(index) not in TYPED_CAUSES or tokens.at(index + 1) not in ("(", "{"):
                    continue
                payload = [tokens.at(child) for child in tokens.children(index + 1)]
                # A tuple variant holds the cause first; a struct variant names it.
                if tokens.at(index + 1) == "(":
                    kept = payload[:1] not in ([], ["_"], [".."])
                else:
                    kept = "failure" in payload and payload[payload.index("failure") + 1 :][:2] != [":", "_"]
                if not kept:
                    line = source.count("\n", 0, tokens.offset[index]) + 1
                    errors.append(
                        f"{rel}:{line}: this arm drops the cause that `{tokens.at(index)}` holds; "
                        "bind it and map it (ADR 0253)"
                    )
    return errors


# Callers that classify a temporary database failure (skip to the next pass,
# keep the error typed) instead of waiting in place. Counts are per file. A new
# in-place wait uses crate::database::retry, which backs off with jitter and
# reports a long wait (#1847). Raise a count only for another classification.
TRANSIENT_CALLERS = {
    "server/src/apps/execution/models/subnode_journal/batch.rs": 1,
    "server/src/apps/execution/repositories/live_previews.rs": 1,
    # A browser credential read that the database refused only for now is
    # propagated so the step waits, instead of starting the Pod without it.
    "server/src/apps/execution/repositories/operations/pods.rs": 1,
    # The Card Writer classifies a failed try: a temporary one backs off,
    # any other counts toward giving up (ADR 0222).
    "server/src/apps/execution/repositories/settle.rs": 1,
    # The Materializer separates a database that is busy from an archive that
    # cannot be derived: only the second spends the archive's attempts.
    "server/src/apps/execution/repositories/task_pods/materialize.rs": 1,
    "server/src/apps/execution/repositories/worker.rs": 1,
    "server/src/apps/identity/repositories/secret_store.rs": 1,
    "server/src/apps/identity/services/execution/conductor.rs": 1,
    # Both sweeps only choose the log level: queue evaluation and External
    # Agent profile wakes retry on the next tick (#2076).
    "server/src/apps/identity/services/execution/conductor/work_queues.rs": 2,
    "server/src/apps/identity/services/execution/conductor/work_queues/judge.rs": 1,
    "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs": 4,
    "server/src/apps/identity/services/execution/conductor/work_queues/receiver_contention.rs": 2,
    "server/src/apps/knowledge/repositories/engine_jobs.rs": 1,
    "server/src/apps/knowledge/repositories/engine_jobs/managed.rs": 2,
    "server/src/apps/knowledge/repositories/purge.rs": 1,
    "server/src/apps/workspaces/services/duty_scripts.rs": 2,
    "server/src/bootstrap/migrations.rs": 1,
    "server/src/database/retry.rs": 1,
    "server/src/database/visibility.rs": 1,
    # The fourth looks through an unconfirmed rollback at its cause.
    "server/src/error.rs": 4,
}


def check_transient_retries(root):
    """Waiting out a temporary database failure goes through one helper (#1847)."""
    errors = []
    for name in tracked(root, "server/src/*.rs"):
        if "/tests/" in name or name.endswith(("tests.rs", "_tests.rs")):
            continue
        count = (root / name).read_text().count("is_transient_database")
        allowed = TRANSIENT_CALLERS.get(name, 0)
        if count > allowed:
            errors.append(
                f"{name}: {count} is_transient_database call(s), {allowed} reviewed; wait with "
                "crate::database::retry, or record a classifying caller in TRANSIENT_CALLERS (#1847)"
            )
    return errors


def check_tier2_protocols(root):
    """Tier 2 protocol projections cross storage and wire boundaries (ADR 0228)."""
    domains = root / "crates/aidash-domain/src"
    apps = root / "server/src/apps"
    paths = [
        domains / name for name in (
            "transactions/coordination.rs", "transactions/management.rs",
            "generation/dispatch.rs", "generation/remote.rs", "generation/requests.rs",
            "semantic/remote/journal.rs", "semantic/indexing.rs",
        )
    ] + [
        apps / name for name in (
            "execution/capabilities/models/live_previews.rs",
            "execution/generation/models/generation_requests.rs",
            "execution/generation/models/generation_history.rs",
            "execution/models/generation_remote_dispatches.rs",
            "execution/models/generation_remote_usage.rs",
            "drives/models.rs", "knowledge/models/memory_records.rs",
            "knowledge/models/embedding_attempt.rs", "knowledge/models/semantic_remote_attempts.rs",
            "knowledge/models/semantic_remote_operations.rs", "knowledge/repositories/receiver_caches.rs",
        )
    ]
    paths.extend((apps / "federation/transactions/models").glob("*.rs"))
    untyped = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:state|status|phase)\s*:\s*(?:Option\s*<\s*)?String\b")
    for path in sorted(paths):
        if not path.is_file():
            continue
        for line, source in enumerate(strip_rust_comments(path.read_text()).splitlines(), 1):
            if untyped.match(source):
                yield f"{path.relative_to(root)}:{line}: use the typed protocol state (ADR 0228)"


def check_side_effect_states(root):
    """Catch raw predicates at the Operation and Approval persistence seams (#1934)."""
    errors = []
    rules = []
    for table, receiver, variants in [
        ("core_operations", "op|operation", "prepared|submitted|running|cancelling|completed|failed|cancelled|withdrawn|uncertain"),
        ("approvals", "approval", "pending|awaiting_home|approved|consumed|denied|revoked|closed|expired|blocked|attempted|active|completed|failed|uncertain"),
    ]:
        literal = rf"""["'](?:{variants})["']"""
        predicate = (
            r"(?:[!=]=?|,|\.(?:eq|ne|is_in|is_not_in)\s*\(\s*\[?)\s*"
            rf"(?:(?:\w+::)*Expr::(?:value|val)\(\s*)?{literal}"
        )
        field = rf"\b(?:{receiver}|{table})\.state(?:\.as_str\(\))?\s*"
        column = r'(?:Alias::new\(\s*)?"state"\s*\)*\s*'
        rules.append((table, re.compile(field + predicate),
                      re.compile(rf'"{table}"[^;]{{0,1200}}?{column}{predicate}'),
                      re.compile(rf'(?:\b(?:record|row|self)\.state(?:\.as_str\(\))?\s*|{column}){predicate}')))
    for rel in tracked(root, "server/src/*.rs", "crates/*/src/*.rs"):
        if is_test_rs(rel) or "/migrations/" in rel:
            continue
        source = (root / rel).read_text()
        if "state" not in source or not (
            "core_operations" in source or "approvals" in source
            or any(name in source for name in ("op.state", "operation.state", "approval.state"))
            or re.search(r"/(?:operations|approvals)(?:/|\.rs$)", rel)
        ):
            continue
        code = _without_test_module(strip_rust_comments(source))
        for table, field, query, local in rules:
            module = table.removeprefix("core_")
            patterns = [field]
            if f"/{module}/" in rel or rel.endswith(f"/{module}.rs"):
                patterns.append(local)
            else:
                patterns.append(query)
            for pattern in patterns:
                for match in pattern.finditer(code):
                    line = code.count("\n", 0, match.end()) + 1
                    errors.append(f"{rel}:{line}: use a typed {table}.state predicate (#1934)")
    return errors


# ADR 0256. Count occurrences, not files. A second identical acquisition in
# an existing repository is a new lock site. Delete entries as callers migrate.
CORE_TABLES = (
    r"card_heads|subnodes|threads|tasks|task_executions|memory_banks|"
    r"memory_participants|run_inbox_heads"
)
CORE_MODELS = (
    r"CardHead|Subnode(?:Record)?|Thread(?:Record)?|Task(?:Record)?|Run(?:Record)?|"
    r"MemoryBank|MemoryParticipant|RunInbox"
)
ORM_WRITE = (
    r"::(?:objects\(\)[^;]*?\.)?"
    r"(?:update(?:_fields)?|delete|create|bulk_create|insert|save|upsert)(?:_with_conn)?\s*\("
)
LOCK_SITE = re.compile(
    r"\bLockType\s*::\s*(?:\w+|\{[^}]*\}|\*)|\bFOR\s+(?:NO\s+KEY\s+UPDATE|UPDATE|KEY\s+SHARE|SHARE)\b"
    r"|\b(?:public\s*\.\s*)?aidash_lock_(?!refusals_total\b)\w+|\bpg_(?:try_)?advisory_xact_lock\w*"
    r"|\.(?:select_for_update|lock_exclusive|lock_shared|for_update|for_share)\s*\("
    rf'|\b(?:UPDATE|DELETE\s+FROM|INSERT\s+INTO)\s+(?:"?\w+"?\s*\.\s*)?"?(?:{CORE_TABLES})\b'
    rf'|\.(?:table|into_table|from_table)\s*\(\s*(?:Alias::new\s*\(\s*)?"?(?:{CORE_TABLES}|{CORE_MODELS})\b'
    rf'|\bQuery::delete\s*\(\s*\)\s*\.from(?:_table)?\s*\(\s*(?:Alias::new\s*\(\s*)?"?(?:{CORE_TABLES}|{CORE_MODELS})\b'
    r"|\b(?:CardHead|RunInbox)::lock\s*\(|\bbump_bank\s*\(",
    re.I,
)
MODEL_WRITE = re.compile(rf"\b(?:{CORE_MODELS}){ORM_WRITE}")
SELF_WRITE = re.compile(r"Self" + ORM_WRITE + r"|\.(?:table|into_table|from_table)\s*\(\s*(?:Alias::new\()?Self::table_name")


# ADR 0256 strict mode allowlist: exact (path, function, token) -> count.
# No baseline file remains; every other acquisition outside database::lock_order
# is rejected. Add an entry only for pure SQL builders, non-Remembering
# connections, deliberate test-only DDL/upgrade simulations, or string assertions.
LOCK_ORDER_ALLOWLIST = {
    # Pure SQL migration-seed string builders (never execute directly).
    "server/src/apps/operations/services/migration_seeds/playbooks.rs threads_forward .table(Alias::new(\"threads": 1,
    "server/src/apps/operations/services/migration_seeds/playbooks.rs threads_backward .table(Alias::new(\"threads": 1,
    "server/src/apps/workspaces/services/duty_start_backfill.rs forward .table(Alias::new(\"tasks": 1,
    # Raw non-Remembering connections (migrations & pre-transaction probes).
    "server/src/bootstrap/migrations.rs run pg_advisory_xact_lock": 1,
    "server/src/database/authority_change.rs is_clear pg_try_advisory_xact_lock_shared": 1,
    "server/src/database/authority_change.rs sentinel_try_acquire_authority pg_try_advisory_xact_lock_shared": 1,
    "server/src/database/visibility.rs share_in pg_try_advisory_xact_lock_shared": 1,
    # Test-only ad-hoc DDL tables / ledger marker locks inside database tests.
    "server/src/apps/collections/aidash_data_tests.rs v1_all_eight_kinds_placement_scoping_effects_privacy_and_coalescing UPDATEtasks": 1,
    "server/src/database/contention/tests.rs reads_the_relation_of_a_refusal FORUPDATE": 1,
    "server/src/database/contention/tests.rs reads_the_relation_of_a_refusal FORSHARE": 1,
    "server/src/database/contention/tests.rs row_lock FORUPDATE": 1,
    "server/src/database/native/ownership/tests.rs a_transaction_beside_a_held_one_refuses_its_locks FORUPDATE": 1,
    # Deliberate mid-check Share -> Update upgrade simulation in test.
    "server/src/apps/identity/services/access/read_recheck_tests.rs a_write_a_subnode_fences_is_checked_afresh_inside_a_check UPDATEsubnodes": 1,
    # Tests that change a live fact inside the transaction under test. The change is not one of its locks.
    "server/src/apps/execution/tests/settlements.rs a_resume_reads_every_live_fact_in_its_own_transaction UPDATEtask_executions": 1,
    "server/src/apps/execution/tests/settlements.rs a_resume_reads_every_live_fact_in_its_own_transaction UPDATEthreads": 1,
    "server/src/apps/execution/tests/settlements.rs the_executing_node_checks_a_resume_again_before_it_restarts UPDATEtask_executions": 1,
    # A stand-in table of a migration test, which has only the migrated column.
    "server/src/apps/execution/tests/migrations.rs the_retired_query_policy_refuses_the_upgrade_while_still_stored INSERTINTOpublic.task_executions": 1,
    "server/src/apps/execution/tests/migrations.rs the_retired_query_policy_refuses_the_upgrade_while_still_stored DELETEFROMpublic.task_executions": 1,
    # Fixture statements that change one row and commit alone, or wait for nothing else in their transaction.
    "server/src/apps/execution/tests/settle_writer.rs a_deleted_cards_broken_stop_effect_is_given_up UPDATEthreads": 1,
    "server/src/apps/execution/tests/settle_writer.rs a_delegated_allowance_wait_shares_the_outage_of_its_account UPDATEtask_executions": 1,
    "server/src/apps/execution/tests/settle_writer.rs settle_wait_preserves_resume_state_stint_and_all_four_gates UPDATEtask_executions": 4,
    "server/src/apps/workspaces/tests/conductor_e2e/conductor_requests.rs defer_inputs UPDATEtask_executions": 2,
    "server/src/apps/workspaces/tests/conductor_e2e/conductor_requests.rs show_assigned_pages UPDATEtask_executions": 1,
    "server/src/apps/execution/repositories/task_pods/materialize/tests.rs a_checkpoint_wait_progresses_only_while_its_tree_is_pending UPDATEtask_executions": 1,
    "server/src/apps/execution/repositories/task_pods/tests/final_completion.rs a_fold_is_recorded_on_the_completion_it_belongs_to UPDATEthreads": 1,
    "server/src/apps/execution/repositories/task_pods/tests/final_completion.rs a_fold_is_recorded_on_the_completion_it_belongs_to UPDATEtasks": 1,
    "server/src/apps/execution/repositories/task_pods/tests/machines.rs leased INSERTINTOtask_executions": 1,
    "server/src/apps/execution/repositories/task_pods/tests/machines.rs take_over UPDATEtask_executions": 1,
    "server/src/apps/execution/repositories/task_pods/tests/machines.rs a_run_without_authority_is_neither_placed_nor_mounted UPDATEtask_executions": 2,
    "server/src/apps/execution/repositories/task_pods/tests/retry.rs run .into_table(\"task_executions": 1,
    "server/src/apps/execution/tests/agent_recheck.rs provider_completion_cancels_open_recheck UPDATEtask_executions": 1,
    "server/src/apps/execution/tests/settle_writer.rs save UPDATEtask_executions": 1,
    "server/src/apps/execution/tests/settle_writer.rs a_seat_that_a_person_ended_settles_from_its_wait UPDATEtask_executions": 1,
    "server/src/apps/identity/services/execution/conductor/work_queues/pass_tests.rs dispatched_item INSERTINTOtask_executions": 1,
    # Rows of an earlier schema, which the current helpers and models cannot write.
    "server/src/apps/execution/tests/migrations.rs settle_wait_migration_upgrades_in_flight_requests_and_rolls_back INSERTINTOthreads": 1,
    "server/src/apps/execution/tests/migrations.rs settle_wait_migration_upgrades_in_flight_requests_and_rolls_back INSERTINTOtasks": 1,
    "server/src/apps/execution/tests/migrations.rs settle_wait_migration_upgrades_in_flight_requests_and_rolls_back INSERTINTOtask_executions": 1,
    "server/src/apps/execution/tests/migrations.rs checkpoint_trees_refuse_inconsistent_rows_and_an_undrained_downgrade INSERTINTOthreads": 2,
    "server/src/apps/execution/tests/migrations.rs checkpoint_trees_refuse_inconsistent_rows_and_an_undrained_downgrade INSERTINTOtasks": 2,
    # Locks on the file of the recovery ledger, not on a row.
    "server/src/apps/knowledge/repositories/memory_documents/phase2/tests.rs readers_of_the_withdrawal_ledger_do_not_exclude_each_other .lock_shared(": 1,
    "server/src/apps/knowledge/repositories/recovery.rs read_lock .lock_shared(": 1,
    # Observers of a disposal test: one lock in a transaction of their own, to see whether the abandoned one is gone.
    "server/src/apps/execution/capabilities/services/reclamation.rs drop .lock_exclusive(": 1,
    "server/src/apps/execution/capabilities/services/reclamation.rs drop LockType::Update": 1,
    "server/src/apps/execution/capabilities/services/reclamation.rs join_isolated_drains_physical_rollback_before_propagating_panic LockType::Update": 1,
    "server/src/apps/execution/tests/agent_recheck.rs provider_completion_cancels_open_recheck LockType::Update": 1,
    "server/src/apps/execution/tests/agent_recheck.rs provider_completion_cancels_open_recheck FORUPDATE": 2,
    "server/src/database/disposal.rs nowait_label_sql LockType::Update": 1,
    "server/src/database/disposal.rs failover_probe_to_standby_with_same_cluster_id_keeps_hold_until_original_terminates LockType::Update": 1,
    "server/src/database/disposal.rs failover_probe_to_standby_with_same_cluster_id_keeps_hold_until_original_terminates FORUPDATE": 2,
    "server/src/database/disposal.rs try_exclusive_gate_lock pg_try_advisory_xact_lock": 1,
    "server/src/database/native/tests/outside_tx.rs lock_label LockType::Update": 1,
    "server/src/database/native/tests/outside_tx.rs cancelled_atomic_and_in_scope_operations_poison_the_root LockType::Update": 1,
    # Tests that probe or hold one lock on a connection of their own, to show what a rollback, an
    # external call or another writer keeps locked. They never wait for a second lock.
    "server/src/apps/execution/tests/tool_batch_drain.rs a_tool_batch_keeps_its_lease_until_the_last_child_has_rolled_back LockType::Update": 1,
    "server/src/apps/identity/services/execution/conductor/work_queues/pass_tests.rs invoke LockType::Update": 2,
    "server/src/apps/identity/services/execution/conductor/work_queues/pass_tests.rs resume_visibility LockType::Update": 2,
    "server/src/apps/identity/services/tenant_purge/tests.rs nothing_is_held pg_try_advisory_xact_lock": 1,
    "server/src/apps/identity/services/tenant_purge/tests.rs nothing_is_held FORUPDATE": 1,
    "server/src/apps/identity/tests/plan_connections/serialization.rs oidc_http_refresh_runs_with_no_open_database_transaction FORUPDATE": 2,
    "server/src/apps/identity/tests/secret_readiness.rs agent_readiness_reports_every_status_and_repair pg_advisory_xact_lock": 1,
    "server/src/apps/workspaces/tests/conductor_e2e/conductor_requests.rs fence_inputs UPDATEtask_executions": 1,
    # A gateway function that a test replaces in its own database, to pause its caller there.
    "server/src/apps/identity/tests/execution_authorization.rs pause_at_child_approval public.aidash_lock_catalog_approval": 3,
    # String assertions / pg_stat_activity LIKE patterns in tests.
    "server/src/apps/identity/tests/execution_authorization.rs child_execution_retains_parent_authority_and_supports_credential_rotation_and_cancellation aidash_lock_catalog_approval": 1,
    "server/src/apps/identity/services/access/read_recheck_tests.rs auxiliary_counts_follow_the_cursor_across_two_rechecks_and_an_effect pg_advisory_xact_lock": 1,
    "server/src/apps/identity/tests/execution_authorization.rs child_execution_retains_parent_authority_and_supports_credential_rotation_and_cancellation pg_advisory_xact_lock": 1,
    "server/src/apps/identity/tests/execution_authorization.rs a_call_after_the_end_is_refused FORSHARE": 1,
    "server/src/apps/marketplace/tests/marketplace_authorization.rs revoked_authority_cannot_commit_a_waiting_installation aidash_lock_credential": 1,
    "server/src/apps/marketplace/tests/marketplace_authorization.rs revoked_authority_cannot_commit_a_waiting_installation aidash_lock_policy": 1,
    "server/src/apps/marketplace/tests/marketplace_authorization.rs live_dependency_and_consent_leases_order_installation_with_revocation aidash_lock_policy": 1,
}
RUST_IMPL_FOR_LOCK_TYPE = re.compile(r"\bimpl\b[^\n;\"{}]*\bfor\s+(?:Update|Share)\s*(?:<|\{|where\b)")


# DML that names its table outside the patterns above. Tests seed core rows
# through both forms, so these two rules cover production sources only.
_DML_TABLE = r"\.(?:table|into_table|from_table)\s*\(\s*"
QUALIFIED_CORE_DML = re.compile(rf'{_DML_TABLE}(?:\w+\s*::\s*)+Alias\s*::\s*new\s*\(\s*"(?:{CORE_TABLES})"')
RUNTIME_TABLE_DML = re.compile(
    rf"{_DML_TABLE}(?:(?:\w+\s*::\s*)*Alias\s*::\s*new\s*\(\s*)?"
    r"\*?[a-z_]\w*(?:\s*\.\s*\w+(?:\s*\(\s*\))?)*\s*\)"
)
# A table named by a constant: `TABLE`, `Alias::new(TABLE)`, `schema::TABLE`.
CONSTANT_TABLE_DML = re.compile(
    rf"{_DML_TABLE}(?:(?:\w+\s*::\s*)*Alias\s*::\s*new\s*\(\s*)?\*?((?:\w+\s*::\s*)*[A-Z][A-Z0-9_]*)\s*\)"
)
STRING_CONSTANT = re.compile(r"""\bconst\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*"(\w+)"\s*;""")
# Reviewed statements whose table is a run-time value: path -> count. None of
# them can name a core table, except in the purges and the Node copy. The purges
# run theirs through lock_order::execute_table_dml. The Node copy writes a
# target Cell whose rows clear_previous has locked in rank order.
# Name a core table to a lock_order helper instead of adding an entry.
RUNTIME_TABLE_ALLOWLIST = {
    "server/src/apps/collections/maintenance.rs": 1,
    "server/src/apps/drives/dependencies.rs": 1,
    "server/src/apps/drives/repository.rs": 4,
    "server/src/apps/execution/models/run_leases.rs": 2,
    "server/src/apps/execution/repositories/reclamation.rs": 1,
    "server/src/apps/execution/services/area_queue_sleep_backfill.rs": 1,
    "server/src/apps/federation/remote/models/federation_token_ids.rs": 2,
    "server/src/apps/federation/services/transaction_journal_reset.rs": 1,
    "server/src/apps/federation/transactions/repositories/authority/persistence.rs": 2,
    "server/src/apps/identity/repositories/catalog_carry.rs": 1,
    "server/src/apps/identity/repositories/catalog_mutation.rs": 3,
    "server/src/apps/identity/repositories/catalog_node_copy.rs": 1,
    "server/src/apps/identity/repositories/manual_keys.rs": 1,
    "server/src/apps/identity/repositories/receiving_keys.rs": 1,
    "server/src/apps/identity/repositories/standing_instructions.rs": 1,
    "server/src/apps/identity/repositories/tool_asks.rs": 1,
    "server/src/apps/identity/services/data_protection_backfill.rs": 3,
    "server/src/apps/identity/services/node_purge/copy/shared.rs": 3,
    "server/src/apps/identity/services/node_purge/copy/stage.rs": 1,
    "server/src/apps/identity/services/node_purge/rows.rs": 1,
    "server/src/apps/identity/services/node_purge.rs": 1,
    "server/src/apps/knowledge/repositories/memory_lookup.rs": 2,
    "server/src/apps/knowledge/repositories/paid/admission.rs": 5,
    "server/src/apps/marketplace/repositories/storage.rs": 2,
    "server/src/apps/registry/services/keyless_provider_backfill.rs": 2,
    "server/src/apps/uploads/maintenance.rs": 1,
    "server/src/apps/uploads/repository.rs": 2,
    "server/src/apps/workspaces/services/thread_backfill.rs": 1,
    "server/src/database/purge.rs": 2,
}


def is_test_source(path):
    parts = pathlib.PurePosixPath(path)
    return "tests" in parts.parts or parts.stem == "tests" or parts.stem.endswith("_tests")


def runtime_table_sites(clean):
    """Statements whose table only a reader can tell. A constant of the same file that names a table
    outside the core ones is as plain as a literal; one that names a core table, or that another
    file declares, is not."""
    named = {}
    for name, table in STRING_CONSTANT.findall(clean):
        named.setdefault(name, set()).add(table)
    count = sum(1 for _ in RUNTIME_TABLE_DML.finditer(clean))
    for match in CONSTANT_TABLE_DML.finditer(clean):
        tables = named.get(match[1])
        if not tables or any(re.fullmatch(CORE_TABLES, table) for table in tables):
            count += 1
    return count


def runtime_table_errors(root, allowlist=None):
    allowed = RUNTIME_TABLE_ALLOWLIST if allowlist is None else allowlist
    errors, seen = [], set()
    for path, file in rust_files_under(root, "server/src"):
        if is_test_source(path) or path.startswith("server/src/database/lock_order"):
            continue
        clean = strip_rust_comments(file.read_text())
        count = runtime_table_sites(clean)
        if count:
            seen.add(path)
        if count != allowed.get(path, 0):
            errors.append(
                f"{path}: {count} statement(s) name their table at run time, {allowed.get(path, 0)} reviewed; "
                "use a database::lock_order helper for a core table, or review RUNTIME_TABLE_ALLOWLIST"
            )
    errors.extend(f"remove stale run-time table allowance for {path}" for path in sorted(set(allowed) - seen))
    return errors


def lock_sites(root):
    for path, file in rust_files_under(root, "server/src"):
        if path == "server/src/database/lock_order.rs" or path.startswith("server/src/database/lock_order/"):
            continue
        source = file.read_text()
        qualified = not is_test_source(path) and QUALIFIED_CORE_DML.search(source)
        if not (
            qualified
            or LOCK_SITE.search(source)
            or MODEL_WRITE.search(source)
            or SELF_WRITE.search(source)
            or r'\"' in source
        ):
            continue
        clean = strip_rust_comments(source).replace(r'\"', ' "')
        matches = [*LOCK_SITE.finditer(clean), *MODEL_WRITE.finditer(clean)]
        if qualified:
            matches.extend(QUALIFIED_CORE_DML.finditer(clean))
        if re.search(rf'table_name\s*=\s*"(?:{CORE_TABLES})"', clean):
            matches.extend(SELF_WRITE.finditer(clean))
        if not matches:
            continue
        functions = iter(re.finditer(r"\bfn\s+(\w+)\s*[(<]", clean))
        following = next(functions, None)
        function = "-"
        for match in sorted(matches, key=lambda m: m.start()):
            while following and following.start() <= match.start():
                function = following[1]
                following = next(functions, None)
            line = clean.count("\n", 0, match.start()) + 1
            token = "".join(match.group().split())
            if token.lower() in {"forupdate", "forshare"}:
                line_start = clean.rfind("\n", 0, match.start()) + 1
                line_end = clean.find("\n", match.end())
                if line_end == -1:
                    line_end = len(clean)
                if RUST_IMPL_FOR_LOCK_TYPE.search(clean[line_start:line_end]):
                    continue
            if "::objects()" in token:
                token = token.split("::objects()")[0] + "::objects()." + token.rsplit(".", 1)[1]
            yield f"{path} {function} {token}", line


def check_lock_order(root, allowlist=None):
    from collections import Counter

    allowed = Counter(LOCK_ORDER_ALLOWLIST if allowlist is None else allowlist)
    errors = []
    for site, line in lock_sites(root):
        if allowed[site]:
            allowed[site] -= 1
        else:
            path, function, token = site.split(" ", 2)
            errors.append(f"{path}:{line}: unguarded lock in {function} ({token}), use database::lock_order")
    for site, unused in allowed.items():
        if unused:
            errors.append(f"remove {unused} stale lock-order allowance(s) for {site}")
    return errors + tables_without_lock_resource(root)


def tables_without_lock_resource(root):
    """The purges delete by table name through LockResource, so a table it misses stops every purge."""
    resources = root / "server/src/database/lock_order/resources.rs"
    if not resources.exists():
        return []
    ranked = set(re.findall(r'=> "([^"@]+)"', resources.read_text()))
    required = []
    for name in ("server/src/database/classification.rs", "enterprise/server/src/classification.rs"):
        classification = root / name
        if not classification.exists():
            continue
        source = strip_rust_comments(classification.read_text())
        tables = re.findall(r'\btable\(\s*"\w+",\s*"(\w+)",\s*(\w+)', source)
        required.extend(table for table, owner in tables if owner != "DeploymentWide")
        # Table::purged also includes Deployment-wide tables with names_tenant.
        required.extend(re.findall(r'\bnamed\(\s*"\w+",\s*"(\w+)"', source))
    return [
        f"server/src/database/lock_order/resources.rs: {table} has no LockResource, so no Tenant or Node can be purged"
        for table in required
        if table not in ranked
    ]


def check_runtime_tables(root):
    """ADR 0256: no production DML may reach a core table through a name the lock-order check cannot read."""
    return runtime_table_errors(root)


PURGE_EXCLUDED_PATHS = (
    "server/src/apps/identity/services/node_purge.rs",
    "server/src/apps/identity/services/tenant_purge.rs",
)
PURGE_EXCLUDED_PREFIXES = (
    "server/src/apps/identity/services/node_purge/",
    "server/src/apps/identity/services/tenant_purge/",
)


def check_purge_settlement_exclusion(root):
    """ADR 0233 §4: node_purge and tenant_purge must stay outside LeasedSettlement."""
    errors = []
    for path, file in rust_files_under(root, "server/src/apps/identity/services"):
        if path not in PURGE_EXCLUDED_PATHS and not path.startswith(PURGE_EXCLUDED_PREFIXES):
            continue
        clean = strip_rust_comments(file.read_text())
        for match in re.finditer(r"\bleased_settlement\b", clean):
            line = clean.count("\n", 0, match.start()) + 1
            errors.append(
                f"{path}:{line}: purge services are intentionally excluded from "
                "leased_settlement to preserve in-transaction Restore exclusion (ADR 0233 §4)"
            )
    return errors


def check_interventions(root):
    """ADR 0227. The Run writes facts and appends requests. Only Card Writer receipts mutate."""
    base = "server/src/apps/execution/repositories/"
    owner = base + "interventions.rs"
    writer = base + "settle/interventions.rs"
    if not (root / owner).exists():
        return ["missing Intervention persistence boundary"]
    errors = []
    for name in tracked(root, "server/src/*.rs"):
        if _is_test_path(name):
            continue
        source = (root / name).read_text()
        projection = name.endswith(("/kanban.rs", "/conductor/plan.rs", "/conductor/work_queues.rs"))
        if name not in (writer, owner) and not projection and not re.search(r"intervention|Intervention", source):
            continue
        source = _strip_comments(_without_test_module(source))
        for statement in source.split(";"):
            for table, model in (("run_interventions", "RunIntervention"),
                                 ("card_intervention_requests", "CardInterventionRequest")):
                handoff = table.startswith("card_")
                resource = "LockResource::" + model + "s"
                if table not in statement and model not in statement and resource not in statement and not (
                    handoff and name == writer and "REQUESTS" in statement
                ):
                    continue
                insert = re.search(r"\.into_table\s*\(|\binsert\s+into\b|\.create\w*\(|\bexecute_\w*insert\w*\(", statement, re.I)
                change = re.search(r"Query::(?:update|delete)\(|\.table\(|\b(?:update|delete\s+from)\s+(?:public\.)?" + table +
                                   r"|\.(?:update|delete|save|on_conflict)\w*\(|\bon\s+conflict\b|\bexecute_\w*(?:update|delete)\w*\(", statement, re.I)
                if (insert and name != owner) or (change and name != (writer if handoff else owner)):
                    errors.append(f"{name}: unauthorized write to {table} (ADR 0227)")
                if handoff and re.search(r"on[_ ]conflict|upsert", statement, re.I):
                    errors.append(f"{name}: Intervention handoff must never upsert")
                if not handoff and re.search(r"\.lock\(|select_for_update|\bfor\s+(?:no key )?(?:update|share)\b|LockResource::", statement, re.I):
                    errors.append(f"{name}: Intervention projections must use MVCC")
        if projection:
            for item in re.split(r"(?m)^(?=(?:pub(?:\([^)]*\))? )?(?:async )?fn )", source):
                if re.match(r".*fn (?:progress|member_details|plan_participants|batch_member_runs|has_intervention)\(", item):
                    if re.search(r"\.lock\(LockType|\.lock\(reinhardt|select_for_update|FOR (?:NO KEY )?(?:UPDATE|SHARE)|locked_run|LockResource::", item):
                        errors.append(f"{name}: Task Plan and Kanban progress must use MVCC")
        if name == writer:
            if re.search(r"control_in|interventions::transition|locked_run|task_protected|LockResource::TaskExecutions", source):
                errors.append(f"{name}: Card delivery cannot control or lock the source Run")
            for statement in source.split(";"):
                if "task_executions" in statement and re.search(
                    r"\.lock\(|select_for_update|Query::(?:update|delete)|(?:update|delete from)\s+(?:public\.)?task_executions|\bfor\s+(?:no key )?(?:update|share)", statement, re.I
                ):
                    errors.append(f"{name}: use MVCC to read source Runs")
        if name == owner:
            projection = source.split("pub(crate) async fn protected(")[0]
            if re.search(r"\.lock\(|select_for_update|LockResource::|card_heads|run_inbox_heads|control_revision|current_timestamp", projection, re.I):
                errors.append(f"{name}: Run handoff and projections must be lock-free and generation-based")
    sql = (root / "server/migrations/execution/sql/forward/0317_run_interventions.sql").read_text()
    sql = " ".join(sql.lower().split())
    classification = (root / "server/src/database/classification.rs").read_text()
    node = (root / "server/src/database/classification/node.rs").read_text()
    for table in ("run_interventions", "card_intervention_requests"):
        if f'table("execution", "{table}", TenantOwned)' not in classification or not re.search(
            rf'"{table}"[^=]*=> Link\("run_id", Run\)', node
        ):
            errors.append(f"{table}: register TenantOwned and Run-based Node scope")
        for required in (f"alter table public.{table} enable row level security",
                         f"alter table public.{table} force row level security",
                         f"create policy tenant_isolation on public.{table}",
                         f"alter table public.{table} add constraint {table}_run_fkey foreign key (tenant, run_id) "
                         "references public.task_executions (tenant, id) on delete cascade on update restrict",
                         f"alter table public.{table} add constraint {table}_tenant_fkey foreign key (tenant) references public.tenants(name)"):
            if required not in sql:
                errors.append(f"{table}: missing {required}")
    if any(field in (root / "server/src/apps/execution/models/run_interventions.rs").read_text()
           for field in ("delivered_at", "delivered_to", "notified_conductor", "hold_applied")):
        errors.append("Run history must not own Card receipts")
    if sql.count("references ") != 4 or sql.count("tenant = (select public.aidash_scope_tenant())") != 4:
        errors.append("Intervention tables must reference only Tenant and Run and isolate reads and writes")
    if ("unique (tenant, run_id, generation)" not in sql or
            "unique (tenant, intervention_id, generation, change_kind)" not in sql or
            "unique index run_interventions_open_idx on public.run_interventions (tenant, run_id) where state = 'open'" not in sql or
            re.search(r"unique[^;]*\([^)]*card_id", sql)):
        errors.append("expected one open Intervention per Run and per-change handoff uniqueness")
    return errors


RUN_LIFECYCLE_EVENTS = (
    "model.completed",
    "context.summary_revoked",
    "execution.repeat_paused",
    "execution.retrying",
    "execution.semantic_retrying",
    "execution.decider_retrying",
    "execution.node_retrying",
    "execution.outage_waiting",
    "execution.outage_resumed",
    "execution.failure_pending",
    "execution.failure_deferred_for_connection",
    "execution.semantic_degraded",
    "execution.plugin_tools_pinned",
    "execution.sources_observed",
    "execution.memory_recall_pinned",
    "execution.semantic_recovered",
    "execution.skill_rendering_pinned",
    "execution.mcp_checkpoint",
    "execution.memory_notice",
    "execution.unassigned_tasks_abandoned",
    "execution.settle_waiting",
)
RUN_EVENT_SWITCH = re.compile(
    r'(?:==|!=)\s*"(?:' + "|".join(re.escape(e) for e in RUN_LIFECYCLE_EVENTS) + r')"'
    r'|\bmatches!\s*\([^;{}]{0,120}"(?:' + "|".join(re.escape(e) for e in RUN_LIFECYCLE_EVENTS) + r')"'
    r'|\b(?:save_run|save_run_in|save_run_fenced|worker_snapshot|retains_lease)\s*\([^;{}]{0,120}"[a-z_]+\.[a-z_]+"'
    r'|\bpub\s+fn\s+retains_lease\s*\(\s*\w+\s*:\s*&str\s*\)'
)
RAW_SETTLE_CAUSE_GATE = re.compile(
    r"""causes\s*->\s*'current_wait'\s*->>\s*'kind'\s*(?:=|!=|<>|IS\s+(?:NOT\s+)?DISTINCT\s+FROM)\s*'settle'""",
    re.IGNORECASE,
)
WAIT_KIND_SETTLE_ALLOW = {
    "crates/aidash-domain/src/run_state/machine.rs",
    "crates/aidash-domain/src/run_state/causes.rs",
}


def check_run_fsm_guards(root):
    """Forbid event-name string switches and raw causes.current_wait settle gating (ADR 0227 §1)."""
    errors = []
    for rel, path in rust_files_under(root, "crates", "server/src"):
        if _is_test_path(rel) or rel.endswith("_tests.rs"):
            continue
        source = _strip_comments(_without_test_module(path.read_text()))
        for match in RUN_EVENT_SWITCH.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not branch on Run event-name strings or pass string literals to "
                "save_run/worker_snapshot; use RunEventKind and RunEffects (ADR 0227 §1)"
            )
        for match in RAW_SETTLE_CAUSE_GATE.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not gate on causes->'current_wait'->>'kind' = 'settle'; "
                "match WaitingState::Settle (phase = 'WAITING' AND pending->'data'->>'reason' = 'settle') (ADR 0227 §1)"
            )
        if rel not in WAIT_KIND_SETTLE_ALLOW:
            for match in re.finditer(r"\bWaitKind\s*::\s*Settle\b", source):
                line = source.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: do not gate on WaitKind::Settle outside Run machine/causes; "
                    "use ExecutionLifecycle / InputAdmission / SchedulingContract / SettlementContract (ADR 0227 §1–2)"
                )
    return errors


RUN_LIFECYCLE_WRITERS = {
    "server/src/apps/execution/repositories/store.rs",
    "server/src/apps/execution/repositories/store/run_state.rs",
    "server/src/apps/execution/repositories/store/declines.rs",
    "server/src/apps/execution/repositories/run_stops.rs",
    "server/src/apps/execution/repositories/settle.rs",
    "server/src/apps/execution/repositories/settlement/terminal.rs",
    "server/src/apps/execution/activation/repositories/scheduling.rs",
    "server/src/apps/execution/repositories/subnodes.rs",
    "server/src/apps/execution/models/runs.rs",
}
RUN_LIFECYCLE_COLS = ("phase", "control", "control_source", "control_revision", "lease_owner")
RUN_LIFECYCLE_VALUE = re.compile(
    rf'\.value(?:_expr)?\(\s*(?:Alias::new\(\s*)?"({"|".join(RUN_LIFECYCLE_COLS)})"'
    r"""|\bcurrent_wait\b"""
)
RUN_LIFECYCLE_RAW_SQL = re.compile(
    rf"\bUPDATE\s+(?:public\.)?task_executions\b[^;]*?\bSET\b[^;]*?\b({'|'.join(RUN_LIFECYCLE_COLS)})\s*="
    r"""|\bUPDATE\s+(?:public\.)?task_executions\b[^;]*?\bSET\b[^;]*?\{current_wait\}""",
    re.I | re.S,
)
TRIGGER_IMPLICIT_ASSIGN = re.compile(
    r"\bNEW\.(control_source|control_revision|control|phase)\s*:=",
    re.I,
)
HISTORICAL_IMPLICIT_TRIGGERS = {
    "server/migrations/execution/sql/forward/0076_run_control_trigger.sql",
}


def check_run_lifecycle_writes(root):
    """Forbid direct task_executions lifecycle mutations and implicit trigger transitions (ADR 0226 §3)."""
    errors = []
    for rel, path in rust_files_under(root, "crates", "server/src", "enterprise"):
        if (
            rel in RUN_LIFECYCLE_WRITERS
            or _is_test_path(rel)
            or rel.endswith(("_tests.rs", "/testing.rs"))
        ):
            continue
        source = _strip_comments(_without_test_module(path.read_text()))
        for match in re.finditer(r'\.table\(\s*(?:Alias::new\(\s*)?"task_executions"', source):
            window = source[match.end() : match.end() + 1400].split(".to_string(", 1)[0]
            for val in RUN_LIFECYCLE_VALUE.finditer(window):
                line = source.count("\n", 0, match.end() + val.start()) + 1
                errors.append(
                    f"{rel}:{line}: do not mutate task_executions.{val.group(1) or 'causes.current_wait'} "
                    "outside authorized transition entry points (ADR 0226 §3)"
                )
        for match in RUN_LIFECYCLE_RAW_SQL.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not mutate task_executions lifecycle columns in raw SQL "
                "outside authorized transition entry points (ADR 0226 §3)"
            )
    for path in sorted((root / "server/migrations").glob("*/sql/forward/*.sql")):
        rel = path.relative_to(root).as_posix()
        if rel in HISTORICAL_IMPLICIT_TRIGGERS:
            continue
        text = path.read_text()
        for match in TRIGGER_IMPLICIT_ASSIGN.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not implicitly mutate NEW.{match.group(1)} inside a database trigger; "
                "keep triggers as invariant guards only (ADR 0226 §3)"
            )
    return errors


def check_journal_outer_edges(root):
    """Enforce PR 4 outer-edge invariants (ADR 0227 §6): no ACP string heuristics, no PAUSED-as-terminal, no blanket migration refusal, no Intervention->circuit_breaker coupling."""
    errors = []
    wq = root / "server/src/apps/identity/services/execution/conductor/work_queues.rs"
    if wq.is_file():
        cleaned = _strip_comments(_without_test_module(wq.read_text()))
        for token in (
            "EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED",
            "EXTERNAL_AGENT_SIGN_IN",
            "EXTERNAL_AGENT_UNKNOWN_DISCONNECT",
        ):
            for match in re.finditer(re.escape(token), cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"server/src/apps/identity/services/execution/conductor/work_queues.rs:{line}: "
                    f"do not sniff {token} in Completion strings; drive SharedOutageHold from typed "
                    "WaitingState::ExternalAgentAllowance transitions (ADR 0227 §6)"
                )
    expert = root / "server/src/apps/identity/services/execution/conductor/work_queues/expert.rs"
    if expert.is_file():
        cleaned = _strip_comments(_without_test_module(expert.read_text()))
        for match in re.finditer(r"\bfn\s+run_is_terminal\s*\(", cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"server/src/apps/identity/services/execution/conductor/work_queues/expert.rs:{line}: "
                "do not use raw-string run_is_terminal; classify seats with six-axis ExecutionLifecycle / "
                "InputAdmission / ProgressContract (ADR 0227 §2, §6)"
            )
    outbox = root / "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs"
    if outbox.is_file():
        cleaned = _strip_comments(_without_test_module(outbox.read_text()))
        for pattern, message in (
            (
                r"\brun\.phase\(\)\.is_terminal\(\)|\brun\.control\s*==\s*RunControl::Cancelled|\brun\.state\.failure_delivery\(\)|\binput_ledger::closing\(&run\)",
                "use six-axis run.input_admission(...) / derive_progress(...) instead of raw phase/control checks (ADR 0227 §2, §6)",
            ),
            (
                r"RunControl::Paused[^;]{0,80}BLOCKER_ENDED",
                "do not classify PAUSED as BLOCKER_ENDED in outbox.rs (ADR 0227 §6)",
            ),
        ):
            for match in re.finditer(pattern, cleaned):
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs:{line}: {message}"
                )
    migration = root / "server/src/apps/identity/services/execution/conductor/migration.rs"
    if migration.is_file():
        cleaned = _strip_comments(_without_test_module(migration.read_text()))
        # A positive predicate gating the whole handoff on Active excludes
        # eligible system pauses just like an early rejection of non-Active.
        for match in re.finditer(
            r"\bsource\.control\s*(?:!=\s*RunControl::Active\b|"
            r"==\s*RunControl::Active\s*&&\s*source\.lease_owner\.is_none\(\))",
            cleaned,
        ):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"server/src/apps/identity/services/execution/conductor/migration.rs:{line}: "
                "do not refuse local migration with a blanket Active-only gate; "
                "use typed derive_handoff_readiness (ADR 0227 §6)"
            )
    domain_wq = root / "crates/aidash-domain/src/topology/work_queue.rs"
    if domain_wq.is_file():
        cleaned = _strip_comments(_without_test_module(domain_wq.read_text()))
        for fn_name in ("park_for_intervention", "record_acp_allowance_exhausted"):
            m = re.search(rf"\bpub\s+fn\s+{fn_name}\s*\(", cleaned)
            if not m:
                continue
            body_start = cleaned.find("{", m.end())
            if body_start == -1:
                continue
            depth, i = 0, body_start
            while i < len(cleaned):
                if cleaned[i] == "{":
                    depth += 1
                elif cleaned[i] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                i += 1
            body = cleaned[body_start : i + 1]
            if "circuit_breaker" in body:
                line = cleaned.count("\n", 0, m.start()) + 1
                errors.append(
                    f"crates/aidash-domain/src/topology/work_queue.rs:{line}: "
                    f"{fn_name} must not feed into circuit_breaker; use separate InterventionHold (ADR 0227 §6)"
                )
    return errors


def check_wait_resolvers(root):
    """ADR 0231. Forbid diagnostic current_wait.detail gates and unauthorized direct PAUSED writes."""
    allowed_paused_writers = {
        "server/src/apps/execution/repositories/store.rs",
        "server/src/apps/execution/repositories/store/run_state.rs",
        "server/src/apps/identity/repositories/tenant_deletions.rs",
        "server/src/apps/identity/models/dashboard_execution_origins.rs",
    }
    errors = []
    for name in tracked(root, "server/src/*.rs"):
        if _is_test_path(name):
            continue
        source = _strip_comments(_without_test_module((root / name).read_text()))
        if re.search(r"causes\s*->\s*'current_wait'\s*->>\s*'detail'", source):
            errors.append(
                f"{name}: do not gate execution on diagnostic causes.current_wait.detail (ADR 0231)"
            )
        for statement in source.split(";"):
            # A `database::lock_order` helper names the table and hands the statement to a closure.
            guarded = "LockResource::TaskExecutions" in source and re.search(r"\|\s*update\s*\|", statement)
            if not guarded and ("task_executions" not in statement or not re.search(
                r"Query::update\s*\(|\bupdate\s+(?:public\.)?task_executions\b", statement, re.I
            )):
                continue
            assignment = re.search(
                r'\.(?:value|value_expr)\s*\(\s*(?:(?:reinhardt::query::)?Alias::new\s*\(\s*)?"control"\s*\)?\s*,(.*?)(?=\.(?:value|and_where|returning|build|to_string)|$)'
                r"|\bset\b[^;]*?\bcontrol\s*=\s*([^,]*)",
                statement, re.I | re.S,
            )
            if not assignment or not re.search(r"""["']PAUSED["']""", assignment.group(), re.I):
                continue
            if name not in allowed_paused_writers:
                errors.append(
                    f"{name}: unauthorized direct PAUSED write to task_executions; route through authorized transition boundary (ADR 0231)"
                )
            # Tenant Deletion owns a bulk pause fenced by pending.tenant_deletion.
            elif name != "server/src/apps/identity/repositories/tenant_deletions.rs" and not re.search(
                r'(?:\.value(?:_expr)?\s*\([^,]*"control_revision"[^,]*,|\bcontrol_revision\s*=)'
                r'[^;]*?(?:\bcontrol_revision\s*\+\s*1\b|Expr::col\("control_revision"\)\s*\.add\(Expr::value\(1(?:_i64)?\)\))',
                statement, re.I,
            ):
                errors.append(f"{name}: direct PAUSED write must increment control_revision (ADR 0231)")
    return errors


HARNESS_SRC = "crates/aidash-harness/src"
TASK_WAIT_LITERAL = re.compile(r"\bWaitingState\s*::\s*TaskWait\s*\{")
# Another name for the enum or its variant would hide a construction from the literal above.
WAITING_STATE_RENAME = re.compile(
    r"\bWaitingState\s+as\s+\w+|\btype\s+\w+\s*=\s*(?:\w+\s*::\s*)*WaitingState\s*;"
)
WAITING_STATE_VARIANT_IMPORT = re.compile(
    r"\buse\s+[\w:{}\s,*]*?\bWaitingState\s*::\s*"
    r"(?:\*|TaskWait\b|\{[\w:{}\s,*]*?(?:\*|\bTaskWait\b))"
)


def _closing_brace(source, open_index):
    """Index of the `}` closing the `{` at `open_index`, skipping string literals."""
    depth, i, n = 0, open_index, len(source)
    while i < n:
        ch = source[i]
        if ch == '"':
            i += 1
            while i < n and source[i] != '"':
                i += 2 if source[i] == "\\" else 1
        elif ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return n


def _task_wait_constructions(source):
    """Offsets of `WaitingState::TaskWait { .. }` written as a value, not a pattern.

    A pattern ends its fields with a rest `..`, or is followed by `=>`, `|`, a match
    guard `if`, or the single `=` of a `let` / `if let` destructuring.
    """
    for match in TASK_WAIT_LITERAL.finditer(source):
        close = _closing_brace(source, match.end() - 1)
        fields = source[match.end() : close].rstrip()
        after = source[close + 1 :].lstrip()
        if fields.endswith(".."):
            continue
        if after.startswith("=>") or (after.startswith("|") and not after.startswith("||")):
            continue
        if re.match(r"if\b", after) or (after.startswith("=") and not after.startswith("==")):
            continue
        yield match.start()


def check_task_wait_entry(root):
    """The harness enters a Task Wait only through the Run state machine (#2098, ADR 0226 §3).

    A direct `WaitingState::TaskWait { .. }` assignment bypassed `machine::next`, so the
    wait's event, its Task Plan team wait and the clearing its save owes lived in nine
    hand-written copies. `RunEvent::EnterTaskWait` owns them. Patterns that read a Task
    Wait, tests and the domain's own state machine stay allowed.
    """
    errors = []
    for rel, path in rust_files_under(root, HARNESS_SRC):
        if is_test_rs(rel):
            continue
        source = _strip_cfg_test_items(_strip_comments(path.read_text()))
        for pattern in (WAITING_STATE_RENAME, WAITING_STATE_VARIANT_IMPORT):
            for match in pattern.finditer(source):
                line = source.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: name WaitingState::TaskWait in full in the harness; an alias "
                    "or a variant import hides its construction from this check "
                    "(ADR 0226 §3, #2098)"
                )
        for start in _task_wait_constructions(source):
            line = source.count("\n", 0, start) + 1
            errors.append(
                f"{rel}:{line}: do not construct WaitingState::TaskWait in the harness; enter it "
                "with RunEvent::EnterTaskWait through aidash_domain::run_state::machine::next "
                "(ADR 0226 §3, #2098)"
            )
    return errors


# Constructions of the reasonless `Error::Forbidden` left in the workspace, tests included
# (#2075). New refusals return `Error::ForbiddenBecause(reason)`. This number only goes down:
# a change that removes constructions lowers it by as many, and the check holds it to that.
FORBIDDEN_BASELINE = 2622
# These crates declare an `Error` of their own whose `Forbidden` has no reason to carry.
OWN_ERROR_CRATES = ("enterprise/auth/", "enterprise/marketplace/")
ERROR_ALIAS = re.compile(r"\bError\s+as\s+(\w+)")
RUST_LEXEME = re.compile(
    r"""(?P<space>\s+|//[^\n]*)
    |(?P<comment>/\*)
    |(?P<token>
        (?:b|c)?r(?P<hashes>\#*)"[\s\S]*?"(?P=hashes)
        |(?:b|c)?"(?:\\[\s\S]|[^"\\])*"
        |b?'(?:\\u\{[^}]*\}|\\x[0-9A-Fa-f]{2}|\\.|[^\\'])'
        |'\w+
        |(?:r\#)?\w+
        |::|=>|->|\.\.=|\.\.|==|!=|<=|>=|&&|\|\||[-+*/%^&|]=
        |[\s\S]
    )""",
    re.X,
)
BLOCK_COMMENT_EDGE = re.compile(r"/\*|\*/")
BLOCK_LIKE = {"{", "if", "match", "while", "loop", "for", "unsafe"}
IDENTIFIER = re.compile(r"[A-Za-z_]\w*\Z")


class RustTokens:
    """The tokens of one Rust file and the delimiters around them, enough to tell a pattern from
    an expression. It never looks at a fixed window, so nesting and length do not matter."""

    def __init__(self, source):
        self.text, self.offset = [], []
        position = 0
        while position < len(source):
            found = RUST_LEXEME.match(source, position)
            position = found.end()
            if found["comment"]:
                depth = 1
                while depth:
                    edge = BLOCK_COMMENT_EDGE.search(source, position)
                    if edge is None:
                        position = len(source)
                        break
                    depth += 1 if edge.group() == "/*" else -1
                    position = edge.end()
            elif found["token"]:
                self.text.append(found["token"])
                self.offset.append(found.start())
        self.parent, self.closer, stack = [], {}, []
        for index, text in enumerate(self.text):
            if text in (")", "]", "}") and stack:
                self.closer[stack.pop()] = index
            self.parent.append(stack[-1] if stack else -1)
            if text in ("(", "[", "{"):
                stack.append(index)
        self._children, self._arms, self._openers = {}, {}, None

    def at(self, index):
        return self.text[index] if 0 <= index < len(self.text) else ""

    def end(self, opener):
        return len(self.text) if opener < 0 else self.closer.get(opener, len(self.text))

    def parent_opener(self, closer):
        """The opening delimiter that `closer` closes."""
        if self._openers is None:
            self._openers = {last: first for first, last in self.closer.items()}
        return self._openers.get(closer, -1)

    def children(self, opener):
        """Token indices directly inside `opener`; a nested group appears as its opener only."""
        if opener not in self._children:
            found, index, end = [], opener + 1, self.end(opener)
            while index < end:
                found.append(index)
                index = self.closer.get(index, index) + 1
            self._children[opener] = found
        return self._children[opener]

    def commas(self, indices):
        """The commas among `indices` that separate items, not turbofish arguments."""
        found, angle = [], 0
        for index in indices:
            text = self.text[index]
            if text == "<" and (angle or self.at(index - 1) == "::"):
                angle += 1
            elif text == ">" and angle:
                angle -= 1
            elif text == "," and not angle:
                found.append(index)
        return found

    def arms(self, opener):
        """(start, end, guarded) of each arm pattern in a `match` or `select!` body, or []."""
        if opener not in self._arms:
            self._arms[opener] = self._parse_arms(opener)
        return self._arms[opener]

    def _parse_arms(self, opener):
        children = self.children(opener)
        if self.at(opener) != "{" or not any(self.text[index] == "=>" for index in children):
            return []
        arms, start, end, body = [], None, None, None
        commas = set(self.commas(children))
        for position, index in enumerate(children):
            text = self.text[index]
            following = self.text[children[position + 1]] if position + 1 < len(children) else ""
            if body is not None:
                block_ends = (
                    text == "{"
                    and self.text[body] in BLOCK_LIKE
                    and following not in ("else", ".", "?", "=", ",")
                )
                if index in commas or block_ends:
                    start = end = body = None
                continue
            if start is None:
                start = index
            if end is None and text in ("if", "=", "=>"):
                end, guarded = index, text == "if"
            if text == "=>":
                arms.append((start, end, guarded))
                body = children[position + 1] if following else index
        return arms

    def test_items(self):
        """(start, end) of each item, field or arm under a `#[cfg(test)]` attribute."""
        found = []
        for index, text in enumerate(self.text):
            if text != "cfg" or self.at(index - 1) != "[" or self.at(index - 2) != "#":
                continue
            condition = self.text[index + 1 : self.end(index + 1)]
            if "test" not in condition or "not" in condition:
                continue
            attribute, angle = index - 1, 0
            siblings = self.children(self.parent[index - 2])
            last = attribute
            for last in siblings[siblings.index(attribute) + 1 :]:
                word = self.text[last]
                angle += (word == "<") - (word == ">")
                if word in (";", "{") or (word == "," and angle <= 0):
                    break
            found.append((index, self.closer.get(last, last) + 1))
        return found

    def implemented_trait(self, index):
        """The last word of the trait of the `impl Trait for Type` block holding `index`."""
        opener = self.parent[index]
        while opener >= 0:
            if self.text[opener] == "{":
                first = opener
                while first > 0 and self.text[first - 1] not in ("{", "}", ";"):
                    first -= 1
                header = self.text[first:opener]
                if "impl" in header and "for" in header:
                    return header[header.index("for") - 1]
            opener = self.parent[opener]
        return ""

def check_agent_results(root):
    """An `impl Explain` names every case (ADR 0258).

    A `_ =>` arm, or a bare binding, would give a new case the words of another."""
    errors = []
    for name in tracked(root, "*.rs"):
        source = (root / name).read_text()
        if "Explain" not in source:
            continue
        tokens = RustTokens(source)
        for opener, text in enumerate(tokens.text):
            if text != "{":
                continue
            for start, end, _ in tokens.arms(opener):
                word = tokens.at(start)
                if (
                    end - start == 1
                    and re.fullmatch(r"_|[a-z_][a-z0-9_]*", word)
                    and word not in ("true", "false")
                    and tokens.implemented_trait(start) == "Explain"
                ):
                    line = source.count("\n", 0, tokens.offset[start]) + 1
                    errors.append(
                        f"{name}:{line}: the arm `{word} =>` takes every case that is left; "
                        "an impl Explain names each one (ADR 0258)"
                    )
    return errors


# The one module that ends a Task or a Run: it writes the settlement in the same transaction.
TERMINAL_PORT = "server/src/apps/execution/repositories/settlement/terminal.rs"
# The column of each table that says a Task or a Run ended, the enum behind it, and the values
# anyone may write because the work goes on.
LIFECYCLE_COLUMNS = {
    "tasks": ("status", "TaskStatus", {"Open", "Claimed", "Running", "Blocked"}),
    "task_executions": ("phase", "RunPhase", {"Ready", "Thinking", "ToolCall", "Waiting"}),
}
# These writes take a computed value on a branch that a terminal one never reaches.
COMPUTED_LIFECYCLE_WRITES = {
    # The other branch of the `is_terminal` test, or of the `RunEnd` the port returned.
    ("server/src/apps/execution/repositories/store.rs", "transition_item_task_in"),
    ("server/src/apps/execution/repositories/store.rs", "save_run_transition"),
    ("server/src/apps/execution/repositories/store/run_state.rs", "resolve_failure_delivery"),
    # Puts back the ResumeState that the Settle Wait kept, which is never an end.
    ("server/src/apps/execution/repositories/settle.rs", "hand_back"),
    # Admits a tool call of a Run that is about to make it.
    ("server/src/apps/execution/repositories/store.rs", "persist_tool_input_in"),
    # Only tests call it: a Run that ended and whose Card ledger has not heard of it.
    ("server/src/apps/identity/services/execution/testing.rs", "end_run_before_the_sweep"),
}
LIFECYCLE_SQL = re.compile(
    r"""\bUPDATE\s+(?:ONLY\s+)?["\\]*(tasks|task_executions)\b(?P<rest>.*)""", re.I | re.S
)
LIFECYCLE_MODELS = {"Task", "TaskRecord", "Run", "RunRecord"}
LOCKED_TABLES = {"Tasks": "tasks", "TaskExecutions": "task_executions"}


def _string_value(token):
    """The text of a string literal token, or None."""
    found = re.fullmatch(r"""b?c?r?(\#*)"(.*)"\1""", token, re.S)
    return found and found[2]


def _call_chain(tokens, index):
    """The method and path names of the call chain whose `.name(` starts at `index`, with their
    opening parentheses, and the first word of the chain: `a.b(..).c(..)` gives b, c and `a`."""
    first = index
    while True:
        before = first - 1
        while tokens.at(before) in (")", "]", "?"):
            before = tokens.parent_opener(before) - 1 if tokens.at(before) != "?" else before - 1
        if not IDENTIFIER.match(tokens.at(before)):
            break
        while tokens.at(before - 1) == "::":
            before -= 2
        if tokens.at(before - 1) != ".":
            first = before
            break
        first = before - 1
    calls, cursor = [], first
    while True:
        while tokens.at(cursor) in (".", "::", "?") or IDENTIFIER.match(tokens.at(cursor)):
            cursor += 1
        if tokens.at(cursor) != "(":
            return tokens.at(first), calls
        calls.append((tokens.at(cursor - 1), cursor))
        cursor = tokens.end(cursor) + 1


def _lifecycle_tables(tokens, calls):
    """The guarded tables that the `.table(..)` calls among `calls` name, and whether any call
    names a table at all."""
    names = [
        _string_value(text)
        for name, opener in calls
        if name == "table"
        for text in tokens.text[opener + 1 : tokens.end(opener)]
    ]
    return {name for name in names if name in LIFECYCLE_COLUMNS}, any(name == "table" for name, _ in calls)


def _locked_tables(tokens, index):
    """The guarded table whose `database::lock_order` helper builds the statement around `index` in
    a closure, and whether such a helper does: the helper names the table, the closure does not."""
    opener = tokens.parent[index]
    while opener >= 0:
        if tokens.at(opener) == "(":
            for cursor in range(opener + 1, index):
                if tokens.at(cursor) == "LockResource" and tokens.at(cursor + 1) == "::":
                    table = LOCKED_TABLES.get(tokens.at(cursor + 2))
                    return {table} - {None}, True
        opener = tokens.parent[opener]
    return set(), False


def _enclosing_function(tokens, index):
    """(start, end) of the outermost `fn` body around `index`."""
    found, opener = (0, len(tokens.text)), tokens.parent[index]
    while opener >= 0:
        if tokens.at(opener) == "{":
            first = opener
            while first > 0 and tokens.at(first - 1) not in ("{", "}", ";"):
                first -= 1
            if "fn" in tokens.text[first:opener]:
                found = (first, tokens.end(opener))
        opener = tokens.parent[opener]
    return found


def _is_live(tokens, first, last, enum, live):
    """Whether the value in `first..last` can only be a state the work goes on in."""
    named = 0
    for index in range(first, last):
        text = tokens.at(index)
        literal = _string_value(text)
        if literal is not None:
            word = literal.strip("' ").title().replace("_", "")
        elif tokens.at(index - 1) == "::" and tokens.at(index - 2) == enum:
            word = text
        elif IDENTIFIER.match(text) and text not in (
            enum, "Expr", "value", "cust", "as_str", "to_string", "into", "to_owned", "aidash_domain",
            "domain", "crate", "reinhardt", "query",
        ):
            return False
        else:
            continue
        if word not in live:
            return False
        named += 1
    return named > 0


def lifecycle_writes(source):
    """(line, table, enclosing function) of each write in `source` that may end a Task or a Run."""
    tokens = RustTokens(source)
    tests = tokens.test_items()
    found = []

    def report(index, table):
        first, _ = _enclosing_function(tokens, index)
        name = next(
            (tokens.at(i + 1) for i in range(first, index) if tokens.at(i) == "fn"), ""
        )
        found.append((source.count("\n", 0, tokens.offset[index]) + 1, table, name))

    for index, text in enumerate(tokens.text):
        if any(first <= index < last for first, last in tests):
            continue
        statement = _string_value(text)
        if statement is not None:
            raw = LIFECYCLE_SQL.search(statement)
            if raw:
                column, _, live = LIFECYCLE_COLUMNS[raw[1].lower()]
                for value in re.findall(
                    rf"\b{column}\s*=\s*('?[\w$]+)", re.split(r"\bWHERE\b", raw["rest"], flags=re.I)[0]
                ):
                    if value.strip("'").title().replace("_", "") not in live:
                        report(index, raw[1].lower())
            continue
        if text != "." or tokens.at(index + 2) != "(":
            continue
        method, opener = tokens.at(index + 1), index + 2
        if method.startswith("update_") and method.endswith("conn"):
            root, _ = _call_chain(tokens, index)
            if root in LIFECYCLE_MODELS:
                report(index, "tasks" if root.startswith("Task") else "task_executions")
            continue
        if method not in ("value", "value_expr"):
            continue
        commas = tokens.commas(tokens.children(opener))
        if not commas:
            continue
        columns = {_string_value(word) for word in tokens.text[opener + 1 : commas[0]]}
        if not columns & {column for column, _, _ in LIFECYCLE_COLUMNS.values()}:
            continue
        root, calls = _call_chain(tokens, index)
        if any(name == "insert" for name, _ in calls):
            continue
        tables, named = _lifecycle_tables(tokens, calls)
        if not named:
            tables, named = _locked_tables(tokens, index)
        if not named:
            # The builder lives in a variable: `update.table(..)` or `let mut update = ..table(..)`.
            first, last = _enclosing_function(tokens, index)
            for other in range(first, last):
                if tokens.at(other) != "table" or tokens.at(other + 1) != "(":
                    continue
                owner, chain = _call_chain(tokens, other - 1)
                start = next(
                    (i for i in range(other, first, -1) if tokens.at(i) in (";", "{", "}")), first
                )
                if owner == root or root in tokens.text[start:other]:
                    more, _ = _lifecycle_tables(tokens, chain)
                    tables |= more
                    named = True
            if not named:
                tables = {table for table, (column, _, _) in LIFECYCLE_COLUMNS.items() if column in columns}
        for table in sorted(tables):
            column, enum, live = LIFECYCLE_COLUMNS[table]
            if column in columns and not _is_live(tokens, commas[0] + 1, tokens.end(opener), enum, live):
                report(index, table)
    return found


def check_terminal_writes(root):
    """Only the settlement port ends a Task or a Run (#2075, ADR 0253).

    An end written elsewhere leaves no settlement, so nobody learns why it ended or whether it may
    run again. A write names a state the work goes on in, or it goes through the port. A computed
    value counts as an end unless `COMPUTED_LIFECYCLE_WRITES` says why it cannot be one."""
    errors, unused = [], set(COMPUTED_LIFECYCLE_WRITES)
    for name in tracked(root, "server/src/*.rs", "enterprise/*.rs"):
        if name == TERMINAL_PORT or is_test_rs(name):
            continue
        source = (root / name).read_text()
        if not re.search(r"\btasks\b|\btask_executions\b|UpdateStatement|LockResource::Task", source):
            continue
        for line, table, function in lifecycle_writes(source):
            if (name, function) in COMPUTED_LIFECYCLE_WRITES:
                unused.discard((name, function))
                continue
            column = LIFECYCLE_COLUMNS[table][0]
            errors.append(
                f"{name}:{line}: this may end a row of {table} without a settlement; write "
                f"{column} through settlement::terminal, or name the live state it takes (#2075)"
            )
    errors.extend(
        f"{name}: {function} no longer writes a computed state; drop it from COMPUTED_LIFECYCLE_WRITES"
        for name, function in sorted(unused)
        if (root / name).is_file()
    )
    return errors


POLICY_VERSION = re.compile(r'"[a-z][a-z-]*@\d+"')
RUST_ENUM = re.compile(r"((?:#\[[^\]]*\]\s*)*)pub enum (\w+)\s*\{(.*?)\n\}", re.S)
# Versioned policies whose variants are not spelled `name@N`. ProjectionVersion is
# not one: admission records it on a Run, and no definition names it.
POLICY_ENUMS = {"ExposurePolicy", "ProjectionFamily", "PromptCache"}
POLICY_SELECT = re.compile(
    r'<NativeSelect\b[^>]*?\bname="(source_query|wire_api|cache_mode|prompt_cache|projection_version|harness_contract|exposure)"[^>]*?>',
    re.S,
)
AGENT_BINDINGS_UI = "web/src/agent-bindings.tsx"
AGENT_BINDINGS_RUST = "crates/aidash-domain/src/registry/bindings.rs"
# Findings an open Issue removes, as {(file, finding): Issue}. An entry without
# its finding fails, so the change that resolves the Issue deletes the entry.
POLICY_EXCEPTIONS = {
}


def _default_tools(root, name, declaration):
    match = re.search(declaration + r"\s*(?:&)?\[(.*?)\]", _strip_comments((root / name).read_text()), re.S)
    return re.findall(r'"(\w+)"', match.group(1)) if match else None


def check_registry_policies(root):
    """New definitions take their policy versions from registration alone (ADR 0249)."""
    errors, enums, found = [], set(), set()
    # Agent registration refuses these fields (#1022) and uses `thread_read`
    # instead of the retired `workspace_read` operation. Other examples, such
    # as Source definitions, still use schema_version. Leave evidence alone.
    retired_agent_fields = {"tool_parallelism", "schema_version", "max_steps"}
    non_agent_keys = {
        "source",
        "adapter",
        "provider",
        "operation",
        "transport",
        "sandbox",
        "workbench",
        "policy",
        "entries",
        "participants",
    }
    agent_signal_keys = {"instructions", "bindings", "remove_default", "exposure"}
    for name in tracked(root, "README.md", ":(glob)docs/features/*.md", ":(glob)docs/operations/*.md"):
        text = (root / name).read_text()
        for match in re.finditer(r"`workspace_read`", text):
            line = text.count("\n", 0, match.start()) + 1
            errors.append(
                f"{name}:{line}: documentation advertises retired `workspace_read`; "
                "use `thread_read`, `human_request`, and `task_outcome` for newly registered Agents"
            )
        for block in re.finditer(r"(?ms)^```json[ \t]*\n(.*?)^```", text):
            try:
                parsed = json.loads(block.group(1))
            except json.JSONDecodeError:
                continue
            if not isinstance(parsed, dict):
                continue
            if parsed.get("kind") == "agent" and isinstance(parsed.get("config"), dict):
                config = parsed["config"]
            elif not (parsed.keys() & non_agent_keys) and (
                bool(parsed.keys() & agent_signal_keys)
                or ("model" in parsed and bool(parsed.keys() & retired_agent_fields))
            ):
                config = parsed
            else:
                continue
            for field in sorted(retired_agent_fields & config.keys()):
                line = text.count("\n", 0, block.start(1)) + 1
                errors.append(f"{name}:{line}: Agent configuration example uses retired field {field}")

    for name in tracked(root, "crates/aidash-domain/src/*.rs"):
        source = _strip_comments((root / name).read_text())
        for attributes, enum, body in RUST_ENUM.findall(source):
            if enum not in POLICY_ENUMS and not POLICY_VERSION.search(body):
                continue
            enums.add(enum)
            if (
                re.search(r"derive\([^)]*\bDefault\b", attributes)
                or "#[default]" in body
                or re.search(rf"impl\s+(?:\w+::)*Default\s+for\s+{enum}\b", source)
            ):
                found.add((name, f"{enum} implements Default"))
    errors += [f"POLICY_ENUMS names {enum}, which no longer exists" for enum in sorted(POLICY_ENUMS - enums)]

    for name in tracked(root, "web/src/*.ts", "web/src/*.tsx"):
        source = _strip_comments((root / name).read_text())
        for tag in POLICY_SELECT.finditer(source):
            value = re.search(r"\bdefaultValue=(\"[^\"]*\"|\{[^}]*\})", tag.group())
            if value and value.group(1) != '""':
                found.add((name, f"{tag.group(1)} defaults to {value.group(1)}"))
            # Without an option for the empty default, a browser selects the first one.
            options = re.findall(r"<option\b[^>]*>", source[tag.end() :].split("</NativeSelect>")[0])
            if not any('value=""' in option and "disabled" not in option for option in options):
                found.add((name, f"{tag.group(1)} has no empty option"))
        # An option offers a version and a comparison reads one; neither chooses it.
        chosen = re.sub(r'(<option\s+value=|[!=]==\s*|<NativeSelect\b[^>]*?defaultValue=)"[^"]*"', "", source)
        found |= {(name, f"hardcoded {version}") for version in POLICY_VERSION.findall(chosen)}

    ui = _default_tools(root, AGENT_BINDINGS_UI, r"export const defaults =")
    rust = _default_tools(root, AGENT_BINDINGS_RUST, r"pub const DEFAULT_TOOLS: &\[&str\] =")
    if not ui or not rust:
        errors.append(f"cannot read the default tools of {AGENT_BINDINGS_UI} or {AGENT_BINDINGS_RUST}")
    else:
        if ui != rust:
            errors.append(
                f"{AGENT_BINDINGS_UI}: defaults must equal DEFAULT_TOOLS of {AGENT_BINDINGS_RUST}; "
                f"differs in {sorted(set(ui) ^ set(rust)) or 'order'}"
            )
        found |= {
            (AGENT_BINDINGS_UI, f"default tool {tool}") for tool in ui if tool.startswith("workspace_") or tool in {"skill_list", "skill_load", "skill_read"}
        }
    errors += [
        f"{name}: {finding}; leave the choice to registration (ADR 0249). Rust callers say "
        "from_omitted() for stored definitions and latest() for new ones"
        if finding.endswith("implements Default")
        else f"{name}: {finding}; leave the choice to registration (ADR 0249)"
        for name, finding in sorted(found - POLICY_EXCEPTIONS.keys())
    ]
    errors += [
        f"{name}: '{finding}' is gone; delete its POLICY_EXCEPTIONS entry (#{issue})"
        for (name, finding), issue in POLICY_EXCEPTIONS.items()
        if (name, finding) not in found
    ]
    return errors
TENANT_APP_TEMPLATE_REQUIRED_FILES = (
    "app.json",
    "server.ts",
    "lib/html.ts",
    "lib/htmx.ts",
    "lib/page.ts",
    "lib/router.ts",
    "lib/app_api.ts",
    "lib/forms.ts",
    "lib/format.ts",
    "api/queries.ts",
    "api/client.ts",
    "domain/model.ts",
    "views/components.ts",
    "views/main.ts",
    "views/drawers.ts",
    "routes/index.ts",
    "routes/views.ts",
    "routes/actions.ts",
    "static/index.html",
    "static/styles.css",
    "tests/lib_test.ts",
    "tests/server_test.ts",
)

# The helpers a built-in app copies from the template. They are the same bytes in
# every app, so that a fix to one of them reaches all. An app's own helpers live beside.
SHARED_TENANT_APP_LIBS = (
    "html.ts", "htmx.ts", "page.ts", "router.ts", "app_api.ts", "forms.ts", "format.ts",
)
MAX_TENANT_APP_SERVER_LINES = 400


def check_tenant_apps(root):
    errors = []
    template_dir = root / "apps" / "template"
    if not template_dir.is_dir():
        errors.append("apps/template: missing Tenant App template directory")
    else:
        for rel in TENANT_APP_TEMPLATE_REQUIRED_FILES:
            if not (template_dir / rel).is_file():
                errors.append(f"apps/template/{rel}: missing required template file")

    app_dirs = []
    if template_dir.is_dir():
        app_dirs.append(("template", template_dir))
    builtin_root = root / "apps" / "builtin"
    if builtin_root.is_dir():
        for entry in sorted(builtin_root.iterdir()):
            if entry.is_dir() and (entry / "app.json").is_file():
                app_dirs.append((entry.name, entry))

    for _, app_dir in app_dirs:
        rel_dir = app_dir.relative_to(root).as_posix()
        for path in sorted(app_dir.rglob("*")):
            if path.is_file() and path.suffix.lower() in {".graphql", ".gql", ".graphqls"}:
                errors.append(
                    f"{path.relative_to(root).as_posix()}: GraphQL files are forbidden in Tenant App packages"
                )
        server_path = app_dir / "server.ts"
        if not server_path.is_file():
            errors.append(f"{rel_dir}/server.ts: missing entrypoint")
        else:
            line_count = len(server_path.read_text(encoding="utf-8").splitlines())
            if line_count > MAX_TENANT_APP_SERVER_LINES:
                errors.append(
                    f"{rel_dir}/server.ts: {line_count} lines exceeds limit {MAX_TENANT_APP_SERVER_LINES}; split routes/views/api/lib following apps/template/"
                )
        for required_subdir in ("lib", "views", "routes", "static"):
            if not (app_dir / required_subdir).is_dir():
                errors.append(
                    f"{rel_dir}/{required_subdir}: missing required modular directory (scaffold from apps/template/ via scripts/new-app.sh)"
                )
        for required_util in ("lib/html.ts", "lib/router.ts"):
            if not (app_dir / required_util).is_file():
                errors.append(
                    f"{rel_dir}/{required_util}: missing required template utility (use auto-escaping html and URLPattern Router)"
                )
        for shared in SHARED_TENANT_APP_LIBS:
            copy, original = app_dir / "lib" / shared, template_dir / "lib" / shared
            if (
                copy.is_file()
                and original.is_file()
                and copy.read_bytes() != original.read_bytes()
            ):
                errors.append(
                    f"{rel_dir}/lib/{shared}: differs from apps/template/lib/{shared}; change the template and copy it"
                )
    return errors


SCRIPT_TRANSPORT = "crates/aidash-domain/src/tool.rs"


# This is a deliberately narrow static recognizer, not a SQL interpreter.
# Pin the executable token shapes of the two known migrations (including the
# backup/delegation statements). Only the real 0137 rejection guard's array may
# vary. A change to the validator's control flow must update this checker.
SCRIPT_DESCRIPTOR_BASE = "0140_script_tools_descriptor.sql"
SCRIPT_DESCRIPTOR_WRAPPER = "0146_app_kind_and_tools.sql"
SCRIPT_DESCRIPTOR_BASE_SHAPE = "2974a0f2f612ec68151f4b816b7ffb6089c7c34477c1fbd025f897d2af43c440"
SCRIPT_DESCRIPTOR_WRAPPER_SHAPE = "7306bc589675a53ef7482698929792a707dbf7c70281b2af0382b292276f03bb"
# Later migrations that preserve the Script descriptor validator chain unchanged
# (0144 alters only registry_model_config; 0145 delegates all transport descriptors).
SCRIPT_DESCRIPTOR_PASSTHROUGH_SHAPES = {
    "0144_model_family.sql": "1a19eddc83b4f9e5ef2a9e033c3c3ec4ca1ec7a7ab73f50c98d477488bfe3c21",
    "0145_deferred_exposure.sql": "c96e999b5a18562540c18d42bd1ca590b274c41ca20faae3f345c9e2d413932c",
}
_SQL_TOKEN = re.compile(r"""'(?:''|[^'])*'|"(?:""|[^"])*"|[A-Za-z_]\w*|\$\w*\$|[^\s]""")
_SQL_DOLLAR_TAG = re.compile(r"\$\w*\$")
_SCRIPT_GUARD = re.compile(
    r"\bOR \( transport - ARRAY \[ ((?:'[a-z_]+' , )*'[a-z_]+') \] : : text \[ \] \) < > '\{\}' : : jsonb\b"
)


def _descriptor_sql_tokens(sql):
    """Preserve literals and executable tokens; discard actual SQL comments.

    Recurse into dollar-quoted PL/pgSQL bodies, whose comments are SQL too.
    Quoted values remain indivisible, so an arbitrary SELECT or literal cannot
    masquerade as the rejection guard.
    """
    tokens = []
    i = 0
    while i < len(sql):
        if sql[i].isspace():
            i += 1
        elif sql.startswith("--", i):
            end = sql.find("\n", i)
            i = len(sql) if end < 0 else end + 1
        elif sql.startswith("/*", i):
            depth = 1
            i += 2
            while depth:
                if i >= len(sql):
                    raise ValueError("unterminated SQL comment")
                if sql.startswith("/*", i):
                    depth += 1
                    i += 2
                elif sql.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
        else:
            match = _SQL_TOKEN.match(sql, i)
            if match is None:
                raise ValueError("unknown SQL token")
            token = match[0]
            i = match.end()
            if _SQL_DOLLAR_TAG.fullmatch(token):
                end = sql.find(token, i)
                if end < 0:
                    raise ValueError("unterminated SQL body")
                tokens.extend([token, *_descriptor_sql_tokens(sql[i:end]), token])
                i = end + len(token)
            elif token in {"'", '"'}:
                raise ValueError("unterminated SQL quote")
            else:
                tokens.append(token)
    return tokens


def _descriptor_shape(tokens):
    return hashlib.sha256(tokens.encode()).hexdigest()


def check_script_descriptor(root):
    """Check keys accepted by the current, recognized Script validator chain."""
    path = root / SCRIPT_TRANSPORT
    source = path.read_text(encoding="utf-8") if path.is_file() else ""
    variant = re.search(r"^\tScript \{\n(.*?)^\t\},", source, re.M | re.S)
    if variant is None:
        return [f"{SCRIPT_TRANSPORT}: the Script transport is no longer here; update this check"]
    known = set()
    failures = []
    forward = root / "server/migrations/registry/sql/forward"
    for sql in sorted(forward.glob("*.sql")):
        if sql.name < SCRIPT_DESCRIPTOR_BASE:
            continue
        try:
            tokens = " ".join(_descriptor_sql_tokens(sql.read_text(encoding="utf-8")))
        except ValueError as error:
            failures.append(f"{sql.name}: cannot recognize descriptor SQL: {error}")
            continue
        if sql.name == SCRIPT_DESCRIPTOR_BASE:
            guards = list(_SCRIPT_GUARD.finditer(tokens))
            if len(guards) == 1:
                guard = guards[0]
                shape = tokens[:guard.start(1)] + "<allowed_keys>" + tokens[guard.end(1):]
                if _descriptor_shape(shape) == SCRIPT_DESCRIPTOR_BASE_SHAPE:
                    known = set(re.findall(r"'([a-z_]+)'", guard[1]))
                    continue
            failures.append(f"{sql.name}: unrecognized Script descriptor rejection guard; update this check")
        elif sql.name == SCRIPT_DESCRIPTOR_WRAPPER:
            if _descriptor_shape(tokens) == SCRIPT_DESCRIPTOR_WRAPPER_SHAPE and known:
                # 0146 checks that data_flows is an array, strips that key, and
                # delegates to a backup of the preceding validator.
                known.add("data_flows")
            else:
                failures.append(f"{sql.name}: unrecognized Script descriptor strip/delegate chain; update this check")
        elif sql.name in SCRIPT_DESCRIPTOR_PASSTHROUGH_SHAPES:
            if _descriptor_shape(tokens) != SCRIPT_DESCRIPTOR_PASSTHROUGH_SHAPES[sql.name]:
                failures.append(f"{sql.name}: unrecognized later descriptor SQL; update this check")
        elif re.search(r"\baidash_descriptor_\w+\b|\bEXECUTE\b", tokens, re.I):
            # Later changes to the validator or opaque dynamic SQL may override
            # or bypass the checked chain. Do not credit any older allowlist.
            failures.append(f"{sql.name}: unrecognized later descriptor SQL; update this check")
    return failures + [
        f"{SCRIPT_TRANSPORT}: no registry migration lets aidash_descriptor_is_valid accept"
        f" the Script transport key `{field}`"
        for field in re.findall(r"^\t\t([a-z_]+):", variant[1], re.M)
        if field not in known
    ]


ORM_QUERY_BASELINE = "scripts/orm_query_baseline.json"
ORM_QUERY_START = re.compile(r"\bQuery::(select|insert|update|delete)\s*\(\s*\)")
ORM_MODEL_ATTRIBUTE = re.compile(r"#\[\s*(?:reinhardt::)?model\s*\(")
ORM_FIELD_ATTRIBUTE = re.compile(r"#\[\s*(?:reinhardt::)?(?:field|rel)\b")
ORM_CHAINED_CALL = re.compile(r"\s*\??\s*\.\s*(\w+)\s*(?:::\s*<[^;(){}]*>\s*)?\(")
ORM_TABLE_METHODS = {"from", "from_as", "from_table", "into_table", "table"}
ORM_JOIN_METHODS = {
    "join", "join_as", "left_join", "right_join", "inner_join", "cross_join", "full_outer_join",
}
# What `Model::objects()` cannot express.
ORM_COMPLEX_METHODS = ORM_JOIN_METHODS | {
    "from_subquery", "on_conflict", "returning", "returning_all", "returning_col", "returning_columns",
    "lock", "lock_exclusive", "lock_shared", "lock_with_behavior", "lock_with_tables", "group_by",
    "group_by_col", "group_by_columns", "add_group_by", "having", "and_having", "distinct",
    "distinct_on", "union", "unions", "with_cte", "with", "value_expr", "expr", "expr_as", "exprs",
    "cond_where", "or_where", "and_where_option",
}
ORM_COMPLEX_ARGUMENT = re.compile(
    r"\bQuery::|\bExpr::(?:cust|exists|case|tuple)|\bFunc::|\bCaseStatement\b|\bSimpleExpr::Custom|"
    r"\bSelectStatement\b|\bin_subquery\b|\bCondition::(?:any|not)\b"
)
# The arguments of these name columns: every string, or the first argument's.
ORM_COLUMN_LIST_METHODS = {
    "column", "columns", "group_by_col", "group_by_columns", "distinct_on", "returning",
    "returning_col", "returning_columns",
}
ORM_FIRST_ARGUMENT_COLUMN_METHODS = {"order_by", "value", "value_expr"}
ORM_COLUMN_CALL = re.compile(r"\b(?:Expr::col|OnConflict::columns?)\s*\(|\.\s*update_columns?\s*\(")
ORM_STRING = re.compile(r'"([a-z0-9_]+)"')
ORM_EXCEPTION_COMMENT = re.compile(r"//\s*orm-query-exception\s*:\s*\S")
ORM_TRY_GET = re.compile(r'\b(\w+)\s*\.\s*try_get\s*(?:::\s*<[^()]*>\s*)?\(\s*"([a-z0-9_]+)"')
ORM_LET = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;{}]+)?=\s*&?\s*(?:mut\s+)?$")
ORM_FN_BODY = re.compile(r"\bfn\s+\w+")

OrmQuery = collections.namedtuple("OrmQuery", "kind start end calls variable scope_end")
OrmCall = collections.namedtuple("OrmCall", "name start end")


def _arguments(text, code, opening):
    """The (start, end) of each argument of the bracket that opens at `opening`."""
    end, commas = _bracketed(code, opening)
    edges = [opening, *commas, end]
    return [(a + 1, b) for a, b in zip(edges, edges[1:]) if text[a + 1:b].strip()]


def _orm_models(sources):
    """{struct: (table, {rust field: column})} of the models in production code."""
    models = {}
    for _, _, text, code in sources:
        for attribute in ORM_MODEL_ATTRIBUTE.finditer(code):
            end = _bracketed(code, attribute.start() + 1)[0]
            table = re.search(r'\btable_name\s*=\s*"([a-z0-9_]+)"', text[attribute.start():end])
            struct = re.compile(r"\bstruct\s+(\w+)[^{;]*\{").search(code, end)
            if not table or not struct:
                continue
            columns, column = {}, None
            at, stop = struct.end(), _bracketed(code, struct.end() - 1)[0]
            while at < stop:
                if code[at] == "#":
                    close = _bracketed(code, code.index("[", at))[0]
                    if ORM_FIELD_ATTRIBUTE.match(code, at):
                        named = re.search(r'\bdb_column\s*=\s*"([a-z0-9_]+)"', text[at:close])
                        column = named[1] if named else column
                    at = close + 1
                    continue
                field = MODEL_FIELD.match(code[at:stop]) if not code[at].isspace() else None
                if not field:
                    at += 1
                    continue
                name = field[1].removeprefix("r#")
                columns[name] = column or name
                column = None
                # Past this field's type, whose commas are inside brackets.
                depth = 0
                while at < stop and (code[at] != "," or depth):
                    depth += (code[at] in "([{<") - (code[at] in ")]}") - (code[at] == ">" and code[at - 1] != "-")
                    at += 1
                at += 1
            models[struct[1]] = (table[1], columns)
    return models


def _orm_scopes(code):
    """The (start, end) of every function body, outer ones first."""
    scopes = []
    for header in ORM_FN_BODY.finditer(code):
        depth, at = 0, header.end()
        while at < len(code) and (depth or code[at] not in "{;"):
            depth += (code[at] in "([") - (code[at] in ")]")
            at += 1
        if at < len(code) and code[at] == "{":
            scopes.append((at, _bracketed(code, at)[0]))
    return scopes


def _orm_chain(code, at):
    """The method calls chained from `at`, and where the chain ends."""
    calls = []
    while call := ORM_CHAINED_CALL.match(code, at):
        opening = call.end() - 1
        at = _bracketed(code, opening)[0] + 1
        calls.append(OrmCall(call[1], opening, at - 1))
    return calls, at


def _block_end(code, at, limit):
    """Where the innermost block around `at` closes."""
    depth = 0
    for index in range(at, limit):
        depth += (code[index] in "([{") - (code[index] in ")]}")
        if depth < 0:
            return index
    return limit


def _orm_queries(code):
    """Every builder with the calls made on it, also those of later statements."""
    scopes = _orm_scopes(code)
    for start in ORM_QUERY_START.finditer(code):
        calls, end = _orm_chain(code, start.end())
        inner = [scope for scope in scopes if scope[0] < start.start() < scope[1]]
        scope_end = max(inner)[1] if inner else end
        prefix = code[max(0, start.start() - 200):start.start()]
        variable = ORM_LET.search(prefix)
        if variable and code[end:end + 1] == ";":
            name = variable[1]
            stop = _block_end(code, end, scope_end)
            shadowed = re.compile(rf"\blet\s+(?:mut\s+)?{name}\b").search(code, end, stop)
            stop = shadowed.start() if shadowed else stop
            for use in re.compile(rf"(?<![\w.]){name}(?=\s*\.)").finditer(code, end, stop):
                calls.extend(_orm_chain(code, use.end())[0])
        yield OrmQuery(start[1], start.start(), end, calls, variable and variable[1], scope_end)


def _orm_tables(query, text, code, models):
    """The tables `query` reads or writes by the name it gives them, and the one it is about."""
    structs = {name: table for name, (table, _) in models.items()}
    tables, primary = {}, None
    for call in query.calls:
        if call.name not in ORM_TABLE_METHODS | ORM_JOIN_METHODS:
            continue
        arguments = _arguments(text, code, call.start)
        if call.name in {"join", "join_as"}:
            arguments = arguments[1:]
        if not arguments:
            continue
        spelled = text[slice(*arguments[0])]
        names = ORM_STRING.findall(spelled)
        table = names[-1] if names else None
        if named := re.search(r"\b(\w+)::table_name\s*\(", spelled):
            struct = named[1]
            if struct == "Self":
                owner = re.findall(r"\bimpl\b[^{;]*?\b(\w+)\s*\{", code[:query.start])
                struct = owner[-1] if owner else struct
            table = structs.get(struct)
        elif not names and (constant := re.fullmatch(r"\s*(?:\w+(?:::\w+)*\s*\(\s*)?([A-Z][A-Z0-9_]*)\s*\)?\s*", spelled)):
            value = re.search(rf'\bconst\s+{constant[1]}\s*:[^=;]+=\s*"([a-z0-9_]+)"', text)
            table = value[1] if value else None
        if not table:
            continue
        alias = table
        if call.name in {"from_as", "join_as"} and len(arguments) > 1:
            alias = (ORM_STRING.findall(text[slice(*arguments[1])]) or [table])[-1]
        tables[alias] = table
        if call.name in ORM_TABLE_METHODS and primary is None:
            primary = table
    return tables, primary


def _orm_column_references(query, text, code):
    """(offset, qualifier, column) of each string `query` uses as a source column."""
    nested = [
        (start.start(), _orm_chain(code, start.end())[1])
        for call in query.calls
        for start in ORM_QUERY_START.finditer(code, call.start, call.end)
    ]
    aliases, spans = set(), []
    for call in query.calls:
        arguments = _arguments(text, code, call.start)
        if call.name == "expr_as" and len(arguments) > 1:
            aliases.update(ORM_STRING.findall(text[slice(*arguments[1])]))
        if call.name in ORM_COLUMN_LIST_METHODS:
            spans.append((call.start + 1, call.end, False))
        elif call.name in ORM_FIRST_ARGUMENT_COLUMN_METHODS and arguments:
            # An alias of the select list can be ordered by.
            spans.append((*arguments[0], call.name == "order_by"))
        for reference in ORM_COLUMN_CALL.finditer(code, call.start, call.end):
            opening = reference.end() - 1
            spans.append((opening + 1, _bracketed(code, opening)[0], False))
    for start, end, may_be_alias in spans:
        strings = [
            found for found in ORM_STRING.finditer(text, start, end)
            if not any(a <= found.start() < b for a, b in nested)
        ]
        at = 0
        while at < len(strings):
            found, qualifier = strings[at], None
            if at + 1 < len(strings) and _is_pair(code, start, found, strings[at + 1]):
                qualifier, found = found[1], strings[at + 1]
                at += 1
            at += 1
            if may_be_alias and qualifier is None and found[1] in aliases:
                continue
            yield found.start(), qualifier, found[1]


def _is_pair(code, start, first, second):
    """Whether two strings are the `(table, column)` of one tuple."""
    if not re.fullmatch(r"[\s)]*,\s*(?:[\w:]+\s*\(\s*)?", code[first.end():second.start()]):
        return False
    before = code[start - 1:first.start()]
    return re.search(r"(?<![\w>])\(\s*(?:[\w:]+\s*\(\s*)?$", before) is not None


def _orm_result_reads(query, text, code):
    """(offset, column) of each `try_get` on a row this query returned.

    Follows only what is certain: a name bound to the result, and a loop or
    closure over that name. Anything else may be the row of another query.
    """
    line = max(code.rfind(edge, 0, query.start) for edge in ";{}") + 1
    scopes = []  # (name, start, end, kind); the last start decides.

    def names(pattern):
        return {name for name in re.findall(r"\b[a-z_]\w*\b", pattern) if name not in {"mut", "ref", "_"}}

    def kind(name, at):
        around = [scope for scope in scopes if scope[0] == name and scope[1] <= at < scope[2]]
        return max(around, key=lambda scope: scope[1])[3] if around else None

    def source_end(at, conditional):
        """Where the expression of a `let` or `for` at `at` ends."""
        depth = 0
        for index in range(at, query.scope_end):
            if depth == 0 and (
                code[index] == ";" or conditional and (code[index] == "{" or code.startswith("&&", index))
            ):
                return index
            depth += (code[index] in "([{") - (code[index] in ")]}")
            if depth < 0:
                return index
        return query.scope_end

    def result(start, end):
        """What the expression gives: rows of this query, the query itself, or neither."""
        source = code[start:end]
        if "try_get" in source:
            return None
        if start <= query.start < end:
            return "row" if re.search(r"\bfetch\w*", source) else "query"
        if ORM_QUERY_START.search(source):
            return None
        used = re.match(r"\s*(?:&\s*)?(?:mut\s+)?(\w+)\b", source)
        if used and kind(used[1], start) == "row":
            return "row"
        if re.search(r"\bfetch\w*", source) and any(
            kind(use[0], start + use.start()) == "query" for use in re.finditer(r"(?<![\w.])[a-z_]\w*", source)
        ):
            return "row"
        return None

    def iterates(at):
        """Whether the closure at `at` gets the rows of the chain it is an argument of."""
        opened, depth = [], 0
        for index in range(at - 1, line - 1, -1):
            if depth == 0 and code[index] in "([{;":
                if code[index] != "(":
                    break
                opened.append(index)
                continue
            depth += (code[index] in ")]}") - (code[index] in "([{")
        if not opened:
            return False
        method = re.search(r"\.\s*\w+\s*$", code[:opened[0]])
        start = method.start() if method else None
        while start is not None:
            before = code[:start].rstrip()
            if before.endswith("?"):
                start = len(before) - 1
            elif step := re.search(r"\.\s*await$", before):
                start = step.start()
            elif before.endswith(")"):
                depth, index = 0, len(before) - 1
                while index >= line:
                    depth += (code[index] in ")]}") - (code[index] in "([{")
                    if not depth:
                        break
                    index -= 1
                call = re.search(r"(?:\.\s*)?\b[\w:]+\s*(?:::\s*<[^()]*>\s*)?$", code[:index])
                if not call or "try_get" in code[index:len(before)]:
                    return False
                if index <= query.start < len(before):
                    return call[0].lstrip(". ").startswith("fetch")
                if not call[0].startswith("."):
                    return False
                start = call.start()
            else:
                base = re.search(r"(?<![\w.])[a-z_]\w*$", before)
                return bool(base) and kind(base[0], base.start()) == "row"
        return False

    events = re.compile(
        r"(?P<cond>(?:\b(?:if|while)|&&)\s+)?\blet\s+(?P<let>[^=;]*?)(?::(?!:)[^=;]+)?=(?!=)"
        r"|\bfor\s+(?P<for>[^;{}]*?)\s+in\b"
        r"|(?<![|\w)])\s*\|(?P<closure>[^|(){};]*(?:\([^|(){};]*\)[^|(){};]*)?)\|(?!\|)"
        r"|(?P<arm>[^,;{}=>|]*)=>"
    )
    for event in events.finditer(code, line, query.scope_end):
        after = event.end()
        if event["let"] is not None or event["for"] is not None:
            loop = event["for"] is not None
            conditional = loop or event["cond"] is not None
            end = source_end(after, conditional)
            opening = code.find("{", end, query.scope_end) if conditional else -1
            stop = _bracketed(code, opening)[0] if opening >= 0 else _block_end(code, end, query.scope_end)
            pattern, given = event["for"] if loop else event["let"], result(after, end)
        elif event["closure"] is not None:
            pattern = re.sub(r":[^,|]*", "", event["closure"])
            end, stop, depth = after, query.scope_end, 0
            for index in range(after, query.scope_end):
                depth += (code[index] in "([{") - (code[index] in ")]}")
                if depth < 0 or depth == 0 and code[index] in ",;":
                    stop = index
                    break
            given = "row" if iterates(event.start("closure") - 1) else None
        else:
            pattern, given, end = event["arm"], None, after
            stop = _block_end(code, after, query.scope_end)
        scopes.extend((name, end, stop, given) for name in names(pattern))
    for read in ORM_TRY_GET.finditer(text, query.end, query.scope_end):
        if kind(read[1], read.start()) == "row":
            yield read.start(2), read[2]


def _orm_identity(query, text, code):
    """The query without its formatting, so that only its meaning pins it."""
    pieces = [query.kind]
    for call in query.calls:
        written = text[call.start:call.end + 1]
        strings = re.split(r'("(?:\\.|[^"\\])*")', written)
        strings[::2] = [re.sub(r",(?=[)\]}])", "", re.sub(r"\s+", "", part)) for part in strings[::2]]
        joined = re.sub(r',([)\]}])', r"\1", "".join(strings))
        pieces.append(call.name + joined)
    return hashlib.sha256(".".join(pieces).encode()).hexdigest()[:16]


def _orm_sources(root):
    sources = []
    for name in tracked(root, "server/src/*.rs", "enterprise/*/src/*.rs"):
        if _is_test_path(name) or name.endswith("_tests.rs"):
            continue
        raw = (root / name).read_text()
        if "model" in raw or "Query::" in raw:
            text, code = _strip_test_items(*_scan_rust_lex(raw))
            sources.append((name, raw, text, code))
    return sources


def _scan_orm_queries(root):
    """The misnamed columns, and the simple queries as {file: [(line, kind, table, identity)]}."""
    sources = _orm_sources(root)
    models = _orm_models(sources)
    columns = {}
    for table, fields in models.values():
        columns.setdefault(table, {}).update(fields)
    misnamed = {
        table: {field: column for field, column in fields.items() if field != column and field not in fields.values()}
        for table, fields in columns.items()
    }
    errors, simple = [], {}
    for name, raw, text, code in sources:
        lines, covered = raw.splitlines(), -1
        for query in _orm_queries(code):
            tables, primary = _orm_tables(query, text, code, models)

            def wrong(qualifier, column, tables=tables):
                """The (table, real column) `column` misnames, if it does."""
                candidates = [tables[qualifier]] if qualifier in tables else list(tables.values())
                if qualifier and qualifier not in tables or any(
                    # An unknown table may well have this column.
                    table not in columns or column in columns[table].values() for table in candidates
                ):
                    return None
                return next(((t, misnamed[t][column]) for t in candidates if column in misnamed[t]), None)

            produced = {
                alias
                for call in query.calls if call.name == "expr_as"
                for argument in _arguments(text, code, call.start)[1:]
                for alias in ORM_STRING.findall(text[slice(*argument)])
            }
            for call in query.calls:
                produced.update(re.findall(r"\bAS\s+(\w+)", text[call.start:call.end], re.IGNORECASE))
            # A subquery returns no row to the program.
            named = query.start >= covered and any(misnamed.get(table) for table in tables.values())
            returned = _orm_result_reads(query, text, code) if named else []
            reads = [(at, None, column) for at, column in returned if column not in produced]
            for at, qualifier, column in [*_orm_column_references(query, text, code), *reads]:
                if found := wrong(qualifier, column):
                    line = text.count("\n", 0, at) + 1
                    errors.append(
                        f'{name}:{line}: "{column}" is the Rust field; the column of "{found[0]}" is "{found[1]}". '
                        "Use Model::objects() with typed field accessors, or the column name."
                    )

            if query.start < covered:
                continue
            covered = query.end
            if primary not in columns or any(call.name in ORM_COMPLEX_METHODS for call in query.calls):
                continue
            if any(ORM_COMPLEX_ARGUMENT.search(code, call.start, call.end) for call in query.calls):
                continue
            line = code.count("\n", 0, query.start) + 1
            statement = code.count("\n", 0, max(code.rfind(edge, 0, query.start) for edge in ";{}") + 1)
            if any(ORM_EXCEPTION_COMMENT.search(above) for above in lines[statement:line]):
                continue
            simple.setdefault(name, []).append((line, query.kind, primary, _orm_identity(query, text, code)))
    return errors, simple


def orm_query_baseline(root):
    """The simple queries of `root` as the baseline records them."""
    return {
        name: dict(sorted(collections.Counter(identity for *_, identity in hits).items()))
        for name, hits in sorted(_scan_orm_queries(root)[1].items())
    }


def write_orm_query_baseline(root):
    """Record the simple queries of `root`. Queries may go or move to another file, not appear."""
    path, found = root / ORM_QUERY_BASELINE, orm_query_baseline(root)
    if path.is_file():
        totals = [collections.Counter(), collections.Counter()]
        for total, files in zip(totals, (json.loads(path.read_text()), found)):
            for identities in files.values():
                total.update(identities)
        if totals[1] - totals[0]:
            return False
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(found, indent=2) + "\n")
    return True


def check_orm_queries(root):
    """New single-table statements use `Model::objects()`, and a builder names real columns (#2066).

    The baseline pins each older query by what it says. Replacing one, or
    adding another, needs `Model::objects()` or a stated exception.
    """
    path = root / ORM_QUERY_BASELINE
    baseline = json.loads(path.read_text()) if path.is_file() else {}
    errors, simple = _scan_orm_queries(root)
    for name, hits in simple.items():
        allowed = collections.Counter(baseline.get(name, {}))
        for line, kind, table, identity in hits:
            if allowed[identity]:
                allowed[identity] -= 1
                continue
            errors.append(
                f'{name}:{line}: use Model::objects() instead of Query::{kind}() on the modeled table "{table}"; '
                "if it cannot express this query, say why in `// orm-query-exception: <reason>` (AGENTS.md); "
                "after moving an older query to another file, run `static_checks.py orm-queries --write-baseline`"
            )
    return errors


# The queries of a Run's read check. The Preview gateway runs it for every
# request, under a database role that reads only what it is granted (#2748).
PREVIEW_READ_CHECK = (
    "server/src/apps/collections/aidash_audit.rs",
    "server/src/apps/identity/repositories/execution_settings.rs",
    "server/src/apps/identity/repositories/visibility.rs",
    "server/src/apps/identity/repositories/visibility",
    "server/src/apps/identity/services/access.rs",
    "server/src/apps/identity/services/access",
    "server/src/apps/identity/services/resources.rs",
    "server/src/apps/identity/services/run_inputs.rs",
    "server/src/apps/identity/services/visibility.rs",
)
# Named in those files by code that no gateway request reaches.
PREVIEW_READ_CHECK_EXEMPT = {
    "app_read_audit": "written when an App reads data",
    "marketplace_audiences": "read for the event page",
    "marketplace_installations": "batch of a page of Runs",
    "marketplace_revisions": "batch of a page of Runs",
}


def _preview_read_check_errors(root, grants, sql):
    """The tables that the read check names and `aidash_preview` cannot read."""
    granted = {
        table
        for relations in re.findall(
            r"\('aidash_preview',\s*'SELECT\b[^']*',\s*ARRAY\s*\[([^\]]*)\]", sql
        )
        for table in re.findall(r"'([a-z0-9_]+)'", relations)
    }
    # The Tenant's columns are classified on their own below.
    granted.add("tenants")
    models = {
        struct: table
        for path in (root / "server/src/apps").rglob("*.rs")
        if "table_name" in (raw := path.read_text())
        for struct, (table, _) in _orm_models([(str(path), raw, *_scan_rust_lex(raw))]).items()
    }
    tables, errors = set(models.values()), []
    for source in PREVIEW_READ_CHECK:
        for path in (root / source).rglob("*.rs") if (root / source).is_dir() else [root / source]:
            if not path.is_file() or "tests" in path.name or any("tests" in p for p in path.parts):
                continue
            text, _ = _scan_rust_lex(path.read_text())
            named = set(re.findall(r'"([a-z0-9_]+)"', text)) & tables
            named |= {
                models[name]
                for name in re.findall(r"\b([A-Z]\w+)::(?:objects|table_name|field_)", text)
                if name in models
            }
            errors.extend(
                f"{path.relative_to(root)}: the read check names `{table}`, which `{grants}` "
                "does not let `aidash_preview` read"
                for table in sorted(named - granted - set(PREVIEW_READ_CHECK_EXEMPT))
            )
    return errors


def check_gateway_grants(root):
    """Classify every Tenant ORM field before workers load the full model (#2285).

    gateway_row_locks checks the migrated schema and effective role privileges.
    """
    model = "server/src/apps/identity/models/tenants.rs"
    grants = "deploy/postgres/gateway-grants.sql"
    raw = (root / model).read_text()
    models = _orm_models([(model, raw, *_scan_rust_lex(raw))])
    table, fields = models.get("Tenant", (None, {}))
    if table != "tenants" or not fields:
        return [f"{model}: cannot determine the Tenant projection"]
    sql = re.sub(r"--[^\n]*", "", (root / grants).read_text())
    policy = re.search(r"VALUES\s+([^;]+?)\)\s+AS tenant_columns\b", sql, re.I)
    if not policy:
        return [f"{grants}: missing tenant_columns classification"]
    columns = re.findall(r"\(\s*'([a-z0-9_]+)'\s*,\s*(?:true|false)\s*\)", policy[1], re.I)
    errors = []
    if "home_cell" in fields.values() or "home_cell" in columns:
        errors.append(f"{grants}: home_cell must stay server-only")
    if len(columns) != len(set(columns)):
        errors.append(f"{grants}: duplicate Tenant column classification")
    for name in sorted(set(fields.values()) ^ set(columns)):
        errors.append(f"{grants}: Tenant projection and column policy disagree on {name}")
    return errors + _preview_read_check_errors(root, grants, sql)


def _brace_block(lexed, start_brace):
    """Return slice inside balanced `{ ... }` starting at `start_brace`, or None."""
    if start_brace < 0 or start_brace >= len(lexed) or lexed[start_brace] != "{":
        return None
    depth = 0
    for idx in range(start_brace, len(lexed)):
        ch = lexed[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return lexed[start_brace + 1 : idx]
    return None


def _extract_async_fns(block):
    return set(re.findall(r"\basync\s+fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*[<(]", block))


def check_egress_scope_forwarding(root):
    """Every EgressScopes and Meter method must be forwarded by its own-task wrapper.

    DurableScopes and ScopedMeter delegate every method onto an isolated Tokio task
    (ADR 0234). Because EgressScopes and Meter carry default methods for test mocks,
    omitting one silently routes production gateway calls to the deny-all default.
    """
    trait_path = "crates/aidash-application/src/egress.rs"
    own_task_path = "server/src/apps/execution/repositories/scope_egress/own_task.rs"
    scope_egress_path = "server/src/apps/execution/repositories/scope_egress.rs"
    errors = []

    def body_of(rel_path, header_re, label):
        path = root / rel_path
        if not path.exists():
            errors.append(f"{rel_path}: missing file for {label}")
            return None
        _, lexed = _scan_rust_lex(path.read_text())
        match = re.search(header_re, lexed)
        if not match:
            errors.append(f"{rel_path}: missing `{label}`")
            return None
        brace = lexed.find("{", match.end() - 1)
        body = _brace_block(lexed, brace)
        if body is None:
            errors.append(f"{rel_path}: unbalanced braces in `{label}`")
        return body

    pairs = [
        (
            r"\bpub\s+trait\s+EgressScopes\b[^{]*\{",
            "pub trait EgressScopes",
            [
                (own_task_path, r"\bimpl\s+EgressScopes\s+for\s+DurableScopes\s*\{", "impl EgressScopes for DurableScopes"),
                (scope_egress_path, r"\bimpl\s+EgressScopes\s+for\s+CallerTask\s*\{", "impl EgressScopes for CallerTask"),
            ],
        ),
        (
            r"\bpub\s+trait\s+Meter\b[^{]*\{",
            "pub trait Meter",
            [
                (scope_egress_path, r"\bimpl\s+Meter\s+for\s+ScopedMeter\s*\{", "impl Meter for ScopedMeter"),
            ],
        ),
    ]
    for trait_re, trait_label, impls in pairs:
        trait_body = body_of(trait_path, trait_re, trait_label)
        if trait_body is None:
            continue
        expected = _extract_async_fns(trait_body)
        if not expected:
            errors.append(f"{trait_path}: found no async methods in `{trait_label}`")
            continue
        for impl_path, impl_re, impl_label in impls:
            impl_body = body_of(impl_path, impl_re, impl_label)
            if impl_body is None:
                continue
            missing = sorted(expected - _extract_async_fns(impl_body))
            for method in missing:
                errors.append(
                    f"{impl_path}: `{impl_label}` omits `{method}`; forward it explicitly "
                    f"instead of inheriting `{trait_label}`'s default"
                )
    return errors


def check_graphql_serial_resolvers(root):
    """App API GraphQL resolvers must not open concurrent DB transactions on one task (#1853).

    QueryRoot must use `#[Object(serial)]` so multi-alias queries execute sequentially,
    and every async method inside a `#[ComplexObject]` impl must hold the request mutex directly or through GraphqlContext.turn
    so list-element fan-out cannot overlap database transactions on the same Tokio task.
    """
    rel_path = "server/src/apps/collections/graphql.rs"
    path = root / rel_path
    if not path.exists():
        return [f"{rel_path}: missing GraphQL schema file"]
    _, lexed = _scan_rust_lex(path.read_text())
    errors = []
    if not re.search(r"#\[\s*Object\s*\(\s*[^]]*\bserial\b[^]]*\)\s*\]\s*impl\s+QueryRoot\b", lexed):
        errors.append(
            f"{rel_path}: `impl QueryRoot` must use `#[Object(serial)]` so multi-alias queries "
            "cannot nest database transactions on one Tokio task (#1853)"
        )
    has_serial_turn = False
    for ctx_match in re.finditer(r"\bimpl\s+GraphqlContext\s*\{", lexed):
        ctx_body = _brace_block(lexed, ctx_match.end() - 1)
        if ctx_body and re.search(
            r"\basync\s+fn\s+turn\b[^{]*\{\s*let\s+(?!_\b)\w+\s*=\s*"
            r"self\s*\.\s*turn\s*\.\s*lock\s*\(\s*\)\s*\.\s*await\s*;",
            ctx_body,
        ):
            has_serial_turn = True
            break
    for match in re.finditer(r"#\[\s*ComplexObject(?:\s*\([^]]*\))?\s*\]\s*impl\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{", lexed):
        struct_name = match.group(1)
        body = _brace_block(lexed, match.end() - 1)
        if body is None:
            errors.append(f"{rel_path}: unbalanced braces in `#[ComplexObject] impl {struct_name}`")
            continue
        for fn_match in re.finditer(r"\basync\s+fn\s+([A-Za-z_][A-Za-z0-9_]*)\b", body):
            fn_name = fn_match.group(1)
            brace = body.find("{", fn_match.end())
            fn_body = _brace_block(body, brace)
            if fn_body is None:
                continue
            uses_serial_lock = re.search(r"\bdb_serial\s*\.\s*lock\s*\(\s*\)\s*\.\s*await", fn_body)
            uses_serial_turn = has_serial_turn and re.match(
                r"\s*ctx\s*\.\s*data\s*::\s*<\s*GraphqlContext\s*>\s*\(\s*\)\s*\?"
                r"\s*\.\s*turn\s*\(\s*async\s*\|",
                fn_body,
            )
            if not (uses_serial_lock or uses_serial_turn):
                errors.append(
                    f"{rel_path}: `#[ComplexObject] impl {struct_name}::{fn_name}` must serialize "
                    "database I/O with the request lock or GraphqlContext.turn (#1853)"
                )
    return errors


def check_browser_evidence_mapping(root):
    """Every browser journey in core-capabilities-evidence.json must match a Playwright test title."""
    rel_path = "docs/operations/core-capabilities-evidence.json"
    path = root / rel_path
    if not path.exists():
        return [f"{rel_path}: missing core capabilities evidence mapping"]
    try:
        mapping = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as exc:
        return [f"{rel_path}: invalid JSON ({exc})"]
    entries = mapping.get("browser_tests")
    if not isinstance(entries, list) or not entries:
        return [f"{rel_path}: expected non-empty browser_tests list"]
    errors = []
    source_cache = {}
    for entry in entries:
        name = entry.get("name") if isinstance(entry, dict) else None
        source = entry.get("source") if isinstance(entry, dict) else None
        if not isinstance(name, str) or not name or not isinstance(source, str) or not source:
            errors.append(f"{rel_path}: malformed browser_tests entry {entry!r}")
            continue
        source_path = root / source
        if source not in source_cache:
            if not source_path.is_file():
                source_cache[source] = None
            else:
                source_cache[source] = source_path.read_text()
        content = source_cache[source]
        if content is None:
            errors.append(f"{rel_path}: browser_tests source {source!r} does not exist")
            continue
        double_lit = json.dumps(name)
        single_lit = "'" + name.replace("\\", "\\\\").replace("'", "\\'") + "'"
        pattern = re.compile(
            r"\btest(?:\.[A-Za-z_]+)?\(\s*(?:"
            + re.escape(double_lit)
            + r"|"
            + re.escape(single_lit)
            + r")\s*,"
        )
        if not pattern.search(content):
            errors.append(
                f"{rel_path}: browser_tests entry {name!r} has no matching Playwright `test(...)` "
                f"in {source}; update the mapping when renaming or removing a browser journey"
            )
    return errors


CHECKS = {
    "browser-evidence": check_browser_evidence_mapping,
    "gateway-grants": check_gateway_grants,
    "run-lifecycle-writes": check_run_lifecycle_writes,
    "tier2-protocols": check_tier2_protocols,
    "side-effect-states": check_side_effect_states,
    "egress-scope-forwarding": check_egress_scope_forwarding,
    "graphql-serial-resolvers": check_graphql_serial_resolvers,
    "da-revocation": check_da_revocation,
    "lent-lease": check_lent_lease,
    "step-lease": check_step_lease,
    "lock-order": check_lock_order,
    "runtime-table-dml": check_runtime_tables,
    "purge-settlement-exclusion": check_purge_settlement_exclusion,
    "run-fsm-guards": check_run_fsm_guards,
    "journal-outer-edges": check_journal_outer_edges,
    "task-wait-entry": check_task_wait_entry,
    "no-completion-message-retry": check_no_completion_message_retry,
    "boundary-mapper-wildcards": check_boundary_mapper_wildcards,
    "boundary-mapper-causes": check_boundary_mapper_causes,
    "interventions": check_interventions,
    "wait-resolvers": check_wait_resolvers,
    "auxiliary-audit": check_auxiliary_audit,
    "event-writers": check_event_writers,
    "lock-waits": check_lock_waits,
    "transient-retries": check_transient_retries,
    "transaction-ownership": check_transaction_ownership,
    "fixture-openers": check_fixture_openers,
    "one-root-per-task": check_one_root_per_task,
    "outside-tx-roots": check_outside_tx_roots,
    "held-blob-io": check_held_blob_io,
    "outside-deadlines": check_outside_deadlines,
    "service-loops": check_service_loops,
    "no-access-suspend": check_no_access_suspend,
    "drive-index-single-send": check_drive_index_single_send_sole_callers,
    "conductor-queue-writes": check_conductor_queue_writes,
    "conductor-task-sql": check_conductor_task_sql,
    "conductor-effect-applier": check_conductor_effect_applier,
    "conductor-entry-points": check_conductor_entry_points,
    "run-input-admission": check_run_input_admission,
    "host-receipt-continuations": check_host_receipt_continuations,
    "work-queue-request-intake": check_work_queue_request_intake,
    "journal-replay": check_journal_replay,
    "provenance-projection": check_provenance_projection,
    "message-publish": check_message_publish,
    "run-input-writes": check_run_input_writes,
    "old-visibility-calls": check_old_visibility_calls,
    "work-queue-audiences": check_work_queue_audiences,
    "external-agent-tokens": check_external_agent_tokens,
    "runner-codes": check_runner_codes,
    "runner-refusals": check_runner_refusals,
    "observation-kinds": check_observation_kinds,
    "runner-task-pod-state": check_runner_task_pod_state,
    "runner-routes": check_runner_routes,
    "lifecycle-seam": check_lifecycle_seam,
    "runner-outside-locks": check_runner_outside_locks,
    "task-isolation": check_task_isolation,
    "blocking-io": check_blocking_io,
    "runner-identity": check_runner_identity,
    "runner-proof-boundary": check_runner_proof_boundary,
    "shared-manifests": check_shared_manifests,
    "cargo-locks": check_cargo_locks,
    "runner-docker-manifests": check_runner_docker_manifests,
    "runner-image-sources": check_runner_image_sources,
    "server-image-apps": check_server_image_apps,
    "runner-python-imports": check_runner_python_imports,
    "runner-fixtures": check_runner_fixtures,
    "flattened-errors": check_flattened_errors,
    "agent-results": check_agent_results,
    "insert-values": check_insert_values,
    "terminal-writes": check_terminal_writes,
    "migrations": check_migrations,
    "adr-numbers": check_adr_numbers,
    "boundaries": check_boundaries,
    "model-fields": check_model_fields,
    "orm-queries": check_orm_queries,
    "mod-rs": check_mod_rs,
    "route-middleware": check_route_middleware,
    "clippy-alignment": check_clippy_alignment,
    "markers": check_markers,
    "tenant-apps": check_tenant_apps,
    "registry-policies": check_registry_policies,
    "script-descriptor": check_script_descriptor,
}


def run_check(name, root):
    # Two pinned literals can fail for one reason. Report each message once.
    return list(dict.fromkeys(CHECKS[name](root)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("check", nargs="?", default="all", choices=["all", *CHECKS])
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    parser.add_argument(
        "--write-baseline", action="store_true", help="record removed and moved queries before `orm-queries` runs"
    )
    parser.add_argument("--jobs", type=int, default=1, help="maximum number of concurrent checks")
    args = parser.parse_args(argv)
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.write_baseline and not write_orm_query_baseline(args.root.resolve()):
        print("the baseline does not take new queries")
    names = list(CHECKS) if args.check == "all" else [args.check]
    root = args.root.resolve()
    if args.jobs == 1:
        results = map(run_check, names, repeat(root))
    else:
        # Preserve the serial diagnostic order, including when several checks fail.
        with ProcessPoolExecutor(max_workers=min(args.jobs, len(names))) as pool:
            results = pool.map(run_check, names, repeat(root))
    failed = False
    for name, errors in zip(names, results, strict=True):
        print(f"{'FAIL' if errors else 'ok  '} {name}")
        for error in errors:
            print(f"  {error}")
        failed |= bool(errors)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
