#!/usr/bin/env bash
# Add swap space on GitHub-hosted Linux runners so aidash_server codegen does
# not trigger the host OOM killer or drop the runner agent (ADR 0263, #1865).
set -euo pipefail

if [[ ${GITHUB_ACTIONS:-} != true || $(uname -s) != Linux ]]; then
  echo "Swap setup runs only on GitHub-hosted Linux runners; skipping." >&2
  exit 0
fi

swap_path="${AIDASH_CI_SWAP_FILE:-/swapfile-ci}"
requested_gib="${AIDASH_CI_SWAP_GIB:-16}"
reserve_gib="${AIDASH_CI_SWAP_RESERVE_GIB:-12}"

if swapon --show=NAME --noheadings 2>/dev/null | grep -Fxq "$swap_path"; then
  echo "CI swap already active at $swap_path"
  free -h
  exit 0
fi

avail_gib=$(df -BG --output=avail / | tail -n 1 | tr -dc '0-9')
if [[ -z "$avail_gib" ]]; then
  echo "Could not determine free disk space on /" >&2
  exit 1
fi

max_gib=$(( avail_gib - reserve_gib ))
if (( max_gib < 4 )); then
  echo "Insufficient free disk (${avail_gib} GiB) to allocate swap while reserving ${reserve_gib} GiB; skipping." >&2
  free -h
  exit 0
fi

swap_gib="$requested_gib"
if (( swap_gib > max_gib )); then
  swap_gib="$max_gib"
fi

echo "Allocating ${swap_gib} GiB swapfile at ${swap_path} (root free: ${avail_gib} GiB)"
sudo rm -f "$swap_path"
if ! sudo fallocate -l "${swap_gib}G" "$swap_path" 2>/dev/null; then
  sudo dd if=/dev/zero of="$swap_path" bs=1M count="$((swap_gib * 1024))" status=none
fi
sudo chmod 600 "$swap_path"
sudo mkswap "$swap_path" >/dev/null
sudo swapon "$swap_path"
free -h
