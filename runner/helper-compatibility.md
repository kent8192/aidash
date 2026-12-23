# Rolling Execution Pod base updates

`helper_image` in the Execution Pod configuration pins the base image by
digest (ADR 0235). A new digest applies to new launches. Existing Pods keep
their base until replacement.

The Runner reads the helper's manifest from each Pod. It admits work only
when the Pod helper protocol has the Runner's own major version and the
manifest names every capability the operation needs. Unknown optional
capabilities and additional fields are safe to advertise. Every receipt
carries the helper's protocol version. The Runner refuses a receipt with a
missing version or another major.

The base image contains `/opt/aidash/aidash-pod-helper`. The no-argument
`manifest` command must report the manifest that `prepare` installs at
`/.aidash-helpers/manifest.json`. Browser clients read the file directly.
The helpers init container runs `prepare` to populate `/helpers`. `prepare`
writes to the scratch volume only after the guard gate opens. The Runner opens
the gate once it confirmed the UID and the binding of the mounted claim. The
other containers mount `/helpers` read-only at `/.aidash-helpers`. The helper
also runs directly from the base in the disposable probe, canary and reader
Pods.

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

Standard input carries the operation payload. Result recovery and stops use
the target Pod's helper even when admission fails.
