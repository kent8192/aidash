/** Shared Node, Thread and Kanban records for the native desktop suites. */
export function desktopScene(now = Date.now()) {
  const time = (minutes) => new Date(now - minutes * 60_000).toISOString();
  const home = "aidash://product-lab";
  const node = {
    name: "default",
    label: "Default",
    default: true,
    state: "live",
    address: `${home}/default`,
  };
  const subject = { kind: "subject", tenant: "acme", subject: "alice" };
  const peer = "aidash://acme-corp";
  const ref = (id) => ({ id, version: "1.0.0" });
  const principal = (id) => `${node.address}/agents/${id}@1.0.0`;
  const entry = (id, kind, name, config = {}, description = name) => ({
    ...ref(id),
    kind,
    name: { en: name },
    description: { en: description },
    config,
    capabilities: [],
    languages: ["en"],
    skills: [],
    tags: [],
    schema: {},
  });
  const agent = (id, name, tools, description) =>
    entry(
      id,
      "agent",
      name,
      {
        model: ref("reasoning-model"),
        tools: tools.map(ref),
        skills: [ref("planning")],
      },
      description,
    );
  const registry = [
    agent(
      "planner",
      "Planner Agent",
      ["search"],
      "Plans · Decomposes · Coordinates",
    ),
    agent(
      "researcher",
      "Research Agent",
      ["search", "notes"],
      "Searches · Synthesizes",
    ),
    agent("builder", "Builder Agent", ["github"], "Implements · Tests"),
    agent("observer", "Observer Agent", [], "Observes · Alerts"),
    agent("reviewer", "Reviewer Agent", ["github"], "Reviews · Validates"),
    entry("local-cluster", "cluster", "Local Agent Cluster", {
      coordinator: ref("planner"),
    }),
    entry("search", "tool", "Web Search"),
    entry("github", "tool", "GitHub"),
    entry("notes", "tool", "Notes"),
    entry("reasoning-model", "model", "Reasoning model"),
    entry("planning", "skill", "Task planning"),
  ];
  registry[0].capabilities = [
    "Task Planning",
    "Decomposition",
    "Agent Coordination",
    "Context Synthesis",
    "Risk Analysis",
  ];
  const threads = [
    {
      id: "product-lab",
      title: "Product Lab",
      node: node.name,
      created_by: "Ryota",
      goal: "Launch Aidash v0.1",
      state: {},
      revision: 1,
      created_at: time(120),
    },
  ];
  const tasks = [
    {
      id: "t-101",
      title: "Research & Plan",
      status: "COMPLETED",
      owner: principal("researcher"),
      created_by: "Ryota",
      dependencies: [],
      parent_id: null,
    },
    {
      id: "t-102",
      title: "Build Prototype",
      status: "RUNNING",
      owner: principal("builder"),
      created_by: principal("planner"),
      dependencies: ["t-101"],
      parent_id: "t-101",
    },
    {
      id: "t-103",
      title: "Run Evaluation",
      status: "BLOCKED",
      owner: principal("reviewer"),
      created_by: principal("planner"),
      dependencies: ["t-102"],
      parent_id: "t-101",
    },
  ].map((t, i) => ({
    ...t,
    thread_id: "product-lab",
    description: `${t.title} for the first Aidash release.`,
    requirements: {},
    revision: 1,
    created_at: time(90 - i * 20),
  }));
  const runs = ["planner", "researcher", "builder", "observer", "reviewer"].map(
    (id, i) => ({
      id: `run-${id}`,
      task_id: tasks[[0, 0, 1, 1, 2][i]].id,
      thread_id: "product-lab",
      home_node: node.address,
      agent_id: id,
      agent_version: "1.0.0",
      phase: i === 4 ? "WAITING" : i === 1 ? "COMPLETED" : "THINKING",
      control: "ACTIVE",
      step: i + 1,
      revision: 1,
      pending: {},
      input_tokens: 1234 + i,
      output_tokens: 432 + i,
      tool_calls: 5 + i,
      error: null,
      lease_owner: null,
      lease_until: null,
      updated_at: time(i + 1),
    }),
  );
  const events = Array.from({ length: 18 }, (_, i) => ({
    id: `event-${i}`,
    sequence: i,
    node: null,
    thread_id: "product-lab",
    kind: [
      "task.created",
      "task.claimed",
      "execution.started",
      "message.created",
      "task.completed",
      "execution.waiting",
    ][i % 6],
    data: { task_id: tasks[i % 3].id, run_id: runs[i % 5].id },
    created_at: time(3 + i * 4),
  }));
  const conversations = [
    {
      id: "conversation-strategy",
      thread_id: "product-lab",
      target: "planner@1.0.0",
      target_kind: "agent",
      created_by: "Ryota",
      created_at: time(90),
    },
  ];
  const discovery = {
    agents: [
      entry("analyst", "agent", "Data Analyst"),
      entry("expert", "agent", "Domain Expert"),
    ].map((entity) => ({ node_id: peer, entity })),
    errors: [],
  };
  const [thread] = threads;
  const counts = {};
  for (const task of tasks)
    counts[task.status] = (counts[task.status] ?? 0) + 1;
  const changed = time(3);
  const empty = { cards: [], next_cursor: null };
  return {
    node,
    kanban: {
      planning: empty,
      your_turn: empty,
      doing: empty,
      stuck: empty,
      ended: {
        cards: [
          {
            thread_id: thread.id,
            number: 1,
            title: thread.title,
            requester: thread.created_by,
            conducted: false,
            column: "ended",
            ending: "completed",
            tasks_by_status: counts,
            open_questions: 0,
            open_approvals: 0,
            last_changed_at: changed,
            closed_at: changed,
          },
        ],
        next_cursor: null,
      },
    },
    data: {
      access: subject,
      deployment: {
        id: home,
        endpoint: "http://localhost",
        protocol_version: "0.1",
        key: null,
      },
      installations: [],
      unconfirmed: [],
      registry,
      threads,
      tasks,
      runs,
      events,
      conversations,
      next_cursors: {
        threads: null,
        tasks: null,
        runs: null,
        human_requests: null,
        conversations: null,
      },
      human_requests: [],
    },
    discovery,
  };
}
