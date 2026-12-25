#!/usr/bin/env bash
# Admit and activate swap space on GitHub-hosted Linux runners so aidash_server
# codegen does not trigger the host OOM killer or drop the runner agent
# (ADR 0264, #1865).
#
# Admission contract:
# - Target swap:  AIDASH_CI_SWAP_GIB (default 16 GiB)
# - Minimum swap: AIDASH_CI_SWAP_MIN_GIB (default 8 GiB; fails closed below minimum)
# - Disk reserve: AIDASH_CI_SWAP_RESERVE_GIB (default 12 GiB kept free on /)
# - Idempotent path verifies active swap size meets the minimum and recreates
#   any undersized swapfile instead of silently accepting it.
set -euo pipefail

if [[ ${GITHUB_ACTIONS:-} != true || $(uname -s) != Linux ]]; then
  echo "Swap setup runs only on GitHub-hosted Linux runners; skipping." >&2
  exit 0
fi

swap_path="${AIDASH_CI_SWAP_FILE:-/swapfile-ci}"
requested_gib="${AIDASH_CI_SWAP_GIB:-16}"
min_gib="${AIDASH_CI_SWAP_MIN_GIB:-8}"
reserve_gib="${AIDASH_CI_SWAP_RESERVE_GIB:-12}"

if (( min_gib < 1 || requested_gib < min_gib )); then
  echo "Invalid swap configuration: requested=${requested_gib}GiB min=${min_gib}GiB" >&2
  exit 2
fi

gib_bytes=$((1024 * 1024 * 1024))
min_bytes=$((min_gib * gib_bytes))

active_swap_bytes() {
  swapon --show=NAME,SIZE --bytes --noheadings 2>/dev/null \
    | awk -v target="$1" '$1 == target { print $2; found=1; exit } END { if (!found) print 0 }'
}

free_root_gib() {
  df -BG --output=avail / | tail -n 1 | tr -dc '0-9'
}

avail_gib=$(free_root_gib)
if [[ -z "$avail_gib" ]]; then
  echo "Could not determine free disk space on /" >&2
  exit 1
fi

existing_bytes=$(active_swap_bytes "$swap_path")
if (( existing_bytes > 0 )); then
  existing_gib=$((existing_bytes / gib_bytes))
  if (( existing_bytes >= min_bytes )); then
    echo "CI swap active: requested=${requested_gib}GiB min=${min_gib}GiB achieved=${existing_gib}GiB root_free=${avail_gib}GiB (already active at ${swap_path})"
    free -h
    exit 0
  fi
  echo "Existing swap at ${swap_path} is undersized (${existing_gib}GiB < min ${min_gib}GiB); recreating." >&2
  sudo swapoff "$swap_path"
  sudo rm -f "$swap_path"
  avail_gib=$(free_root_gib)
  if [[ -z "$avail_gib" ]]; then
    echo "Could not determine free disk space on / after swapoff" >&2
    exit 1
  fi
fi

max_gib=$((avail_gib - reserve_gib))
if (( max_gib < min_gib )); then
  echo "Insufficient free disk (${avail_gib}GiB) to allocate required minimum ${min_gib}GiB swap while reserving ${reserve_gib}GiB (available for swap: ${max_gib}GiB)." >&2
  free -h
  exit 1
fi

swap_gib="$requested_gib"
if (( swap_gib > max_gib )); then
  swap_gib="$max_gib"
fi

echo "Allocating ${swap_gib}GiB swapfile at ${swap_path} (requested=${requested_gib}GiB min=${min_gib}GiB root_free=${avail_gib}GiB reserve=${reserve_gib}GiB)"
sudo rm -f "$swap_path"
if ! sudo fallocate -l "${swap_gib}G" "$swap_path" 2>/dev/null; then
  sudo dd if=/dev/zero of="$swap_path" bs=1M count="$((swap_gib * 1024))" status=none
fi
sudo chmod 600 "$swap_path"
sudo mkswap "$swap_path" >/dev/null
sudo swapon "$swap_path"

achieved_bytes=$(active_swap_bytes "$swap_path")
achieved_gib=$((achieved_bytes / gib_bytes))
if (( achieved_bytes < min_bytes )); then
  echo "Activated swap at ${swap_path} is below minimum (${achieved_gib}GiB < min ${min_gib}GiB)." >&2
  free -h
  exit 1
fi

post_avail_gib=$(free_root_gib)
echo "CI swap active: requested=${requested_gib}GiB min=${min_gib}GiB achieved=${achieved_gib}GiB root_free=${post_avail_gib:-unknown}GiB"
free -h
