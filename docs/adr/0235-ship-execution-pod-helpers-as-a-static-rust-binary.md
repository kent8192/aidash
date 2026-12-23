---
status: accepted
---

# 0235. Ship Execution Pod helpers as a static Rust binary

[ADR 0149](0149-stream-the-execution-pod-helper-per-exec.md) streamed Python code on each exec so a Runner update could leave running Pods alone. A missing module could then break an operation after placement (#1480). We supersede that decision in #2018. Helper changes now require a base rollout.

Build the digest-pinned Execution Pod base with `runner/control.Dockerfile --target pod-base`. Give `pod-base` and `control` independent final stages so a control-only change leaves the base digest alone. Ship one static musl Rust binary, `aidash-pod-helper`, for each of amd64 and arm64.

The binary does all helper work inside the Pod. It prepares the Pod and the guest root, enters the guest, supervises and stops commands, and serves files, System changes, Task Layer checkpoints, MCP sessions and the Execution Pod probes. No exec carries helper code, and the base needs no interpreter, shared library or loader.

## Guest entry

PID 1 holds the file descriptor for the Task Layer's shared `flock` for its entire lifetime. A separate single-threaded `guest-exec` process performs namespace entry (`setns`), `chroot`, capability changes and seccomp setup before starting any async runtime. Set `PR_SET_DUMPABLE=0` before reading secrets.

Clamp the guest and probe process limits to the inherited finite hard ceiling (#1819). Set both soft and hard `RLIMIT_NPROC` to the resulting limit. Generate the seccomp BPF filter in pure Rust. Verify under gVisor on both amd64 and arm64 that `setrlimit` where available and `prlimit64` cannot write that limit, while reads including `prlimit64` with a null new limit succeed. Refuse admission if installation or verification fails.

## Versions and restarts

Negotiate SemVer and required capabilities independently at five boundaries. The server negotiates with the Runner. The Runner negotiates separately with the Pod helper, Node guard, Sandbox and ACP. Every peer must share the Runner's major version for its boundary. A Pod helper also sends its version in every receipt. Accept additive minor changes and ignore unknown fields. Version durable journal and receipt formats independently of each other and of the wire protocols.

Check advertised versions and capabilities before placement. After start, verify the actual peers' evidence against the placement requirements before admitting work. A mismatch blocks new work. Continue supervising accepted commands and honoring stops.

These rules hold when the Runner restarts or is replaced:

- The supervisors in the Pods keep running, and the Runner recovers accepted results from its journal and from the Pod.
- A repeated command with the same operation ID and request identity returns its record and starts nothing again. The same ID with another request is a conflict.
- A stop obligation remains until the stop is proved.
- A billing receipt remains until the server acknowledges it.

A release names one Runner digest and one base digest. Deploy them together.

The Runner reports the Pod UID, base digest, compatibility and live processes. The server owns transitions in `aidash-domain` (#1731). On the first pending base update it persists a deadline at most 24 hours away for that UID. Later publishes never extend it. Only time-limited Background processes can defer replacement, and only while within their limits. Incompatibility or immediate application by a Deployment Administrator bypasses deferral. Record `pod_updated` on replacement or incompatibility, including immediate application.
