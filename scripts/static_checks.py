#!/usr/bin/env python3
"""Static checks that need no build and no database (#1200).

Each check turns a correction agents kept needing into a rule CI enforces.
The first CI job (`scope`) runs `all` before any heavy job starts, so a
failure here stops the run within seconds.

Usage: python3 scripts/static_checks.py [all|provenance-projection|message-publish|run-input-writes|old-visibility-calls|work-queue-audiences|runner-codes|flattened-errors|migrations|model-fields|boundaries|mod-rs|route-middleware|clippy-alignment|markers] [--root DIR]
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
    r"\bMessage\s*::\s*(append(?:_in|_keyed|_caused|_completion)?)\s*(?:::<[^>]*>\s*)?\("
)
MESSAGES_WRITER = "server/src/apps/workspaces/models/messages.rs"


def check_message_publish(root):
    """All message writes go through Message::publish_message (ADR 0218)."""
    errors = []
    for rel, path in rust_files_under(root, "server/src"):
        if rel == MESSAGES_WRITER or is_test_rs(rel):
            continue
        cleaned = strip_cfg_test_items(strip_rust_comments(path.read_text()))
        for match in MESSAGE_APPEND.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: call Message::publish_message instead of "
                f"Message::{match.group(1)} (ADR 0218)"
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
RAW_INSERT_RUN_INPUT = re.compile(
    r'\bINSERT\s+INTO\s+(?:(?:\\?"?public\\?"?)\s*\.\s*)?(?:\\?")?('
    + "|".join(RUN_INPUT_TABLES)
    + r')\b',
    re.IGNORECASE,
)
INTO_TABLE_CALL = re.compile(r"\.\s*into_table\s*\(")
INTO_TABLE_LITERAL = re.compile(r'"(' + "|".join(RUN_INPUT_TABLES) + r')"')
INTO_TABLE_MODEL = re.compile(
    r"\b(" + "|".join(RUN_INPUT_MODELS) + r")\s*::\s*table_name\s*\("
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


def check_run_input_writes(root):
    """Only run_inputs.rs writes publications, run inputs, and run outputs; read_dependencies.rs writes reads only (ADR 0218)."""
    errors = []
    for rel, path in rust_files_under(root, "server/src"):
        if rel == RUN_INPUTS_WRITER or is_test_rs(rel):
            continue
        allowed_tables = {"authorization_run_reads"} if rel == READ_DEPENDENCIES else set()
        cleaned = strip_cfg_test_items(strip_rust_comments(path.read_text()))
        for match in RAW_INSERT_RUN_INPUT.finditer(cleaned):
            table = match.group(1).lower()
            if table not in allowed_tables:
                line = cleaned.count("\n", 0, match.start()) + 1
                errors.append(
                    f"{rel}:{line}: do not insert into {table} outside {RUN_INPUTS_WRITER} (ADR 0218)"
                )
        for match in INTO_TABLE_CALL.finditer(cleaned):
            arg = balanced_paren_arg(cleaned, match.end() - 1)
            tables = list(INTO_TABLE_LITERAL.findall(arg))
            tables.extend(RUN_INPUT_MODELS[model] for model in INTO_TABLE_MODEL.findall(arg))
            if INTO_TABLE_SELF.search(arg):
                impl_type = enclosing_impl_type(cleaned, match.start())
                if impl_type in RUN_INPUT_MODELS:
                    tables.append(RUN_INPUT_MODELS[impl_type])
            for table in dict.fromkeys(tables):
                if table not in allowed_tables:
                    line = cleaned.count("\n", 0, match.start()) + 1
                    errors.append(
                        f"{rel}:{line}: do not insert into {table} outside {RUN_INPUTS_WRITER} (ADR 0218)"
                    )
    return errors


OLD_VISIBILITY_CALL = re.compile(
    r"\b(message_delivery_visible|exchange_visible|undelivered_exchanges|walk_exchange_delivered|producers_to_check)\s*(?:::<[^>]*>\s*)?\("
)


def check_old_visibility_calls(root):
    """Deleted per-path visibility helpers must not reappear on Run paths (ADR 0218)."""
    errors = []
    for rel, path in rust_files_under(root, "crates", "server/src"):
        cleaned = strip_rust_comments(path.read_text())
        for match in OLD_VISIBILITY_CALL.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{rel}:{line}: do not call {match.group(1)}; Run visibility follows Run Inputs via provenance::Recheck (ADR 0218)"
            )
    return errors


WORK_QUEUES_PREFIX = "server/src/apps/identity/services/execution/conductor/work_queues"
AUDIENCE_THREAD = re.compile(r"\bAudience\s*::\s*Thread\s*\(")
# A started Work Queue item always has a child Task; a missing one is an error, not a Thread.
ITEM_FALLBACK = re.compile(r"\bAudience\s*::\s*Item\s*\)\s*\.\s*unwrap_or")


def check_work_queue_audiences(root):
    """Work Queue item paths must use Audience::Item or Audience::Run, never Audience::Thread (ADR 0218)."""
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
                f"{rel}:{line}: do not use Audience::Thread in work_queues; item paths use Audience::Item or Audience::Run, and a post on a Card link uses teams::card_link_audience (ADR 0218)"
            )
    for path in sorted((root / "server" / "src").rglob("*.rs")):
        cleaned = strip_rust_comments(path.read_text())
        for match in ITEM_FALLBACK.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            errors.append(
                f"{path.relative_to(root).as_posix()}:{line}: an Item Audience never falls back; return an error when the item has no child Task (ADR 0218)"
            )
    return errors


CHECKS = {
    "provenance-projection": check_provenance_projection,
    "message-publish": check_message_publish,
    "run-input-writes": check_run_input_writes,
    "old-visibility-calls": check_old_visibility_calls,
    "work-queue-audiences": check_work_queue_audiences,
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
