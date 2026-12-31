#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Run controller SQL checks against a fresh local-only PostgreSQL container."""

from pathlib import Path
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "enterprise/infra/gcp/control"))
from kube import LEGACY_OWNERSHIP_SQL, OWNER_ROLE  # noqa: E402


def check_legacy_ownership(container):
    """The pre-role check must also refuse a database whose owner role does not exist yet."""
    def psql(sql, database="aidash_legacy_test"):
        return subprocess.check_output(
            ["docker", "exec", container, "psql", "-U", "postgres", "-d", database,
             "--tuples-only", "--no-align", "-v", "ON_ERROR_STOP=1", "-c", sql],
            text=True,
        ).strip()

    psql("CREATE DATABASE aidash_legacy_test", "postgres")
    expectations = [
        (None, "f"),
        ("CREATE TABLE legacy_probe (id integer)", "t"),
        (f"CREATE ROLE {OWNER_ROLE}", "t"),
        (f"ALTER TABLE legacy_probe OWNER TO {OWNER_ROLE}", "f"),
    ]
    for statement, expected in expectations:
        if statement:
            psql(statement)
        actual = psql(LEGACY_OWNERSHIP_SQL)
        if actual != expected:
            raise AssertionError(f"legacy ownership after {statement!r}: {actual!r} != {expected!r}")


def main():
    container = subprocess.check_output(
        [
            "docker",
            "run",
            "--detach",
            "--rm",
            "--label",
            "aidash-purpose=infra-role-test",
            "--env",
            "POSTGRES_HOST_AUTH_METHOD=trust",
            "--env",
            "POSTGRES_DB=aidash_role_test",
            "--publish",
            "127.0.0.1::5432",
            "postgres:17-bookworm",
        ],
        text=True,
    ).strip()
    try:
        for _ in range(50):
            probe = subprocess.run(
                [
                    "docker",
                    "exec",
                    container,
                    "pg_isready",
                    "-h",
                    "127.0.0.1",
                    "-U",
                    "postgres",
                    "-d",
                    "aidash_role_test",
                ],
                capture_output=True,
            )
            if probe.returncode == 0:
                break
            time.sleep(1)
        else:
            raise RuntimeError("disposable PostgreSQL did not become ready")
        check_legacy_ownership(container)
        print("controller role SQL: legacy ownership check verified")
    finally:
        subprocess.run(
            ["docker", "rm", "--force", container],
            stdout=subprocess.DEVNULL,
            check=False,
        )


if __name__ == "__main__":
    main()
