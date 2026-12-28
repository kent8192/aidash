import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { transportGeneration } from "../src/transport";
import { LocaleContext, type Locale } from "../src/ui";
import type { Replay, Snapshot, TaskPlanSnapshot } from "../src/topology/api";
import { ThreadEditor } from "../src/topology/editor";
import { TopologyFrame } from "../src/topology/picture";
import { ThreadReplay } from "../src/topology/replay";
import { TaskPlanGraph } from "../src/topology/task-plan";
import { ThreadTopology } from "../src/topology/thread-view";

function render(
  content: ReactNode,
  client?: QueryClient,
  locale: Locale = "en-US",
) {
  const localized = (
    <LocaleContext.Provider value={locale}>{content}</LocaleContext.Provider>
  );
  return renderToStaticMarkup(
    client ? (
      <QueryClientProvider client={client}>{localized}</QueryClientProvider>
    ) : (
      localized
    ),
  );
}

export function renderTaskPlan(options: {
  snapshot: TaskPlanSnapshot;
  canWrite?: boolean;
  canSave?: boolean;
  unconfirmed?: boolean;
  locale?: Locale;
}) {
  return render(
    <TaskPlanGraph
      id="thread-1"
      snapshot={options.snapshot}
      canWrite={options.canWrite ?? true}
      canSave={options.canSave ?? true}
      unconfirmed={options.unconfirmed ?? false}
    />,
    new QueryClient(),
    options.locale,
  );
}

export function renderThreadTopology(options: {
  snapshot: Snapshot;
  canSave?: boolean;
  locale?: Locale;
}) {
  const client = new QueryClient();
  client.setQueryData(
    ["thread-topology", transportGeneration(), "thread-1"],
    options.snapshot,
  );
  return render(
    <ThreadTopology
      id="thread-1"
      canSave={options.canSave ?? true}
      exchange={() => {}}
    />,
    client,
    options.locale,
  );
}

export function renderTopologyView(snapshot: Snapshot) {
  return render(<TopologyFrame snapshot={snapshot} exchange={() => {}} />);
}

export function renderEditorView(snapshot: Snapshot) {
  return render(<ThreadEditor id="t1" snapshot={snapshot} done={() => {}} />);
}

export function renderReplayView(replay: Replay) {
  const client = new QueryClient();
  client.setQueryData(["thread-replay", transportGeneration(), "t1"], replay);
  return render(<ThreadReplay id="t1" exchange={() => {}} />, client);
}
