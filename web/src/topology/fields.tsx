import { useState } from "react";
import { useI18n } from "../ui";
import {
  memberKind,
  backFor,
  effectiveControl,
  pairKey,
  type BackPass,
  type LoopControl,
  type LoadBalancing,
  type Topology,
  type Member,
  type Link,
  type Pair,
  type Wake,
} from "./document";
import { connectThread } from "./edit-model";
import { TopologyGraph } from "./graph";
const inputStyle = "w-full rounded border bg-surface px-2 py-1 text-sm";
function TextField({
  label,
  value,
  save,
}: {
  label: string;
  value: string;
  save: (value: string) => void;
}) {
  // Commit a complete field on blur, allowing commas and incomplete references while typing.
  return (
    <label>
      {label}
      <input
        key={value}
        className={inputStyle}
        defaultValue={value}
        onBlur={(e) => {
          if (e.target.value !== value) save(e.target.value);
        }}
      />
    </label>
  );
}
function BackPassFields({
  pair,
  back,
  change,
  maxRounds,
}: {
  pair: Pair;
  back?: BackPass;
  change: (next?: BackPass) => void;
  maxRounds?: number;
}) {
  const { t } = useI18n();
  return (
    <div className="grid gap-1">
      <label>
        <input
          type="checkbox"
          checked={!!back}
          onChange={(event) =>
            change(event.target.checked ? { pair, rounds: 1 } : undefined)
          }
        />{" "}
        {t("topBackPass")}
      </label>
      {back && (
        <div className="flex flex-wrap gap-2">
          <label>
            {t("topBackRounds")}
            <input
              key={String(back.rounds)}
              className={inputStyle}
              type="number"
              min={1}
              max={maxRounds}
              step={1}
              placeholder={t("topUnbounded")}
              defaultValue={back.rounds ?? ""}
              onBlur={(event) => {
                const field = event.currentTarget;
                if (field.validity.badInput) return;
                const rounds =
                  field.value === "" ? undefined : field.valueAsNumber;
                if (rounds === (back.rounds ?? undefined)) return;
                change({
                  ...back,
                  rounds,
                  control:
                    rounds === undefined
                      ? "break_continue"
                      : (back.control ?? undefined),
                });
              }}
            />
          </label>
          <label>
            {t("topLoopControl")}
            <select
              className={inputStyle}
              value={
                back.rounds == null ? "break_continue" : effectiveControl(back)
              }
              disabled={back.rounds == null}
              onChange={(event) =>
                change({ ...back, control: event.target.value as LoopControl })
              }
            >
              <option value="fixed">{t("topFixed")}</option>
              <option value="break_continue">{t("topBreakContinue")}</option>
            </select>
          </label>
        </div>
      )}
    </div>
  );
}

