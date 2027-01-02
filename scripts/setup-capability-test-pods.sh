#!/usr/bin/env bash
# Provision v2/v3 Execution Pod storage dependencies across every sandbox node in the
# disposable kind cluster. The real Egress gateway comes from the Helm chart (ADR 0295).
set -euo pipefail
cluster=$1
state=$2
export KUBECONFIG="$state/private/kubeconfig"
group=${cluster//-/_}
image="docker.io/library/aidash-pod-base:$cluster"
docker buildx build --target pod-base --load --provenance=false --metadata-file "$state/helper.json" \
  -t "$image" -f runner/control.Dockerfile .
digest=$(jq -er '."containerimage.digest" | select(test("^sha256:[0-9a-f]{64}$"))' "$state/helper.json")
helper="docker.io/library/aidash-pod-base@$digest"
kind load docker-image --name "$cluster" "$image"

if [[ -f "$state/private/nodes.json" ]]; then
  mapfile -t nodes < <(jq -er '.nodes[]' "$state/private/nodes.json")
else
  nodes=("$cluster-control-plane")
fi

# A loop-backed volume group gives each Scratch Space its own fixed-size filesystem
# on every sandbox node. Loop devices do not survive an engine or VM restart, so a
# boot unit reattaches the recorded backing files before kubelet starts (#1832).
for node in "${nodes[@]}"; do
  docker exec "$node" ctr -n k8s.io images tag "$image" "$helper"
  docker exec "$node" apt-get update -qq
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
  # Sparse 48 GiB backing per sandbox node leaves room for concurrent Task Pod volumes
  # and TopoLVM overhead while test teardown catches up.
  docker exec "$node" python3 -I /opt/aidash/kind_scratch_volumes.py create "$group" \
    /var/lib/aidash-test-volumes.img $((48 << 30))
  docker exec "$node" systemctl daemon-reload
  docker exec "$node" systemctl enable --now aidash-scratch-volumes.service
done

helm upgrade --install topolvm topolvm --repo https://topolvm.github.io/topolvm --version 17.3.1 \
  --namespace topolvm-system --create-namespace --wait --timeout 10m -f - <<VALUES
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

kubectl label namespace aidash-sandbox pod-security.kubernetes.io/enforce=privileged --overwrite
printf '%s\n' "$helper" > "$state/private/helper-image.txt"
jq -e --arg helper "$helper" \
  --argjson absent "${AIDASH_KIND_METADATA_SERVER_ABSENT:-false}" \
  'select(.node_cache | type == "string" and length > 0)
  | del(.cache_node)
  | . + {enabled:true,helper_image:$helper,storage_class:"aidash-ci-scratch",
    metadata_server_absent:$absent,allow_docker:false}' \
  "$state/private/execution-pod-cache.json" > "$state/private/execution-pods.json"
