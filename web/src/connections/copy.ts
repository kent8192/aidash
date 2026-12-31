import type {
  AgentHarness,
  Connection,
  ExternalAgentProfile,
} from "../api/types";
import type { PlanConnection } from "../plan-connection-api";
import { localized, type StatusTone } from "../ui";

export const connectionCopy = localized<{
  states: Record<Connection["state"], string>;
  state: string;
  pending: string;
  enterSecret: string;
  replaceSecret: string;
  account: string;
  workspaces: string;
  allWorkspaces: string;
  otherWorkspace: string;
  hosts: string;
  operations: string;
  added: string;
  labelled: (action: string, name: string) => string;
  removeAction: string;
  removeBody: string;
  provider: string;
  slug: string;
  paidThrough: (payer: string) => string;
  payer: string;
  removeModel: string;
  removeModelBody: string;
  plan: string;
  /** A model whose endpoint asks for no key. */
  nobody: string;
  gone: string;
}>(
  {
    states: {
      pending: "Awaiting credential",
      active: "Connected",
      needs_reconnection: "Credential invalid",
      revoked: "Revoked",
    },
    state: "Status",
    pending:
      "Enter a credential to activate this Connection. For OAuth-based services, delete this entry and reconnect instead.",
    enterSecret: "Add credential",
    replaceSecret: "Rotate credential",
    account: "Account",
    workspaces: "Workspace scope",
    allWorkspaces: "All Workspaces",
    otherWorkspace: "a restricted Workspace",
    hosts: "Allowed hosts",
    operations: "Permitted operations",
    added: "Created",
    labelled: (action, name) => `${action} — ${name}`,
    removeAction: "Delete Connection",
    removeBody:
      "In-flight requests terminate immediately, and Tasks relying on this Connection will pause. Dependent Models and External Agents won't be able to run.",
    provider: "Provider",
    slug: "Provider model ID",
    paidThrough: (payer) => `Billed via ${payer}`,
    payer: "Billing source",
    removeModel: "Delete Model",
    removeModelBody:
      "Agents using this Model won't start until reassigned to another engine.",
    plan: "ChatGPT Plan",
    nobody: "none, no key needed",
    gone: "deleted Connection",
  },
  {
    states: {
      pending: "認証情報待ち",
      active: "有効",
      needs_reconnection: "認証エラー",
      revoked: "失効済み",
    },
    state: "ステータス",
    pending:
      "認証情報を登録するまで利用できません。OAuth でサインインする接続の場合は、一度削除して再作成してください。",
    enterSecret: "認証情報を登録",
    replaceSecret: "認証情報を更新",
    account: "アカウント",
    workspaces: "利用可能ワークスペース",
    allWorkspaces: "全ワークスペース",
    otherWorkspace: "閲覧権限のないワークスペース",
    hosts: "許可ホスト",
    operations: "許可された操作",
    added: "登録日時",
    labelled: (action, name) => `${action}: ${name}`,
    removeAction: "接続を削除",
    removeBody:
      "実行中の通信は即座に遮断され、この接続に依存するタスクは待機状態になります。課金元として紐づくモデルや外部エージェントも実行できなくなります。",
    provider: "プロバイダ",
    slug: "プロバイダ側モデル ID",
    paidThrough: (payer) => `課金元: ${payer}`,
    payer: "課金元",
    removeModel: "モデルを削除",
    removeModelBody:
      "このモデルを参照しているエージェントは、別のエンジンに切り替えるまで起動できません。",
    plan: "ChatGPT Plan",
    nobody: "なし(鍵は不要)",
    gone: "削除された接続",
  },
);

type SignInState = ExternalAgentProfile["state"] | "none";
export const signInTone: Record<SignInState, StatusTone> = {
  none: "neutral",
  pending: "brand",
  active: "success",
  needs_reconnection: "warning",
  revoked: "neutral",
};
/** Words for a person's own sign-in to an External Agent. */
export const signInCopy = localized<{
  states: Record<SignInState, string>;
  pays: Record<AgentHarness, string>;
}>(
  {
    states: {
      none: "Not signed in",
      pending: "Authorizing…",
      active: "Signed in",
      needs_reconnection: "Session expired",
      revoked: "Signed out",
    },
    pays: {
      claude_code: "Personal Claude subscription",
      codex: "Personal ChatGPT subscription",
      antigravity: "Personal Google account",
    },
  },
  {
    states: {
      none: "未サインイン",
      pending: "認証中…",
      active: "サインイン済み",
      needs_reconnection: "要再サインイン",
      revoked: "サインアウト済み",
    },
    pays: {
      claude_code: "個人の Claude サブスクリプション",
      codex: "個人の ChatGPT サブスクリプション",
      antigravity: "個人の Google アカウント",
    },
  },
);

type PlanState = PlanConnection["state"] | "none";
export const planTone: Record<PlanState, StatusTone> = {
  none: "neutral",
  active: "success",
  needs_reconnection: "warning",
  ineligible: "danger",
};
export const planCopy = localized<{
  states: Record<PlanState, string>;
  pays: string;
}>(
  {
    states: {
      none: "Disconnected",
      active: "Connected",
      needs_reconnection: "Reconnect required",
      ineligible: "Plan ineligible",
    },
    pays: "Covers internal Model usage",
  },
  {
    states: {
      none: "未接続",
      active: "接続済み",
      needs_reconnection: "再接続が必要",
      ineligible: "対象外プラン",
    },
    pays: "内部モデルの利用料金に充当されます",
  },
);
