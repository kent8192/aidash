#!/usr/bin/env python3
"""The PostgreSQL image starts its supervisor as `postgres` and keeps the Pod's groups.

Run it after scripts/build-test-postgres.sh: it starts deploy/postgres/start.sh in that image.
"""
import pathlib
import subprocess
import unittest

from acceptance_stack import POSTGRES_IMAGE, ROOT

POD_GROUP = "10001"
# Kubernetes gives the enrolment token to the Pod's fsGroup, and to nobody else.
PREPARE = f"""
set -e
mkdir -p /run/aidash/enrolment
echo enrolment-token > /run/aidash/enrolment/token
chown 0:{POD_GROUP} /run/aidash/enrolment/token
chmod 0640 /run/aidash/enrolment/token
printf '#!/bin/sh\\nid -u; id -g; echo "$HOME"; echo "$@"; id -G; cat /run/aidash/enrolment/token\\n' > /usr/local/bin/python3
chmod 0755 /usr/local/bin/python3
exec bash /start.sh -c max_connections=50
"""


def start(*options):
    result = subprocess.run(
        ["docker", "run", "--rm", *options, "--env", "POSTGRES_HOST_AUTH_METHOD=trust",
         "--volume", f"{pathlib.Path(ROOT) / 'deploy/postgres/start.sh'}:/start.sh:ro",
         "--entrypoint", "sh", POSTGRES_IMAGE, "-c", PREPARE],
        capture_output=True, text=True, timeout=60, check=False)
    return result.stdout.splitlines(), result.stderr


class PostgresStartTests(unittest.TestCase):
    def test_the_supervisor_reads_the_token_of_the_pod_group(self):
        output, errors = start("--group-add", POD_GROUP)
        self.assertEqual(output[:4], ["999", "999", "/var/lib/postgresql", "/opt/aidash/postgres.py -c max_connections=50"], errors)
        self.assertIn(POD_GROUP, output[4].split())
        self.assertNotIn("0", output[4].split())
        self.assertEqual(output[5:], ["enrolment-token"], errors)

    def test_without_a_pod_group_the_supervisor_has_only_its_own(self):
        output, _ = start()
        self.assertEqual(sorted(output[4].split()), ["101", "999"])


if __name__ == "__main__":
    unittest.main()
