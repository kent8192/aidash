import { useNavigate } from "@tanstack/react-router";
import { ArrowRight } from "lucide-react";
import { lazy, Suspense, useState } from "react";
import { FilterTabs } from "../components/filter-tabs";
import { Loading } from "../components/patterns";
import { shellCopy } from "../shell/copy";
import { localized, useCopy } from "../ui";
import type { Picked } from "./graph/canvas";
import { RunsView } from "./runs";
import { useAttention } from "./use-attention";

// The graph and D3 weigh more than the rest of the Task screen together.
const GraphView = lazy(() =>
  import("./graph/graph-view").then(({ GraphView }) => ({
    default: GraphView,
  })),
);

const RunPane = lazy(() =>
  import("./graph/run-pane").then(({ RunPane }) => ({ default: RunPane })),
);

const shapes = ["graph", "runs"] as const;
type Shape = (typeof shapes)[number];
const text = localized<{ show: string; shapes: Record<Shape, string> }>(
  { show: "Show as", shapes: { graph: "Graph", runs: "Runs" } },
  { show: "表示方法", shapes: { graph: "グラフ", runs: "Run の一覧" } },
);

/** What the Runs of the Task do, drawn over time or as a list. */
export function ActivityView({
  roomy,
  pane,
}: {
  /** Whether a graph has room; without it only the list is shown. */
  roomy: boolean;
  /** Where the details of a picked node go; `null` without room for them. */
  pane: HTMLElement | null;
}) {
  const copy = useCopy(text);
  const [wanted, setWanted] = useState<Shape>("graph");
  const shape = roomy ? wanted : "runs";
  /** Stays picked while someone goes from one view to the other. */
  const [picked, setPicked] = useState<Picked | null>(null);
  return (
    <>
      <div className="flex min-h-11 shrink-0 flex-wrap items-center justify-between gap-x-4 gap-y-1 border-b border-border px-4 py-2 empty:hidden md:px-6">
        {roomy && (
          <FilterTabs
            label={copy.show}
            value={wanted}
            onChange={setWanted}
            options={shapes.map((value) => ({
              value,
              label: copy.shapes[value],
            }))}
          />
        )}
        <WaitingStrip />
      </div>
      {shape === "graph" ? (
        <Suspense
          fallback={
            <div className="px-4 py-4 md:px-6">
              <Loading />
            </div>
          }
        >
          <GraphView pane={pane} picked={picked} setPicked={setPicked} />
        </Suspense>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
          <RunsView
            beside={pane !== null}
            thread={picked && "id" in picked ? picked.id : null}
            showThread={(run) => setPicked(run === null ? null : { id: run })}
          />
          {picked && (
            <Suspense fallback={null}>
              <RunPane pane={pane} picked={picked} setPicked={setPicked} />
            </Suspense>
          )}
        </div>
      )}
    </>
  );
}

/** The way back to what a person has to answer, which is not shown here. */
function WaitingStrip() {
  const { waiting } = useCopy(shellCopy);
  const navigate = useNavigate({ from: "/w/$ws/tasks/$task" });
  const { cards } = useAttention();
  const first = cards[0];
  if (!first) return null;
  return (
    <button
      type="button"
      onClick={() =>
        void navigate({ search: { card: first.ids[0] }, replace: true })
      }
      className="inline-flex h-7 items-center gap-1.5 rounded-md bg-warning-soft px-2.5 text-xs font-medium text-warning transition-colors hover:bg-warning/20"
    >
      {waiting(cards.length)}
      <ArrowRight aria-hidden className="size-3.5" />
    </button>
  );
}
