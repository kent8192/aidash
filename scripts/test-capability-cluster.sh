#!/usr/bin/env bash
# Rebuild and verify the real isolation boundary in an owned disposable cluster.
set -euo pipefail
cd "$(dirname "$0")/.."
# The focused gate runs the current core_capabilities binary. The full historical
# acceptance packet additionally checks its mapped test inventory and recovery.
mode=${1:-full}
case "$mode" in full|--core-capabilities) ;; *) echo "usage: $0 [--core-capabilities]" >&2; exit 2 ;; esac
cluster="aidash-core-ci-$(date +%s)-$$"
state="$PWD/private/core-runtime/$cluster"
tools_dir="$state/tools"
evidence="$state/evidence"
mkdir -p "$tools_dir" "$evidence"
export PATH="$tools_dir:$PATH"
runner_pid=
cleanup() {
  command_status=$?
  trap - EXIT
  set +e
  evidence_status=0
  if [[ "$mode" == full ]]; then
    python3 scripts/core-capability-evidence.py finish "$evidence" --exit-code "$command_status"
    evidence_status=$?
  fi
  if [[ -f "$state/private/runner.pid" ]]; then runner_pid=$(cat "$state/private/runner.pid"); fi
  if [[ -n "$runner_pid" ]]; then kill "$runner_pid" 2>/dev/null || true; fi
  if [[ -f "$state/private/owner.json" ]]; then
    node="$cluster-control-plane"
    if docker exec "$node" test -f /var/lib/aidash-scratch-volumes.json; then
      kubectl --kubeconfig "$state/private/kubeconfig" delete namespace aidash-sandbox --timeout=120s
      # Detach only devices whose label matches the record; loop numbers are shared by every node.
      docker exec "$node" python3 -I /opt/aidash/kind_scratch_volumes.py release || evidence_status=1
    fi
    kind delete cluster --name "$cluster" || evidence_status=1
  fi
  if [[ "$command_status" -ne 0 || "$evidence_status" -ne 0 ]]; then exit 1; fi
}
trap cleanup EXIT
if [[ "$mode" == full ]]; then
  python3 scripts/core-capability-evidence.py capture "$evidence"
  # Reject stale acceptance identifiers before provisioning the isolated cluster.
  # Listing tests compiles the same targets but does not execute their fixtures.
  {
    RUSTC_WRAPPER='' cargo test --locked --features capability-runtime-tests --lib -- --list
    RUSTC_WRAPPER='' cargo test --locked --features capability-runtime-tests --test execution core_capabilities:: -- --list
    RUSTC_WRAPPER='' cargo test --locked --features capability-runtime-tests --test identity scoped_remote_execution:: -- --list
    RUSTC_WRAPPER='' cargo test --locked --features capability-runtime-tests --test persistence migrations:: -- --list
  } > "$evidence/tests.list" 2>&1
  python3 scripts/core-capability-evidence.py inventory "$evidence"
  python3 scripts/test-capability-controller.py > "$evidence/controller-tests.log" 2>&1
elif [[ "$mode" == --core-capabilities ]]; then
  # Compile the capability test targets before kind and its containers take runner memory.
  RUSTC_WRAPPER='' cargo test --locked --no-run -p aidash-server --features capability-runtime-tests --test execution
  if [[ "${AIDASH_RUST_TEST_SHARD:-1}" == "${AIDASH_RUST_TEST_SHARD_COUNT:-1}" ]]; then
    RUSTC_WRAPPER='' cargo test --locked --no-run -p aidash-server --features capability-runtime-tests --test collaboration
  fi
