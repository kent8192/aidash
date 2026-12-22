#!/usr/bin/env python3
"""Static checks that need no build and no database (#1200).

Each check turns a correction agents kept needing into a rule CI enforces.
The first CI job (`scope`) runs `all` before any heavy job starts, so a
failure here stops the run within seconds.

Usage: python3 scripts/static_checks.py [all|journal-replay|auxiliary-audit|event-writers|lock-waits|transaction-ownership|outside-tx-roots|conductor-queue-writes|conductor-task-sql|conductor-effect-applier|provenance-projection|message-publish|run-input-writes|old-visibility-calls|work-queue-audiences|runner-codes|runner-identity|observation-kinds|runner-task-pod-state|lifecycle-seam|runner-outside-locks|task-isolation|blocking-io|flattened-errors|migrations|boundaries|model-fields|mod-rs|route-middleware|clippy-alignment|markers] [--root DIR]
"""

import argparse
import ast
import collections
import json
import pathlib
import re
import subprocess
import sys
import tomllib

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


def dependencies_of(manifest):
    """Every package a manifest names, across normal, dev, build and target tables."""
    data = tomllib.loads(manifest.read_text())
    tables = [data.get(kind, {}) for kind in ("dependencies", "dev-dependencies", "build-dependencies")]
    for target in data.get("target", {}).values():
        tables += [target.get(kind, {}) for kind in ("dependencies", "dev-dependencies", "build-dependencies")]
    names = set()
    for table in tables:
        for key, spec in table.items():
            names.add(spec.get("package", key) if isinstance(spec, dict) else key)
    return data.get("package", {}).get("name"), names


def forbidden(package, banned):
    return package in banned or any(
        package == framework or package.startswith(framework + "-") for framework in FRAMEWORKS
    )


def check_boundaries(root):
    graph = {}
    for manifest in [*sorted((root / "crates").glob("*/Cargo.toml")), root / "server" / "Cargo.toml"]:
        if manifest.exists():
            name, names = dependencies_of(manifest)
            graph[name] = names
    errors = []
    for crate, banned in FORBIDDEN.items():
        # Walk the workspace crates this one reaches, so a path through
        # another workspace crate counts too.
        stack, seen = [(crate, [crate])], {crate}
        while stack:
            current, path = stack.pop()
            for dependency in sorted(graph.get(current, ())):
                if forbidden(dependency, banned):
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
    """Every literal Runner refusal must hit an exhaustively classified Rust variant."""
    contract = root / "crates/aidash-application/src/ports/capabilities/execution_pod.rs"
    known = set(re.findall(r'"([a-z_0-9]+)"\s*=> Self::', contract.read_text()))
    errors = []
    for path in sorted((root / "runner").glob("*.py")):
        if path.name.startswith("test"):
            continue
        for node in ast.walk(ast.parse(path.read_text())):
            if (isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                    and node.func.id in {"ExecutionPodError", "PodStartupWait"} and node.args
                    and isinstance(node.args[0], ast.Constant) and node.args[0].value not in known):
                errors.append(f"{path.relative_to(root)}:{node.lineno}: classify the Runner code {node.args[0].value!r}")
    return errors


OBSERVATIONS = "crates/aidash-domain/src/scratch/lifecycle/observation.rs"


def check_observation_kinds(root):
    """Every Runner observation kind has a row in the server's transition table (ADR 0217)."""
    source = (root / OBSERVATIONS).read_text()
    listed = re.search(r"OBSERVATION_KINDS: &\[&str\] = &\[(.*?)\];", source, re.S)
    known = set(re.findall(r'"([a-z_]+)"', listed.group(1))) if listed else set()
    errors = []
    for path in sorted((root / "runner").glob("*.py")):
        if path.name.startswith("test"):
            continue
        for node in ast.walk(ast.parse(path.read_text())):
            if (isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                    and node.func.id == "_observation" and node.args
                    and isinstance(node.args[0], ast.Constant) and node.args[0].value not in known):
                errors.append(
                    f"{path.relative_to(root)}:{node.lineno}: add the observation kind "
                    f"{node.args[0].value!r} to OBSERVATION_KINDS and the transition table in {OBSERVATIONS}"
                )
    return errors


# The Runner is stateless for Task Pods and Task Layers (ADR 0217): these files
# keep no placement, incarnation, claim, storage binding, purge record or
# waiting-release archive of their own. Kubernetes labels and the server do.
TASK_POD_FILES = ("runner/task_pods.py", "runner/task_layer.py", "runner/layer_checkpoint.py")
TASK_POD_STATE_FILES = {
    "placement.json", "incarnation", "claim.json", "storage.json", "execution-v2-spaces", "waiting-release",
}


