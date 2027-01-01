# Scratch Space and Artifacts

Aidash creates a private Scratch Space for each Run. Other Runs cannot
mount it, even if they use the same Agent version on the same Task.
A Run can publish selected results at any time.

| Event                     | Private files                                                                                          | Published Artifacts                                                  |
| ------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------- |
| A Pod stops unexpectedly. | The same Run can restore its latest verified checkpoint. Aidash reports any gap since that checkpoint. | Peers retain access to each published version.                       |
| A participant retires.    | Termination removes its Scratch Space. A replacement starts with its own files.                        | The replacement can read the published versions.                     |
| An author edits a draft.  | Only the author sees the changes until publication.                                                    | An existing version is immutable. Publication creates a new version. |

## Excluding files from checkpoints

Put disposable dependencies in `env/` at the Scratch root. Checkpoints
skip that directory by default. A nested `project/env/` is kept. Exclusion
leaves live files in place, but they will be absent after a restore.
Keep lockfiles and setup scripts outside excluded directories.

Checkpoints also skip `node_modules/`, `.venv/`, `__pycache__/`,
`.pytest_cache/`, `.mypy_cache/`, `.ruff_cache/`, `.tox/`, `.gradle/` and
`.cargo/registry/`. Keep a dependency or add exclusions with a UTF-8
`.archiveignore` at the Scratch root (up to 64 KiB). To skip
temporary files while keeping a test fixture, use these Git ignore patterns:

```gitignore
*.tmp
!fixture.tmp
```

Rules in this file apply after the defaults. The last matching rule wins. Use `!/env/` to keep the
root environment. To include a file inside an excluded directory, include
its parent directories first. The root rule file stays in the checkpoint. Invalid syntax fails the save.
The rules only affect new Scratch checkpoints. They do not change existing
archives, session state, credentials or explicit Artifact publication.

## Publishing a handover

For a long [Work Claim](shared-tasks.md#work-claims), publish completed
units while the claim is valid. Include the input version and range.
For example, if the first Run publishes pages 1 through 20 of revision 3,
a peer can read that exact Artifact and continue at page 21. The peer
cannot recover unpublished edits by requesting the first Run's checkpoint.

List or publish versions at
`/api/workspaces/{ws}/tasks/{task_id}/artifacts` with `GET` or `POST`.
Read the bytes of a specific version with
`GET /api/workspaces/{ws}/artifacts/{artifact_id}/versions/{ver}/content`.
A [Completion Candidate](goals.md) names the exact versions for judgment.

## Commands and Plugin data

Commands run in isolation. Shell commands use Bash when the image provides
`/bin/bash` and `/bin/sh` otherwise. For portable commands, use POSIX shell
syntax. The shell ignores a startup file named in the image's `BASH_ENV`.

[Connections](connections-and-plugins.md) control external access. A
checkpoint never publishes private Plugin data. Persisting that data
requires a separate opt-in and a version check.
