#!/usr/bin/env python3
"""Static checks that need no build and no database (#1200).

Each check turns a correction agents kept needing into a rule CI enforces.
The first CI job (`scope`) runs `all` before any heavy job starts, so a
failure here stops the run within seconds.

Usage: python3 scripts/static_checks.py [all|journal-replay|auxiliary-audit|event-writers|lock-waits|transaction-ownership|conductor-queue-writes|conductor-task-sql|conductor-effect-applier|provenance-projection|message-publish|run-input-writes|old-visibility-calls|work-queue-audiences|runner-codes|runner-refusals|runner-identity|runner-proof-boundary|shared-manifests|runner-docker-manifests|runner-image-sources|runner-python-imports|runner-fixtures|observation-kinds|runner-task-pod-state|runner-routes|lifecycle-seam|runner-outside-locks|flattened-errors|migrations|boundaries|model-fields|mod-rs|route-middleware|clippy-alignment|markers] [--root DIR]
"""

import argparse
import ast
import fnmatch
import json
import pathlib
import re
import subprocess
import sys
import tomllib
from http import HTTPStatus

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
    errors += check_migrations_test(root, graph, by_app)
    errors += check_tenant_references(root)
    errors += check_migration_sql_comments(root)
    errors += check_migration_sources_are_literal(root)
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
    """Compares the literals the migrations test pins with the files."""
    path = root / MIGRATIONS_TEST
    if not path.exists():
        return []
    text, errors = path.read_text(), []
    for app, name in re.findall(r'assert_eq!\(head\("(\w+)"\),\s*\["([^"]+)"\]\);', text):
        actual = by_app.get(app, [])
        if actual != [name]:
            errors.append(f'{MIGRATIONS_TEST}: head("{app}") pins {name}, but the files give {", ".join(actual)}')
    state_only = sum(1 for _, flag in graph.values() if flag)
    counts = re.findall(r"\.filter\(\|migration\| migration\.state_only\)\s*\.count\(\),\s*(\d+)\s*\)", text)
    for count in counts:
        if int(count) != state_only:
            errors.append(
                f"{MIGRATIONS_TEST}: pins {count} state-only migrations, but {state_only} files call "
                ".state_only(true). Both sides of a merge may have raised the same number."
            )
    probe = re.search(r'get_migration\("execution",\s*"(\d{4})_policy_probe"\)', text)
    execution = by_app.get("execution", [])
    if probe and len(execution) == 1:
        expected = f"{int(execution[0][:4]) + 1:04d}"
        if probe.group(1) != expected:
            errors.append(
                f"{MIGRATIONS_TEST}: the policy probe is {probe.group(1)}_policy_probe; after "
                f"execution/{execution[0]} it must be {expected}_policy_probe"
            )
        parent = re.search(
            r'"execution"\.to_owned\(\),\s*"([^"]+)"\.to_owned\(\)', text[probe.end() : probe.end() + 400]
        )
        if parent and parent.group(1) != execution[0]:
            errors.append(
                f"{MIGRATIONS_TEST}: the policy probe depends on {parent.group(1)}; it must depend on "
                f"the execution head {execution[0]}"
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
RUNNER_REFUSAL_EXEMPT = ("refusal.rs", "base_transfer.rs")
RUNNER_REFUSAL_STATUS = re.compile(r"(?:(\w+)\(\s*)?(?<!\w)StatusCode::([A-Z_]+)\b")
RUNNER_REFUSAL_BUILDERS = {"refusal", "new", "access_refused"}
# Python and `http` name some 4xx differently, so whatever is not one of these is an error.
SUCCESS_STATUSES = {status.name for status in HTTPStatus if status < 400}


def check_runner_refusals(root):
    """A Runner 4xx or 5xx is a refusal with a code; the server reads nothing else (#2197)."""
    exempt = {f"{RUNNER_SOURCES}/{name}" for name in RUNNER_REFUSAL_EXEMPT}
    return [
        f"{name}:{code.count(chr(10), 0, match.start()) + 1}: "
        f"answer {match[2]} through refusal(status, code, message), so that the server can read why"
        for name, _, code in _runner_production_sources(root) if name not in exempt
        for match in RUNNER_REFUSAL_STATUS.finditer(code)
        if match[2] not in SUCCESS_STATUSES and match[1] not in RUNNER_REFUSAL_BUILDERS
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


# Route families with typed handlers (#2119). A family never goes back to the
# untyped `ControlPlane::dispatch`; add each one here when its routes move.
RUNNER_TYPED_ROUTES = (
    "/v3/task-pods/", "/v3/task-pool/", "/v2/storage-capacity", "/v2/capacity-metrics", "/v2/allocations",
    "/v2/document-jobs", "/v2/journal-eval/", "/v3/spaces/", "/v3/legacy-spaces/",
    "/v3/tasks/", "/v3/external-agent-jobs", "/v2/pods/",
)
AXUM_ROUTE = re.compile(r"\.\s*(route|nest|nest_service|route_service)\s*\(")
AXUM_METHOD = re.compile(r"\b(any|get|post|put|patch|delete|head|options|trace|connect)\s*\(")
METHOD_FILTER = re.compile(r"\bMethodFilter::(\w+)")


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


def _route_methods(code, handler):
    """The methods a method router serves, and the source that names its handler."""
    if re.match(r"on\s*\(", handler):
        filters = METHOD_FILTER.findall(handler)
        if not filters:
            argument = re.match(r"on\s*\(\s*(\w+)", handler)
            filters = METHOD_FILTER.findall(_definition(code, argument[1])) if argument else []
        return {name.lower() for name in filters}, handler
    methods, at = set(), 0
    while found := AXUM_METHOD.search(handler, at):
        methods.add(found[1])
        at = _bracketed(handler, found.end() - 1)[0]
    helper = re.match(r"(\w+)\s*!?\s*\(", handler)
    if helper and not AXUM_METHOD.match(handler):
        # A helper such as `task_call!(stop)` names the method in its definition.
        definition = _definition(code, helper[1])
        found = AXUM_METHOD.search(definition)
        return ({found[1]} if found else set()), handler + definition
    return methods, handler


def check_runner_routes(root):
    """The Runner registers each method and path once, and typed families stay typed (#2119).

    axum merges `any` with a specific method on one path without a word, so a
    second registration replaced the 6 MiB body limit of /v2/document-jobs."""
    errors, served = [], {}
    typed = [re.sub(r"\{\w+\}", "{}", prefix).rstrip("/") for prefix in RUNNER_TYPED_ROUTES]
    for name, text, code in _runner_production_sources(root):
        for match in AXUM_ROUTE.finditer(code):
            where = f"{name}:{code.count(chr(10), 0, match.start()) + 1}"
            end, commas = _bracketed(code, match.end() - 1)
            paths = _route_paths(text, code, match.end(), commas[0]) if commas else []
            methods, handler = _route_methods(code, code[commas[0] + 1:end].strip()) if commas else (set(), "")
            if match[1] != "route" or not paths or not methods:
                errors.append(f"{where}: register with .route(\"/path\", method(handler)), so this check can read it")
                continue
            for path in paths:
                shape = re.sub(r"\{\w+\}", "{}", path)
                if re.search(r"\bdispatch\b", handler) and any(
                    shape == prefix or shape.startswith(f"{prefix}/") for prefix in typed
                ):
                    errors.append(f"{where}: {path} has a typed handler; do not route it through dispatch (#2119)")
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
    f"{PODS}/stint.rs": ("pending", "pending_for", "park_pending"),
    f"{PODS}/fold.rs": ("complete_pending", "complete_locked", "locked_source"),
    f"{PODS}/bases.rs": ("lock_content", "register_content_with", "collect_versions"),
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
    r"\b(begin_under_lease|begin_audit|begin_in_cell|atomic_in_cell|serializable_in_cell|in_other_cell|commit_read_membership)\s*\("
)
# One protocol per owner. Keep independently committed audit and lease
# checkouts out of arbitrary application repositories.
PROTOCOLS = {
    "identity/services/access/auxiliary.rs": {"commit_batch": {"begin_audit"}},
    "identity/services/access.rs": {
        "under_lease_on": {"begin_under_lease"},
        "commit_read_membership": {"begin_audit"},
        "complete": {"begin_audit"},
    },
    "identity/repositories/visibility/journals.rs": {
        "record_sources": {"commit_read_membership"},
        "record_registry_reads": {"commit_read_membership"},
    },
    "execution/repositories/context_journal.rs": {"export": {"commit_read_membership"}},
    "identity/services/identity.rs": {"lock_on_copy": {"begin_in_cell", "in_other_cell"}},
    "identity/services/credential_cells.rs": {
        "on_owner": {"atomic_in_cell"},
        "lock_maximum_placement": {"begin_in_cell"},
        "prepare_maximum": {"begin_in_cell"},
        "issuer": {"begin_in_cell"},
        "remote_credential": {"atomic_in_cell"},
        "page": {"atomic_in_cell"},
    },
    "identity/models/tenant_administration/credentials.rs": {"revoke_credential": {"atomic_in_cell"}},
    "identity/services/node_purge/copy.rs": {"check": {"serializable_in_cell", "begin_in_cell"}},
    "identity/services/node_purge/copy/shared.rs": {"refresh": {"serializable_in_cell"}},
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
RUNNER_PARAM_TYPES = re.compile(r"\b(?:RunnerTransport|RunnerHttp|Snapshot)\b")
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


def _blank_preserving_newlines(chunk):
    return "".join("\n" if ch == "\n" else " " for ch in chunk)


def _scan_rust_lex(source):
    """Return equal-length (with_strings, without_strings) with comments stripped."""
    with_strings = []
    without_strings = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            j = i + 2
            while j < n and source[j] != "\n":
                j += 1
            blank = _blank_preserving_newlines(source[i:j])
            with_strings.append(blank)
            without_strings.append(blank)
            i = j
            continue
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if source[j : j + 2] == "/*":
                    depth += 1
                    j += 2
                elif source[j : j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank = _blank_preserving_newlines(source[i:j])
            with_strings.append(blank)
            without_strings.append(blank)
            i = j
            continue
        # Raw strings r#"..."# / br#"..."#
        raw_match = None
        if ch == "r" or (ch == "b" and i + 1 < n and source[i + 1] == "r"):
            k = i + (2 if ch == "b" else 1)
            hashes = 0
            while k < n and source[k] == "#":
                hashes += 1
                k += 1
            if k < n and source[k] == '"':
                closing = '"' + ("#" * hashes)
                end = source.find(closing, k + 1)
                j = n if end == -1 else end + len(closing)
                raw_match = source[i:j]
                with_strings.append(raw_match)
                without_strings.append(_blank_preserving_newlines(raw_match))
                i = j
                continue
        if ch == '"':
            j = i + 1
            while j < n:
                if source[j] == "\\" and j + 1 < n:
                    j += 2
                elif source[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            lit = source[i:j]
            with_strings.append(lit)
            without_strings.append(_blank_preserving_newlines(lit))
            i = j
            continue
        if ch == "'":
            # Distinguish char literals ('a', '\n', '\x7f', '\'') from lifetimes ('a).
            if i + 1 < n and source[i + 1] == "\\":
                j = i + 2
                while j < n and source[j] != "'" and source[j] != "\n":
                    if source[j] == "\\" and j + 1 < n:
                        j += 2
                    else:
                        j += 1
                if j < n and source[j] == "'":
                    j += 1
                    lit = source[i:j]
                    with_strings.append(lit)
                    without_strings.append(_blank_preserving_newlines(lit))
                    i = j
                    continue
            elif i + 2 < n and source[i + 2] == "'" and source[i + 1] != "\n":
                lit = source[i : i + 3]
                with_strings.append(lit)
                without_strings.append(_blank_preserving_newlines(lit))
                i += 3
                continue
        with_strings.append(ch)
        without_strings.append(ch)
        i += 1
    return "".join(with_strings), "".join(without_strings)


def _strip_test_items(with_strings, without_strings):
    """Mask #[cfg(test)], #[test], and #[...::test] items while keeping offsets aligned."""
    ws = list(with_strings)
    wo = list(without_strings)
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
        for idx in range(m.start(), end):
            if ws[idx] != "\n":
                ws[idx] = " "
            if wo[idx] != "\n":
                wo[idx] = " "
        i = end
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
            if not (RUNNER_CALL_TOKENS.search(raw) or RUNNER_PARAM_TYPES.search(raw)):
                continue
            with_strings, without_strings = _strip_test_items(*_scan_rust_lex(raw))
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
    return "tests" in parts[:-1] or parts[-1] == "tests.rs" or parts[-1].endswith("_tests.rs")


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
)
RUN_INPUT_MODELS = {
    "AuthorizationRunRead": "authorization_run_reads",
    "AuthorizationRunOutput": "authorization_run_outputs",
    "AuthorizationRunInput": "authorization_run_inputs",
    "AuthorizationPublication": "authorization_publications",
}
RUN_INPUTS_WRITER = "server/src/apps/identity/services/run_inputs.rs"
READ_DEPENDENCIES = "server/src/apps/identity/models/read_dependencies.rs"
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
    """Only run_inputs.rs writes publications, run inputs, and run outputs; read_dependencies.rs writes reads only (ADR 0221)."""
    errors = []
    for rel, path in rust_files_under(root, "server/src"):
        if rel == RUN_INPUTS_WRITER or is_test_rs(rel):
            continue
        allowed_tables = {"authorization_run_reads"} if rel == READ_DEPENDENCIES else set()
        cleaned = strip_cfg_test_items(strip_rust_comments(path.read_text()))
        for line, table in protected_inserts(cleaned):
            if table in RUN_INPUT_TABLES and table not in allowed_tables:
                errors.append(
                    f"{rel}:{line}: do not insert into {table} outside {RUN_INPUTS_WRITER} (ADR 0221)"
                )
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
    "server/src/apps/execution/repositories/worker.rs": 1,
    "server/src/apps/identity/repositories/secret_store.rs": 1,
    "server/src/apps/identity/services/execution/conductor.rs": 1,
    "server/src/apps/identity/services/execution/conductor/settlement.rs": 1,
    "server/src/apps/identity/services/execution/conductor/work_queues.rs": 1,
    "server/src/apps/identity/services/execution/conductor/work_queues/judge.rs": 2,
    "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs": 4,
    "server/src/apps/identity/services/execution/conductor/work_queues/receiver_contention.rs": 2,
    "server/src/apps/knowledge/repositories/engine_jobs.rs": 1,
    "server/src/apps/knowledge/repositories/engine_jobs/managed.rs": 2,
    "server/src/apps/knowledge/repositories/memory_reads.rs": 1,
    "server/src/apps/knowledge/repositories/purge.rs": 1,
    "server/src/apps/workspaces/services/duty_scripts.rs": 2,
    "server/src/bootstrap/migrations.rs": 1,
    "server/src/database/retry.rs": 1,
    "server/src/database/visibility.rs": 1,
    "server/src/error.rs": 3,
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
                if table not in statement and model not in statement and not (
                    handoff and name == writer and "REQUESTS" in statement
                ):
                    continue
                insert = re.search(r"\.into_table\s*\(|\binsert\s+into\b|\.create\w*\(", statement, re.I)
                change = re.search(r"Query::(?:update|delete)\(|\.table\(|\b(?:update|delete\s+from)\s+(?:public\.)?" + table +
                                   r"|\.(?:update|delete|save|on_conflict)\w*\(|\bon\s+conflict\b", statement, re.I)
                if (insert and name != owner) or (change and name != (writer if handoff else owner)):
                    errors.append(f"{name}: unauthorized write to {table} (ADR 0227)")
                if handoff and re.search(r"on[_ ]conflict|upsert", statement, re.I):
                    errors.append(f"{name}: Intervention handoff must never upsert")
                if not handoff and re.search(r"\.lock\(|select_for_update|\bfor\s+(?:no key )?(?:update|share)\b", statement, re.I):
                    errors.append(f"{name}: Intervention projections must use MVCC")
        if projection:
            for item in re.split(r"(?m)^(?=(?:pub(?:\([^)]*\))? )?(?:async )?fn )", source):
                if re.match(r".*fn (?:progress|member_details|plan_participants|batch_member_runs|has_intervention)\(", item):
                    if re.search(r"\.lock\(LockType|\.lock\(reinhardt|select_for_update|FOR (?:NO KEY )?(?:UPDATE|SHARE)|locked_run", item):
                        errors.append(f"{name}: Task Plan and Kanban progress must use MVCC")
        if name == writer:
            if re.search(r"control_in|interventions::transition|locked_run|task_protected", source):
                errors.append(f"{name}: Card delivery cannot control or lock the source Run")
            for statement in source.split(";"):
                if "task_executions" in statement and re.search(
                    r"\.lock\(|select_for_update|Query::(?:update|delete)|(?:update|delete from)\s+(?:public\.)?task_executions|\bfor\s+(?:no key )?(?:update|share)", statement, re.I
                ):
                    errors.append(f"{name}: use MVCC to read source Runs")
        if name == owner:
            projection = source.split("pub(crate) async fn protected(")[0]
            if re.search(r"\.lock\(|select_for_update|card_heads|run_inbox_heads|control_revision|current_timestamp", projection, re.I):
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


def check_wait_resolvers(root):
    """ADR 0231. Forbid diagnostic current_wait.detail gates and unauthorized direct PAUSED writes."""
    allowed_paused_writers = {
        "server/src/apps/execution/repositories/store.rs",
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
            if "task_executions" not in statement or not re.search(
                r"Query::update\s*\(|\bupdate\s+(?:public\.)?task_executions\b", statement, re.I
            ):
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


CHECKS = {
    "interventions": check_interventions,
    "wait-resolvers": check_wait_resolvers,
    "auxiliary-audit": check_auxiliary_audit,
    "event-writers": check_event_writers,
    "lock-waits": check_lock_waits,
    "transient-retries": check_transient_retries,
    "transaction-ownership": check_transaction_ownership,
    "conductor-queue-writes": check_conductor_queue_writes,
    "conductor-task-sql": check_conductor_task_sql,
    "conductor-effect-applier": check_conductor_effect_applier,


    "journal-replay": check_journal_replay,
    "provenance-projection": check_provenance_projection,
    "message-publish": check_message_publish,
    "run-input-writes": check_run_input_writes,
    "old-visibility-calls": check_old_visibility_calls,
    "work-queue-audiences": check_work_queue_audiences,
    "runner-codes": check_runner_codes,
    "runner-refusals": check_runner_refusals,
    "observation-kinds": check_observation_kinds,
    "runner-task-pod-state": check_runner_task_pod_state,
    "runner-routes": check_runner_routes,
    "lifecycle-seam": check_lifecycle_seam,
    "runner-outside-locks": check_runner_outside_locks,
    "runner-identity": check_runner_identity,
    "runner-proof-boundary": check_runner_proof_boundary,
    "shared-manifests": check_shared_manifests,
    "runner-docker-manifests": check_runner_docker_manifests,
    "runner-image-sources": check_runner_image_sources,
    "runner-python-imports": check_runner_python_imports,
    "runner-fixtures": check_runner_fixtures,
    "flattened-errors": check_flattened_errors,
    "migrations": check_migrations,
    "boundaries": check_boundaries,
    "model-fields": check_model_fields,
    "mod-rs": check_mod_rs,
    "route-middleware": check_route_middleware,
    "clippy-alignment": check_clippy_alignment,
    "markers": check_markers,
}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("check", nargs="?", default="all", choices=["all", *CHECKS])
    parser.add_argument("--root", type=pathlib.Path, default=ROOT)
    args = parser.parse_args(argv)
    names = list(CHECKS) if args.check == "all" else [args.check]
    failed = False
    for name in names:
        # Two pinned literals can fail for one reason; report each message once.
        errors = list(dict.fromkeys(CHECKS[name](args.root.resolve())))
        print(f"{'FAIL' if errors else 'ok  '} {name}")
        for error in errors:
            print(f"  {error}")
        failed |= bool(errors)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