def check_runner_task_pod_state(root):
    """The Runner journal holds operations only; no Task Pod or Task Layer state (ADR 0217)."""
    errors = []
    for name in TASK_POD_FILES:
        path = root / name
        if not path.is_file():
            continue
        for node in ast.walk(ast.parse(path.read_text())):
            if isinstance(node, ast.Constant) and node.value in TASK_POD_STATE_FILES:
                errors.append(
                    f"{name}:{node.lineno}: do not keep {node.value!r} in the Runner journal; report a Runner "
                    "observation or read the server's values and the Kubernetes labels (ADR 0217)"
                )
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
    # Checkpoint Tree materialization (ADR 0239 §3a): every transition goes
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


def check_runner_identity(root):
    """A Runner request digest must leave out the Run Credential (#1822).

    The server issues a new Run Credential for each send, so a resend after a
    lost reply differs only there. Hashing the whole request turned such a
    resend into `command_conflict` and a failed command. A function that
    reads `proxy_credential` from its request is checked; requests without
    one may still bind every field.
    """
    errors = []
    for path in sorted((root / "runner").glob("*.py")):
        if path.name.startswith("test"):
            continue
        for function in ast.walk(ast.parse(path.read_text())):
            if not isinstance(function, (ast.FunctionDef, ast.AsyncFunctionDef)) or not any(
                    isinstance(node, ast.Constant) and node.value == "proxy_credential" for node in ast.walk(function)):
                continue
            for digest in ast.walk(function):
                if not (isinstance(digest, ast.Call) and isinstance(digest.func, ast.Attribute)
                        and digest.func.attr.startswith("sha")):
                    continue
                for node in ast.walk(digest):
                    if (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                            and node.func.attr == "dumps" and node.args
                            and isinstance(node.args[0], ast.Name) and node.args[0].id == "request"):
                        errors.append(f"{path.relative_to(root)}:{node.lineno}: digest a command with "
                                      "request_identity(request); the Run Credential changes on every resend (#1822)")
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
    ("crates/aidash-application/src/task_group.rs", "run_child_body"): 1,
    ("server/src/database/provider_io.rs", "run_root"): 1,
}
OUTSIDE_TX_RUN_ROOT_REEXPORTS = {
    "server/src/database.rs": 1,
}
OUTSIDE_TX_RUN_ROOT_SITES = {}
OUTSIDE_TX_HINT_TOKENS = (
    "with_root",
    "run_root",
    "OutsideTx",
    "outside_tx",
    "provider_io",
    "aidash_application",
)
OUTSIDE_TX_WITH_ROOT = re.compile(r"(?:\br#)?\bwith_root\b")
OUTSIDE_TX_RUN_ROOT = re.compile(r"(?:\br#)?\brun_root\b")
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


def _function_spans(text):
    """Return [(name, start, end)] for every Rust fn item body in lex-cleaned text."""
    spans = []
    n = len(text)
    for match in RUST_FN_HEADER.finditer(text):
        paren = 0
        brace = None
        i = match.end()
        while i < n:
            ch = text[i]
            if ch == "(":
                paren += 1
            elif ch == ")":
                paren -= 1
            elif ch == "{" and paren <= 0:
                brace = i
                break
            elif ch == ";" and paren <= 0:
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
                    spans.append((match.group(1), brace, j + 1))
                    break
            j += 1
    return spans


def _enclosing_fn(spans, offset):
    best = None
    for name, start, end in spans:
        if start <= offset < end and (best is None or (end - start) < best[1]):
            best = (name, end - start)
    return best[0] if best else None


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

    for rel, path in rust_files_under(root, *_outside_tx_scan_roots(root)):
        if is_test_rs(rel):
            continue
        raw = path.read_text()
        if not (
            any(token in raw for token in OUTSIDE_TX_HINT_TOKENS)
            or ("database" in raw and "*" in raw and "use " in raw)
        ):
            continue
        _, clean = _strip_test_items(*_scan_rust_lex(raw))
        spans = _function_spans(clean)
        run_root_reexport_spans = []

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


