import { useState } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { useI18n } from "../ui";
import { transportGeneration } from "../transport";
import { liftSendHold, readTopology } from "./api";
import { ThreadEditor } from "./editor";
import { TopologyFrame } from "./picture";
import { ThreadReplay } from "./replay";
import { TaskPlanGraph } from "./task-plan";
import { isPlanUnconfirmed, planControlPermissions } from "./task-plan-model";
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
  const lift = useMutation({
    mutationFn: (hold: string) => liftSendHold(id, hold),
    onSuccess: () => live.refetch(),
  });
  if (live.isError) return <p role="alert">{live.error.message}</p>;
  if (!live.data) return <p role="status">{t("loading")}</p>;
  const plan = live.data.task_plan;
  const hasPlan = !!plan && Object.keys(plan.plan.entries).length > 0;
  const unconfirmed = isPlanUnconfirmed(live.data, plan);
  const controls = planControlPermissions({
    canWrite: !!live.data.can_write,
    canSave: canSave && !hasPlan,
    unconfirmed,
  });
  return (
    <>
      {unconfirmed && !plan && (
        <p
          role="status"
          data-testid="task-plan-unconfirmed"
          className="rounded border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-sm"
        >
          {t("planUnconfirmedWarning")}
        </p>
      )}
      {live.data.send_holds?.map((hold) => (
        <div key={hold.id} className="rounded border p-2">
          <p>
            <strong>{hold.participant}</strong> · {t("topSendHeld")}
          </p>
          <p>{hold.reason}</p>
          {live.data.can_lift_send_hold && (
            <button
              className="rounded border px-2"
              disabled={lift.isPending}
              onClick={() => lift.mutate(hold.id)}
            >
              {t("topLiftSendHold")}
            </button>
          )}
        </div>
      ))}
      {lift.isError && <p role="alert">{lift.error.message}</p>}
      {live.data.can_write && (
        <button
          className="rounded border px-2"
          disabled={!controls.canEditStructure}
          onClick={() => setEditing(!editing)}
        >
          {t("topEdit")}
        </button>
      )}
      {editing && controls.canEditStructure && (
        <ThreadEditor
          id={id}
          snapshot={live.data}
          done={() => setEditing(false)}
        />
      )}
      {controls.canSaveDraft && live.data.topology && (
        <SaveDraft id={id} revision={live.data.topology.revision} />
      )}
      {plan && (
        <TaskPlanGraph
          id={id}
          snapshot={plan}
          canWrite={!!live.data.can_write}
          canSave={canSave && hasPlan}
          unconfirmed={unconfirmed}
        />
      )}
      {(!hasPlan || live.data.topology) && (
        <TopologyFrame snapshot={live.data} exchange={exchange} />
      )}
    </>
  );
}
