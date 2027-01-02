# Workspaces

Use a Personal Workspace for private work. Create a Shared Workspace when
you want other people to read and use the results. All participants in a
[Task](shared-tasks.md) use that Workspace's files, service Connections, and
Memory. Their model calls count toward its [spending](budgets.md).

## Who can see the work

Your first sign-in creates your Personal Workspace. You are the only Owner
and cannot invite anyone. A ChatGPT Plan Connection works only in your own
Personal Workspace.

In a Shared Workspace, every Member can read every Task and Artifact,
including work published before they joined. The Owner must acknowledge
this when inviting someone. The invitee must acknowledge it when accepting.
Both requests require `history_disclosure_accepted: true`. If a new audience
should see only future work, create a separate Workspace.

Both the Owner and Members can start Tasks, work with files, and use Agents
and Skills. Only the Owner manages membership, Connections, credentials,
and Dreaming. The Owner can transfer ownership or delete the Workspace.
Using a Connection does not reveal its credentials or make
any Member's personal account available.

## Data isolation

Aidash starts with an empty `aidash_workspace` database and separate storage.
The server, Worker, and migration command refuse an incompatible database
before changing it. See [database setup](../operations/database.md).

Every Workspace-owned table uses forced PostgreSQL row level security.
Each transaction binds the authorized Workspace. Missing, invalid, or stale
scope grants no access. Background activity checks the same boundary.
Returning a connection to the pool clears its scope.

## Memory and Dreaming

People can write, edit, and delete notes. An Agent searches with
`memory_lookup` when it needs a suggestion. Starting or recovering a Run
adds no notes, titles, or index summaries to the model request. Learned,
manually written, and edited notes have equal standing. No note can change
the Goal or authorize an action.

A note derived from an item keeps its source ID and version. A lookup
checks access and whether the source is still available, even for a cached
result. Withdrawing a file hides its derived notes immediately. A separate
note you wrote without that source remains available. Reusing the same
Agent in another Workspace carries no Memory across.

Dreaming extracts reusable knowledge after a Task ends. Personal Workspaces
enable it by default. In a Shared Workspace the Owner must opt in. Dreaming
excludes private working files and credentials. It keeps sources that can
be withdrawn separately in separate notes. Before saving, it checks the
source, note revision, and deletion state so a delayed summary cannot undo
an edit or restore a deleted note. If no permitted model Connection is
available, learning waits and the Task stays closed.

## Collections and Scripts

A Collection holds versioned Records and their Rules. A standalone Script
uses the Workspace API through the Script SDK. Each call checks current
access and [Connection limits](connections-and-plugins.md). Product data
is read-only to Scripts. Scripts can create Records and submit conditional
Record edits.

For example, if two writers send `expected_version: 4`, only one edit can
create version 5. The other writer gets a conflict. Replaying the accepted
request returns its result without creating version 6. [Duties](duties.md)
can use Scripts to poll for input or filter events without a model call.