TASK_ISOLATION_ALLOWLIST_FILE = "scripts/task_isolation_allowlist.json"
TASK_ISOLATION_KINDS = frozenset(
    {"mux", "raw-spawn", "outside-tx-root", "independent-root", "tx-owner"}
)
TASK_ISOLATION_PREFILTER = re.compile(
    r"select|join|FuturesUnordered|FuturesOrdered|buffered|buffer_unordered"
    r"|for_each_concurrent|spawn|JoinSet|Handle|with_root|begin|serializable_in_cell|allow-same-task-mux"
)
TASK_MUX_RE = re.compile(
    r"\btokio\s*::\s*(?:select|join|try_join)\s*!"
    r"|(?<![:\w])(?:select|join|try_join)\s*!"
    r"|\bfutures_util\s*::\s*future\s*::\s*(?:join_all|try_join_all|select_all|join|try_join|select)\b"
    r"|\bfuture\s*::\s*(?:join_all|try_join_all|select_all|join|try_join|select)\b"
    r"|(?<![:\w.])(?:join_all|try_join_all|select_all)\s*\("
    r"|\b(?:FuturesUnordered|FuturesOrdered)\b"
    r"|\.\s*(?:buffered|buffer_unordered|for_each_concurrent|try_for_each_concurrent)\s*\("
)
# What follows a function's path when it is called: its arguments, or the start
# of its type arguments. Those may hold any type, `[u8; 32]` too, so nothing
# after `<` is read.
_TASK_CALL_RE = r"\s*(?:\(|::\s*<)"
# The type arguments between a type and its function, brackets included.
_TASK_TYPE_ARGS_RE = (
    r"(?:::\s*<(?:[^;{}\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\]|\{[^{}]*\})*?>\s*)?"
)
_TASK_SPAWN_NAME_RE = r"spawn(?:_local)?(?:_on)?"
_TASK_SPAWN_RE = _TASK_SPAWN_NAME_RE + _TASK_CALL_RE
# `JoinSet` and `Handle` stand for every local name of the two types: see
# `_task_type_re`.
TASK_RAW_SPAWN_RE = (
    r"\btokio\s*::\s*(?:task\s*::\s*)?" + _TASK_SPAWN_RE
    + r"|\b(?:tokio\s*::\s*runtime\s*::\s*)?Handle\s*::\s*(?:(?:try_)?current\s*\(\s*\)\s*\.\s*)?"
    + _TASK_SPAWN_RE
    + r"|\bJoinSet\s*" + _TASK_TYPE_ARGS_RE + r"::\s*" + _TASK_SPAWN_RE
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
TASK_INDEPENDENT_ROOT_RE = re.compile(r"(?<!fn\s)\btry_spawn_independent_root\b")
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
    r"|begin_in_cell|serializable_in_cell)"
)
_TASK_BEGIN_RE = r"\s*\.\s*begin\s*\("
TASK_TX_OWNER_RE = re.compile(
    r"\b(?:[a-zA-Z_]\w*_pool|pool|connection|conn)\s*\.\s*begin\s*\("
    r"|(?:\b\w+\s*)?\.\s*" + _TASK_BEGIN_NAMES_RE + r"\s*\("
    r"|\bself\s*\.\s*begin\s*\((?:[^,()]|\([^()]*\))*\)"
    r"|\.\s*connection\s*\(\s*\)\s*\.\s*begin\s*\("
    r"|\b(?:NativeAccess|Access|Lease|Pool)\s*::\s*begin\w*\s*\("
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
_TASK_ARGS_RE = r"\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)"
# From a call that returns a pool to the `begin` at the end of the same chain.
_TASK_BEGIN_CHAIN_RE = (
    r"\s*" + _TASK_ARGS_RE
    + r"(?:\s*\?|\s*\.\s*await\b|\s*\.\s*\w+\s*" + _TASK_ARGS_RE + r")*?" + _TASK_BEGIN_RE
)
TASK_USE_RE = re.compile(r"\b(pub(?:\s*\([^)]*\))?\s+)?use\s+(?:::\s*)?([^;]+);")
TASK_MUX_MACROS = frozenset({"select", "join", "try_join"})
TASK_MUX_FUNCTIONS = frozenset(
    {"join_all", "try_join_all", "select_all", "join", "try_join", "select"}
)
TASK_MUX_TYPES = frozenset({"FuturesUnordered", "FuturesOrdered"})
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
            if item == "try_spawn_independent_root" and (statement.group(1) or local != item):
                hits.append(("independent-root", statement.start(), f"use {item} as {local}"))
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
    raw_hits, use_spans = _task_isolation_import_hits(wo)
    for match in TASK_MUX_RE.finditer(wo):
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
    for match in re.finditer(r"\b(?:" + "|".join(heads) + r")" + _TASK_BEGIN_CHAIN_RE, wo):
        if match.end() not in begin_ends:
            begin_ends.add(match.end())
            raw_hits.append(("tx-owner", match.start(), re.sub(r"\s+", " ", match.group(0))))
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



BLOCKING_IO_ALLOWLIST_FILE = "scripts/blocking_io_allowlist.json"
BLOCKING_IO_PREFILTER = re.compile(r"\bfs\b|\btempfile\b")
BLOCKING_IO_CATEGORIES = frozenset({"startup", "legacy-followup"})
# Paths that must isolate all blocking file I/O structurally; the allowlist
# may never approve a site here (ADR 0239).
BLOCKING_IO_NO_ALLOWLIST = (
    "server/src/apps/execution/repositories/task_pods.rs",
    "server/src/apps/execution/repositories/task_pods/",
    "crates/aidash-harness/src/execution.rs",
    "crates/aidash-harness/src/execution/",
)
# Synchronous filesystem entry points by origin. A call through any of these
# names inside an async context blocks a runtime worker thread (ADR 0239).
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

# The private blocking archive engine (ADR 0239 section 4): synchronous tar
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
                "behind spawn_blocking (ADR 0239)"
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
    """Keep blocking archive helpers private and offloaded (ADR 0239 section 4)."""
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
                "(ADR 0239)"
            )
    for rel, path in module_files.items():
        if not path.is_file():
            continue
        code = code_of(path)
        for match in re.finditer(r"\basync\b|\.\s*await\b", code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: blocking archive module must stay synchronous; "
                "put async wrappers in the offload module (ADR 0239)"
            )
        for match in re.finditer(r"\bpub\s*(?:\(\s*(?:crate|in\b[^)]*)\s*\))?\s+(?:fn|mod|use|static|struct|enum|trait|type|const)\b", code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: blocking archive item must be private or pub(super) (ADR 0239)"
            )
        scopes = _item_scope_spans(code)
        for match in re.finditer(r"\bpub\s*(?:\([^)]*\))?\s+(?:(?:const|unsafe)\s+)*fn\b", code):
            if _enclosing_site(scopes, match.start()).split("::")[-1].startswith("impl "):
                line = code.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: blocking archive operations must be free functions, not methods, "
                    "so every call site stays visible to this check (ADR 0239)"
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
                    "use the async Snapshot API (ADR 0239)"
                )
            continue
        for match in use_re.finditer(code):
            line = code.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: import from a blocking archive module; call it by qualified path "
                "inside spawn_blocking so this check can see the call (ADR 0239)"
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
                    "(ADR 0239)"
                )
            elif item[:1].islower() and _innermost_kind(spans, match.start()) != "blocking":
                errors.append(
                    f"{rel}:{line}: {module}::{item} runs outside spawn_blocking; wrap it in "
                    f"spawn_blocking or {', '.join(BLOCKING_ARCHIVE_HELPERS)} (ADR 0239)"
                )
        if rel == BLOCKING_ARCHIVE_WRAPPER:
            for helper in BLOCKING_ARCHIVE_HELPERS:
                definition = re.search(rf"\bfn\s+{helper}\b[^{{;]*\{{", code)
                if not definition:
                    errors.append(f"{rel}: approved offload helper {helper} is not defined here (ADR 0239)")
                    continue
                body = code[definition.end() - 1 : _balanced_end(code, definition.end() - 1, "{", "}")]
                if not BLOCKING_WRAPPER_CALL.search(body):
                    errors.append(
                        f"{rel}: approved offload helper {helper} must run its work in spawn_blocking (ADR 0239)"
                    )
    return errors


