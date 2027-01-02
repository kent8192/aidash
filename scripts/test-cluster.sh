#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
distribution="${1:?Usage: scripts/test-cluster.sh kubernetes [platform|run-environments]}"
suite="${2:-platform}"
if [[ "$distribution" != kubernetes || ( "$suite" != platform && "$suite" != run-environments ) || $# -gt 2 ]]; then
  exit 2
fi
cluster="aidash-ci-$(date +%s)-$$"
# Parallel runs must never replace a running, code-signed tool binary or
# share partially downloaded archives and diagnostic files.
tools_dir="$PWD/private/platform/$cluster-tools"
mkdir -p "$tools_dir"
export PATH="$tools_dir:$PATH"
os=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$(uname -m)" in aarch64|arm64) arch=arm64 ;; x86_64) arch=amd64 ;; *) exit 2 ;; esac

# Install pinned, checksum-verified tools inside this task's ignored directory.
curl -fsSL "https://get.helm.sh/helm-v4.1.4-$os-$arch.tar.gz" -o "$tools_dir/helm.tar.gz"
curl -fsSL "https://get.helm.sh/helm-v4.1.4-$os-$arch.tar.gz.sha256sum" -o "$tools_dir/helm.sha256"
python3 - "$tools_dir/helm.tar.gz" "$tools_dir/helm.sha256" <<'PY'
import hashlib, pathlib, sys
assert hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest() == pathlib.Path(sys.argv[2]).read_text().split()[0]
PY
tar -xzf "$tools_dir/helm.tar.gz" -C "$tools_dir" "$os-$arch/helm"
cp "$tools_dir/$os-$arch/helm" "$tools_dir/helm"
curl -fsSL "https://dl.k8s.io/release/v1.37.0/bin/$os/$arch/kubectl" -o "$tools_dir/kubectl"
curl -fsSL "https://dl.k8s.io/release/v1.37.0/bin/$os/$arch/kubectl.sha256" -o "$tools_dir/kubectl.sha256"
python3 - "$tools_dir/kubectl" "$tools_dir/kubectl.sha256" <<'PY'
import hashlib, pathlib, sys
assert hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest() == pathlib.Path(sys.argv[2]).read_text().split()[0]
PY
chmod +x "$tools_dir/kubectl"

export KUBECONFIG="$PWD/private/platform/$cluster.kubeconfig"
created=false
cleanup() {
  if "$created"; then
    kind delete cluster --name "$cluster"
  fi
}
trap cleanup EXIT
curl -fsSL "https://kind.sigs.k8s.io/dl/v0.33.0/kind-$os-$arch" -o "$tools_dir/kind"
curl -fsSL "https://kind.sigs.k8s.io/dl/v0.33.0/kind-$os-$arch.sha256sum" -o "$tools_dir/kind.sha256"
python3 - "$tools_dir/kind" "$tools_dir/kind.sha256" <<'PY'
import hashlib, pathlib, sys
assert hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest() == pathlib.Path(sys.argv[2]).read_text().split()[0]
PY
chmod +x "$tools_dir/kind"
helm lint deploy/helm/aidash --set deployment.id=aidash://acceptance --set existingSecret=acceptance
export AIDASH_CLUSTER_SOURCE_MANIFEST="$PWD/private/platform/$cluster-source.json"
python3 - <<'SOURCE_MANIFEST'
import hashlib,json,os,pathlib,subprocess,datetime
files=subprocess.check_output(['git','ls-files','--cached','--others','--exclude-standard','-z']).decode().split('\0')
files={p:hashlib.sha256(pathlib.Path(p).read_bytes()).hexdigest() for p in sorted(set(files)) if p and pathlib.Path(p).is_file()}
manifest={'git_sha':subprocess.check_output(['git','rev-parse','HEAD']).decode().strip(),'dirty':bool(subprocess.check_output(['git','status','--porcelain'])),'utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'file_hashes':files}
manifest['source_digest']=hashlib.sha256(json.dumps(files,sort_keys=True).encode()).hexdigest()
pathlib.Path(os.environ['AIDASH_CLUSTER_SOURCE_MANIFEST']).write_text(json.dumps(manifest,indent=2)+'\n')
SOURCE_MANIFEST
backend_image="${AIDASH_CLUSTER_IMAGE:-aidash:cluster-acceptance}"
docker build --build-arg CARGO_PROFILE=dev -t "$backend_image" .
docker build --build-arg CARGO_PROFILE=dev --target frontend -t aidash-frontend:cluster-acceptance .
postgres_image="${AIDASH_CLUSTER_POSTGRES_IMAGE:-aidash-postgres:17-pgvector-0.8.7}"
docker build -f deploy/postgres/Dockerfile -t "$postgres_image" .
docker build -f deploy/nats/Dockerfile -t aidash-nats:2.12.15 .

if [[ "$suite" == platform ]]; then
  # The cluster starts after the builds: a Docker machine of 16 GB holds only one of the two.
  created=true
  kind create cluster --name "$cluster" --kubeconfig "$KUBECONFIG" --image kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5 --wait 180s
  # The disposable cluster needs the ScaledObject CRD and an active metrics adapter.
  helm install keda keda --repo https://kedacore.github.io/charts --version 2.18.2 \
    --kubeconfig "$KUBECONFIG" --namespace keda --create-namespace --wait --timeout 5m
  kind load docker-image "$backend_image" aidash-frontend:cluster-acceptance aidash-nats:2.12.15 "$postgres_image" --name "$cluster"
  python3 scripts/cluster_acceptance.py --kubeconfig "$KUBECONFIG" --image "$backend_image" --frontend-image aidash-frontend:cluster-acceptance --postgres-image "$postgres_image"
else
  # ADR 0295 S7 scripted run-environments suite on a 3-node kind cluster (1 control-plane + 2 sandbox workers).
  state="$PWD/private/run-environment/$cluster"
  mkdir -p "$state"
  runner_image="docker.io/library/aidash-control:$cluster"
  docker buildx build --load --provenance=false --metadata-file "$state/control.json" \
    --target control --tag "$runner_image" --file runner/control.Dockerfile .
  created=true
  python3 scripts/setup-capability-runtime.py \
    --name "$cluster" \
    --directory "$state/private" \
    --workers 2 \
    --images browser,base,office,data-science \
    --acp-image-target acceptance \
    --prepare-execution-pod-cache
  export KUBECONFIG="$state/private/kubeconfig"
  export AIDASH_KIND_METADATA_SERVER_ABSENT="${AIDASH_KIND_METADATA_SERVER_ABSENT:-true}"
  scripts/setup-capability-test-pods.sh "$cluster" "$state"
  helm install keda keda --repo https://kedacore.github.io/charts --version 2.18.2 \
    --kubeconfig "$KUBECONFIG" --namespace keda --create-namespace --wait --timeout 5m
  kind load docker-image "$backend_image" aidash-frontend:cluster-acceptance aidash-nats:2.12.15 "$postgres_image" "$runner_image" --name "$cluster"
  python3 scripts/run_environment_acceptance.py scripted \
    --kubeconfig "$KUBECONFIG" \
    --image "$backend_image" \
    --frontend-image aidash-frontend:cluster-acceptance \
    --postgres-image "$postgres_image" \
    --runner-image "$runner_image" \
    --profile "$state/private"
fi
