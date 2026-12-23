"""Read-only checks before starting or resuming a benchmark.

Set PGHOST, PGPORT and PGDATABASE for pg_isready, then run
python3 scripts/rig_preflight.py --issuer https://issuer.example \
    --nats-monitor http://127.0.0.1:8222 --service https://dashboard.example \
    --min-seconds 86400 --ca-file rig-ca.pem
"""

import argparse
from contextlib import closing
import http.client
import json
import ssl
import subprocess
import time
from urllib.parse import urlsplit


def probe(url, context, minimum, endpoint=None):
    target = urlsplit(url)
    if (not target.hostname or target.username is not None or target.password is not None
            or target.query or target.fragment):
        raise ValueError("expected a service URL without credentials or query")
    if target.scheme == "https":
        connection = http.client.HTTPSConnection(target.hostname, target.port, timeout=5,
                                                 context=context)
    elif (target.scheme == "http" and endpoint and
          target.hostname in ("localhost", "127.0.0.1", "::1")):
        connection = http.client.HTTPConnection(target.hostname, target.port, timeout=5)
    else:
        raise ValueError("expected HTTPS or a loopback discovery or monitoring endpoint")
    with closing(connection):
        connection.connect()
        if target.scheme == "https":
            expiry = ssl.cert_time_to_seconds(connection.sock.getpeercert()["notAfter"])
            if expiry - time.time() <= minimum:
                raise ValueError("renew the TLS certificate before starting")
        if endpoint is None:
            return
        connection.request("GET", target.path.rstrip("/") + endpoint)
        response = connection.getresponse()
        if response.status != 200:
            raise ValueError(f"unexpected HTTP status {response.status}")
        data = json.loads(response.read(1024 * 1024))
        if not isinstance(data, dict):
            raise ValueError("expected a JSON object")
        return data


def check(args):
    if args.min_seconds < 0:
        raise ValueError("minimum lifetime cannot be negative")
    subprocess.run(["pg_isready", "-q", "-t", "5"], check=True, timeout=10)
    context = ssl.create_default_context(cafile=args.ca_file)
    health = probe(args.nats_monitor, context, args.min_seconds, "/healthz")
    if health.get("status") != "ok":
        raise ValueError("NATS is unhealthy")
    discovery = probe(args.issuer, context, args.min_seconds, "/.well-known/openid-configuration")
    if discovery.get("issuer") != args.issuer or not all(
        discovery.get(key) for key in ("authorization_endpoint", "token_endpoint", "jwks_uri")
    ):
        raise ValueError("OIDC discovery is incomplete or names a different issuer")
    for url in args.service:
        probe(url, context, args.min_seconds)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--issuer", required=True)
    parser.add_argument("--nats-monitor", required=True)
    parser.add_argument("--service", action="append", required=True)
    parser.add_argument("--min-seconds", required=True, type=int)
    parser.add_argument("--ca-file")
    try:
        check(parser.parse_args())
    except (OSError, ValueError, subprocess.SubprocessError, http.client.HTTPException) as error:
        parser.exit(1, f"Rig preflight failed: {error}\n")
    print("PostgreSQL, NATS, OIDC discovery and TLS checks passed")


if __name__ == "__main__":
    main()