def check_blocking_io(root, allowlist=None):
    """Forbid synchronous file I/O on async runtime workers (ADR 0239 section 4)."""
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
                        "move it into tokio::task::spawn_blocking or use tokio::fs (ADR 0239)"
                    )
                continue
            matched.add((rel, site))
            if len(items) != entry["count"]:
                locations = ", ".join(f"L{line} ({snippet})" for line, snippet in items[:8])
                verdict = "new" if len(items) > entry["count"] else "stale"
                errors.append(
                    f"{rel}: {verdict} blocking-io allowlist count at {site} (allowed {entry['count']}, "
                    f"found {len(items)}): {locations}; update {BLOCKING_IO_ALLOWLIST_FILE} (ADR 0239)"
                )
    for (rel, site), entry in sorted(allowlist.items()):
        if (rel, site) not in matched:
            errors.append(
                f"{rel}: stale blocking-io allowlist entry at {site} (allowed {entry['count']}, found 0); "
                f"remove it from {BLOCKING_IO_ALLOWLIST_FILE} (ADR 0239)"
            )
    return errors


CHECKS = {
    "auxiliary-audit": check_auxiliary_audit,
    "event-writers": check_event_writers,
    "lock-waits": check_lock_waits,
    "transaction-ownership": check_transaction_ownership,
    "outside-tx-roots": check_outside_tx_roots,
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
    "observation-kinds": check_observation_kinds,
    "runner-task-pod-state": check_runner_task_pod_state,
    "lifecycle-seam": check_lifecycle_seam,
    "runner-outside-locks": check_runner_outside_locks,
    "task-isolation": check_task_isolation,
    "blocking-io": check_blocking_io,
    "runner-identity": check_runner_identity,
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
