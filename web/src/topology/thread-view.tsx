import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useI18n } from "../ui";
import { transportGeneration } from "../transport";
import { readTopology } from "./api";
import { ThreadEditor } from "./editor";
import { TopologyFrame } from "./picture";
import { ThreadReplay } from "./replay";
import { TaskPlanGraph } from "./task-plan";
import { SaveDraft } from "./saved";
type Props = { id: string; exchange: () => void; canSave: boolean };
export function ThreadTopology(props: Props) {
  const { t } = useI18n();
  const [replay, setReplay] = useState(false);
  return (
    <section className="space-y-3 p-3">
      <button
        className="rounded border px-2"
        onClick={() => setReplay(!replay)}
      >
        {t(replay ? "topLive" : "topReplay")}
      </button>
      {replay ? (
        <ThreadReplay id={props.id} exchange={props.exchange} />
      ) : (
        <LiveTopology {...props} />
      )}
    </section>
  );
}
function LiveTopology({ id, exchange, canSave }: Props) {
  const { t } = useI18n();
  const [editing, setEditing] = useState(false);
  const live = useQuery({
    queryKey: ["thread-topology", transportGeneration(), id],
    queryFn: ({ signal }) => readTopology(id, signal),
    retry: false,
    gcTime: 0,
    refetchInterval: 2000,
  });
  if (live.isError) return <p role="alert">{live.error.message}</p>;
  if (!live.data) return <p role="status">{t("loading")}</p>;
  const plan = live.data.task_plan;
  const hasPlan = !!plan && Object.keys(plan.plan.entries).length > 0;
  return (
    <>
      {live.data.can_write && (
        <button
          className="rounded border px-2"
          onClick={() => setEditing(!editing)}
        >
          {t("topEdit")}
        </button>
      )}
      {editing && live.data.can_write && (
        <ThreadEditor
          id={id}
          snapshot={live.data}
          done={() => setEditing(false)}
        />
      )}
      {canSave && !hasPlan && live.data.topology && (
        <SaveDraft id={id} revision={live.data.topology.revision} />
      )}
      {plan && (
        <TaskPlanGraph
          id={id}
          snapshot={plan}
          canWrite={!!live.data.can_write}
          canSave={canSave && hasPlan}
        />
      )}
      {(!hasPlan || live.data.topology) && (
        <TopologyFrame snapshot={live.data} exchange={exchange} />
      )}
    </>
  );
}
