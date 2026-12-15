# Graph View and agent relationships

Open an agent from **Agents** or **Registry**. Its detail dialog includes an
agent-centered relationship graph. The dialog also links to authorized Runs and Tasks.

## Relationships

Solid edges show configuration: the agent's exact model, tools, skills and cluster
references, and a cluster's explicitly configured coordinator. They do not imply
that a model or tool has been called. Dashed edges show recorded local
Agent → Run → Task relationships. Repeated execution remains separate Run nodes;
configuration dependencies and execution records are never merged.

Entity identity includes Node, kind, ID and version. A reference to an unavailable
version is shown as **Not available in this view**, not silently replaced with a
newer version. This label does not distinguish absence from restricted access.

Only the current authorized State snapshot is used. Discovery metadata is not
joined into this graph. Private reference documents, document names, document
contents and `agent_knowledge` are not requested or projected. Existing server-side
authorization remains authoritative. If a refreshed snapshot removes the focused
agent, the dialog removes its graph and old metadata.

## Navigation

- Drag the background to pan, use the wheel or zoom buttons to zoom, and drag a
  neighbor to position it. The focused agent stays anchored. **Fit entire graph** and
  **Center selection** adjust the viewport without changing any execution state.
- Select a node and choose **Expand neighbors** to explore another recorded hop.
  **Open details** opens the existing entity, Run or Task dialog. Missing references
  cannot be opened or expanded.
- Filter by node type or disable runtime activity. **Reset exploration** returns
  to the initial neighborhood. The root remains visible regardless of type filters.
- **Relationship list** provides native buttons and a table for keyboard and
  screen-reader users, including edge direction, relationship type and status.
  English and Japanese labels are provided.

Node positions are retained during snapshot, status and membership updates in the
active graph. There is no continuously running force simulation or per-message
animation. Switching away from the graph/list or opening another detail may reset
the viewport.

## Agent relationship implementation and limits

`agent-graph/model.ts` is a pure projection and layout module. `canvas.tsx` is a
replaceable SVG renderer matching the existing dashboard's rendering approach;
the renderer uses the dashboard’s existing graphics dependencies.

A view displays at most 120 nodes and 360 edges. Configuration relationships are
prioritized; a spanning tree is retained before additional edges are capped.
Omission counts are shown rather than implying completeness. These are rendering
limits, not server pagination: the projection still processes the supplied State.
This Agent dialog uses local records.

Run `npm run test:graph` in `web` with Node 22.16 or newer for dependency-free graph
tests. `npm test` runs these tests followed by the existing Playwright suite,
including `tests/agent-graph.spec.ts`. The browser suite requires the normal built
application at `AIDASH_E2E_URL` (default `http://127.0.0.1:18080`).

## Thread Graph View

Open a Card on the Node Kanban, then select **Graph View** in its Thread. A direct
Thread shows that it has no Conductor. In a conducted Thread the Conductor sits
above the team's shape. Select it to open the requester's exchange. Select a
Participant to see its role, model, tools, current work, cost and reason. A
linked Thread opens its own exchange. Participant lanes give the same live
state in text. Another Node exposes its state and result.

**Replay** starts at the beginning of the Thread. Move the time slider, step
between events, or play at 10×, 60× or 600×. Selecting a Topology update shows
its request and reasons. **Return to live** resumes the current view.

A nested Thread that a Topology update drops is read-only: the Card stops
showing it, the Thread view answers `can_write: false`, and a write is refused
until the Card's archive and deletion carry it.

Writers can propose a change under **Edit topology**, including before a team
exists. Give the reason and send the request to the Conductor. If the team
changed during the edit, review the reapplied document before sending. To reuse
a team's design, choose **Save topology as draft**. Registry approval governs
use of the saved version.
