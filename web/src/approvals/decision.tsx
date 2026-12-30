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
    once: "You allow this one call and nothing else. If its Connection, host, operation, target or arguments change before it leaves, your consent is void and Aidash asks again.",
    allow: "Allow this call",
    deny: "Deny",
    allowed: "Allowed this one call.",
    denied: "Denied. The call is not made.",
    fields: {
      connection_id: "Connection",
      destination: "host",
      operation: "operation",
      target: "target",
      arguments_sha256: "arguments",
    },
    changed: (fields) =>
      `The call changed while you were reading: ${fields}. What you read can no longer be allowed.`,
    readAgain: "Read the new call",
    notYours:
      "Only the Requester of the Task or an administrator of the Tenant can answer.",
    conflict:
      "Two Runs want the same action but would send different calls. Choose the one to go on with. Choosing sends nothing: the call still needs its own consent.",
    first: "Proposed first",
    second: "Proposed later",
    use: "Go on with this one",
    chosen: "Chosen. Aidash asks for consent before it sends anything.",
    unknown:
      "Aidash sent this call and got no answer it can rely on. The service may have acted on it, so nothing sends it again.",
    stopped:
      "Work that depended on this call was stopped. Its outcome is still unknown, and a reference can still settle it.",
    evidenceBody:
      "Look the action up at the service and give its ID or address. Aidash checks it there, and only that check settles the outcome. Saying that nothing was sent is not enough.",
    reference: "ID or address at the service",
    referenceHint:
      "For example a message ID, or the address of what was created.",
    check: "Check at the service",
    recorded: "The service confirmed the outcome.",
    stillUnknown:
      "The service did not confirm an outcome for this reference, so the call stays unknown and nothing sends it again.",
    receipts: "What is known so far",
    stop: "Stop dependent work",
    stopTitle: "Stop the work that depends on this call?",
    stopBody:
      "Work that builds on the outcome of this call ends. The call itself stays recorded as unknown, nothing sends it again, and a reference can still settle it later.",
    stopDone: "Stopped the work that depended on this call.",
  },
  {
    once: "許可するのは、この 1 回の呼び出しだけです。送信までに接続・宛先・操作・対象・引数のどれかが変わると許可は無効になり、Aidash があらためて確認します。",
    allow: "この呼び出しを許可する",
    deny: "拒否する",
    allowed: "この 1 回の呼び出しを許可しました。",
    denied: "拒否しました。呼び出しは行われません。",
    fields: {
      connection_id: "接続",
      destination: "宛先",
      operation: "操作",
      target: "対象",
      arguments_sha256: "引数",
    },
    changed: (fields) =>
      `読んでいる間に呼び出しの内容が変わりました（${fields}）。先ほどの内容は、もう許可できません。`,
    readAgain: "新しい内容を読む",
    notYours:
      "回答できるのは、タスクの依頼者か、テナントのオーナーと管理者だけです。",
    conflict:
      "2 つの Run が、同じ操作を別々の内容で行おうとしています。どちらで進めるかを選んでください。選んだだけでは送信されず、呼び出しにはあらためて同意が必要です。",
    first: "先に出た案",
    second: "後から出た案",
    use: "この案で進める",
    chosen: "選択しました。送信する前に、あらためて同意を求めます。",
    unknown:
      "この呼び出しは送信済みですが、確かな応答を受け取れていません。サービス側で実行された可能性があるため、再送はしません。",
    stopped:
      "この呼び出しに依存する作業は停止済みです。結果はまだ不明で、参照を添えれば今からでも確定できます。",
    evidenceBody:
      "サービス側でこの操作を探し、その ID かアドレスを入力してください。Aidash がサービスに照合し、確かめられたときにだけ結果が確定します。「送られていないはず」という申告では確定できません。",
    reference: "サービス側の ID またはアドレス",
    referenceHint: "例: メッセージ ID、作成されたもののアドレス",
    check: "サービスに照合する",
    recorded: "サービス側の記録で結果が確定しました。",
    stillUnknown:
      "この参照からは、サービス側で結果を確かめられませんでした。呼び出しは結果不明のままで、再送もされません。",
    receipts: "これまでに分かっていること",
    stop: "依存する作業を止める",
    stopTitle: "この呼び出しに依存する作業を止めますか？",
    stopBody:
      "この呼び出しの結果を前提にした作業を終了します。呼び出しは結果不明のまま記録に残り、再送されません。あとから参照を添えて確定することもできます。",
    stopDone: "この呼び出しに依存する作業を止めました。",
  },
);

/** Sends the answer and shows what it changed everywhere. */
function useRespond({ id, task_id }: Approval) {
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
}
type AnswerProps<T extends Approval> = {
  approval: T;
  respond: ReturnType<typeof useRespond>;
  finish: (done: string) => void;
};

/** The arguments of a call as they would leave; long ones scroll in place. */
export function Arguments({ value }: { value: Json }) {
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
}

/**
 * One call with everything about it, and the answer it waits for. A call that
 * changes while the person reads cannot be answered until they have read the
 * new one.
 */
export function Decision({
  approval: current,
  finish,
}: {
  approval: Approval;
  finish: (done: string) => void;
}) {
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
}

function ConsentAnswer({
  approval,
  disabled,
  respond,
  finish,
}: AnswerProps<ConsentApproval> & { disabled: boolean }) {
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
}

/** Two calls for one action, side by side. */
function Versions({
  approval,
  conflicting,
  disabled,
  respond,
  finish,
}: AnswerProps<OperationApproval> & {
  conflicting: NonNullable<OperationApproval["conflicting"]>;
  disabled: boolean;
}) {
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
}

/** A call whose outcome is unknown, and what a person can do about it. */
export function UnknownOutcome({ approval }: { approval: OperationApproval }) {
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
}

function OutcomeAnswer({
  approval,
  respond,
  finish,
}: Omit<AnswerProps<OperationApproval>, "finish"> & {
  finish?: (done: string) => void;
}) {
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
}
