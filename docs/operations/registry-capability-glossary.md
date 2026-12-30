# Workspace capabilities

| Term               | Meaning                                                                                                                                          |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| Workspace          | The access, Memory, and Connection boundary, with its own spending total. An identity has one Personal Workspace and can join Shared Workspaces. |
| Owner              | The person who manages membership, Connections, credentials, and the Dreaming setting.                                                           |
| Member             | A participant in a Shared Workspace. Members can read every Task and Artifact, including earlier history.                                        |
| Requester          | The person responsible for the Goal and substantive revisions. A Duty keeps its Requester until explicit takeover.                               |
| Agent version      | A fixed definition with a model and pinned Skills, Plugins, and dependencies.                                                                    |
| Run                | One execution with its own conversation and private Scratch. Several Runs can use the same Agent version.                                        |
| Skill              | Instructions and related files that a Run can load. Loading a Skill grants no additional access.                                                 |
| Plugin             | A versioned package of Skills and MCP servers. A person saves and enables it explicitly.                                                         |
| Tool               | An operation that the Run can call if its current access permits it.                                                                             |
| Connection         | An Owner-configured account, destination, and set of operations. The gateway attaches credentials.                                               |
| Consent            | Permission for an exact call within the Connection's scope. It proves no execution.                                                              |
| External Operation | One durable record for an intended action, shared by Runs handling the same request.                                                             |
| Work Claim         | A time-limited reservation of identifiable work in a Task. It cannot grant dispatch rights.                                                      |
| Artifact           | An immutable version that a Run publishes for others to use.                                                                                     |
| Slot               | Capacity for a Worker to execute a step. A waiting Run can release its Slot.                                                                     |

See [capability operations](registry-capabilities.md) and
[Workspace transaction checks](transaction-acceptance.md).
