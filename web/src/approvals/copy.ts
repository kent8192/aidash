import type {
  ConsentApproval,
  ExternalOperationState,
  OperationReceipt,
} from "../api/types";
import { localized, type StatusTone } from "../ui";
import type { Decision } from "./model";

type Words = {
  decision: Record<Decision, string>;
  consent: Record<ConsentApproval["status"], string>;
  operation: Record<ExternalOperationState, string>;
  receiptSource: Record<OperationReceipt["source"], string>;
  receiptOutcome: Record<OperationReceipt["outcome"], string>;
  connection: string;
  destination: string;
  operationName: string;
  target: string;
  arguments: string;
  digest: string;
  task: string;
  run: string;
  asked: string;
  sent: string;
};
/** Words for one external call, its consent and what became of it. */
export const approvalWords = localized<Words>(
  {
    decision: {
      consent: "Allow or deny a call",
      pick: "Choose between two calls",
      outcome: "Outcome unknown",
    },
    consent: {
      pending: "Waiting for consent",
      approved: "Allowed",
      denied: "Denied",
      invalidated: "Void: the call changed",
    },
    operation: {
      reserved: "Reserved",
      consent_pending: "Waiting for consent",
      payload_conflict: "Two calls proposed",
      dispatched_outcome_unknown: "Outcome unknown",
      succeeded: "Succeeded",
      definitely_not_sent: "Not sent",
      failed_after_send: "Failed at the service",
      stopped: "Stopped before sending",
    },
    receiptSource: {
      response: "Answer to the call",
      service_record: "Record at the service",
      person_supplied: "Reference a person gave",
    },
    receiptOutcome: {
      succeeded: "succeeded",
      failed: "failed",
      not_sent: "not sent",
    },
    connection: "Connection",
    destination: "Host",
    operationName: "Operation",
    target: "Target",
    arguments: "Arguments",
    digest: "Digest of the arguments",
    task: "Task",
    run: "Run",
    asked: "Asked",
    sent: "Sent",
  },
  {
    decision: {
      consent: "呼び出しの許可",
      pick: "2 つの案から選択",
      outcome: "結果が不明",
    },
    consent: {
      pending: "同意待ち",
      approved: "許可済み",
      denied: "拒否済み",
      invalidated: "無効（呼び出しが変わりました）",
    },
    operation: {
      reserved: "予約済み",
      consent_pending: "同意待ち",
      payload_conflict: "2 つの案があります",
      dispatched_outcome_unknown: "結果が不明",
      succeeded: "成功",
      definitely_not_sent: "未送信",
      failed_after_send: "サービス側で失敗",
      stopped: "送信前に停止",
    },
    receiptSource: {
      response: "呼び出しへの応答",
      service_record: "サービス側の記録",
      person_supplied: "人が添えた参照",
    },
    receiptOutcome: {
      succeeded: "成功",
      failed: "失敗",
      not_sent: "未送信",
    },
    connection: "接続",
    destination: "宛先ホスト",
    operationName: "操作",
    target: "対象",
    arguments: "引数",
    digest: "引数のダイジェスト",
    task: "タスク",
    run: "Run",
    asked: "依頼日時",
    sent: "送信日時",
  },
);
export const consentTone: Record<ConsentApproval["status"], StatusTone> = {
  pending: "warning",
  approved: "success",
  denied: "neutral",
  invalidated: "danger",
};
export const operationTone: Record<ExternalOperationState, StatusTone> = {
  reserved: "neutral",
  consent_pending: "warning",
  payload_conflict: "warning",
  dispatched_outcome_unknown: "warning",
  succeeded: "success",
  definitely_not_sent: "neutral",
  failed_after_send: "danger",
  stopped: "neutral",
};
