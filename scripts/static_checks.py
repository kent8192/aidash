#!/usr/bin/env python3
"""Static checks that need no build and no database (#1200).

Each check turns a correction agents kept needing into a rule CI enforces.
The first CI job (`scope`) runs `all` before any heavy job starts, so a
failure here stops the run within seconds.

Usage: python3 scripts/static_checks.py [all|auxiliary-audit|event-writers|lock-waits|transaction-ownership|conductor-queue-writes|conductor-task-sql|conductor-effect-applier|provenance-projection|runner-codes|flattened-errors|migrations|boundaries|model-fields|mod-rs|route-middleware|clippy-alignment|markers] [--root DIR]
"""

import argparse
import ast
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
        "cleanup", "unsaved", "pool", "checkpoints", "preservation", "locks",
        "wait_release", "wait_release/placement", "storage/reconcile",
    )),
    f"{APPS}/execution/repositories/work_queue_signals.rs",
    f"{APPS}/execution/repositories/store/finalization.rs",
    f"{ACTIVATION}.rs", f"{ACTIVATION}/durable.rs", f"{ACTIVATION}/scheduling.rs",
    f"{CONDUCTOR}/work_queues.rs", f"{CONDUCTOR}/work_queues/judge.rs",
    f"{CONDUCTOR}/work_queues/outbox.rs", f"{CONDUCTOR}/work_queues/admission.rs",
)
SWEEP_FUNCTIONS = {
    f"{PODS}.rs": ("lock_generation", "end_incarnation", "require_space_nowait", "try_lock_space"),
    f"{PODS}/bases.rs": ("lock_content", "collect_version", "collect_versions"),
    f"{PODS}/inspection.rs": ("task_info",),
    f"{PODS}/fold.rs": ("locked_source",),
    f"{PODS}/stint.rs": ("pending", "pending_for"),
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


CHECKS = {
    "auxiliary-audit": check_auxiliary_audit,
    "event-writers": check_event_writers,
    "lock-waits": check_lock_waits,
    "transaction-ownership": check_transaction_ownership,
    "conductor-queue-writes": check_conductor_queue_writes,
    "conductor-task-sql": check_conductor_task_sql,
    "conductor-effect-applier": check_conductor_effect_applier,
    "provenance-projection": check_provenance_projection,
    "runner-codes": check_runner_codes,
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
