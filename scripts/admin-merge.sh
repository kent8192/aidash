#!/usr/bin/env bash
# Wrapper around `gh pr merge --admin` that runs scripts/merge-gate.sh first
# and records the bypass reason and local verification outcome on the PR (ADR 0263).
#
# Usage:
#   scripts/admin-merge.sh <pr-number> --reason "<why admin bypass is needed>" \
#     [--method squash|merge|rebase] [--skip-clippy] [--skip-gate] [--dry-run]
set -euo pipefail

pr_number=""
reason=""
method="squash"
skip_clippy=false
skip_gate=false
dry_run=false

while (($#)); do
	case "$1" in
	--reason)
		reason="${2:?--reason requires a non-empty explanation}"
		shift 2
		;;
	--method)
		method="${2:?--method requires squash, merge, or rebase}"
		shift 2
		;;
	--skip-clippy)
		skip_clippy=true
		shift
		;;
	--skip-gate)
		skip_gate=true
		shift
		;;
	--dry-run)
		dry_run=true
		shift
		;;
	-h|--help)
		sed -n '2,8p' "$0"
		exit 0
		;;
	*)
		if [[ -z "$pr_number" && "$1" =~ ^[0-9]+$ ]]; then
			pr_number="$1"
			shift
		else
			echo "Unexpected argument: $1" >&2
			exit 2
		fi
		;;
	esac
done

if [[ -z "$pr_number" || -z "$reason" ]]; then
	echo "Usage: scripts/admin-merge.sh <pr-number> --reason \"<why>\" [--method squash|merge|rebase] [--skip-clippy] [--skip-gate] [--dry-run]" >&2
	exit 2
fi

case "$method" in
	squash|merge|rebase) ;;
	*) echo "Invalid --method '$method'; expected squash, merge, or rebase" >&2; exit 2 ;;
esac

cd "$(git rev-parse --show-toplevel)"
head_sha=$(git rev-parse HEAD)

gate_summary=""
if "$skip_gate"; then
	gate_summary="skipped (\`--skip-gate\` specified)"
else
	gate_args=()
	"$skip_clippy" && gate_args+=(--skip-clippy)
	scripts/merge-gate.sh "${gate_args[@]}"
	if "$skip_clippy"; then
		gate_summary="passed \`scripts/merge-gate.sh --skip-clippy\` at \`${head_sha:0:10}\`"
	else
		gate_summary="passed \`scripts/merge-gate.sh\` at \`${head_sha:0:10}\`"
	fi
fi

comment_body=$(cat <<EOF
Admin bypass merge recorded via \`scripts/admin-merge.sh\` (ADR 0263).

- **Reason**: ${reason}
- **Local merge gate**: ${gate_summary}
- **Verified tree**: \`${head_sha}\`
EOF
)

if "$dry_run"; then
	echo "=== DRY RUN: would post PR #${pr_number} comment ==="
	printf '%s\n' "$comment_body"
	echo "=== DRY RUN: would run: gh pr merge ${pr_number} --admin --${method} ==="
	exit 0
fi

gh pr comment "$pr_number" --body "$comment_body"
gh pr merge "$pr_number" --admin "--${method}"
