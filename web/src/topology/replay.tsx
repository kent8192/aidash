import { useState, useEffect, useRef } from "react";
import { useQuery } from "@tanstack/react-query";
import { transportGeneration } from "../transport";
import { useI18n } from "../ui";
import { readReplay } from "./api";
import { TopologyFrame } from "./picture";
import { TaskPlanGraph } from "./task-plan";
import type { Topology } from "./document";
import { migrationDiff, participantChanges } from "./migration";
import { MigrationCard, useMigrationLabels } from "./migration-panel";
function changedElements(before?: Topology, after?: Topology) {
  function elements(doc?: Topology) {
    return new Map<string, unknown>([
      ...(doc?.participants ?? []).map(
        (member) => [`participant/${member.id}`, member] as const,
      ),
      ...(doc?.threads ?? []).map(
        (thread) => [`thread/${thread.id}`, thread] as const,
      ),
      ...(doc?.load_balancing ?? []).map(
        (queue) => [`queue/${queue.queue}`, queue] as const,
      ),
      ...(doc?.duties ?? []).map((duty) => [`duty/${duty.id}`, duty] as const),
    ]);
  }
  const old = elements(before);
  const next = elements(after);
  const ids = [...next]
    .filter(
      ([key, value]) => JSON.stringify(old.get(key)) !== JSON.stringify(value),
    )
    .map(([key]) => key);
  if (
    JSON.stringify([
      before?.entry_points,
      before?.exit_points,
      before?.why_entry_exit,
    ]) !==
    JSON.stringify([
      after?.entry_points,
      after?.exit_points,
      after?.why_entry_exit,
    ])
  )
    ids.push("entry_exit");
  return { ids, removed: [...old.keys()].filter((key) => !next.has(key)) };
}
export function ThreadReplay({
  id,
  exchange,
}: {
  id: string;
  exchange: () => void;
}) {
  const { t, locale } = useI18n();
  const { local, modeLabel } = useMigrationLabels();
  const replayIds = useRef<{ key: string; ids: Set<string> } | null>(null);
  const generation = transportGeneration();
  const history = useQuery({
    queryKey: ["thread-replay", generation, id],
    queryFn: async ({ signal }) => {
      const sessionKey = `${generation}:${id}`;
      const page = await readReplay(id, signal);
      // Freeze the recorded interval while fresh reads may withdraw any frame.
      const allowedAtStart =
        replayIds.current?.key === sessionKey
          ? replayIds.current.ids
          : new Set(page.events.map((e) => e.id));
      replayIds.current = { key: sessionKey, ids: allowedAtStart };
      return {
        ...page,
        events: page.events.filter((e) => allowedAtStart.has(e.id)),
      };
    },
    gcTime: 0,
    refetchInterval: 2000,
    retry: false,
  });
  const [position, seek] = useState({ at: 0, index: -1 });
  const [speed, setSpeed] = useState(60);
  const [playing, play] = useState(false);
  const data = history.data;
  const start = Date.parse(data?.started_at ?? "");
  const events = data?.events ?? [];
  const end = events.length ? Date.parse(events[events.length - 1].at) : start;
  const time = Math.max(start, Math.min(end, position.at));
  const i = events.reduce(
    (last, e, i) =>
      Date.parse(e.at) < time ||
      (Date.parse(e.at) === time && i <= position.index)
        ? i
        : last,
    -1,
  );
  useEffect(() => {
    if (!playing || history.isError || !Number.isFinite(start) || time >= end)
      return;
    const timer = window.setInterval(
      () =>
        seek((p) => ({
          at: Math.min(end, Math.max(start, p.at) + 250 * speed),
          index: Infinity,
        })),
      250,
    );
    return () => window.clearInterval(timer);
  }, [playing, speed, start, end, time, history.isError]);
  if (history.isError) return <p role="alert">{history.error.message}</p>;
  if (!data) return <p role="status">{t("loading")}</p>;
  const mark = events[i],
    prevSnap = events[i - 1]?.snapshot ?? data.initial,
    snap = mark?.snapshot ?? data.initial;
  const changes =
    mark?.kind === "topology_update" ||
    mark?.kind === "topology_migration" ||
    prevSnap.topology?.revision !== snap.topology?.revision
      ? changedElements(prevSnap.topology?.document, snap.topology?.document)
      : undefined;
  const memberComparison = changes
    ? participantChanges(prevSnap.topology?.document, snap.topology?.document)
    : undefined;
  const migDiff = mark ? migrationDiff(prevSnap, snap, mark) : undefined;
  const markKindLabel = (kind: string) => {
    const translated = t(kind);
    if (translated !== kind) return translated;
    if (kind === "topology_migration")
      return local({ en: "Topology migration", ja: "トポロジー移行" });
    return kind;
  };
  function laneHistory(id: string) {
    const span = Math.max(1, end - start);
    const position = (at: number) => (100 * (at - start)) / span + "%";
    return (
      <div
        className="relative mt-1 h-5 border-y"
        aria-label={t("topTime") + " · " + id}
      >
        {events.map((event, index) => {
          const member = event.snapshot.participants.find((p) => p.id === id);
          const last = (
            events[index - 1]?.snapshot ?? data!.initial
          ).participants.find((p) => p.id === id);
          if (JSON.stringify(member) === JSON.stringify(last)) return null;
          return (
            <button
              key={event.id}
              className="absolute h-full w-2 -translate-x-1/2 bg-muted-foreground"
              style={{ left: position(Date.parse(event.at)) }}
              title={event.summary}
              aria-label={event.summary + " · " + id}
              onClick={() => step(index)}
            />
          );
        })}
        <span
          className="pointer-events-none absolute inset-y-0 border-l-2 border-primary"
          style={{ left: position(time) }}
        />
      </div>
    );
  }
  function step(index: number) {
    play(false);
    seek({ at: index < 0 ? start : Date.parse(events[index].at), index });
  }
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-3">
        <button disabled={i < 0} onClick={() => step(i - 1)}>
          {t("topPrevious")}
        </button>
        <button disabled={i >= events.length - 1} onClick={() => step(i + 1)}>
          {t("topNext")}
        </button>
        <button
          disabled={start === end}
          onClick={() => {
            if (time >= end) {
              seek({ at: start, index: -1 });
              play(true);
            } else play(!playing);
          }}
        >
          {t(playing && time < end ? "topPause" : "topPlay")}
        </button>
        <select
          aria-label={t("topSpeed")}
          value={speed}
          onChange={(e) => setSpeed(Number(e.target.value))}
        >
          {[10, 60, 600].map((n) => (
            <option key={n} value={n}>
              {n}×
            </option>
          ))}
        </select>
        <time>{new Date(time).toLocaleString(locale)}</time>
      </div>
      <input
        type="range"
        className="w-full"
        aria-label={t("topTime")}
        min={start}
        max={end}
        value={time}
        onChange={(e) => {
          play(false);
          seek({ at: Number(e.target.value), index: Infinity });
        }}
      />
      <ol className="flex flex-wrap gap-2">
        {events.map((m, n) => (
          <li key={m.id}>
            <button
              aria-pressed={i === n}
              className="rounded border px-1"
              onClick={() => step(n)}
            >
              {markKindLabel(m.kind)} ·{" "}
              {new Date(m.at).toLocaleTimeString(locale)}
            </button>
          </li>
        ))}
      </ol>
      {mark && (
        <div role="status" className="space-y-1.5">
          <strong>
            {mark.kind === "task_plan_revision" && snap.task_plan
              ? t("task_plan_revision") + " " + snap.task_plan.plan.revision
              : mark.summary}
          </strong>
          {changes?.removed.map((id) => (
            <p className="text-destructive" key={id}>
              {t("topRemoved")} · {id.slice(id.indexOf("/") + 1)}
            </p>
          ))}
          {memberComparison && memberComparison.added.length > 0 && (
            <p className="text-xs">
              {t("topAdded")} · {memberComparison.added.join(", ")}
            </p>
          )}
          {memberComparison &&
            memberComparison.continued.length > 0 &&
            (memberComparison.added.length > 0 ||
              memberComparison.removed.length > 0) && (
              <p className="text-xs text-muted-foreground">
                {local({ en: "Continued", ja: "継続" })} ·{" "}
                {memberComparison.continued.join(", ")}
              </p>
            )}
          {migDiff?.modeChanged && (
            <p className="text-xs">
              {local({ en: "Migration mode", ja: "移行モード" })}:{" "}
              {migDiff.modeChanged.from
                ? modeLabel(migDiff.modeChanged.from)
                : "—"}{" "}
              →{" "}
              {migDiff.modeChanged.to ? modeLabel(migDiff.modeChanged.to) : "—"}
            </p>
          )}
          {migDiff?.migrations.map(({ record, prevStatus }) => (
            <MigrationCard
              key={record.id}
              record={record}
              prevStatus={prevStatus}
            />
          ))}
          {mark.request && <p>{mark.request}</p>}
          {mark.reasons?.map((why, n) => (
            <p key={n}>{why}</p>
          ))}
        </div>
      )}
      {snap.task_plan && (
        <TaskPlanGraph id={id} snapshot={snap.task_plan} canWrite={false} />
      )}
      <TopologyFrame
        snapshot={snap}
        laneHistory={laneHistory}
        exchange={exchange}
        changed={changes?.ids}
      />
    </div>
  );
}