fi
python3 - "$tools_dir" <<'PY'
import hashlib, io, pathlib, platform, sys, tarfile, urllib.request
root=pathlib.Path(sys.argv[1]);osname=platform.system().lower()
arch={'aarch64':'arm64','arm64':'arm64','x86_64':'amd64'}[platform.machine()]
for name,url,checksum in [
    ('kind',f'https://kind.sigs.k8s.io/dl/v0.33.0/kind-{osname}-{arch}', '.sha256sum'),
    ('kubectl',f'https://dl.k8s.io/release/v1.37.0/bin/{osname}/{arch}/kubectl','.sha256'),
    ('helm',f'https://get.helm.sh/helm-v4.1.4-{osname}-{arch}.tar.gz','.sha256sum'),
]:
    data=urllib.request.urlopen(url,timeout=120).read()
    expected=urllib.request.urlopen(url+checksum,timeout=60).read().decode().split()[0]
    if hashlib.sha256(data).hexdigest()!=expected: raise SystemExit('tool checksum mismatch: '+name)
    if name=='helm':
        with tarfile.open(fileobj=io.BytesIO(data),mode='r:gz') as archive:
            data=archive.extractfile(f'{osname}-{arch}/helm').read()
    path=root/name;path.write_bytes(data);path.chmod(0o700)
PY
runner_port=$(python3 - <<'PORT'
import socket
with socket.socket() as listener:
    listener.bind(('127.0.0.1',0))
    print(listener.getsockname()[1])
PORT
)
cache_option=
if [[ "$mode" == --core-capabilities ]]; then
  cache_option=--prepare-execution-pod-cache
fi
python3 scripts/setup-capability-runtime.py --name "$cluster" --directory "$state/private" \
  --port "$runner_port" ${cache_option:+"$cache_option"} > "$evidence/setup.log" 2>&1
if [[ "$mode" == --core-capabilities ]]; then
  scripts/setup-capability-test-pods.sh "$cluster" "$state" >> "$evidence/setup.log" 2>&1
fi
python3 scripts/start-capability-runner.py "$state/private" > "$evidence/runner.log" 2>&1 &
runner_pid=$!
printf '%s\n' "$runner_pid" > "$state/private/runner.pid"
export AIDASH_CAPABILITY_PROFILE="$state/private/profile.json"
export AIDASH_WORKLOAD_DIR="$state/private/server"
export AIDASH_RUNNER_CONNECT_HOST=127.0.0.1
# Admission runs actual isolation/freeze/resource probes before opening HTTP.
python3 - "$runner_pid" "$evidence/runtime-admission.json" <<'PY'
import json, os, pathlib, sys, time, urllib.error, urllib.request
profile=json.loads(pathlib.Path(os.environ['AIDASH_CAPABILITY_PROFILE']).read_text())
runner=profile['runner']
sys.path.insert(0, 'scripts')
from workload_fixture import client as workload_client
client=workload_client(pathlib.Path(os.environ['AIDASH_WORKLOAD_DIR']))
request=urllib.request.Request(runner['endpoint']+'/v1/health')
for _ in range(600):
    os.kill(int(sys.argv[1]),0)
    try:
        with client.open(request,timeout=5) as response: health=json.load(response)
        if not health.get('verified') or not health.get('python_verified'): raise SystemExit('isolation admission failed')
        pathlib.Path(sys.argv[2]).write_text(json.dumps(health,indent=2)+'\n')
        break
    except (urllib.error.URLError, TimeoutError): time.sleep(1)
else: raise SystemExit('runner admission did not become ready')
PY
if [[ "$mode" == --core-capabilities ]]; then
  # Every shard owns a cluster like this one, so what is not sharded runs in the first alone.
  if [[ "${AIDASH_RUST_TEST_SHARD:-1}" == 1 ]]; then
    python3 scripts/test_app_pods_cluster.py "$state/private" 2>&1 | tee "$evidence/app-pods.log"
  fi
  RUST_TEST_THREADS=1 scripts/test-capability-runtime.sh --core-capabilities
  exit
fi
python3 scripts/test-capability-recovery.py "$state/private" "$evidence" "$runner_pid" > "$evidence/recovery.log" 2>&1
# Keep each harness result line intact for the evidence parser, then include
# captured measurements and fault diagnostics in the successful-test output.
RUST_TEST_THREADS=1 scripts/test-capability-runtime.sh -- --show-output > "$evidence/runtime.log" 2>&1
