#!/usr/bin/env bash
# Admit and activate swap space on GitHub-hosted Linux runners so aidash_server
# codegen does not trigger the host OOM killer or drop the runner agent
# (ADR 0269, ADR 0264, #1865).
#
# Admission contract:
# - Target usable swap:  AIDASH_CI_SWAP_GIB (default 32 GiB: one server compiler
#   needs over 33 GiB of memory and swap together, and dies when both run out)
# - Minimum usable swap: AIDASH_CI_SWAP_MIN_GIB (default 8 GiB; fails closed below minimum)
# - Disk reserve:        AIDASH_CI_SWAP_RESERVE_GIB (default 12 GiB kept free on /)
# - `--verify` re-checks active swap and the root disk reserve after cache restore.
# - Idempotent path verifies active swap size meets the minimum and recreates
#   any undersized swapfile instead of silently accepting it.
set -euo pipefail

verify_only=false
if (($# > 0)); then
  case "$1" in
    --verify)
      verify_only=true
      shift
      ;;
    *)
      echo "Usage: scripts/setup-ci-swap.sh [--verify]" >&2
      exit 2
      ;;
  esac
fi
if (($# > 0)); then
  echo "Usage: scripts/setup-ci-swap.sh [--verify]" >&2
  exit 2
fi

if [[ ${GITHUB_ACTIONS:-} != true || $(uname -s) != Linux ]]; then
  echo "Swap setup runs only on GitHub-hosted Linux runners; skipping." >&2
  exit 0
fi

swap_path="${AIDASH_CI_SWAP_FILE:-/swapfile-ci}"
requested_gib="${AIDASH_CI_SWAP_GIB:-32}"
min_gib="${AIDASH_CI_SWAP_MIN_GIB:-8}"
reserve_gib="${AIDASH_CI_SWAP_RESERVE_GIB:-12}"

if (( min_gib < 1 || requested_gib < min_gib )); then
  echo "Invalid swap configuration: requested=${requested_gib}GiB min=${min_gib}GiB" >&2
  exit 2
fi

gib_bytes=$((1024 * 1024 * 1024))
min_bytes=$((min_gib * gib_bytes))
reserve_bytes=$((reserve_gib * gib_bytes))
page_bytes=$(getconf PAGESIZE)
# Linux reserves the first page for the swap header. All admission sizing
# is in bytes so df's GiB rounding cannot consume the disk reserve.
if [[ ! "$page_bytes" =~ ^[0-9]+$ ]] || (( page_bytes <= 0 )); then
  echo "Could not determine the Linux page size" >&2
  exit 1
fi

active_swap_bytes() {
  swapon --show=NAME,SIZE --bytes --noheadings 2>/dev/null \
    | awk -v target="$1" '$1 == target { print $2; found=1; exit } END { if (!found) print 0 }'
}

free_root_bytes() {
  df -B1 --output=avail / | tail -n 1 | tr -d '[:space:]'
}

check_reserve() {
  if [[ ! "$1" =~ ^[0-9]+$ ]]; then
    echo "Could not determine free disk space on /" >&2
    exit 1
  fi
  if (( $1 < reserve_bytes )); then
    echo "Insufficient free disk ($1 bytes) to retain the ${reserve_gib}GiB root disk reserve." >&2
    free -h
    exit 1
  fi
}

avail_bytes=$(free_root_bytes)
if [[ ! "$avail_bytes" =~ ^[0-9]+$ ]]; then
  echo "Could not determine free disk space on /" >&2
  exit 1
fi

existing_bytes=$(active_swap_bytes "$swap_path")
if "$verify_only"; then
  if (( existing_bytes < min_bytes )); then
    echo "Active CI swap at ${swap_path} is below minimum (${existing_bytes} bytes < ${min_bytes} bytes)." >&2
    free -h
    exit 1
  fi
  check_reserve "$avail_bytes"
  existing_gib=$((existing_bytes / gib_bytes))
  echo "CI swap verified after cache restore: min=${min_gib}GiB achieved=${existing_gib}GiB achieved_bytes=${existing_bytes} root_free_bytes=${avail_bytes}"
  exit 0
fi

if (( existing_bytes > 0 )); then
  existing_gib=$((existing_bytes / gib_bytes))
  if (( existing_bytes >= min_bytes )); then
    check_reserve "$avail_bytes"
    echo "CI swap active: requested=${requested_gib}GiB min=${min_gib}GiB achieved=${existing_gib}GiB achieved_bytes=${existing_bytes} root_free_bytes=${avail_bytes} (already active at ${swap_path})"
    free -h
    exit 0
  fi
  echo "Existing swap at ${swap_path} is undersized (${existing_gib}GiB < min ${min_gib}GiB); recreating." >&2
  sudo swapoff "$swap_path"
  sudo rm -f "$swap_path"
  avail_bytes=$(free_root_bytes)
fi

check_reserve "$avail_bytes"
max_file_bytes=$(( (avail_bytes - reserve_bytes) / page_bytes * page_bytes ))
min_file_bytes=$(( (min_bytes + page_bytes - 1) / page_bytes * page_bytes + page_bytes ))
if (( max_file_bytes < min_file_bytes )); then
  echo "Insufficient free disk (${avail_bytes} bytes) to allocate required minimum ${min_gib}GiB usable swap plus header while reserving ${reserve_gib}GiB." >&2
  free -h
  exit 1
fi

swap_file_bytes=$(( (requested_gib * gib_bytes + page_bytes - 1) / page_bytes * page_bytes + page_bytes ))
if (( swap_file_bytes > max_file_bytes )); then
  swap_file_bytes="$max_file_bytes"
fi

echo "Allocating ${swap_file_bytes}-byte swapfile at ${swap_path} (requested=${requested_gib}GiB min=${min_gib}GiB root_free_bytes=${avail_bytes} reserve=${reserve_gib}GiB)"
sudo rm -f "$swap_path"
if ! sudo fallocate -l "$swap_file_bytes" "$swap_path" 2>/dev/null; then
  sudo dd if=/dev/zero of="$swap_path" bs=1M iflag=count_bytes count="$swap_file_bytes" status=none
fi
sudo chmod 600 "$swap_path"
sudo mkswap "$swap_path" >/dev/null
post_avail_bytes=$(free_root_bytes)
check_reserve "$post_avail_bytes"
sudo swapon "$swap_path"

achieved_bytes=$(active_swap_bytes "$swap_path")
achieved_gib=$((achieved_bytes / gib_bytes))
if (( achieved_bytes < min_bytes )); then
  echo "Activated swap at ${swap_path} is below minimum (${achieved_bytes} bytes < ${min_bytes} bytes)." >&2
  free -h
  exit 1
fi

post_avail_bytes=$(free_root_bytes)
check_reserve "$post_avail_bytes"
echo "CI swap active: requested=${requested_gib}GiB min=${min_gib}GiB achieved=${achieved_gib}GiB achieved_bytes=${achieved_bytes} root_free_bytes=${post_avail_bytes}"
free -h
