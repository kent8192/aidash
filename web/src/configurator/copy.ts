import type { ConfiguratorDiff, TenantKind } from "../api/types";
import { localized } from "../ui";
import type { Command } from "./model";

type Kind = ConfiguratorDiff["target_kind"];

export const configuratorCopy = localized<{
  title: string;

  sessions: string;
  newSession: string;
  startedBy: (name: string) => string;
  engine: string;
  internalModels: string;
  externalAgents: string;

  stream: string;
  latest: string;
  welcome: string;
  welcomeBody: string;
  privacy: Record<TenantKind, string>;
  brakes: string;
  examples: Record<TenantKind, readonly string[]>;
  configurator: string;
  system: string;
  working: (time: string) => string;
  refused: string;
  cutOff: string;

  prompt: string;
  placeholder: string;
  send: string;
  keys: string;
  notReady: string;
  toConnections: string;
  commands: string;
  commandHelp: Record<Command, string>;
  commandGuide: Record<Exclude<Command, "workspace">, string>;
  workspaceGuide: Record<TenantKind, string>;

  tools: Record<string, string>;
  tool: string;
  took: string;
  arguments: string;
  result: string;
  done: string;
  running: string;
  found: (count: number) => string;
  failed: string;
  changes: Record<ConfiguratorDiff["change"], (kind: string) => string>;
  kinds: Record<Kind, string>;
  open: (name: string) => string;
  skipped: (count: number) => string;
  showAll: (count: number) => string;
}>(
  {
    title: "Tenant Configurator",

    sessions: "Sessions",
    newSession: "New session",
    startedBy: (name) => `Started by ${name}`,
    engine: "Configurator engine",
    internalModels: "Internal Models",
    externalAgents: "External Agents",

    stream: "Tenant Configurator conversation",
    latest: "Scroll to latest",
    welcome: "Configure your Tenant conversationally",
    welcomeBody:
      "Describe the setup you want in plain language. The Configurator updates your Registry, Workspaces, and Budgets within your permissions and shows every diff inline.",
    privacy: {
      personal: "Dreaming never reads Configurator sessions.",
      shared: "Tenant Members and Dreaming cannot read Configurator sessions.",
    },
    brakes:
      "Sensitive actions always stay with you: entering credentials, viewing webhook signing secrets, and permanent deletions. Never paste API keys into chat — the Configurator will open a secure form instead.",
    examples: {
      personal: [
        "Set up a Claude Code Agent specialized in pull request reviews",
        "Add a GitHub Connection restricted to a single Workspace",
        "Create a Workspace for tax prep with a 50-credit monthly cap",
      ],
      shared: [
        "Set up a Claude Code Agent specialized in pull request reviews",
        "Add a GitHub Connection restricted to a single Workspace",
        "Create a Restricted Workspace for payroll with a 50-credit monthly cap",
      ],
    },
    configurator: "Configurator",
    system: "Aidash",
    working: (time) => `Processing (${time})`,
    refused: "Couldn't process that request.",
    cutOff:
      "Stream interrupted. Your prompt was received and execution continues — updates will appear here automatically.",

    prompt: "Message",
    placeholder: "Describe a configuration change, or type / for commands",
    send: "Send",
    keys: "Enter to send · Shift+Enter for newline · / for commands",
    notReady: "No eligible engine is configured to run the Configurator yet.",
    toConnections: "Configure Connections",
    commands: "Slash commands",
    commandHelp: {
      model: "Register or update an internal Model",
      skill: "Create or update a reusable Skill",
      agent: "Configure an Agent on any engine",
      plugin: "Import, test, and enable a Plugin",
      script: "Author and test a Script tool",
      connection: "Draft a new external Connection",
      workspace: "Create or update a Workspace",
      budget: "Configure the monthly Tenant Budget",
    },
    commandGuide: {
      model: "Specify the model ID and the billing Connection.",
      skill: "Describe when to load it and the step-by-step workflow.",
      agent: "Describe its specialty, execution engine, and bound Skills.",
      plugin:
        "Provide a GitHub repository + commit/version, or a Workspace Artifact.",
      script: "Define expected inputs, outputs, and one sample payload.",
      connection:
        "Specify the target service, allowed operations, and Workspace scope.",
      budget: "Provide a monthly credit cap or ask for current spend.",
    },
    workspaceGuide: {
      personal: "Provide a name and an optional monthly Budget.",
      shared:
        "Provide a name, access level (Open or Restricted), and an optional Budget.",
    },

    tools: {
      registry_list: "Inspect Registry",
      connection_draft: "Draft Connection",
      model_upsert: "Save Model",
      skill_upsert: "Save Skill",
      agent_upsert: "Save Agent",
      script_upsert: "Test & save Script tool",
      plugin_register_and_test: "Import & test Plugin",
      plugin_set_enabled: "Toggle Plugin status",
      workspace_create: "Create Workspace",
      workspace_update: "Update Workspace",
      tenant_budget_set: "Update Tenant Budget",
      tenant_invite_prepare: "Draft invitation",
      request_human_gate: "Request direct confirmation",
    },
    tool: "Action",
    took: "Duration",
    arguments: "Inputs",
    result: "Output",
    done: "Completed",
    running: "Executing…",
    found: (count) => (count === 1 ? "1 item" : `${count} items`),
    failed: "Declined",
    changes: {
      created: (kind) => `Created ${kind}`,
      updated: (kind) => `Updated ${kind}`,
      removed: (kind) => `Deleted ${kind}`,
    },
    kinds: {
      model: "Model",
      skill: "Skill",
      agent: "Agent",
      plugin: "Plugin",
      script: "Script tool",
      connection: "Connection",
      workspace: "Workspace",
      budget: "Budget",
      invitation: "invitation",
    },
    open: (name) => `Open ${name}`,
    skipped: (count) =>
      count === 1
        ? "1 unchanged line hidden"
        : `${count} unchanged lines hidden`,
    showAll: (count) =>
      count === 1
        ? "Expand 1 remaining line"
        : `Expand ${count} remaining lines`,
  },
  {
    title: "Tenant Configurator",

    sessions: "セッション一覧",
    newSession: "新規セッション",
    startedBy: (name) => `作成者: ${name}`,
    engine: "Configurator 実行エンジン",
    internalModels: "内部モデル",
    externalAgents: "外部エージェント",

    stream: "Tenant Configurator の対話履歴",
    latest: "最新メッセージへ移動",
    welcome: "対話形式でテナント環境をセットアップ",
    welcomeBody:
      "必要な設定を自然言語で伝えてください。あなたの権限の範囲内でレジストリ・ワークスペース・予算を更新し、すべての変更差分をここに表示します。",
    privacy: {
      personal: "Dreaming はこのセッション内容を読み取りません。",
      shared: "一般メンバーおよび Dreaming はこのセッションを閲覧できません。",
    },
    brakes:
      "認証情報の入力、Webhook 署名シークレットの発行、データの完全削除は必ず手動操作が必要です。API キーをチャット欄に貼り付けないでください（必要時は専用フォームが開きます）。",
    examples: {
      personal: [
        "Claude Code でプルリクエストをレビューするエージェントを作成して",
        "特定のワークスペース専用の GitHub 接続を追加して",
        "確定申告用ワークスペースを月 50 クレジット上限で作成して",
      ],
      shared: [
        "Claude Code でプルリクエストをレビューするエージェントを作成して",
        "特定のワークスペース専用の GitHub 接続を追加して",
        "給与管理用の限定公開ワークスペースを月 50 クレジット上限で作成して",
      ],
    },
    configurator: "Configurator",
    system: "Aidash",
    working: (time) => `処理中（${time}）`,
    refused: "リクエストを処理できませんでした。",
    cutOff:
      "ストリームが中断されましたが、リクエストは受付済みで処理を継続しています。完了次第ここに結果が表示されます。",

    prompt: "メッセージ",
    placeholder: "設定変更を指示するか、/ でコマンド一覧を表示",
    send: "送信",
    keys: "Enter で送信 · Shift+Enter で改行 · / でコマンド一覧",
    notReady: "Configurator を実行できるエンジンが未設定です。",
    toConnections: "接続設定を開く",
    commands: "コマンド一覧",
    commandHelp: {
      model: "内部モデルを登録・更新",
      skill: "再利用可能なスキルを作成・更新",
      agent: "任意のエンジンでエージェントを作成・更新",
      plugin: "プラグインを取り込み・テスト・有効化",
      script: "スクリプトツールを作成してテスト",
      connection: "外部サービス接続の下書きを作成",
      workspace: "ワークスペースを作成・更新",
      budget: "テナントの月間予算を設定",
    },
    commandGuide: {
      model: "モデル ID と課金元となる接続を指定してください。",
      skill: "適用条件と具体的な手順を記述してください。",
      agent: "得意領域・使用エンジン・紐づけるスキルを指定してください。",
      plugin:
        "GitHub リポジトリとコミット/バージョン、または成果物を指定してください。",
      script: "入出力の仕様とサンプルデータを 1 件指定してください。",
      connection:
        "対象サービス・許可する操作・利用範囲のワークスペースを指定してください。",
      budget:
        "月間クレジット上限を指定するか、現在の利用額を照会してください。",
    },
    workspaceGuide: {
      personal: "ワークスペース名と、必要に応じた月間予算を指定してください。",
      shared:
        "ワークスペース名・公開範囲（公開/限定公開）・必要に応じた予算を指定してください。",
    },

    tools: {
      registry_list: "レジストリを参照",
      connection_draft: "接続の下書きを作成",
      model_upsert: "モデルを保存",
      skill_upsert: "スキルを保存",
      agent_upsert: "エージェントを保存",
      script_upsert: "スクリプトツールをテスト・保存",
      plugin_register_and_test: "プラグインを登録・テスト",
      plugin_set_enabled: "プラグインの有効状態を切替",
      workspace_create: "ワークスペースを作成",
      workspace_update: "ワークスペースを更新",
      tenant_budget_set: "テナント予算を設定",
      tenant_invite_prepare: "招待リンクを準備",
      request_human_gate: "手動操作をリクエスト",
    },
    tool: "アクション",
    took: "実行時間",
    arguments: "入力パラメータ",
    result: "実行結果",
    done: "完了",
    running: "実行中…",
    found: (count) => `${count} 件`,
    failed: "却下",
    changes: {
      created: (kind) => `${kind}を作成`,
      updated: (kind) => `${kind}を更新`,
      removed: (kind) => `${kind}を削除`,
    },
    kinds: {
      model: "モデル",
      skill: "スキル",
      agent: "エージェント",
      plugin: "プラグイン",
      script: "スクリプトツール",
      connection: "接続",
      workspace: "ワークスペース",
      budget: "予算",
      invitation: "招待",
    },
    open: (name) => `${name} を開く`,
    skipped: (count) => `変更のない ${count} 行を省略`,
    showAll: (count) => `残りの ${count} 行を展開`,
  },
);
