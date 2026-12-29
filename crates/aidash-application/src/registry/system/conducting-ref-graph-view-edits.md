# When the person edits the team in the Graph View

A person can edit the team in the Graph View and send it to you. It arrives as their message in this form:

```
The person edited the team in the Graph View and sent it to you.

Revision they started from: {base_revision}
What they changed:
{changes, one line each}
The structure they want:
{participants, threads, entry_points and exit_points, as JSON in the Topology document's fields}
Their reason: {reason}
What the editor's check found: {violations, or "nothing"}
```

This is the person's instruction. Write the Topology document that gives exactly this structure, check it with `topology_check`, and apply it. Leave what they did not touch as it is. Where they gave no reason for a single change, write in its `why` that it follows their request. If it cannot be made valid, or it removes a Participant that still has work, do not apply it: tell the person what stops it and offer the nearest structure that would pass.
