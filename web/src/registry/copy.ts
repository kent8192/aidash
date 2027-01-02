import type { RegistryKind } from "../api/queries";
import { localized } from "../ui";

export const registryCopy = localized<{
  kinds: Record<RegistryKind, string>;
  signIns: string;
  about: Record<RegistryKind, string>;
  shared: string;
  /** Of no External Agent, where the server can run none. */
  sharedBody: (externalAgents: string) => string;
  /** Between names of a list. */
  separator: string;
  membersOnly: string;
  search: string;
  show: string;
  all: string;
  attention: string;
  rest: string;
  add: string;
  adds: Record<RegistryKind, string>;
  ask: string;
  empty: string;
  emptyBody: string;
  noneOf: (kind: string) => string;
  nothingFound: string;
  gone: string;
  unread: (list: string, reason: string) => string;
  changed: string;
  edit: string;
  editNamed: (name: string) => string;
  remove: string;
  removeNamed: (name: string) => string;
}>(
  {
    kinds: {
      agents: "Agents",
      skills: "Skills",
      plugins: "Plugins",
      scripts: "Script tools",
      images: "Images",
      connections: "Connections",
      models: "Models",
    },
    signIns: "Personal sign-ins",
    about: {
      agents:
        "All Agents participate as equal peers regardless of engine — no Agent assigns work or acts as a coordinator.",
      skills:
        "Reusable instructions loaded on demand by any Agent engine, standalone or bundled inside a Plugin.",
      plugins:
        "Version-pinned Agent Plugins 1.0.0 packages containing Skills and MCP servers for both internal Models and External Agents. Passing an isolated test never enables a Plugin automatically.",
      scripts:
        "Deterministic programs that execute without calling an LLM. Trigger them manually, expose them as Agent tools, or use them in Duties.",
      images:
        "Prebuilt OCI base images imported and digest-pinned by Aidash. Each digest is scanned for malware and vulnerabilities and requires explicit Workspace approval before Runs can use it.",
      connections:
        "Scoped credentials and host policies for external APIs. Actions that mutate state or disclose private data still require explicit approval.",
      models:
        "Internal LLM backends available to Agents, Dreaming, and the Tenant Configurator.",
    },
    shared: "All usage in this Shared Tenant bills to Tenant Connections",
    sharedBody: (externalAgents) =>
      `API keys and gateways registered here power ${externalAgents ? `both internal Models and External Agents (${externalAgents})` : "internal Models"}. Personal ChatGPT Plan connections and individual OAuth profiles are never used as fallbacks in a Shared Tenant.`,
    separator: ", ",
    membersOnly:
      "Only Tenant Owners and Administrators can modify the Registry. Members can use all enabled items and run Script tools.",
    search: "Filter by name, description, or engine",
    show: "Category",
    all: "All",
    attention: "Needs action",
    rest: "Other",
    add: "Add item",
    adds: {
      agents: "Create Agent",
      skills: "Create Skill",
      plugins: "Import Plugin",
      scripts: "Create Script tool",
      images: "Register custom image",
      connections: "Add Connection",
      models: "Add Model",
    },
    ask: "Open Tenant Configurator",
    empty: "Your Registry has no items yet",
    emptyBody:
      "Items added here are shared across Workspaces in this Tenant. Describe your setup to the Tenant Configurator, or register items individually.",
    noneOf: (kind) => `No ${kind} registered yet`,
    nothingFound:
      "No items match your filter. Try clearing the search or viewing all categories.",
    gone: "This Registry entry no longer exists.",
    unread: (list, reason) => `${list}: ${reason}`,
    changed: "Updated just now",
    edit: "Edit",
    editNamed: (name) => `Edit ${name}`,
    remove: "Delete",
    removeNamed: (name) => `Delete ${name}`,
  },
  {
    kinds: {
      agents: "エージェント",
      skills: "スキル",
      plugins: "プラグイン",
      scripts: "スクリプトツール",
      images: "イメージ",
      connections: "接続",
      models: "モデル",
    },
    signIns: "個人サインイン連携",
    about: {
      agents:
        "実行エンジンを問わず、すべてのエージェントは対等な参加者として協調します。指示役や管理者となるエージェントはありません。",
      skills:
        "作業に応じてエージェントが参照する手順書です。単体でもプラグイン内でも利用でき、すべてのエンジンに対応します。",
      plugins:
        "スキルと MCP サーバーをバージョン固定した Agent Plugins 1.0.0 パッケージです。隔離テストに合格しても自動では有効にならず、管理者の明示的な有効化が必要です。",
      scripts:
        "モデルを呼び出さずに決定論的に動作するプログラムです。手動実行、エージェント用ツール、定期タスクのイベント監視・フィルタに利用できます。",
      images:
        "Aidash 外でビルドしダイジェスト固定で取り込んだカスタム OCI ベースイメージです。マルウェア・脆弱性検査とワークスペースごとの承認を経て利用可能になります。",
      connections:
        "外部サービスの認証情報と許可範囲を管理します。データの変更や外部送信を伴う操作には、範囲内でも実行時の承認が必要です。",
      models:
        "内部モデル型エージェント、Dreaming、および Tenant Configurator が使用するモデル定義です。",
    },
    shared: "この共有テナントの実行はすべてテナント接続で課金されます",
    sharedBody: (externalAgents) =>
      `内部モデル${externalAgents && `および外部エージェント（${externalAgents}）`}は、ここに登録された API キーやゲートウェイを使用します。共有テナントでは、利用可能な接続がない場合でも個人の ChatGPT Plan や個人サインインへフォールバックすることはありません。`,
    separator: "・",
    membersOnly:
      "レジストリの編集はテナントオーナーと管理者のみ可能です。メンバーは有効化された項目の利用とスクリプトツールの実行を行えます。",
    search: "名前・説明・エンジンで絞り込み",
    show: "カテゴリ",
    all: "すべて",
    attention: "要対応",
    rest: "その他",
    add: "追加",
    adds: {
      agents: "エージェントを作成",
      skills: "スキルを作成",
      plugins: "プラグインを取り込む",
      scripts: "スクリプトツールを作成",
      images: "カスタムイメージを登録",
      connections: "接続を追加",
      models: "モデルを追加",
    },
    ask: "Tenant Configurator で設定",
    empty: "レジストリに項目がありません",
    emptyBody:
      "ここで登録したエージェントやツールはテナント内のワークスペースで共有されます。Tenant Configurator に要件を伝えるか、個別に登録してください。",
    noneOf: (kind) => `${kind}はまだ登録されていません`,
    nothingFound:
      "条件に一致する項目がありません。検索語を見直すか、すべてのカテゴリを表示してください。",
    gone: "指定された項目はレジストリから削除されています。",
    unread: (list, reason) => `${list}: ${reason}`,
    changed: "更新済み",
    edit: "編集",
    editNamed: (name) => `${name} を編集`,
    remove: "削除",
    removeNamed: (name) => `${name} を削除`,
  },
);
