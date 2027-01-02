# Run Environment Acceptance (ADR 0295)

This document describes how to verify the ADR 0295 Run Environment acceptance criteria (`AC1`–`AC20`, plus explicit-stop checkpoint retention `CK15`) in both **scripted** (CI / deterministic, no external vendor credentials) and **live** (real models against any running Aidash deployment) modes.

## Modes and Coverage

| Mode       | Purpose                                                                                                                                                                                                                                        | Covered ACs                                                                                                                                                        | Credentials Required                                      |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------- |
| `scripted` | Full Helm deployment on a 3-node `kind` cluster (1 control-plane + 2 gVisor/TopoLVM sandbox workers) using `scripts/run_environment_model.py`, `scripts/s3_fixture.py`, and the non-production `acceptance` target of `runner/acp.Dockerfile`. | `AC2`–`AC7`, `AC9`–`AC20` (and Runner SIGKILL journal/receipt recovery + `CK15` stop-checkpoint retention). `AC8` is explicitly recorded as `not_run` (live-only). | None                                                      |
| `live`     | Real model / external harness execution against any running Aidash deployment using `scripts/fixtures/run_environment_goal.md` and dynamically generated 6-character PNG code images.                                                          | `AC1`–`AC8` across supported `(engine, auth)` cells, plus refusal proof (`disabled`) for unsupported cells at both Agent registration and Run start.               | Tenant provider API keys or personal subscription sign-in |

## Commands

### 1. Scripted Cluster Acceptance (CI `isolated-runner`)

Builds backend, frontend, PostgreSQL, sandbox (`browser`, `base`, `office`, `data-science`), helper (`pod-base`), guard (`control`), and ACP `acceptance` images before launching a disposable 3-node `kind` cluster:

```bash
AIDASH_KIND_METADATA_SERVER_ABSENT=true \
  scripts/test-cluster.sh kubernetes run-environments
```

To run a subset of checks against an already provisioned cluster and profile directory:

```bash
python3 scripts/run_environment_acceptance.py scripted \
  --kubeconfig /path/to/kubeconfig \
  --image aidash-cluster:local \
  --frontend-image aidash-cluster-frontend:local \
  --postgres-image aidash-cluster-postgres:local \
  --profile /path/to/profile-dir \
  --only AC9,AC11,AC18
```

### 2. Live Acceptance Against a Running Deployment

```bash
python3 scripts/run_environment_acceptance.py live \
  --base http://localhost:20461 \
  --engine internal \
  --auth chatgpt_plan \
  --tenant <tenant-id> \
  --timeout 3600
```

Supported `--engine` values: `internal`, `claude_code`, `codex`, `antigravity`.
Supported `--auth` values: `api_key`, `subscription`, `chatgpt_plan`.

Pass `--token <bearer-or-desktop-token>` or `--cookie <session-cookie>` (or set `AIDASH_ACCEPTANCE_TOKEN` / `AIDASH_ACCEPTANCE_COOKIE`) to authenticate against the target deployment.

### 3. Local Unit Tests (No Cluster Required)

```bash
python3 -m unittest discover -s scripts -p test_run_environment_acceptance.py
```

## Engine × Auth Matrix (`AC1`)

The `live` harness queries the deployment's own public Tenant capability endpoints (`/api/tenants/{tenant_id}` -> `harnesses`, `subscription_harnesses`, `kind`) rather than duplicating isolation rules in Python.

| Engine        | Auth           | Expected Behaviour                                                                                                                  |
| ------------- | -------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `internal`    | `api_key`      | Full `AC2`–`AC8` goal when a provider API-key Connection is configured.                                                             |
| `internal`    | `chatgpt_plan` | Full `AC2`–`AC8` goal when a ChatGPT Plan Connection is configured.                                                                 |
| `claude_code` | `api_key`      | Full `AC2`–`AC8` goal when Egress gateway isolation is active and an Anthropic API-key Connection is configured.                    |
| `claude_code` | `subscription` | Allowed only on `SelfHosted` + `Personal` Tenant with gateway isolation; refused (`disabled`) on Cloud/Dedicated or Shared Tenants. |
| `codex`       | `api_key`      | Full `AC2`–`AC8` goal when Egress gateway isolation is active and an OpenAI API-key Connection is configured.                       |
| `codex`       | `subscription` | Allowed when subscription sign-in is enabled for the Tenant; otherwise refused (`disabled`).                                        |
| `antigravity` | `subscription` | Allowed when subscription sign-in is enabled for the Tenant; otherwise refused (`disabled`).                                        |
| `antigravity` | `api_key`      | Full `AC2`–`AC8` goal when Egress gateway isolation is active and a Gemini API-key Connection is configured.                        |

For every cell that the deployment reports as unsupported, `live` mode verifies that **both** Agent registration (`POST /api/tenants/{tenant}/agents`) **and** Run start are refused, and records the cell as `status: "passed"` with `reason: "disabled"` and explicit refusal evidence (never as exercised).

## Report Format and Exit Codes

Both modes write a machine-readable JSON report to:

```text
private/run-environment/<run-id>/report.json
```

Schema:

```json
{
  "git_sha": "<commit>",
  "dirty": false,
  "mode": "scripted|live",
  "engine": "scripted|internal|claude_code|codex|antigravity",
  "auth": "none|api_key|subscription|chatgpt_plan",
  "results": [
    {
      "id": "AC9",
      "status": "passed|failed|not_run",
      "reason": "...",
      "evidence": {}
    }
  ]
}
```

Exit codes:

- `0`: All executed checks passed and no explicitly requested `--only` check was `not_run`.
- `1`: One or more checks `failed`.
- `2`: Zero failures, but an explicitly requested `--only` check returned `not_run` (for example, `--only AC8` in `scripted` mode).

## What CI Does Not Run

- **Live vendor models and subscriptions (`AC1` live matrix & `AC8` visual reading)**: GitHub Actions has no vendor API keys or personal OAuth logins. `isolated-runner` runs `scripted` mode and explicitly records `AC8` as `not_run` (`reason: "live-only: scripted model cannot visually read rendered slide images"`).
- **Production ACP image publishing**: `runner/acp.Dockerfile` keeps `job` as the final/default stage; the `acceptance` target replaces the three ACP adapters with `runner/acp/fixture-agent.cjs` solely for `scripted` cluster verification and is never published.
