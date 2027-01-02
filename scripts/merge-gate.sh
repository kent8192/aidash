#!/usr/bin/env bash
# The gate to run on the exact tree before `gh pr merge --admin` (#1200, ADR 0264).
#
# An admin merge skips hosted CI, so these are the checks that caught merge
# breakage in past sweeps: static checks and their tests, CI scope/aggregate
# contracts, workspace and runner checks, optional clippy, the enterprise
# lockfile, migration graph/seeds, generated API/web types, Bruno contracts,
# and formatting. It never starts a database; develop's Release CI runs the
# DB-backed and full E2E suites after merge.
#
# Usage: scripts/merge-gate.sh [--skip-clippy]
set -uo pipefail

skip_clippy=false
while (($#)); do
	case "$1" in
	--skip-clippy)
		skip_clippy=true
		shift
		;;
	*)
		echo "Usage: scripts/merge-gate.sh [--skip-clippy]" >&2
		exit 2
		;;
	esac
done

cd "$(git rev-parse --show-toplevel)" || exit 1
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"
failed=()

step() {
	local name=$1
	shift
	echo "== $name"
	if "$@"; then
		echo "ok   $name"
	else
		echo "FAIL $name"
		failed+=("$name")
	fi
}

target_dir() {
	cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])'
}

step "static checks" python3 scripts/static_checks.py all
step "static check tests" python3 -m unittest scripts/test_static_checks.py
step "CI contract tests" python3 -m unittest \
	scripts/test_ci_scope.py \
	scripts/test_ci_success_aggregate.py \
	scripts/test_prune_ci_queue.py \
	scripts/test_setup_ci_swap.py \
	scripts/test_admin_merge.py \
	scripts/test_artifact_restore.py
step "cargo check" cargo check --workspace --all-targets --locked --message-format short
step "runner check" cargo check --manifest-path runner/Cargo.toml --workspace --all-targets --locked --message-format short
step "enterprise lockfile" cargo metadata --format-version 1 --locked --manifest-path enterprise/Cargo.toml --no-deps -q >/dev/null
if ! "$skip_clippy"; then
	step "runner clippy" cargo clippy --manifest-path runner/Cargo.toml --locked --all-targets -- -D warnings
	step "workspace clippy" cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
fi
step "build manage" cargo build --bin manage --locked --message-format short
manage="$(target_dir)/debug/manage"
step "migration graph" bash -c "cd server && '$manage' makemigrations --state-source files --dry-run --check"
step "migration seeds" bash -c "cd server && '$manage' migrationseeds --check"
if [[ -f web/package-lock.json && ! -x web/node_modules/.bin/orval ]]; then
	step "web dependencies" npm ci --prefix web --no-audit --no-fund
fi
step "generated API" env AIDASH_MANAGE_BINARY="$manage" bash scripts/generate-api.sh
step "web types" bash -c "cd web && npx tsc -b"
step "Bruno contracts" python3 scripts/bruno_contracts.py --binary "$manage"
step "Bruno contract tests" python3 scripts/test_bruno_contracts.py
step "formatting" cargo fmt --all --check
# Regenerated files must already be committed.
# shellcheck disable=SC2016
step "clean tree" bash -c 'test -z "$(git status --porcelain)" || { git status --short; false; }'

if ((${#failed[@]})); then
	echo "merge gate failed: ${failed[*]}"
	exit 1
fi
echo "merge gate passed at $(git rev-parse --short HEAD)"
