# GitHub Labels

## Label Definitions

[`.github/labels.yml`](../.github/labels.yml) is the source of truth for repository
label names, colors, and descriptions. It uses the same YAML list of `name`,
`color`, and `description` entries as Reinhardt's label definitions.

When changing label definitions, update this catalog and the relevant guidance
below together. Apply the intended metadata changes on GitHub with
[`gh label create --force`](https://cli.github.com/manual/gh_label_create), then
verify them against the live inventory. Renames and deletions require an explicit
migration. Issue/PR assignments are managed separately using the steps below.

## Select Labels

Before creating or updating an Issue or PR, inspect the repository's current labels
and descriptions:

```bash
gh label list --repo kent8192/aidash --limit 200 --json name,description
```

Use exact names from this live inventory. Templates and the examples below may lag
behind it. Reuse existing labels; creating, renaming, or deleting repository labels
belongs in a task that explicitly changes the label taxonomy. If a narrower label
is unavailable, use the appropriate type label and describe the scope in the body.

For implementation Issues and PRs, choose one primary type based on the main
purpose of the work:

| Label           | Use for                                                                                           |
| --------------- | ------------------------------------------------------------------------------------------------- |
| `bug`           | Defects and their fixes, including regressions, broken CI, and performance defects.               |
| `enhancement`   | Features and improvements, including refactoring, maintenance, and optimization without a defect. |
| `documentation` | Work limited to documentation, instructions, or contribution templates.                           |

Use `question` for information requests. On implementation items, add it while
clarification is needed and remove it once the missing information is supplied.
Use `research` for literature reviews, paper analyses, spikes, or architecture
explorations before committing to an implementation design.
Classify each PR from its actual changes rather than copying all labels from its
linked Issue. Supporting documentation or tests do not change a fix's primary type.

Add supplementary labels only when their meaning applies:

- `breaking-change`: add alongside the type label when existing APIs, stored data,
  configuration, or runtime behavior become incompatible, even if Rust signatures
  stay the same. Keep the PR's breaking-change assessment, migration guidance, and
  Conventional Commit `!` marker consistent with this label.
- `accessibility`: barriers affecting people with disabilities.
- `after-release`: work deliberately deferred until after the first release, to be
  reconsidered then. Keep such an Issue out of release umbrellas and say in its body
  what should be reassessed.
- `help wanted` or `good first issue`: an explicit request for help or a bounded
  task suitable for newcomers, respectively.
- `duplicate`, `invalid`, or `wontfix`: a recorded triage decision. Link the
  canonical Issue for duplicates and explain invalid or wontfix decisions. Closing
  an Issue or merging a PR alone does not justify these labels.

## Severity and Priority

Use `severity:*` for observed impact and `priority:*` for scheduling urgency.
Assess them independently: impact alone does not determine when work should be
scheduled. Add at most one label from each family when the classification is
known and applicable; leave it unset otherwise. When reassessing a classification,
replace the previous label in that family and preserve other valid labels.

### Severity

| Label               | Meaning                                                                                  |
| ------------------- | ---------------------------------------------------------------------------------------- |
| `severity:critical` | Critical impact: core functionality unavailable, data loss, or severe security exposure. |
| `severity:high`     | Major impact: important functionality is broken with no practical workaround.            |
| `severity:medium`   | Moderate impact: functionality is impaired, but a practical workaround exists.           |
| `severity:low`      | Minor impact: limited disruption, cosmetic defects, or small usability issues.           |

### Priority

| Label         | Meaning                                                                             |
| ------------- | ----------------------------------------------------------------------------------- |
| `priority:P0` | Immediate: address before other planned work; blocks release or ongoing operations. |
| `priority:P1` | High: schedule in the next available work cycle.                                    |
| `priority:P2` | Normal: schedule through regular backlog planning.                                  |
| `priority:P3` | Low: address when capacity permits; may be deferred.                                |

## Apply and Verify

1. Apply labels during creation with `gh issue create --label` or
   `gh pr create --label`; checking boxes or mentioning labels in a body does not
   apply them on GitHub.
2. When triaging an existing item, starting its implementation, or changing scope,
   inspect its current labels and reassess them. Use `gh issue edit --add-label`
   or `gh pr edit --add-label` for missing labels and `--remove-label` only for
   labels that no longer apply. Preserve other valid labels.
3. Before reporting completion, read back the labels using the commands below.
   Confirm the primary type and any supplementary labels match the final scope.
   If access or permissions prevent applying or verifying labels, report that
   specific blocker rather than claiming labeling is complete.

```bash
gh issue view <number> --repo kent8192/aidash --json number,url,labels
gh pr view <number> --repo kent8192/aidash --json number,url,labels
```
