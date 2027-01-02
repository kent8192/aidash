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
  run: string;
  asked: string;
  decidedBy: string;
  decidedAt: string;
  decidedVia: string;
  sent: string;
};
/** Words for one external call, its consent and what became of it. */
export const approvalWords = localized<Words>(
  {
    decision: {
      consent: "Approve or reject call",
      pick: "Resolve conflicting calls",
      outcome: "Verify call outcome",
    },
    consent: {
      pending: "Pending approval",
      approved: "Approved",
      denied: "Rejected",
      invalidated: "Expired (parameters changed)",
    },
    operation: {
      reserved: "Reserved",
      consent_pending: "Awaiting approval",
      payload_conflict: "Payload conflict",
      dispatched_outcome_unknown: "Outcome unconfirmed",
      succeeded: "Completed",
      definitely_not_sent: "Not dispatched",
      failed_after_send: "Remote error",
      stopped: "Cancelled before dispatch",
    },
    receiptSource: {
      response: "Direct response",
      service_record: "Provider audit log",
      person_supplied: "User-provided receipt",
    },
    receiptOutcome: {
      succeeded: "succeeded",
      failed: "failed",
      not_sent: "not dispatched",
    },
    connection: "Connection",
    destination: "Destination host",
    operationName: "Action",
    target: "Target",
    arguments: "Parameters",
    run: "Run",
    asked: "Requested at",
    decidedBy: "Decided by",
    decidedAt: "Decided at",
    decidedVia: "Decided via",
    sent: "Dispatched at",
  },
  {
    decision: {
      consent: "外部呼び出しの承認",
      pick: "競合する呼び出しの選択",
      outcome: "実行結果の確認",
    },
    consent: {
      pending: "承認待ち",
      approved: "承認済み",
      denied: "却下済み",
      invalidated: "失効（引数が変更されました）",
    },
    operation: {
      reserved: "予約済み",
      consent_pending: "承認待ち",
      payload_conflict: "引数の競合あり",
      dispatched_outcome_unknown: "送信後の結果不明",
      succeeded: "完了",
      definitely_not_sent: "未送信",
      failed_after_send: "接続先でエラー",
      stopped: "送信前にキャンセル",
    },
    receiptSource: {
      response: "API 応答",
      service_record: "外部サービスの記録",
      person_supplied: "手動で登録された証跡",
    },
    receiptOutcome: {
      succeeded: "成功",
      failed: "失敗",
      not_sent: "未送信",
    },
    connection: "接続",
    destination: "送信先ホスト",
    operationName: "操作名",
    target: "対象リソース",
    arguments: "パラメータ",
    run: "Run",
    asked: "申請日時",
    decidedBy: "判断者",
    decidedAt: "判断日時",
    decidedVia: "経由クライアント",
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
