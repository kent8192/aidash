import { useState } from "react";
import { useI18n } from "../ui";
import {
  memberKind,
  roundsOf,
  type LoadBalancing,
  type Topology,
  type Member,
  type Link,
  type Pair,
  type Wake,
} from "./document";
import {
  HARNESSES,
  INSTRUCTION_MAX,
  SEAT_KINDS,
  TEXT_MAX,
  chars,
  type Harness,
  type Seat,
  type SeatKind,
  type Violation,
  violationText,
} from "./playbook";
export const inputStyle = "w-full rounded border bg-surface px-2 py-1 text-sm";
export function FieldCount({ value, max }: { value: string; max: number }) {
  const count = chars(value);
  return (
    <span
      className={
        "ml-2 text-xs tabular " +
        (count > max ? "text-destructive" : "text-muted-foreground")
      }
    >
      {count} / {max}
    </span>
  );
}
export function TextField({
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
export function Traffic({
  kind,
  pairs,
  ids,
  change,
}: {
  kind: "ask" | "pass";
  pairs: Pair[];
  ids: string[];
  change: (pairs: Pair[]) => void;
}) {
  const { t } = useI18n();
  const [from, setFrom] = useState(""),
    [to, setTo] = useState("");
  const options = ids.map((id) => <option key={id}>{id}</option>);
  return (
    <fieldset className="space-y-1">
      <legend>{kind}</legend>
      {pairs.map(([a, b], i) => (
        <div key={i}>
          {a} → {b}{" "}
          <button
            type="button"
            onClick={() => change(pairs.filter((_, j) => j !== i))}
          >
            {t("remove")}
          </button>
        </div>
      ))}
      <div className="flex gap-1">
        <select
          aria-label={kind + " · " + t("topFrom")}
          value={from}
          onChange={(e) => setFrom(e.target.value)}
        >
          <option value="">{t("topFrom")}</option>
          {options}
        </select>
        →
        <select
          aria-label={kind + " · " + t("topTo")}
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
          onClick={() => change([...pairs, [from, to]])}
        >
          {t("add")}
        </button>
      </div>
    </fieldset>
  );
}
export function Names({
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
const seatKindLabel = (kind: SeatKind) =>
  kind === "external_agent" ? "external_agent" : kind;

/** One seat of a Playbook Task, with the fields the contract gives a seat. */
export function SeatFields({
  seat,
  save,
  remove,
  violations = [],
}: {
  seat: Seat;
  save: (seat: Seat) => void;
  remove?: () => void;
  violations?: Violation[];
}) {
  const { t } = useI18n();
  const patch = (fields: Partial<Seat>) => save({ ...seat, ...fields });
  return (
    <div className="grid gap-2 rounded border border-border p-2">
      {violations.length > 0 && (
        <ul
          aria-label={t("playbookSeatViolations")}
          className="text-xs text-destructive"
        >
          {violations.map((violation, index) => (
            <li key={index}>
              {violation.path}: {violationText(violation)}
            </li>
          ))}
        </ul>
      )}
      <label>
        {t("kind")}
        <select
          className={inputStyle}
          value={seat.kind}
          onChange={(e) => {
            const kind = e.target.value as SeatKind;
            save({
              ...seat,
              kind,
              ...(kind === "external_agent" || kind === "any"
                ? {}
                : { harness: undefined }),
              ...(kind === "agent" ? {} : { model: undefined }),
            });
          }}
        >
          {SEAT_KINDS.map((kind) => (
            <option key={kind} value={kind}>
              {t(seatKindLabel(kind))}
            </option>
          ))}
        </select>
      </label>
      <TextField
        label={
          seat.kind === "person"
            ? t("playbookPersonRef")
            : seat.kind === "node"
              ? t("playbookNodeRef")
              : t("playbookSeatRef")
        }
        value={seat.ref ?? ""}
        save={(value) => patch({ ref: value.trim() ? value : undefined })}
      />
      <p className="text-xs text-muted-foreground">
        {t("playbookSeatRefHelp")}
      </p>
      {(seat.kind === "external_agent" || seat.kind === "any") && (
        <label>
          {t("playbookHarness")}
          <select
            className={inputStyle}
            value={seat.harness ?? ""}
            onChange={(e) =>
              patch({
                harness: e.target.value
                  ? (e.target.value as Harness)
                  : undefined,
              })
            }
          >
            <option value="">—</option>
            {HARNESSES.map((harness) => (
              <option key={harness} value={harness}>
                {harness}
              </option>
            ))}
          </select>
        </label>
      )}
      <label>
        {t("playbookSeatDescription")}
        <FieldCount value={seat.description ?? ""} max={TEXT_MAX} />
        <textarea
          key={seat.description ?? ""}
          rows={3}
          className={inputStyle}
          defaultValue={seat.description ?? ""}
          onBlur={(e) => {
            if (e.target.value !== (seat.description ?? ""))
              patch({ description: e.target.value || undefined });
          }}
        />
      </label>
      <label>
        {t("topWhy")}
        <FieldCount value={seat.why} max={TEXT_MAX} />
        <input
          key={seat.why}
          aria-label={t("playbookSeatWhy")}
          className={inputStyle}
          defaultValue={seat.why}
          onBlur={(e) => {
            if (e.target.value !== seat.why) patch({ why: e.target.value });
          }}
        />
      </label>
      <label>
        {t("playbookInstruction")}
        <FieldCount value={seat.instruction ?? ""} max={INSTRUCTION_MAX} />
        <textarea
          key={seat.instruction ?? ""}
          rows={3}
          className={inputStyle}
          defaultValue={seat.instruction ?? ""}
          onBlur={(e) => {
            if (e.target.value !== (seat.instruction ?? ""))
              patch({ instruction: e.target.value || undefined });
          }}
        />
      </label>
      {seat.kind === "agent" && (
        <TextField
          label={t("topFallbackModel")}
          value={seat.model ?? ""}
          save={(value) => patch({ model: value || undefined })}
        />
      )}
      {remove && (
        <button
          type="button"
          className="justify-self-start underline"
          onClick={remove}
        >
          {t("remove")}
        </button>
      )}
    </div>
  );
}

/// The live Thread whose person-owned queue limits this editor may change.
/// Absent while editing a Playbook: a person sets the limit for the Thread
/// after starting it (ADR 0193).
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
  seats,
  changeSeat,
  addSeat,
  seatViolations,
}: {
  doc: Topology;
  change: (doc: Topology) => void;
  limit?: LimitEditor;
  maxRounds?: number;
  /** A Playbook Task's team: Participants are seats, and `doc.participants`
   *  holds the placeholders the Graph View draws. */
  seats?: Seat[];
  changeSeat?: (seat: Seat) => void;
  addSeat?: (id: string) => void;
  seatViolations?: (seat: Seat) => Violation[];
}) {
  const { t } = useI18n();
  const [unit, choose] = useState(""),
    [newId, setId] = useState("");
  const p = doc.participants.find((el) => "p/" + el.id === unit),
    l = doc.threads.find((el) => "t/" + el.id === unit),
    q = (doc.load_balancing ?? []).find((el) => "q/" + el.queue === unit);
  const seat = seats?.find((el) => el.id === p?.id);
  const seatMode = Boolean(seat && changeSeat);
  const ids = doc.participants.map((el) => el.id);
  const rounds = roundsOf(doc.shape);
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
            scaling: { mode: "dynamic" },
            completion_criteria: "",
            why: "",
          },
        ],
      });
    } else {
      if (!available) return;
      if (group === "p") {
        if (addSeat) addSeat(trimmedId);
        else
          change({
            ...doc,
            participants: [
              ...doc.participants,
              { id: trimmedId, agent: "", why: "" },
            ],
          });
      } else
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
    "agent" in member
      ? member.agent
      : "external_agent" in member
        ? member.external_agent
        : "person" in member
          ? member.person
          : member.node;
  return (
    <details className="rounded border p-2">
      <summary>{t("topStructure")}</summary>
      <div className="grid gap-2 py-2">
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
        {p &&
          (seat && changeSeat ? (
            <SeatFields
              seat={seat}
              save={changeSeat}
              violations={seatViolations?.(seat)}
              remove={() => {
                change({
                  ...doc,
                  participants: doc.participants.filter((el) => el !== p),
                });
                choose("");
              }}
            />
          ) : (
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
              {"agent" in p && (
                <TextField
                  label={t("topFallbackModel")}
                  value={p.model ?? ""}
                  save={(v) => saveMember({ ...p, model: v || undefined })}
                />
              )}
            </>
          ))}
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
                pairs={l[kind]}
                ids={l.participants}
                change={(v) => saveThread({ ...l, [kind]: v })}
              />
            ))}
            <label>
              {t("topWake")}
              <select
                className={inputStyle}
                value={
                  typeof l.wake === "object" ? "moderator" : (l.wake ?? "")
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
            {typeof l.wake === "object" && (
              <TextField
                label={t("topModerator")}
                value={l.wake.moderator}
                save={(v) => saveThread({ ...l, wake: { moderator: v } })}
              />
            )}
          </>
        )}
        {rounds.length > 0 && (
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
        {(p && !seatMode) || l || q ? (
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
            {t(seats ? "playbookAddSeat" : "topAddMember")}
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
