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
