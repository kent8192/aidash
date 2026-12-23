"""Named Deployment Administrator setup for disposable acceptance databases."""
import json
import subprocess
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


def fixture_migration(manage, root):
    """Check the pinned executable before allocating a disposable database."""
    directory = root / "server" / "migrations"
    if not any(directory.glob("*/*.rs")):
        raise RuntimeError("missing fixture migration sources")
    for command, option in (("issue-deployment-administrator-token", "--identity"),
                            ("migrate", "--migrations-dir")):
        result = subprocess.run(
            [str(manage), command, "--help"], cwd=root, timeout=30,
            text=True, capture_output=True,
        )
        if result.returncode or option not in result.stdout.split():
            raise RuntimeError(f"fixture executable lacks {command} {option}")
    # Aidash checks applied identities and their dependencies against this tree
    # before executing migrations. Never use an old binary's build directory.
    return ["migrate", "--migrations-dir", str(directory.resolve())]
