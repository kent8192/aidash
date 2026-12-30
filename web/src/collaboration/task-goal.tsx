import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Textarea } from "../components/ui/textarea";
import type { Submit } from "../forms";
import {
  taskCallAcknowledge,
  taskGoal,
  taskGoalChange,
} from "../generated/aidash";
import type { TaskUnrecordedCall } from "../generated/models";
import type { Task } from "../types";
import { Badge, Field, Panel, useI18n } from "../ui";

export function TaskGoal({
  task,
  editable,
  submit,
}: {
  task: Task;
  editable: boolean;
  submit: Submit;
}) {
  const { locale, t } = useI18n();
  const ja = locale === "ja-JP";
  const [draft, setDraft] = useState<string | null>(null);
  const history = useQuery({
    queryKey: ["task-goal", task.id],
    queryFn: ({ signal }) => taskGoal(task.id, { signal }),
    refetchInterval: 2000,
    retry: false,
  });
  const detail = history.data;
  const stopped = task.status === "FAILED" ? detail?.stopped : null;
  const sameGoal = stopped?.retry_class === "same_goal_eligible";
  const resume =
    sameGoal || stopped?.retry_class === "requires_goal_or_plan_change";
  const canEdit =
    editable &&
    (resume ||
      !["COMPLETED", "FAILED", "CANCELLED", "ABANDONED"].includes(task.status));
  const goal = detail ? detail.goal : task.goal;
  const change = (next: string | null) =>
    submit(
      () =>
        taskGoalChange(task.id, {
          goal: next,
          expected_revision: task.revision,
          resume,
        }),
      "keepOpen",
    ).then((saved) => {
      if (saved) {
        setDraft(null);
        void history.refetch();
      }
    });
  return (
    <Panel title={t("taskGoal")}>
      <div className="grid gap-3">
        <p className="whitespace-pre-wrap text-sm">
          {goal ?? (ja ? "ゴール未設定" : "No Goal set")}
        </p>
        {task.outcome && (
          <div className="grid gap-1 text-sm">
            <span>
              {ja ? "Agent の申告" : "Agent outcome"} ·{" "}
              {task.outcome === "could_not"
                ? ja
                  ? "実行できなかった"
                  : "Could not"
                : ja
                  ? "実行した"
                  : "Done"}
            </span>
            {task.outcome_reason && (
              <p className="whitespace-pre-wrap">{task.outcome_reason}</p>
            )}
          </div>
        )}
        {history.isError && (
          <p role="status" className="text-xs text-faint">
            {ja
              ? "ゴールの履歴を読み込めません。"
              : "Could not load Goal history."}
          </p>
        )}
        {stopped && stopped.unrecorded_calls.length > 0 && (
          <section className="grid gap-2 text-sm">
            <Hint>
              {ja
                ? "結果を記録できなかったツールです。一部だけ実行された可能性があります。すべて確認すると再開できるようになります。"
                : "Aidash could not record the result of these tool calls, so each may have partly happened. Check all of them before resuming."}
            </Hint>
            <ul
              aria-label={
                ja ? "結果を記録できなかったツール" : "Unrecorded tool calls"
              }
              className="grid divide-y divide-border"
            >
              {stopped.unrecorded_calls.map((call) => (
                <UnrecordedCall
                  key={call.invocation_id}
                  call={call}
                  editable={editable}
                  acknowledge={(note) =>
                    submit(
                      () =>
                        taskCallAcknowledge(task.id, call.invocation_id, {
                          settlement_id: stopped.settlement_id,
                          note,
                        }),
                      "keepOpen",
                    ).then((saved) => {
                      if (saved) void history.refetch();
                    })
                  }
                />
              ))}
            </ul>
          </section>
        )}
        {canEdit && draft === null && (
          <div className="flex gap-2">
            {sameGoal && (
              <Button onClick={() => void change(goal ?? null)}>
                {ja ? "同じゴールで再開" : "Resume with the same Goal"}
              </Button>
            )}
            <Button variant="outline" onClick={() => setDraft(goal ?? "")}>
              {ja ? "ゴールを編集" : "Edit Goal"}
            </Button>
          </div>
        )}
        {canEdit && draft !== null && (
          <form
            className="grid gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              void change(draft.trim() || null);
            }}
          >
            <Hint>{t("taskGoalCommands")}</Hint>
            <Field label={t("taskGoal")}>
              <Textarea
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                required={resume}
                rows={4}
              />
            </Field>
            <div className="flex gap-2">
              <Button type="submit" disabled={draft.trim() === (goal ?? "")}>
                {resume
                  ? ja
                    ? "保存して再開"
                    : "Save and resume"
                  : ja
                    ? "保存"
                    : "Save"}
              </Button>
              <Button
                type="button"
                variant="outline"
                onClick={() => setDraft(null)}
              >
                {ja ? "取消" : "Cancel"}
              </Button>
            </div>
          </form>
        )}
        {detail && detail.verdicts.length > 0 && (
          <ul
            aria-label={ja ? "判定履歴" : "Verdict history"}
            className="grid divide-y divide-border"
          >
            {[...detail.verdicts].reverse().map((verdict) => (
              <li
                key={`${verdict.run_id}:${verdict.response_epoch}:${verdict.judged_at}`}
                className="grid gap-1 py-2"
              >
                <div className="flex flex-wrap items-center gap-2 text-xs">
                  <Badge value={verdict.judgment.verdict} />
                  <time dateTime={verdict.judged_at}>
                    {new Date(verdict.judged_at).toLocaleString(locale)}
                  </time>
                  <span>
                    {verdict.model
                      ? `${verdict.model.id}@${verdict.model.version}`
                      : "Aidash"}
                  </span>
                  {verdict.model && (
                    <span>
                      {verdict.cost_nanocredits == null
                        ? ja
                          ? "費用不明"
                          : "Cost unreported"
                        : `${(verdict.cost_nanocredits / 1_000_000_000).toLocaleString(locale, { maximumFractionDigits: 9 })} credits`}
                    </span>
                  )}
                </div>
                <p className="whitespace-pre-wrap text-sm">
                  {verdict.judgment.reason}
                </p>
              </li>
            ))}
          </ul>
        )}
        {detail && detail.edits.length > 0 && (
          <details className="text-sm">
            <summary>{ja ? "編集履歴" : "Edit history"}</summary>
            <ul className="grid divide-y divide-border">
              {[...detail.edits].reverse().map((edit) => (
                <li
                  key={`${edit.edited_at}:${edit.edited_by}`}
                  className="py-2"
                >
                  <p className="text-xs text-faint">
                    {new Date(edit.edited_at).toLocaleString(locale)} ·{" "}
                    {edit.edited_by}
                  </p>
                  <p className="whitespace-pre-wrap">
                    {edit.goal ?? (ja ? "ゴールを削除" : "Goal cleared")}
                  </p>
                </li>
              ))}
            </ul>
          </details>
        )}
      </div>
    </Panel>
  );
}

