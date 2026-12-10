"""Create exact DN mappings for this Cell before starting PostgreSQL."""
import os
from pathlib import Path
import re
import sys

from workload_enrol import run

if __name__ == "__main__":
    cell = os.environ.get("AIDASH_CELL", "default")
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", cell):
        raise SystemExit("invalid permanent Cell name")
    admin = os.environ["POSTGRES_USER"]
    if not re.fullmatch(r"[a-z_][a-z0-9_]{0,62}", admin):
        raise SystemExit("invalid PostgreSQL administrator")
    directory = Path("/run/aidash/workload")
    directory.mkdir(parents=True, exist_ok=True)
    hba, ident = directory / "pg_hba.conf", directory / "pg_ident.conf"
    hba.write_text(f"local all {admin} peer map=bootstrap\n"
                   "hostssl all all all cert clientname=DN map=workloads\n"
                   "host all all all reject\n")
    identities = {"CN=server": "aidash_server", "CN=migration": "aidash_owner"}
    for workload, role in (("worker", "worker"), ("preview-gateway", "preview"), ("egress-gateway", "egress"),
                           ("activity", "observer"), ("memory-recovery", "memory_recovery")):
        identities[f"CN={workload},OU={cell}"] = f"aidash_{role}"
    ident.write_text(f"bootstrap postgres {admin}\nbootstrap root {admin}\n" +
                     "".join(f'workloads "{dn}" {role}\n' for dn, role in identities.items()))
    arguments = ["aidash-postgres-entrypoint", "postgres", *sys.argv[1:]]
    for option, value in {"ssl": "on", "ssl_ca_file": directory / "ca.pem", "ssl_cert_file": directory / "tls.crt",
                          "ssl_key_file": directory / "tls.key", "hba_file": hba, "ident_file": ident}.items():
        arguments.extend(["-c", f"{option}={value}"])
    raise SystemExit(run({"material": str(directory), "trust": "/run/aidash/trust/ca.pem",
                          "token_file": "/run/aidash/enrolment/token", "host": os.environ["AIDASH_ISSUER_HOST"],
                          "compose": os.environ.get("AIDASH_ENROLMENT") == "compose",
                          "identity": {"workload": "postgres", "cell": cell}}, arguments))
