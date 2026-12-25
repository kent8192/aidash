#!/usr/bin/env bash
# Wrapper around `gh pr merge --admin` that pins a same-repo open Ready PR
# targeting `develop/*`, builds and verifies the exact combined merge tree in
# an isolated temporary worktree via `scripts/merge-gate.sh`, re-verifies that
# neither head nor base moved during verification, records all identities on
# the PR, and merges with `--match-head-commit` (ADR 0264).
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
		sed -n '2,10p' "$0"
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

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"
repo=$(gh repo view --json nameWithOwner --jq .nameWithOwner)

read_pr_snapshot() {
	local pr_json ref_json base_ref
	pr_json=$(gh api "repos/${repo}/pulls/${pr_number}")
	base_ref=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["base"]["ref"])' <<< "$pr_json")
	ref_json=$(gh api "repos/${repo}/git/ref/heads/${base_ref}")
	python3 - "$repo" "$pr_json" "$ref_json" <<'PY'
import json
import sys

expected_repo, pr_raw, ref_raw = sys.argv[1], sys.argv[2], sys.argv[3]
pr = json.loads(pr_raw)
ref = json.loads(ref_raw)

state = pr.get("state")
draft = bool(pr.get("draft"))
base_repo = ((pr.get("base") or {}).get("repo") or {}).get("full_name", "")
head_repo = ((pr.get("head") or {}).get("repo") or {}).get("full_name", "")
base_ref = (pr.get("base") or {}).get("ref", "")
head_ref = (pr.get("head") or {}).get("ref", "")
head_sha = (pr.get("head") or {}).get("sha", "")
base_sha = (ref.get("object") or {}).get("sha", "")

errors = []
if state != "open":
    errors.append(f"PR must be open (got state={state!r})")
if draft:
    errors.append("PR must be Ready for review (draft PRs cannot use admin-merge)")
if base_repo != expected_repo or head_repo != expected_repo:
    errors.append(f"PR must belong to the same repository {expected_repo!r} (got base={base_repo!r}, head={head_repo!r})")
if not base_ref.startswith("develop/"):
    errors.append(f"admin-merge is restricted to develop/* base branches (got {base_ref!r})")
if len(head_sha) != 40 or len(base_sha) != 40:
    errors.append(f"Missing authoritative commit SHAs (base={base_sha!r}, head={head_sha!r})")

if errors:
    for err in errors:
        print(f"Refused: {err}", file=sys.stderr)
    sys.exit(1)

print("\t".join([base_ref, base_sha, head_ref, head_sha]))
PY
}

IFS=$'\t' read -r base_ref base_sha head_ref head_sha < <(read_pr_snapshot)

tmp_worktree=""
cleanup() {
	if [[ -n "$tmp_worktree" ]]; then
		git -C "$repo_root" worktree remove --force "$tmp_worktree" >/dev/null 2>&1 || true
		rm -rf "$tmp_worktree"
	fi
}
trap cleanup EXIT

combined_tree=""
gate_summary=""
if "$skip_gate"; then
	gate_summary="skipped (\`--skip-gate\` specified)"
	combined_tree="not-built (--skip-gate)"
else
	# Fetch the exact authoritative base tip and PR head rather than trusting local HEAD.
	git fetch --no-tags origin "refs/heads/${base_ref}"
	fetched_base=$(git rev-parse FETCH_HEAD)
	if [[ "$fetched_base" != "$base_sha" ]]; then
		echo "Refused: fetched ${base_ref} (${fetched_base}) does not match live GitHub base (${base_sha})." >&2
		exit 1
	fi

	git fetch --no-tags origin "refs/pull/${pr_number}/head"
	fetched_head=$(git rev-parse FETCH_HEAD)
	if [[ "$fetched_head" != "$head_sha" ]]; then
		echo "Refused: fetched PR #${pr_number} head (${fetched_head}) does not match live GitHub head (${head_sha})." >&2
		exit 1
	fi

	tmp_worktree=$(mktemp -d "${TMPDIR:-/tmp}/aidash-admin-merge.XXXXXX")
	git worktree add --detach "$tmp_worktree" "$base_sha" >/dev/null
	if ! git -C "$tmp_worktree" \
		-c user.name="aidash-admin-merge" \
		-c user.email="noreply@aidash.local" \
		merge --no-ff -m "Verify combined merge tree for PR #${pr_number}" "$head_sha" >/dev/null; then
		echo "Refused: PR #${pr_number} (${head_sha}) does not merge cleanly onto ${base_ref} (${base_sha})." >&2
		exit 1
	fi
	combined_tree=$(git -C "$tmp_worktree" rev-parse 'HEAD^{tree}')

	if [[ -f "$tmp_worktree/web/package-lock.json" ]]; then
		echo "Installing web dependencies in temporary verification worktree from combined lockfile..."
		(cd "$tmp_worktree" && npm ci --prefix web --no-audit --no-fund)
	fi

	gate_args=()
	"$skip_clippy" && gate_args+=(--skip-clippy)
	(cd "$tmp_worktree" && scripts/merge-gate.sh "${gate_args[@]}")
	if "$skip_clippy"; then
		gate_summary="passed \`scripts/merge-gate.sh --skip-clippy\` on combined tree \`${combined_tree:0:12}\`"
	else
		gate_summary="passed \`scripts/merge-gate.sh\` on combined tree \`${combined_tree:0:12}\`"
	fi
fi

# Re-verify live PR head, base, draft, and open status immediately before merging.
IFS=$'\t' read -r live_base_ref live_base_sha _live_head_ref live_head_sha < <(read_pr_snapshot)
if [[ "$live_base_ref" != "$base_ref" || "$live_base_sha" != "$base_sha" || "$live_head_sha" != "$head_sha" ]]; then
	echo "Refused: PR #${pr_number} or ${base_ref} changed during verification (base ${base_sha} -> ${live_base_sha}, head ${head_sha} -> ${live_head_sha}). Re-run on the updated commits." >&2
	exit 1
fi

comment_body=$(cat <<EOF
Admin bypass merge recorded via \`scripts/admin-merge.sh\` (ADR 0264).

- **Reason**: ${reason}
- **Target**: \`${repo}\` \`${base_ref}\` @ \`${base_sha}\`
- **PR Head**: \`${head_ref}\` @ \`${head_sha}\`
- **Verified combined tree**: \`${combined_tree}\`
- **Local merge gate**: ${gate_summary}
EOF
)

if "$dry_run"; then
	echo "=== DRY RUN: would post PR #${pr_number} comment ==="
	printf '%s\n' "$comment_body"
	echo "=== DRY RUN: would run: gh pr merge ${pr_number} --repo ${repo} --admin --${method} --match-head-commit ${head_sha} ==="
	exit 0
fi

gh pr comment "$pr_number" --repo "$repo" --body "$comment_body"
gh pr merge "$pr_number" --repo "$repo" --admin "--${method}" --match-head-commit "$head_sha"
