"""Named Deployment Administrator setup for disposable acceptance databases."""
import io
import json
import re
import subprocess
import tarfile
import uuid


def administrator_identity(execute, issuer="https://accounts.google.com"):
    """Create one synthetic identity and grant in the isolated fixture."""
    identity = str(uuid.uuid4())
    issuer = issuer.replace("'", "''")
    execute(
        "BEGIN;"
        "INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at) "
        f"VALUES ('{identity}', '{issuer}', 'acceptance-{identity}', clock_timestamp());"
        "INSERT INTO dashboard_deployment_administrator_grants (identity_id) "
        f"VALUES ('{identity}');"
        "COMMIT;"
    )
    return identity


def administrator_command(identity):
    return ["issue-deployment-administrator-token", "--identity", identity]


def token_from_output(stdout):
    return json.loads(stdout.strip().splitlines()[-1])["token"]


def issue_administrator(manage, identity, environment, root):
    result = subprocess.run(
        [str(manage), *administrator_command(identity)], cwd=root, env=environment,
        check=True, text=True, capture_output=True, timeout=120,
    )
    return token_from_output(result.stdout)


def binary_migrations(root, directory, revision):
    """Use only migration sources from the declared external build, never its database."""
    if not revision or not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("--binary requires --server-revision with the full build commit")
    archive = subprocess.check_output(
        ["git", "archive", "--format=tar", revision, "server/migrations"], cwd=root, timeout=60,
    )
    with tarfile.open(fileobj=io.BytesIO(archive)) as migrations:
        migrations.extractall(directory, filter="data")
    return directory


def fixture_migration(manage, root, source=None):
    """Check the pinned executable before allocating a disposable database."""
    source = source or root
    directory = source / "server" / "migrations"
    from migration_inventory import migration_identities
    migration_identities(source)
    for command, option in (("issue-deployment-administrator-token", "--identity"),
                            ("migrate", "--migrations-dir")):
        result = subprocess.run(
            [str(manage), command, "--help"], cwd=root, timeout=30,
            text=True, capture_output=True,
        )
        if result.returncode or option not in result.stdout.split():
            raise RuntimeError(f"fixture executable lacks {command} {option}")
    if "--plan" not in result.stdout.split():
        raise RuntimeError("fixture executable lacks migrate --plan")
    # Aidash checks applied identities and their dependencies against this tree
    # before executing migrations. Never use an old binary's build directory.
    return ["migrate", "--migrations-dir", str(directory.resolve())]


def verify_fixture(postgres, root, tenant, node, setup):
    """Reapply setup on the same disposable database before scheduling work.

    Inspect only the ledger and the three tables provisioned by Node creation.
    Never dump credentials, import historical data or execute the dump.
    """
    from migration_inventory import migration_identities, validate_ledger

    expected = migration_identities(root)
    tables = ("drives", "scratch_spaces", "scratch_space_settings")

    def snapshot():
        dump = subprocess.run([
            "docker", "exec", postgres, "pg_dump", "-U", "aidash", "-d", "aidash_evaluation",
            "--no-owner", "--no-privileges", "--table=public.reinhardt_migrations",
            *("--table=public." + table for table in tables),
        ], check=True, text=True, capture_output=True, timeout=60).stdout
        for table in tables:
            for mode in ("ENABLE", "FORCE"):
                if not re.search(rf"^ALTER TABLE (?:ONLY )?public\.{table} {mode} ROW LEVEL SECURITY;$",
                                 dump, re.MULTILINE):
                    raise RuntimeError(f"fixture lacks {mode} row security on {table}")

        def rows(table):
            match = re.search(rf"^COPY public\.{table} \(([^)]+)\) FROM stdin;\n(.*?)^\\\.$",
                              dump, re.MULTILINE | re.DOTALL)
            if not match:
                raise RuntimeError(f"missing fixture table {table}")
            fields = match[1].split(", ")
            return [dict(zip(fields, row.split("\t"), strict=True)) for row in match[2].splitlines()]

        if not validate_ledger(rows("reinhardt_migrations"), expected):
            raise RuntimeError("fixture migration ledger differs from source")
        drive, spaces, settings = map(rows, tables)
        if not (len(drive) == len(spaces) == len(settings) == 1
                and all(r["tenant"] == tenant for r in (drive[0], spaces[0], settings[0]))
                and drive[0]["node"] == spaces[0]["node"] == node
                and drive[0]["head"] == "0" and drive[0]["closed"] == "f"
                and spaces[0]["is_default"] == "t" and settings[0]["space_id"] == spaces[0]["id"]
                and json.loads(settings[0]["settings"]).get("capacity_bytes", 0) > 0):
            raise RuntimeError("expected one empty Drive and one configured default Scratch Space")
        return drive[0]["id"], spaces[0]["id"], settings[0]["settings"]

    before = snapshot()
    setup()
    if snapshot() != before:
        raise RuntimeError("fixture defaults changed during repeated setup")
