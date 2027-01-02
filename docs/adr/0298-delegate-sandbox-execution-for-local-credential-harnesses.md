---
status: accepted
---

# Delegate Sandbox execution from an Authentication environment for local-credential harnesses

`Claude Code` and `Codex` personal subscriptions isolate OAuth credentials through the [ADR 0295](0295-rebuild-run-environments-from-scratch-checkpoints.md) Egress OAuth broker, so no token enters the Execution Pod. `Antigravity` (`agy`) personal subscription OAuth stores credentials locally, offers an API gateway mode only for Gemini API keys, and invokes neither `terminal/*` nor `fs/*` delegation over ACP.

For `Antigravity` personal subscription Runs in a `Personal Tenant` on `SelfHosted` Deployments, run two containers with separate process and mount namespaces (`shareProcessNamespace: false`) inside the Run's Execution Pod: an **Authentication environment** running `aidash-acp` and `agy`, and a **Sandbox** running the pinned base or custom image. Keep single-container Execution Pods for internal Models, API-key Connections and brokered harnesses.

- **Stateless, replaceable Pod.** Store the encrypted authentication state in `identity.external_agent_profiles` (bounded at 64 KiB). Materialize it into memory-backed storage inside the Authentication environment only during an active turn, renew expiring credentials beforehand in a single-lease short-lived auth Pod, and commit any in-turn refresh back under a monotonic CAS before wiping turn memory. Idle release, pause, node loss and Pod replacement lose no authentication state.
- **Full subprocess delegation and path confinement.** Share `/work`, read-only `/context` and a local execution socket between the two containers so `agy`'s native file tools operate directly on `/work`, while mounting `/work` `noexec` in the Authentication environment and rejecting paths or symlinks that resolve outside `/work` or `/context`. Forward every subprocess — shell `run_command` calls via a static shell forwarder, Agent Plugin `stdio` MCP servers and command hooks — over the socket to `aidash-pod-helper` inside the Sandbox. Allow in-turn background commands and subagents, and terminate and confirm all processes in both containers on turn end, cancellation or Pod suspension.
- **Resource accounting.** Preserve the full `ScratchSettings` CPU and memory budget for the Sandbox; allocate the Authentication environment's overhead on top of that budget and include the combined total in Runner node admission and reservation.
- **Network and `search_web` boundary.** Limit the Authentication environment's outbound traffic to Google authentication and Cloud Code endpoints via the Deployment vendor proxy. Permit `agy`'s built-in `search_web` only when the Workspace allows all hosts (`HostAllowlist::All`), denying it in host-restricted Workspaces; arbitrary network fetches execute inside the Sandbox through the Workspace Egress proxy.
- **Unified usage and prompt-cache observability.** Capture `input_tokens`, `cache_read_tokens` and `output_tokens` reported by the harness and record them into `inference_attempts` (`included`) and `RunActivity` alongside Egress-metered `Claude Code`, `Codex` and internal Model Runs.

## Considered Options

- **Single-container `chroot` separation.** Rejected: root-equivalent package installation inside a shared PID namespace can inspect outer processes through `/proc/<pid>/root` and `/proc/<pid>/environ`.
- **Reverse-proxying `cloudcode-pa` `/v1internal` traffic in the Egress gateway.** Rejected: `agy` provides no supported placeholder-token broker mode for subscription OAuth and speaks internal upstream RPCs.
- **Separate Authentication Pod over Runner HTTP.** Rejected: placing `/work` in another Pod breaks direct POSIX file access for `agy`'s native read, edit and search tools.
