#!/usr/bin/env bash
# Configure only ephemeral Linux Actions runners; leave local sources alone.
set -euo pipefail
if [[ ${GITHUB_ACTIONS:-} != true || $(uname -s) != Linux ]]; then exit 0; fi

# Some hosted runners leave this cloud-init output empty (runner-images#15501).
ubuntu_sources=/etc/apt/sources.list.d/ubuntu.sources
ubuntu_template=/etc/cloud/templates/sources.list.ubuntu.deb822.tmpl
if [[ ! -s $ubuntu_sources && -s $ubuntu_template ]]; then
  echo 'Restoring missing Ubuntu APT sources from the runner image template.'
  sudo install -m 0644 "$ubuntu_template" "$ubuntu_sources"
fi

# Hosted Ubuntu resolves package URLs through apt-mirrors.txt as well as direct
# entries. See docs/operations/ci-coverage.md for evidence and removal conditions.
shopt -s nullglob
for source in /etc/apt/apt-mirrors*.txt /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do
  if [[ -f $source ]]; then
    sudo sed -Ei 's|https?://(azure\.)?archive\.ubuntu\.com/ubuntu|https://archive.ubuntu.com/ubuntu|g' "$source"
  fi
done
sudo tee /etc/apt/apt.conf.d/99-aidash-ci-timeouts >/dev/null <<'APT'
Acquire::Retries "3";
Acquire::http::Timeout "30";
Acquire::https::Timeout "30";
APT

# These jobs install distribution packages only. A failing third-party index
# on the hosted image must not block Ubuntu's signed archives (run 48913392840).
if [[ ${RUNNER_ENVIRONMENT:-} == github-hosted && -s $ubuntu_sources ]]; then
  sudo tee /etc/apt/apt.conf.d/99-aidash-ci-archives >/dev/null <<'APT'
Dir::Etc::sourcelist "sources.list.d/ubuntu.sources";
Dir::Etc::sourceparts "-";
APT
fi
