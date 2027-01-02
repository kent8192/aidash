import type {
  ConfiguratorDiff,
  ConfiguratorPayer,
  TenantKind,
} from "../api/types";
import { localized } from "../ui";
import type { Command } from "./model";

type Kind = ConfiguratorDiff["target_kind"];

export const configuratorCopy = localized<{
  title: string;

  sessions: string;
  newSession: string;
  startedBy: (name: string) => string;
  engine: string;
  payers: Record<ConfiguratorPayer, string>;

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
  /** Where no account of the Tenant can pay. */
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
    engine: "Model and payment",
    payers: {
      deployment: "Server operator",
      tenant: "Tenant Model",
      chatgpt_plan: "ChatGPT Plan",
      anthropic: "Anthropic API key",
      google: "Google API key",
      openai: "OpenAI API key",
      openrouter: "OpenRouter",
    },

    stream: "Tenant Configurator conversation",
    latest: "Scroll to latest",
    welcome: "Configure your Tenant conversationally",
    welcomeBody:
      "Describe the setup you want in plain language. The Configurator updates your Registry and Workspaces within your permissions and shows every diff inline.",
    privacy: {
      personal: "Dreaming never reads Configurator sessions.",
      shared: "Tenant Members and Dreaming cannot read Configurator sessions.",
    },
    brakes:
      "Sensitive actions always stay with you: entering credentials, viewing webhook signing secrets, and permanent deletions. Never paste API keys into chat — the Configurator will open a secure form instead.",
    examples: {
      personal: [
        "Set up an Agent specialized in pull request reviews",
        "Write a Plugin with an MCP server that converts currencies",
        "Create a Workspace for tax prep",
      ],
      shared: [
        "Set up an Agent specialized in pull request reviews",
        "Write a Plugin with an MCP server that converts currencies",
        "Create a Restricted Workspace for payroll",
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
    notReady: "Connect an account above to use the Configurator.",
    commands: "Slash commands",
    commandHelp: {
      model: "Register or update an internal Model",
      skill: "Create or update a reusable Skill",
      agent: "Configure an Agent on any engine",
      plugin: "Write or import a Plugin or MCP server, test and enable it",
      script: "Author and test a Script tool",
      connection: "Draft a new external Connection",
      workspace: "Create or update a Workspace",
      policy: "Review or tighten the Tenant dependency policy",
      image: "Register or approve a custom OCI base image",
    },
    commandGuide: {
      model: "Specify the model ID and the billing Connection.",
      skill: "Describe when to load it and the step-by-step workflow.",
      agent: "Describe its specialty, execution engine, and bound Skills.",
      plugin:
        "Describe what it should do, or provide a GitHub repository + commit/version or a Workspace Artifact.",
      script: "Define expected inputs, outputs, and one sample payload.",
      connection:
        "Specify the target service, allowed operations, and Workspace scope.",
      policy:
        "Describe the sources, banned licenses, banned packages, or exceptions to configure.",
      image:
        "Provide the OCI image name and digest/tag reference, or approve an inspected digest for a Workspace.",
    },
    workspaceGuide: {
      personal: "Provide a name.",
      shared: "Provide a name and an access level (Open or Restricted).",
    },

    tools: {
      registry_list: "Inspect Registry",
      connection_draft: "Draft Connection",
      model_upsert: "Save Model",
      skill_upsert: "Save Skill",
      agent_upsert: "Save Agent",
      script_upsert: "Test & save Script tool",
      plugin_files_write: "Write Plugin files",
      plugin_register_and_test: "Import & test Plugin",
      plugin_set_enabled: "Toggle Plugin status",
      workspace_create: "Create Workspace",
      workspace_update: "Update Workspace",
      tenant_invite_prepare: "Draft invitation",
      request_human_gate: "Request direct confirmation",
      dependency_policy_set: "Update dependency policy",
      dependency_policy_import: "Import dependency policy TOML",
      dependency_exception_grant: "Grant policy exception",
      dependency_exception_revoke: "Revoke policy exception",
      image_register: "Register custom image",
      image_approve: "Approve custom image",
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
      invitation: "invitation",
      image: "Custom image",
      dependency_policy: "Dependency policy",
      dependency_exception: "Policy exception",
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
    engine: "使用モデルと支払い元",
    payers: {
      deployment: "サーバー運営者",
      tenant: "テナント指定のモデル",
      chatgpt_plan: "ChatGPT Plan",
      anthropic: "Anthropic API キー",
      google: "Google API キー",
      openai: "OpenAI API キー",
      openrouter: "OpenRouter",
    },

    stream: "Tenant Configurator の対話履歴",
    latest: "最新メッセージへ移動",
    welcome: "対話形式でテナント環境をセットアップ",
    welcomeBody:
      "必要な設定を自然言語で伝えてください。あなたの権限の範囲内でレジストリとワークスペースを更新し、すべての変更差分をここに表示します。",
    privacy: {
      personal: "Dreaming はこのセッション内容を読み取りません。",
      shared: "一般メンバーおよび Dreaming はこのセッションを閲覧できません。",
    },
    brakes:
      "認証情報の入力、Webhook 署名シークレットの発行、データの完全削除は必ず手動操作が必要です。API キーをチャット欄に貼り付けないでください（必要時は専用フォームが開きます）。",
    examples: {
      personal: [
        "プルリクエストをレビューするエージェントを作成して",
        "通貨を換算する MCP サーバーをプラグインとして作成して",
        "確定申告用のワークスペースを作成して",
      ],
      shared: [
        "プルリクエストをレビューするエージェントを作成して",
        "通貨を換算する MCP サーバーをプラグインとして作成して",
        "給与管理用の限定公開ワークスペースを作成して",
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
    notReady:
      "Configurator を使うには、上のカードからアカウントを接続してください。",
    commands: "コマンド一覧",
    commandHelp: {
      model: "内部モデルを登録・更新",
      skill: "再利用可能なスキルを作成・更新",
      agent: "任意のエンジンでエージェントを作成・更新",
      plugin: "プラグインや MCP サーバーを作成・取り込み・テスト・有効化",
      script: "スクリプトツールを作成してテスト",
      connection: "外部サービス接続の下書きを作成",
      workspace: "ワークスペースを作成・更新",
      policy: "テナントの依存関係ポリシーを確認・強化",
      image: "カスタム OCI ベースイメージを登録・承認",
    },
    commandGuide: {
      model: "モデル ID と課金元となる接続を指定してください。",
      skill: "適用条件と具体的な手順を記述してください。",
      agent: "得意領域・使用エンジン・紐づけるスキルを指定してください。",
      plugin:
        "作りたい機能を書くか、GitHub リポジトリとコミット/バージョン、または成果物を指定してください。",
      script: "入出力の仕様とサンプルデータを 1 件指定してください。",
      connection:
        "対象サービス・許可する操作・利用範囲のワークスペースを指定してください。",
      policy:
        "許可ソース・禁止ライセンス・禁止パッケージ・例外の内容を指定してください。",
      image:
        "OCI イメージ名と参照（タグ/ダイジェスト）、または承認対象のワークスペースを指定してください。",
    },
    workspaceGuide: {
      personal: "ワークスペース名を指定してください。",
      shared: "ワークスペース名と公開範囲（公開/限定公開）を指定してください。",
    },

    tools: {
      registry_list: "レジストリを参照",
      connection_draft: "接続の下書きを作成",
      model_upsert: "モデルを保存",
      skill_upsert: "スキルを保存",
      agent_upsert: "エージェントを保存",
      script_upsert: "スクリプトツールをテスト・保存",
      plugin_files_write: "プラグインのファイルを作成",
      plugin_register_and_test: "プラグインを登録・テスト",
      plugin_set_enabled: "プラグインの有効状態を切替",
      workspace_create: "ワークスペースを作成",
      workspace_update: "ワークスペースを更新",
      tenant_invite_prepare: "招待リンクを準備",
      request_human_gate: "手動操作をリクエスト",
      dependency_policy_set: "依存関係ポリシーを更新",
      dependency_policy_import: "依存関係ポリシー TOML をインポート",
      dependency_exception_grant: "ポリシーの例外を付与",
      dependency_exception_revoke: "ポリシーの例外を取り消し",
      image_register: "カスタムイメージを登録",
      image_approve: "カスタムイメージを承認",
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
      invitation: "招待",
      image: "カスタムイメージ",
      dependency_policy: "依存関係ポリシー",
      dependency_exception: "ポリシーの例外",
    },
    open: (name) => `${name} を開く`,
    skipped: (count) => `変更のない ${count} 行を省略`,
    showAll: (count) => `残りの ${count} 行を展開`,
  },
);