function Traffic({
  kind,
  thread,
  save,
  maxRounds,
}: {
  kind: "ask" | "pass";
  thread: Link;
  save: (thread: Link) => void;
  maxRounds?: number;
}) {
  const { t } = useI18n();
  const [from, setFrom] = useState(""),
    [to, setTo] = useState("");
  const pairs = thread[kind];
  const ids = thread.participants;
  const options = ids.map((id) => <option key={id}>{id}</option>);
  const traffic = t(kind === "ask" ? "topAsk" : "topPass");
  const withoutBack = (pair: Pair) =>
    (thread.back ?? []).filter((b) => pairKey(b.pair) !== pairKey(pair));
  return (
    <fieldset className="space-y-1">
      <legend>{traffic}</legend>
      {pairs.map((pair, i) => (
        <fieldset key={pairKey(pair) + i} className="rounded border p-2">
          <legend>{pair.join(" → ")}</legend>
          {kind === "pass" && (
            <BackPassFields
              pair={pair}
              back={backFor(thread, pair)}
              maxRounds={maxRounds}
              change={(next) => {
                const back = withoutBack(pair);
                if (next) back.push(next);
                save({ ...thread, back: back.length ? back : undefined });
              }}
            />
          )}
          <button
            type="button"
            onClick={() => {
              const next = {
                ...thread,
                [kind]: pairs.filter((_, j) => j !== i),
              };
              if (kind === "pass") {
                const back = withoutBack(pair);
                next.back = back.length ? back : undefined;
              }
              save(next);
            }}
          >
            {t("remove")}
          </button>
        </fieldset>
      ))}
      <div className="flex gap-1">
        <select
          aria-label={traffic + " · " + t("topFrom")}
          value={from}
          onChange={(e) => setFrom(e.target.value)}
        >
          <option value="">{t("topFrom")}</option>
          {options}
        </select>
        →
        <select
          aria-label={traffic + " · " + t("topTo")}
          value={to}
          onChange={(e) => setTo(e.target.value)}
        >
          <option value="">{t("topTo")}</option>
          {options}
        </select>
        <button
          type="button"
          disabled={
            !ids.includes(from) ||
            !ids.includes(to) ||
            pairs.some(([a, b]) => a === from && b === to)
          }
          onClick={() => save({ ...thread, [kind]: [...pairs, [from, to]] })}
        >
          {t("add")}
        </button>
      </div>
    </fieldset>
  );
}
function Names({
  label,
  values,
  ids,
  change,
}: {
  label: string;
  values: string[];
  ids: string[];
  change: (v: string[]) => void;
}) {
  return (
    <fieldset>
      <legend>{label}</legend>
      <div className="flex flex-wrap gap-2">
        {ids.map((id) => (
          <label key={id}>
            <input
              type="checkbox"
              checked={values.includes(id)}
              onChange={(e) =>
                change(
                  e.target.checked
                    ? [...values, id]
                    : values.filter((v) => v !== id),
                )
              }
            />{" "}
            {id}
          </label>
        ))}
      </div>
    </fieldset>
  );
}
/// The live Thread whose person-owned queue limits this editor may change.
/// Absent while editing a Saved Topology: a person sets the limit for the
/// Thread after starting it (ADR 0193).
export type LimitEditor = {
  limits: import("./api").QueueLimit[];
  save: (
    queue: string,
    limit: { max_concurrency: number; why_limit: string } | null,
    expected_revision: number,
  ) => void;
};
function QueueLimitFields({
  queue,
  editor,
  why,
}: {
  queue: string;
  editor: LimitEditor;
  why: string;
}) {
  const { t } = useI18n();
  const current = editor.limits.find((limit) => limit.queue === queue);
  return (
    <>
      <p className="text-xs text-muted-foreground">{t("topLimitPersonOnly")}</p>
      <TextField
        label={t("topMaxConcurrency")}
        value={current ? String(current.max_concurrency) : ""}
        save={(raw) => {
          const expected_revision = current?.revision ?? 0;
          const trimmed = raw.trim();
          if (!trimmed) {
            if (current) editor.save(queue, null, expected_revision);
            return;
          }
          const parsed = Number(trimmed);
          if (!Number.isSafeInteger(parsed) || parsed < 1) return;
          editor.save(
            queue,
            {
              max_concurrency: parsed,
              why_limit: current?.why_limit ?? why,
            },
            expected_revision,
          );
        }}
      />
      <TextField
        label={t("topWhyLimit")}
        value={current?.why_limit ?? ""}
        save={(why_limit) => {
          if (!current || !why_limit.trim()) return;
          editor.save(
            queue,
            { max_concurrency: current.max_concurrency, why_limit },
            current.revision,
          );
        }}
      />
      {current && (
        <p className="text-xs text-muted-foreground">
          {t("topLimitSetBy")} {current.updated_by}
        </p>
      )}
    </>
  );
}
export function StructureFields({
  doc,
  change,
  limit,
  maxRounds,
}: {
  doc: Topology;
  change: (doc: Topology) => void;
  limit?: LimitEditor;
  maxRounds?: number;
}) {
  const { t } = useI18n();
  const [unit, choose] = useState(""),
    [newId, setId] = useState("");
  const p = doc.participants.find((el) => "p/" + el.id === unit),
    l = doc.threads.find((el) => "t/" + el.id === unit),
    q = (doc.load_balancing ?? []).find((el) => "q/" + el.queue === unit);
  const ids = doc.participants.map((el) => el.id);
  const hasBack = doc.threads.some((thread) => thread.back?.length);
  const trimmedId = newId.trim();
  const available =
    !!trimmedId &&
    !ids.includes(trimmedId) &&
    !doc.threads.some((el) => el.id === trimmedId);
  const availableQueue =
    !!trimmedId &&
    !(doc.load_balancing ?? []).some((el) => el.queue === trimmedId);
  const saveMember = (member: Member) =>
    change({
      ...doc,
      participants: doc.participants.map((el) => (el === p ? member : el)),
    });
  const saveThread = (thread: Link) =>
    change({
      ...doc,
      threads: doc.threads.map((el) => (el === l ? thread : el)),
    });
  const saveLoadBalancing = (entry: LoadBalancing) =>
    change({
      ...doc,
      load_balancing: (doc.load_balancing ?? []).map((el) =>
        el === q ? entry : el,
      ),
    });
  const select = (group: "p" | "t" | "q") => {
    if (group === "q") {
      if (!availableQueue) return;
      change({
        ...doc,
        load_balancing: [
          ...(doc.load_balancing ?? []),
          {
            queue: trimmedId,
            members: [],
            scaling: { mode: "dynamic" },
            completion_criteria: "",
            why: "",
          },
        ],
      });
    } else {
      if (!available) return;
      if (group === "p")
        change({
          ...doc,
          participants: [
            ...doc.participants,
            { id: trimmedId, agent: "", why: "" },
          ],
        });
      else
        change({
          ...doc,
          threads: [
            ...doc.threads,
            {
              id: trimmedId,
              participants: [],
              writers: [],
              ask: [],
              pass: [],
              why: "",
            },
          ],
        });
    }
    setId("");
    choose(group + "/" + trimmedId);
  };
  const replace = (kind: string) => {
    if (!p) return;
    const { id, why, model } = p;
    saveMember({
      id,
      why,
      ...(kind === "agent" && model ? { model } : {}),
      [kind]: "",
    } as Member);
  };
  const memberValue = (member: Member) =>
    "node" in member
      ? member.node
      : "agent" in member
        ? member.agent
        : "external_agent" in member
          ? member.external_agent
          : member.person;
  return (
    <details className="rounded border p-2">
      <summary>{t("topStructure")}</summary>
      <div className="grid gap-2 py-2">
        <p className="text-xs text-muted-foreground">{t("topDrawThread")}</p>
        <TopologyGraph
          doc={doc}
          selectMember={(id) => choose("p/" + id)}
          selectThread={(id) => choose("t/" + id)}
          queueBadge={(queue) => (
            <button
              type="button"
              className="rounded border bg-surface px-1.5 text-xs"
              onClick={() => choose("q/" + queue)}
            >
              {t("workQueue")} · {queue}
            </button>
          )}
          connect={(member, target) => {
            const result = connectThread(doc, member, target);
            if (result) {
              change(result.doc);
              choose("t/" + result.id);
            }
          }}
        />
        <label>
          {t("topUnit")}
          <select
            className={inputStyle}
            value={unit}
            onChange={(e) => choose(e.target.value)}
          >
            <option value="">{t("topPoints")}</option>
            {doc.participants.map((el) => (
              <option key={"p/" + el.id} value={"p/" + el.id}>
                {t(memberKind(el))} · {el.id}
              </option>
            ))}
            {doc.threads.map((el) => (
              <option key={"t/" + el.id} value={"t/" + el.id}>
                Thread · {el.id}
              </option>
            ))}
            {(doc.load_balancing ?? []).map((el) => (
              <option key={"q/" + el.queue} value={"q/" + el.queue}>
                {t("workQueue")} · {el.queue}
              </option>
            ))}
          </select>
        </label>
        {p && (
          <>
            <label>
              {t("kind")}
              <select
                className={inputStyle}
                value={memberKind(p)}
                onChange={(e) => replace(e.target.value)}
              >
                {["agent", "external_agent", "person", "node"].map((k) => (
                  <option value={k} key={k}>
                    {t(k)}
                  </option>
                ))}
              </select>
            </label>
            <TextField
              label={t("reference")}
              value={memberValue(p)}
              save={(v) => saveMember({ ...p, [memberKind(p)]: v })}
            />
            {"node" in p && (
              <TextField
                label={t("topNodeAgent")}
                value={p.agent ?? ""}
                save={(v) => saveMember({ ...p, agent: v || undefined })}
              />
            )}
            {"agent" in p && !("node" in p) && (
              <TextField
                label={t("topFallbackModel")}
                value={p.model ?? ""}
                save={(v) => saveMember({ ...p, model: v || undefined })}
              />
            )}
          </>
        )}
        {l && (
          <>
            <Names
              label={t("topMembers")}
              values={l.participants}
              ids={ids}
              change={(v) => saveThread({ ...l, participants: v })}
            />
            <Names
              label={t("topWriters")}
              values={l.writers}
              ids={l.participants}
              change={(v) => saveThread({ ...l, writers: v })}
            />
            <p className="text-xs text-muted-foreground">
              {t("topWritersApproval")}
            </p>
            {(["ask", "pass"] as const).map((kind) => (
              <Traffic
                key={l.id + kind}
                kind={kind}
                thread={l}
                save={saveThread}
                maxRounds={maxRounds}
              />
            ))}
            <label>
              {t("topWake")}
              <select
                className={inputStyle}
                value={
                  l.wake && typeof l.wake === "object"
                    ? "moderator"
                    : (l.wake ?? "")
                }
                onChange={(e) => {
                  const v = e.target.value;
                  saveThread({
                    ...l,
                    wake: !v
                      ? undefined
                      : v === "moderator"
                        ? { moderator: l.writers[0] ?? "" }
                        : (v as Wake),
                  });
                }}
              >
                <option value="">—</option>
                {["named", "all", "moderator"].map((v) => (
                  <option key={v}>{v}</option>
                ))}
              </select>
            </label>
            {l.wake && typeof l.wake === "object" && (
              <TextField
                label={t("topModerator")}
                value={l.wake.moderator}
                save={(v) => saveThread({ ...l, wake: { moderator: v } })}
              />
            )}
          </>
        )}
        {hasBack && (
          <p className="text-xs text-muted-foreground">
            {t("topRoundsPersonOnly")}
            {maxRounds !== undefined ? ` · ${maxRounds}` : ""}
          </p>
        )}
        {q && (
          <>
            <TextField
              label={t("workQueue")}
              value={q.queue}
              save={(queue) => {
                saveLoadBalancing({ ...q, queue });
                choose("q/" + queue);
              }}
            />
            <Names
              label={t("topMembers")}
              values={q.members}
              ids={ids}
              change={(members) => saveLoadBalancing({ ...q, members })}
            />
            <TextField
              label={t("topCompletionCriteria")}
              value={q.completion_criteria}
              save={(completion_criteria) =>
                saveLoadBalancing({ ...q, completion_criteria })
              }
            />
            {limit ? (
              <QueueLimitFields queue={q.queue} editor={limit} why={q.why} />
            ) : (
              <p className="text-xs text-muted-foreground">
                {t("topLimitPersonOnly")}
              </p>
            )}
          </>
        )}
        {p || l || q ? (
          <>
            <TextField
              label={t("topWhy")}
              value={(p ?? l ?? q)!.why}
              save={(why) =>
                p
                  ? saveMember({ ...p, why })
                  : l
                    ? saveThread({ ...l, why })
                    : q && saveLoadBalancing({ ...q, why })
              }
            />
            <button
              type="button"
              className="justify-self-start underline"
              onClick={() => {
                if (p)
                  change({
                    ...doc,
                    participants: doc.participants.filter((el) => el !== p),
                  });
                else if (l)
                  change({
                    ...doc,
                    threads: doc.threads.filter((el) => el !== l),
                  });
                else if (q) {
                  const next = (doc.load_balancing ?? []).filter(
                    (el) => el !== q,
                  );
                  const updated = { ...doc };
                  if (next.length) updated.load_balancing = next;
                  else delete updated.load_balancing;
                  change(updated);
                }
                choose("");
              }}
            >
              {t("remove")}
            </button>
          </>
        ) : (
          <>
            <Names
              label={t("topEntry")}
              values={doc.entry_points}
              ids={ids}
              change={(v) => change({ ...doc, entry_points: v })}
            />
            <Names
              label={t("topExit")}
              values={doc.exit_points}
              ids={ids}
              change={(v) => change({ ...doc, exit_points: v })}
            />
            <TextField
              label={t("topWhy")}
              value={doc.why_entry_exit}
              save={(v) => change({ ...doc, why_entry_exit: v })}
            />
          </>
        )}
        <label>
          {t("topNewId")}
          <input
            className={inputStyle}
            value={newId}
            onChange={(e) => setId(e.target.value)}
          />
        </label>
        <div className="flex flex-wrap gap-2">
          <button
            type="button"
            disabled={!available}
            onClick={() => select("p")}
          >
            {t("topAddMember")}
          </button>
          <button
            type="button"
            disabled={!available}
            onClick={() => select("t")}
          >
            {t("topAddThread")}
          </button>
          <button
            type="button"
            disabled={!availableQueue}
            onClick={() => select("q")}
          >
            {t("topAddLoadBalancing")}
          </button>
        </div>
      </div>
    </details>
  );
}
