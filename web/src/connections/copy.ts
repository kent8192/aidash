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
  gone: string;
}>(
  {
    states: {
      pending: "Credential needed",
      active: "Active",
      needs_reconnection: "Credential refused",
      revoked: "Revoked",
    },
    state: "State",
    pending:
      "It cannot be used until somebody enters its credential. If it signs in at the service instead, remove it and add it again.",
    enterSecret: "Enter credential",
    replaceSecret: "Replace credential",
    account: "Account",
    workspaces: "Workspaces",
    allWorkspaces: "All Workspaces",
    otherWorkspace: "one you cannot see",
    hosts: "Hosts",
    operations: "Operations",
    added: "Added",
    labelled: (action, name) => `${action}: ${name}`,
    removeAction: "Remove Connection",
    removeBody:
      "Calls that are under way stop at once, and Tasks that need this Connection wait. Models and External Agents that it pays for can no longer run.",
    provider: "Provider",
    slug: "Name at the provider",
    paidThrough: (payer) => `Paid through ${payer}`,
    payer: "Paid through",
    removeModel: "Remove Model",
    removeModelBody:
      "Agents that run on it cannot start until they get another engine.",
    plan: "ChatGPT Plan",
    gone: "a removed Connection",
  },
  {
    states: {
      pending: "認証情報が未入力",
      active: "利用可能",
      needs_reconnection: "認証情報が無効",
      revoked: "取り消し済み",
    },
    state: "状態",
    pending:
      "認証情報を入力するまで使えません。サービス側でサインインする接続の場合は、削除してから追加し直してください。",
    enterSecret: "認証情報を入力",
    replaceSecret: "認証情報を交換",
    account: "アカウント",
    workspaces: "ワークスペース",
    allWorkspaces: "すべてのワークスペース",
    otherWorkspace: "あなたには見えないワークスペース",
    hosts: "ホスト",
    operations: "操作",
    added: "追加日",
    labelled: (action, name) => `${action}: ${name}`,
    removeAction: "接続を削除",
    removeBody:
      "進行中の通信はすぐに止まり、この接続が必要なタスクは待機します。この接続で支払っていたモデルと外部エージェントも動かなくなります。",
    provider: "提供元",
    slug: "提供元での名前",
    paidThrough: (payer) => `支払い方法: ${payer}`,
    payer: "支払い方法",
    removeModel: "モデルを削除",
    removeModelBody:
      "このモデルで動くエージェントは、別のエンジンを選ぶまで起動できません。",
    plan: "ChatGPT Plan",
    gone: "削除済みの接続",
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
      pending: "Signing in…",
      active: "Signed in",
      needs_reconnection: "Sign-in ended",
      revoked: "Signed out",
    },
    pays: {
      claude_code: "Your Claude subscription",
      codex: "Your ChatGPT subscription",
      antigravity: "Your Google account",
    },
  },
  {
    states: {
      none: "未サインイン",
      pending: "サインイン中…",
      active: "サインイン済み",
      needs_reconnection: "サインインの期限切れ",
      revoked: "サインアウト済み",
    },
    pays: {
      claude_code: "あなたの Claude の契約",
      codex: "あなたの ChatGPT の契約",
      antigravity: "あなたの Google アカウント",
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
      none: "Not connected",
      active: "Connected",
      needs_reconnection: "Reconnect",
      ineligible: "Not eligible",
    },
    pays: "Pays for internal Models",
  },
  {
    states: {
      none: "未接続",
      active: "接続済み",
      needs_reconnection: "再接続が必要",
      ineligible: "利用対象外",
    },
    pays: "内部モデルの費用をまかないます",
  },
);
