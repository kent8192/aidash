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
    startedBy: (name) => `started by ${name}`,
    engine: "Engine of the Configurator",
    internalModels: "Internal Models",
    externalAgents: "External Agents",

    stream: "Session with the Tenant Configurator",
    latest: "Jump to the latest line",
    welcome: "What should this Tenant be able to do?",
    welcomeBody:
      "Say it in your own words. The Configurator changes the Registry, Workspaces and Budgets with your authority, and every change appears here.",
    privacy: {
      personal: "Dreaming never reads these sessions.",
      shared: "Members and Dreaming never read these sessions.",
    },
    brakes:
      "Three things stay with you: entering a credential, issuing a webhook's signing secret, and deleting something for good. Never paste a key into a prompt; the Configurator opens a form for it.",
    examples: {
      personal: [
        "Create an Agent on Claude Code that reviews pull requests",
        "Connect GitHub, for one Workspace only",
        "Make a Workspace for my taxes with 50 credits a month",
      ],
      shared: [
        "Create an Agent on Claude Code that reviews pull requests",
        "Connect GitHub, for one Workspace only",
        "Make a Restricted Workspace for payroll with 50 credits a month",
      ],
    },
    configurator: "Configurator",
    system: "Aidash",
    working: (time) => `Working for ${time}`,
    refused: "The Configurator did not take the prompt.",
    cutOff:
      "The answer was cut off. The Configurator has your prompt and goes on; what it does appears here.",

    prompt: "Prompt",
    placeholder: "Ask for a change, or type / for a command",
    send: "Send",
    keys: "Enter sends · Shift+Enter starts a line · / lists commands",
    notReady: "Nothing can run the Configurator yet.",
    toConnections: "Open Connections",
    commands: "Commands",
    commandHelp: {
      model: "Add or change an internal Model",
      skill: "Write down a way of working",
      agent: "Create or change an Agent, on any engine",
      plugin: "Register, test and enable an Agent Plugin",
      script: "Write a Script tool and test it",
      connection: "Prepare a Connection to a service",
      workspace: "Create or change a Workspace",
      budget: "Set what the Tenant can spend in a month",
    },
    commandGuide: {
      model: "Name the Model ID and the Connection that pays for it.",
      skill: "Say when to use it and how the work goes, step by step.",
      agent:
        "Say what it is good at, which engine it runs on and which Skills it reads.",
      plugin:
        "Give a GitHub repository and version, or a file from a Workspace.",
      script: "Say what goes in, what comes out, and one example of both.",
      connection:
        "Name the service, what may be done there and which Workspaces may use it.",
      budget: "Give an amount in credits, or ask what was spent so far.",
    },
    workspaceGuide: {
      personal: "Give a name, and a Budget if it needs its own.",
      shared:
        "Give a name, Open or Restricted, and a Budget if it needs its own.",
    },

    tools: {
      registry_list: "Look through the Registry",
      connection_draft: "Prepare a Connection",
      model_upsert: "Save a Model",
      skill_upsert: "Save a Skill",
      agent_upsert: "Save an Agent",
      script_upsert: "Test and save a Script tool",
      plugin_register_and_test: "Register and test a Plugin",
      plugin_set_enabled: "Turn a Plugin on or off",
      workspace_create: "Create a Workspace",
      workspace_update: "Change a Workspace",
      tenant_budget_set: "Set the Tenant Budget",
      tenant_invite_prepare: "Prepare an invitation",
      request_human_gate: "Ask you to do it",
    },
    tool: "Tool",
    took: "Took",
    arguments: "Arguments",
    result: "Result",
    done: "Done",
    running: "Running…",
    found: (count) => (count === 1 ? "1 found" : `${count} found`),
    failed: "Refused",
    changes: {
      created: (kind) => `Created ${kind}`,
      updated: (kind) => `Changed ${kind}`,
      removed: (kind) => `Removed ${kind}`,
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
      count === 1 ? "1 unchanged line" : `${count} unchanged lines`,
    showAll: (count) =>
      count === 1 ? "Show 1 more line" : `Show ${count} more lines`,
  },
  {
    title: "Tenant Configurator",

    sessions: "セッション",
    newSession: "新しいセッション",
    startedBy: (name) => `${name} が開始`,
    engine: "Configurator のエンジン",
    internalModels: "内部モデル",
    externalAgents: "外部エージェント",

    stream: "Tenant Configurator とのセッション",
    latest: "最新の行へ",
    welcome: "このテナントで何ができるようにしますか？",
    welcomeBody:
      "ふだんの言葉で書いてください。Configurator があなたの権限でレジストリ、ワークスペース、予算を変更し、変更内容をすべてここに表示します。",
    privacy: {
      personal: "Dreaming がこのセッションを読むことはありません。",
      shared: "メンバーや Dreaming がこのセッションを読むことはありません。",
    },
    brakes:
      "認証情報の入力、Webhook の署名用の秘密の値の発行、完全な削除は、あなたにしかできません。キーをプロンプトに貼り付けないでください。必要なときは専用のフォームが開きます。",
    examples: {
      personal: [
        "Claude Code で動く、プルリクエストをレビューするエージェントを作って",
        "GitHub に接続して。使えるのは 1 つのワークスペースだけにして",
        "確定申告用のワークスペースを、月 50 クレジットの予算で作って",
      ],
      shared: [
        "Claude Code で動く、プルリクエストをレビューするエージェントを作って",
        "GitHub に接続して。使えるのは 1 つのワークスペースだけにして",
        "給与計算用の制限付きワークスペースを、月 50 クレジットの予算で作って",
      ],
    },
    configurator: "Configurator",
    system: "Aidash",
    working: (time) => `作業中 ${time}`,
    refused: "プロンプトを受け付けられませんでした。",
    cutOff:
      "応答が途中で切れました。プロンプトは届いているので、作業は続きます。結果はここに表示されます。",

    prompt: "プロンプト",
    placeholder: "変更したいことを書く。/ でコマンドを表示",
    send: "送信",
    keys: "Enter で送信 · Shift+Enter で改行 · / でコマンド一覧",
    notReady: "Configurator を動かせるものがまだありません。",
    toConnections: "接続を開く",
    commands: "コマンド",
    commandHelp: {
      model: "内部モデルを追加・変更する",
      skill: "作業の手順を書き残す",
      agent: "どのエンジンのエージェントでも作成・変更する",
      plugin: "Agent Plugin を登録・検査・有効化する",
      script: "スクリプトツールを書いて試す",
      connection: "サービスへの接続を用意する",
      workspace: "ワークスペースを作成・変更する",
      budget: "テナントが 1 か月に使える額を決める",
    },
    commandGuide: {
      model: "モデル ID と、支払いに使う接続を書いてください。",
      skill: "使いどころと、作業の手順を書いてください。",
      agent: "得意なこと、使うエンジン、読むスキルを書いてください。",
      plugin:
        "GitHub のリポジトリと版、またはワークスペースのファイルを指定してください。",
      script: "入力と出力、その例を 1 つ書いてください。",
      connection:
        "サービス名、許可する操作、使えるワークスペースを書いてください。",
      budget: "金額をクレジットで書くか、これまでの使用量を尋ねてください。",
    },
    workspaceGuide: {
      personal: "名前と、必要なら個別の予算を書いてください。",
      shared:
        "名前、オープンか制限付きか、必要なら個別の予算を書いてください。",
    },

    tools: {
      registry_list: "レジストリを確認",
      connection_draft: "接続を用意",
      model_upsert: "モデルを保存",
      skill_upsert: "スキルを保存",
      agent_upsert: "エージェントを保存",
      script_upsert: "スクリプトツールを試して保存",
      plugin_register_and_test: "プラグインを登録して検査",
      plugin_set_enabled: "プラグインの有効・無効を切り替え",
      workspace_create: "ワークスペースを作成",
      workspace_update: "ワークスペースを変更",
      tenant_budget_set: "テナントの予算を設定",
      tenant_invite_prepare: "招待を用意",
      request_human_gate: "あなたに操作を依頼",
    },
    tool: "ツール",
    took: "所要時間",
    arguments: "引数",
    result: "結果",
    done: "完了",
    running: "実行中…",
    found: (count) => `${count} 件`,
    failed: "拒否されました",
    changes: {
      created: (kind) => `${kind}を作成`,
      updated: (kind) => `${kind}を変更`,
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
    skipped: (count) => `変更のない ${count} 行`,
    showAll: (count) => `残り ${count} 行を表示`,
  },
);
