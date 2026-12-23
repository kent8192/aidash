#!/usr/bin/env bash
# Provision v2 admission dependencies in the disposable capability-test cluster.
set -euo pipefail
cluster=$1
state=$2
node="$cluster-control-plane"
export KUBECONFIG="$state/private/kubeconfig"
group=${cluster//-/_}
image="docker.io/library/aidash-pod-base:$cluster"
docker buildx build --target pod-base --load --provenance=false --metadata-file "$state/helper.json" \
  -t "$image" -f runner/control.Dockerfile .
digest=$(jq -er '."containerimage.digest" | select(test("^sha256:[0-9a-f]{64}$"))' "$state/helper.json")
helper="docker.io/library/aidash-pod-base@$digest"
kind load docker-image --name "$cluster" "$image"
docker exec "$node" ctr -n k8s.io images tag "$image" "$helper"

apps="docker.io/library/aidash-app-pod:$cluster"
docker buildx build --load --provenance=false --metadata-file "$state/app-pod.json" \
  -t "$apps" -f runner/app_pod/Dockerfile .
app_pods="docker.io/library/aidash-app-pod@$(jq -er '."containerimage.digest" | select(test("^sha256:[0-9a-f]{64}$"))' "$state/app-pod.json")"
kind load docker-image --name "$cluster" "$apps"
docker exec "$node" ctr -n k8s.io images tag "$apps" "$app_pods"

# A loop-backed volume group gives each Scratch Space its own fixed-size filesystem.
# Loop devices do not survive an engine or VM restart, so a boot unit reattaches
# the recorded backing files before kubelet starts (#1832).
docker exec "$node" apt-get install -y --no-install-recommends lvm2
docker exec -i "$node" sh -c 'cat > /opt/aidash/kind_scratch_volumes.py' < scripts/kind_scratch_volumes.py
docker exec -i "$node" sh -c 'cat > /etc/systemd/system/aidash-scratch-volumes.service' <<'UNIT'
[Unit]
Description=Reattach the recorded Scratch Space volume group
Before=kubelet.service

[Service]
Type=oneshot
RemainAfterExit=yes
TimeoutStartSec=60
ExecStart=/usr/bin/python3 -I /opt/aidash/kind_scratch_volumes.py restore

[Install]
WantedBy=multi-user.target
UNIT
# Sparse backing leaves room for two 20 GiB Task Pod volumes and
# TopoLVM overhead while test teardown catches up.
docker exec "$node" python3 -I /opt/aidash/kind_scratch_volumes.py create "$group" \
  /var/lib/aidash-test-volumes.img $((48 << 30))
docker exec "$node" systemctl daemon-reload
docker exec "$node" systemctl enable --now aidash-scratch-volumes.service
helm upgrade --install topolvm topolvm --repo https://topolvm.github.io/topolvm --version 17.3.1 \
  --namespace topolvm-system --create-namespace --wait --timeout 5m -f - <<VALUES
scheduler:
  enabled: false
cert-manager:
  enabled: true
  crds:
    enabled: true
controller:
  replicaCount: 1
lvmd:
  deviceClasses:
    - name: scratch
      volume-group: $group
      default: true
      spare-gb: 1
storageClasses:
  - name: aidash-ci-scratch
    storageClass:
      fsType: ext4
      volumeBindingMode: WaitForFirstConsumer
      reclaimPolicy: Delete
VALUES

# Admission only needs a reachable TCP peer matching the gateway selector.
# pod-base is a scratch Rust image without Python, so reuse the loaded sandbox image.
kubectl create namespace aidash-ci-egress
gateway_image=$(jq -er '.runner.image' "$state/private/profile.json")
kubectl -n aidash-ci-egress run gateway --image="$gateway_image" --image-pull-policy=Never \
  --labels=app=gateway,app.kubernetes.io/instance=aidash,app.kubernetes.io/component=egress --command -- python3 -I -m http.server 8080 --directory /tmp
kubectl -n aidash-ci-egress expose pod gateway --port=8080
kubectl -n aidash-ci-egress wait --for=condition=Ready pod/gateway --timeout=120s
address=$(kubectl -n aidash-ci-egress get svc gateway -o jsonpath='{.spec.clusterIP}')
kubectl label namespace aidash-sandbox pod-security.kubernetes.io/enforce=privileged --overwrite
jq -e --arg node "$node" --arg helper "$helper" --arg apps "$app_pods" --arg endpoint "http://$address:8080" \
  --argjson absent "${AIDASH_KIND_METADATA_SERVER_ABSENT:-false}" \
  'select(.cache_node == $node and (.node_cache | type == "string" and length > 0))
  | . + {enabled:true,helper_image:$helper,storage_class:"aidash-ci-scratch",proxy_endpoint:$endpoint,
    proxy_namespace:"aidash-ci-egress",proxy_selector:{app:"gateway"},metadata_server_absent:$absent,
    allow_docker:false,app_pods:{image:$apps}}' "$state/private/execution-pod-cache.json" > "$state/private/execution-pods.json"
