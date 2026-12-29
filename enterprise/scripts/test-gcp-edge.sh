#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

# Verify the rendered stateless Caddy edge configuration with a disposable TLS Secret fixture.
set -euo pipefail
cd "$(dirname "$0")/../.."

edge_test_dir=$(mktemp -d)
chmod 0755 "$edge_test_dir"
caddy_container=""
trap 'if [[ -n "$caddy_container" ]]; then docker rm -f "$caddy_container" >/dev/null 2>&1; fi; rm -rf "$edge_test_dir"' EXIT

openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
  -subj '/CN=*.preview.aidash.run' -addext 'subjectAltName=DNS:*.preview.aidash.run' \
  -out "$edge_test_dir/tls.crt" -keyout "$edge_test_dir/tls.key" >/dev/null 2>&1
chmod 0644 "$edge_test_dir/tls.crt"
chmod 0600 "$edge_test_dir/tls.key"

python3 - "$edge_test_dir" <<'PY'
import json
from pathlib import Path
import subprocess
import sys
import yaml

directory = Path(sys.argv[1])
values = {
    'edge': {
        'hostname': 'a' * 32 + '.preview.aidash.run',
        'backend': '127.0.0.1',
        'tlsSecret': 'aidash-preview-tls',
    },
}
objects = yaml.safe_load_all(subprocess.check_output(
    ['helm', 'template', '--kube-version', '1.37.0', 'env', 'enterprise/infra/gcp/helm/environment', '-f', '-'],
    input=json.dumps(values).encode(),
))
caddy = next(value['data']['Caddyfile'] for value in objects
             if value and value['kind'] == 'ConfigMap' and 'Caddyfile' in value['data'])
caddy = caddy.replace('/etc/aidash-edge-tls/', '/fixture/')
# Upstream tries to relax the policy; the edge must overwrite it after proxying.
caddy += '\n:8080 {\n header Referrer-Policy unsafe-url\n respond "backend-ok" 200\n}\n'
(directory / 'Caddyfile').write_text(caddy)
PY

caddy_image=$(python3 -c 'import yaml; print(yaml.safe_load(open("enterprise/infra/gcp/helm/environment/values.yaml"))["edge"]["caddyImage"])')
docker run --rm --network none -v "$edge_test_dir:/fixture:ro" "$caddy_image" \
  caddy validate --config /fixture/Caddyfile --adapter caddyfile
caddy_container=$(docker run -d --network none --label purpose=aidash-random-edge-check \
  -v "$edge_test_dir:/fixture:ro" "$caddy_image" caddy run --config /fixture/Caddyfile --adapter caddyfile)
curl_image="curlimages/curl@sha256:94e9e444bcba979c2ea12e27ae39bee4cd10bc7041a472c4727a558e213744e6"
docker run --rm -i --network "container:$caddy_container" \
  -v "$edge_test_dir:/fixture:ro" "$curl_image" sh -eu <<'SH'
known=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.preview.aidash.run
unknown=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.preview.aidash.run
for attempt in $(seq 50); do
  if curl --http1.1 -fsS --cacert /fixture/tls.crt --resolve "$known:443:127.0.0.1" --max-time 1 "https://$known/" >/dev/null 2>&1; then break; fi
  sleep 0.1
done
check() {
  scheme=$1; host=$2; status=$3; framing=${4:-}; port=443
  if [ "$scheme" = http ]; then port=80; fi
  result=$(curl --http1.1 -sS --cacert /fixture/tls.crt --resolve "$host:$port:127.0.0.1" --max-time 3 -D- -o /dev/null "$scheme://$host/")
  case "$result" in *"HTTP/1.1 $status"*) ;; *) printf "%s\n" "$result"; exit 1;; esac
  case "$result" in *"Referrer-Policy: no-referrer"*|*"referrer-policy: no-referrer"*) ;; *) printf "%s\n" "$result"; exit 1;; esac
  case "$result" in *"Referrer-Policy: unsafe-url"*) exit 1;; esac
  if [ "$framing" = deny ]; then
    case "$result" in *"Content-Security-Policy: frame-ancestors 'none'"*|*"content-security-policy: frame-ancestors 'none'"*) ;; *) printf "%s\n" "$result"; exit 1;; esac
    case "$result" in *"X-Frame-Options: DENY"*|*"x-frame-options: DENY"*) ;; *) printf "%s\n" "$result"; exit 1;; esac
  fi
}
check https "$known" 200 deny
check https "$unknown" 404
check http "$unknown" 404
check http "$known" 308
printf "%s\n" "Chart Caddy: static TLS Secret, exact-host routing, unknown-host HTTPS/HTTP rejected, redirect and backend responses enforce no-referrer, application responses deny framing"
SH