function UnrecordedCall({
  call,
  editable,
  acknowledge,
}: {
  call: TaskUnrecordedCall;
  editable: boolean;
  acknowledge: (note: string) => Promise<void>;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const [note, setNote] = useState("");
  const given = call.acknowledgement;
  return (
    <li className="grid gap-2 py-2">
      <p className="font-medium">{call.tool}</p>
      {given ? (
        <>
          <p className="text-xs text-faint">
            {ja ? "確認済み" : "Checked"} · {given.acknowledged_by} ·{" "}
            <time dateTime={given.acknowledged_at}>
              {new Date(given.acknowledged_at).toLocaleString(locale)}
            </time>
          </p>
          <p className="whitespace-pre-wrap">{given.note}</p>
        </>
      ) : (
        editable && (
          <form
            className="grid gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              void acknowledge(note.trim());
            }}
          >
            <Field
              label={
                ja
                  ? `${call.tool} を確認した結果`
                  : `What you found for ${call.tool}`
              }
            >
              <Textarea
                value={note}
                onChange={(event) => setNote(event.target.value)}
                maxLength={2000}
                required
                rows={2}
              />
            </Field>
            <Button
              type="submit"
              variant="outline"
              className="justify-self-start"
              disabled={!note.trim()}
            >
              {ja ? "確認済みにする" : "Mark as checked"}
            </Button>
          </form>
        )
      )}
    </li>
  );
}
