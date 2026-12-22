# Rolling Execution Pod base updates

Keep the Python Runner from Stack A1 available for rollback (ADR 0235).
Set the digest-pinned `helper_image` and the corresponding launch metadata
together. These settings apply to new launches. Existing Pods retain their
own ABI until replacement.

| Execution Pod setting          | Environment fallback     | Value                                                                                                        |
| ------------------------------ | ------------------------ | ------------------------------------------------------------------------------------------------------------ |
| `helper_base_abi`              | `AIDASH_HELPER_BASE_ABI` | `rust` or `python` (unset preserves an existing undeclared `helper_image` pin on `python`; `rust` otherwise) |
| `helper_manifest`              | `AIDASH_HELPER_MANIFEST` | JSON object from the release's `aidash-pod-helper manifest`, override for other releases                     |
| `required_helper_capabilities` |                          | Additional required names, checked against both peers                                                        |

The Python Runner supplies the streamed manifest locally. The static base
must provide the operation families in `helper_protocol.CAPABILITIES`.
A binary that advertises only `manifest` cannot run a Task. The no-argument
`manifest` command must report the manifest installed by `prepare` at
`/.aidash-helpers/manifest.json`. Browser clients read the file directly.
The Pod helper protocol accepts released versions in majors 2 and 1.
Unknown optional capabilities and additional fields are safe to advertise.

The base image contains `/opt/aidash/aidash-pod-helper`. The helpers
init container runs `prepare` to populate /helpers. `prepare` writes to the
scratch volume only after the guard gate opens. The Runner opens the gate
once it confirmed the UID and the binding of the mounted claim. The other
containers mount /helpers read-only at /.aidash-helpers. The helper also runs
directly from the base in the disposable probe, canary and reader Pods.

| Purpose                      | Static helper arguments                                                                                                                                     |
| ---------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Guard gate                   | `prepare guard-waiting` exits zero when waiting, then `prepare guard-ready LIMIT` publishes the verified process limit atomically                           |
| Image and Pod startup        | `image-environment`, `bootstrap`, `ready`                                                                                                                   |
| Warm claim and execution     | `claim-task PLACEMENT`, `fenced-exec PLACEMENT DEADLINE COMMAND...`                                                                                         |
| Guest entry                  | `guest-exec MODE ROOT CWD COMMAND...`                                                                                                                       |
| Image volume                 | `probe image-volume /image`                                                                                                                                 |
| Network controls             | `network-canary serve HTTP UDP NONCE`, `connect IP PORT`, `positive TARGETS`, `udp-control IP PORT NONCE`, `control-seen`, `seen` under the same subcommand |
| Active or offline checkpoint | `checkpoint` for a live layer, `checkpoint wait 1850` for the offline reader, then `checkpoint ACTION PLACEMENT DEADLINE`                                   |
| Guest MCP                    | `mcp serve SOCKET CONFIG`, `mcp ping SOCKET`, `mcp call SOCKET TIMEOUT`                                                                                     |

Other streamed operations keep their operation names and positional
arguments. Standard input starts with the operation payload. Python
bundle framing is exclusive to the legacy transport. Result recovery and
stops use the target Pod's bootstrap command even when admission fails.

Both health routes retain the original fields. The Runner advertises its
wire version separately from the URL and the configured Pod release.
A null version and empty capability list mean a legacy peer supplied no
SemVer evidence. They grant no capabilities.
