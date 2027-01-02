import { useNavigate, useSearch } from "@tanstack/react-router";
import { ArrowRight } from "lucide-react";
import { lazy, Suspense, useState, type SetStateAction } from "react";
import { FilterTabs } from "../components/filter-tabs";
import { Loading } from "../components/patterns";
import { shellCopy } from "../shell/copy";
import { localized, useCopy } from "../ui";
import { CompletedBanner } from "./completed-banner";
import { useTask } from "./context";
import { useFeed } from "./graph/use-feed";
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
export const ActivityView = ({
  roomy,
  pane,
}: {
  /** Whether a graph has room; without it only the list is shown. */
  roomy: boolean;
  /** Where the details of a picked node go; `null` without room for them. */
  pane: HTMLElement | null;
}) => {
  const copy = useCopy(text);
  const feed = useFeed();
  const [wanted, setWanted] = useState<Shape>("graph");
  const shape = roomy ? wanted : "runs";
  const [picked, setPicked] = usePicked();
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
      <CompletedBanner />
      {shape === "graph" ? (
        <Suspense
          fallback={
            <div className="px-4 py-4 md:px-6">
              <Loading />
            </div>
          }
        >
          <GraphView
            feed={feed}
            pane={pane}
            picked={picked}
            setPicked={setPicked}
          />
        </Suspense>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
          <RunsView
            records={feed.records}
            beside={pane !== null}
            thread={picked && "id" in picked ? picked.id : null}
            showThread={(run) => setPicked(run === null ? null : { id: run })}
          />
          {picked && (
            <Suspense fallback={null}>
              <RunPane
                feed={feed}
                pane={pane}
                picked={picked}
                setPicked={setPicked}
              />
            </Suspense>
          )}
        </div>
      )}
    </>
  );
};

/**
 * What is picked, which stays so while someone goes from one view to the
 * other. The address names a picked Run, so that a link can open its history.
 */
const usePicked = () => {
  const { task } = useTask();
  const { run } = useSearch({ from: "/signed-in/w/$ws/tasks/$task" });
  const navigate = useNavigate({ from: "/w/$ws/tasks/$task" });
  const [picked, setPicked] = useState<Picked | null>(null);
  const [followed, setFollowed] = useState<string | null>(null);
  const isRun = (id: string) => task.runs.some((entry) => entry.id === id);
  // A Run that started just now can be missing until the Task is read again.
  const named = run !== undefined && isRun(run) ? run : null;
  if (named !== followed) {
    setFollowed(named);
    if (named !== null) setPicked({ id: named });
  }
  const pick = (next: SetStateAction<Picked | null>) => {
    const wanted = typeof next === "function" ? next(picked) : next;
    setPicked(wanted);
    const shown =
      wanted && "id" in wanted && isRun(wanted.id) ? wanted.id : undefined;
    if (shown !== run)
      void navigate({
        search: { view: "activity", ...(shown && { run: shown }) },
        replace: true,
      });
  };
  return [picked, pick] as const;
};

/** The way back to what a person has to answer, which is not shown here. */
const WaitingStrip = () => {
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
};
