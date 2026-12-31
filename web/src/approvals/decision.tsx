import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf, statusOf } from "../api/errors";
import { queries, workspaceKey } from "../api/queries";
import type {
  Approval,
  ApprovalResponse,
  ConsentApproval,
  ExactCall,
  Json,
  OperationApproval,
} from "../api/types";
import { ConfirmDialog, onSubmit } from "../components/form";
import { Alert, Hint, Notice, Pre } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { useTask } from "../tasks/context";
import { answerKey } from "../tasks/model";
import { Field, localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { CallFacts, Receipts } from "./call-facts";
import { approvalWords } from "./copy";
import {
  changesSince,
  consentResponse,
  decisionOf,
  isUnsettled,
  mayRespond,
  operationResponse,
} from "./model";

const text = localized<{
  once: string;
  allow: string;
  deny: string;
  allowed: string;
  denied: string;
  fields: Record<keyof ExactCall, string>;
  changed: (fields: string) => string;
  readAgain: string;
  notYours: string;
  conflict: string;
  first: string;
  second: string;
  use: string;
  chosen: string;
  unknown: string;
  stopped: string;
  evidenceBody: string;
  reference: string;
  referenceHint: string;
  check: string;
  recorded: string;
  stillUnknown: string;
  receipts: string;
  stop: string;
  stopBody: string;
  stopTitle: string;
  stopDone: string;
}>(
  {
    once: "Approval applies strictly to this exact call. Any change to Connection, host, operation, target, or parameters invalidates approval and triggers a fresh review.",
    allow: "Approve call",
    deny: "Reject",
    allowed: "Call approved.",
    denied: "Call rejected and blocked.",
    fields: {
      connection_id: "Connection",
      destination: "destination host",
      operation: "operation",
      target: "target",
      arguments_sha256: "parameters",
    },
    changed: (fields) =>
      `Call parameters changed during review (${fields}). Inspect the updated request before deciding.`,
    readAgain: "Review updated call",
    notYours:
      "Only the Task Requester or a Tenant Administrator can decide on this call.",
    conflict:
      "Multiple Runs proposed conflicting parameters for the same external action. Select which version to proceed with — nothing is dispatched until approved.",
    first: "Option A (first proposed)",
    second: "Option B (conflicting)",
    use: "Select this version",
    chosen:
      "Version selected. Final approval is still required before dispatch.",
    unknown:
      "This request was dispatched without receiving a verifiable confirmation. Because the remote service may have executed it, Aidash will not auto-retry.",
    stopped:
      "Dependent work has been halted. The call outcome remains unconfirmed and can still be resolved with a verifiable receipt.",
    evidenceBody:
      "Check the external service and enter the resulting record ID or URL. Aidash verifies it directly to resolve the outcome — manual claims of non-delivery cannot authorize a resend.",
    reference: "External receipt ID or URL",
    referenceHint:
      "e.g., message ID, transaction hash, or created resource URL.",
    check: "Verify with provider",
    recorded: "Outcome verified and recorded.",
    stillUnknown:
      "The provider could not confirm an outcome for that reference. Status remains unconfirmed and no retry will be sent.",
    receipts: "Recorded receipts",
    stop: "Halt dependent work",
    stopTitle: "Halt work depending on this call?",
    stopBody:
      "Stops downstream Tasks/Runs waiting on this call. The operation stays marked as outcome-unknown without retrying, and can still be settled later with a receipt.",
    stopDone: "Dependent work halted.",
  },
  {
    once: "この承認は記載された 1 回の呼び出しのみに有効です。送信前に接続・ホスト・操作・対象・引数のいずれかが変更された場合、承認は自動失効して再確認になります。",
    allow: "この呼び出しを承認",
    deny: "却下",
    allowed: "呼び出しを承認しました。",
    denied: "呼び出しを却下しました（送信されません）。",
    fields: {
      connection_id: "接続",
      destination: "送信先ホスト",
      operation: "操作",
      target: "対象",
      arguments_sha256: "パラメータ",
    },
    changed: (fields) =>
      `確認中に呼び出し内容が変更されました（${fields}）。最新の内容を確認してから判断してください。`,
    readAgain: "最新の内容を表示",
    notYours:
      "承認・却下を行えるのはタスクの依頼者、またはテナントのオーナー・管理者のみです。",
    conflict:
      "複数の Run が同一アクションに対して異なる引数を提案しています。採用する案を選択してください（選択のみでは送信されず、別途承認が必要です）。",
    first: "案 A（先行提案）",
    second: "案 B（競合提案）",
    use: "この案を採用",
    chosen: "案を選択しました。実際の送信前に改めて承認が必要です。",
    unknown:
      "リクエストは送信されましたが、確実な応答を確認できていません。外部側で処理済みの可能性があるため、自動再送は行いません。",
    stopped:
      "この操作に依存する後続作業は停止しました。結果は未確認のままですが、外部証跡を登録して後から確定できます。",
    evidenceBody:
      "外部サービス側で実行履歴を確認し、対象の ID または URL を入力してください。Aidash がサービスへ照合し、確認できた場合のみ結果が確定します（未達申告のみでの再送は不可）。",
    reference: "外部サービスの証跡 ID / URL",
    referenceHint: "例: メッセージ ID、作成されたリソースの URL",
    check: "サービスに照合",
    recorded: "外部サービスとの照合により結果が確定しました。",
    stillUnknown:
      "指定された証跡では外部サービス側の結果を確認できませんでした。状態は未確認のまま維持され、再送は行われません。",
    receipts: "記録済みの証跡",
    stop: "依存作業を停止",
    stopTitle: "この操作に依存する作業を停止しますか？",
    stopBody:
      "この操作の結果を待つ後続処理を終了します。操作自体は結果未確認のまま記録され再送されませんが、後から証跡で確定できます。",
    stopDone: "依存作業を停止しました。",
  },
);

/** Sends the answer and shows what it changed everywhere. */
const useRespond = ({ id, task_id }: Approval) => {
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  return useMutation({
    mutationKey: answerKey(task_id),
    mutationFn: (body: ApprovalResponse) =>
      api.approvals.respond(workspace.id, id, body),
    onSuccess: (updated) =>
      client.setQueryData(queries.approvals(workspace.id).queryKey, (known) =>
        known?.map((entry) => (entry.id === updated.id ? updated : entry)),
      ),
    // The answer can also move the Task, its Runs and the Workspace's usage.
    onSettled: () => {
      void client.invalidateQueries({ queryKey: workspaceKey(workspace.id) });
      void client.invalidateQueries(queries.inbox());
    },
  });
};
type AnswerProps<T extends Approval> = {
  approval: T;
  respond: ReturnType<typeof useRespond>;
  finish: (done: string) => void;
};

/** The arguments of a call as they would leave; long ones scroll in place. */
export const Arguments = ({ value }: { value: Json }) => {
  const words = useCopy(approvalWords);
  return (
    <div className="grid min-w-0 gap-1">
      <p className="text-xs text-faint">{words.arguments}</p>
      <Pre
        // Whoever has no mouse scrolls it with the arrow keys.
        tabIndex={0}
        aria-label={words.arguments}
      >
        {JSON.stringify(value, null, 2)}
      </Pre>
    </div>
  );
};

/**
 * One call with everything about it, and the answer it waits for. A call that
 * changes while the person reads cannot be answered until they have read the
 * new one.
 */
export const Decision = ({
  approval: current,
  finish,
}: {
  approval: Approval;
  finish: (done: string) => void;
}) => {
  const copy = useCopy(text);
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  const [read, setRead] = useState(current);
  const respond = useRespond(current);
  const changes = changesSince(read, current);
  const shown = changes.length === 0 ? current : read;
  const decides = mayRespond(task, workspace, identity);
  const disabled = !decides || changes.length > 0 || respond.isPending;
  return (
    <>
      {shown.kind === "consent" ? (
        <p className="whitespace-pre-wrap text-[13px] [overflow-wrap:anywhere]">
          {shown.reason}
        </p>
      ) : (
        <p className="max-w-[72ch] text-xs leading-relaxed text-muted-foreground">
          {decisionOf(shown) === "pick" ? copy.conflict : copy.unknown}
        </p>
      )}
      <CallFacts approval={shown} />
      {shown.kind === "operation" && shown.conflicting ? (
        <Versions
          approval={shown}
          conflicting={shown.conflicting}
          disabled={disabled}
          respond={respond}
          finish={finish}
        />
      ) : (
        <Arguments value={shown.arguments} />
      )}
      {shown.kind === "operation" && shown.receipts.length > 0 && (
        <div className="grid min-w-0 gap-1">
          <p className="text-xs text-faint">{copy.receipts}</p>
          <Receipts receipts={shown.receipts} />
        </div>
      )}
      {changes.length > 0 && (
        <Notice role="status" tone="warning">
          <p>
            {copy.changed(
              changes.map((field) => copy.fields[field]).join(", "),
            )}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={() => setRead(current)}
          >
            {copy.readAgain}
          </Button>
        </Notice>
      )}
      {!decides ? (
        <Hint>{copy.notYours}</Hint>
      ) : shown.kind === "consent" ? (
        <ConsentAnswer
          approval={shown}
          disabled={disabled}
          respond={respond}
          finish={finish}
        />
      ) : (
        isUnsettled(shown) && (
          <OutcomeAnswer approval={shown} respond={respond} finish={finish} />
        )
      )}
    </>
  );
};

const ConsentAnswer = ({
  approval,
  disabled,
  respond,
  finish,
}: AnswerProps<ConsentApproval> & { disabled: boolean }) => {
  const copy = useCopy(text);
  const answer = (decision: "approve" | "deny", done: string) =>
    respond.mutate(consentResponse(approval, decision), {
      onSuccess: () => finish(done),
    });
  return (
    <>
      <Hint>{copy.once}</Hint>
      {respond.isError && <Alert>{messageOf(respond.error)}</Alert>}
      <div className="flex flex-wrap justify-end gap-2">
        <Button
          type="button"
          variant="outline"
          disabled={disabled}
          onClick={() => answer("deny", copy.denied)}
        >
          {copy.deny}
        </Button>
        <Button
          type="button"
          disabled={disabled}
          onClick={() => answer("approve", copy.allowed)}
        >
          {copy.allow}
        </Button>
      </div>
    </>
  );
};

/** Two calls for one action, side by side. */
const Versions = ({
  approval,
  conflicting,
  disabled,
  respond,
  finish,
}: AnswerProps<OperationApproval> & {
  conflicting: NonNullable<OperationApproval["conflicting"]>;
  disabled: boolean;
}) => {
  const copy = useCopy(text);
  const versions = [
    { title: copy.first, call: approval.call, arguments: approval.arguments },
    { title: copy.second, ...conflicting },
  ];
  return (
    <>
      <div className="grid min-w-0 gap-4 @2xl/main:grid-cols-2">
        {versions.map(({ title, call, arguments: values }) => (
          <section
            key={title}
            aria-label={title}
            className="grid min-w-0 content-start gap-2"
          >
            <h3 className="text-[13px] font-semibold">{title}</h3>
            <p className="font-mono text-xs [overflow-wrap:anywhere]">
              {call.operation} {call.target} ({call.destination})
            </p>
            <Arguments value={values} />
            <Button
              type="button"
              variant="outline"
              disabled={disabled}
              aria-label={`${title}: ${copy.use}`}
              onClick={() =>
                respond.mutate(
                  operationResponse(approval, {
                    resolution: "pick_call",
                    call,
                  }),
                  { onSuccess: () => finish(copy.chosen) },
                )
              }
            >
              {copy.use}
            </Button>
          </section>
        ))}
      </div>
      {respond.isError && <Alert>{messageOf(respond.error)}</Alert>}
    </>
  );
};

/** A call whose outcome is unknown, and what a person can do about it. */
export const UnknownOutcome = ({
  approval,
}: {
  approval: OperationApproval;
}) => {
  const copy = useCopy(text);
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  const respond = useRespond(approval);
  return (
    <>
      {approval.dependent_work_stopped_at && (
        <Notice tone="warning">{copy.stopped}</Notice>
      )}
      {mayRespond(task, workspace, identity) ? (
        <OutcomeAnswer approval={approval} respond={respond} />
      ) : (
        <Hint>{copy.notYours}</Hint>
      )}
    </>
  );
};

const OutcomeAnswer = ({
  approval,
  respond,
  finish,
}: Omit<AnswerProps<OperationApproval>, "finish"> & {
  finish?: (done: string) => void;
}) => {
  const copy = useCopy(text);
  const [reference, setReference] = useState("");
  const [stopping, setStopping] = useState(false);
  const sent = respond.variables;
  // The service knows nothing about the reference that the person gave.
  const unconfirmed =
    sent?.kind === "operation" &&
    sent.resolution === "attach_receipt" &&
    (respond.isSuccess || statusOf(respond.error) === 422);
  return (
    <form
      className="grid min-w-0 gap-3"
      onSubmit={onSubmit(() =>
        respond.mutate(
          operationResponse(approval, {
            resolution: "attach_receipt",
            reference: reference.trim(),
          }),
          {
            onSuccess(updated) {
              if (!isUnsettled(updated)) finish?.(copy.recorded);
            },
          },
        ),
      )}
    >
      <Hint>{copy.evidenceBody}</Hint>
      <Field label={copy.reference} hint={copy.referenceHint}>
        <Input
          required
          value={reference}
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setReference(event.target.value)}
        />
      </Field>
      {unconfirmed ? (
        <Notice role="status" tone="warning">
          {copy.stillUnknown}
        </Notice>
      ) : (
        respond.isError &&
        !stopping && <Alert>{messageOf(respond.error)}</Alert>
      )}
      <div className="flex flex-wrap justify-end gap-2">
        {!approval.dependent_work_stopped_at && (
          <Button
            type="button"
            variant="destructive"
            disabled={respond.isPending}
            onClick={() => {
              respond.reset();
              setStopping(true);
            }}
          >
            {copy.stop}
          </Button>
        )}
        <Button type="submit" disabled={!reference.trim() || respond.isPending}>
          {copy.check}
        </Button>
      </div>
      {stopping && (
        <ConfirmDialog
          title={copy.stopTitle}
          label={copy.stop}
          pending={respond.isPending}
          error={respond.error}
          confirm={() =>
            respond.mutate(
              operationResponse(approval, { resolution: "stop" }),
              {
                onSuccess() {
                  setStopping(false);
                  finish?.(copy.stopDone);
                },
              },
            )
          }
          close={() => setStopping(false)}
        >
          <p>{copy.stopBody}</p>
        </ConfirmDialog>
      )}
    </form>
  );
};
