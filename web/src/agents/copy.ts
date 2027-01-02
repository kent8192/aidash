import { localized } from "../ui";
import type { EngineObstacle } from "./engine";

export const agentCopy = localized<{
  title: string;
  adminsOnly: string;
  agents: string;
  agentsBody: string;
  newAgent: string;
  noAgents: string;
  noAgentsBody: string;
  skills: string;
  skillsBody: string;
  newSkill: string;
  noSkills: string;
  noSkillsBody: string;
  details: string;
  engine: string;
  model: string;
  payer: string;
  ownSignIn: string;
  ownPlan: string;
  harnessChooses: string;
  version: string;
  plugins: string;
  without: string;
  unknown: string;
  obstacles: Record<EngineObstacle, string>;
  edit: string;
  editLabel: (name: string) => string;
  remove: string;
  removeLabel: (name: string) => string;
  removeAgent: string;
  removeAgentBody: string;
  removeSkill: string;
  removeSkillBody: string;
  removeSkillUsed: (agents: string) => string;

  editTitle: (name: string) => string;
  versions: string;
  name: string;
  engineBody: string;
  internalBody: string;
  externalBody: (vendor: string) => string;
  unsupported: (name: string) => string;
  choose: string;
  noModel: string;
  toConnections: string;
  modelSlug: string;
  modelSlugHint: (harness: string) => string;
  paidThrough: string;
  sharedPays: string;
  personalPays: string;
  fitting: (harness: string) => string;
  others: string;
  noConnection: (harness: string) => string;
  notIsolated: (harness: string) => string;
  planNeeded: string;
  planUnavailable: string;
  signInNeeded: (harness: string) => string;
  description: string;
  descriptionHint: string;
  instructions: string;
  instructionsHint: string;
  noSkillsHere: string;
  noPlugins: string;
  tools: string;
  create: string;
  save: string;

  skillNameHint: string;
  skillDescription: string;
  skillDescriptionHint: string;
  skillInstructions: string;
  createSkill: string;
}>(
  {
    title: "Agents & Skills",
    adminsOnly:
      "Only Tenant Owners and Administrators can edit Agents and Skills. All Members can use them in Tasks.",
    agents: "Agents",
    agentsBody:
      "All Agents collaborate as equal peers regardless of engine. No Agent acts as a manager or assigns tasks to others.",
    newAgent: "Create Agent",
    noAgents: "No Agents configured",
    noAgentsBody: "Add an Agent to start running Tasks in this Tenant.",
    skills: "Skills",
    skillsBody:
      "Reusable playbooks loaded by Agents whenever relevant. Works standalone or inside a Plugin across every engine.",
    newSkill: "Create Skill",
    noSkills: "No Skills configured",
    noSkillsBody:
      "Document repeatable workflows that multiple Agents can share.",
    details: "Configuration & capabilities",
    engine: "Execution engine",
    model: "Model",
    payer: "Billing source",
    ownSignIn: "Personal OAuth",
    ownPlan: "ChatGPT Plan",
    harnessChooses: "Engine default",
    version: "Version",
    plugins: "Plugins",
    without: "Excluded tools",
    unknown: "Unavailable",
    obstacles: {
      unsupported: "Not available on this server",
      no_model: "Model removed",
      no_connection: "Connection required",
      connection_inactive: "Connection inactive",
      not_isolated: "Subscription unavailable — use a Connection",
      sign_in: "Sign-in required",
    },
    edit: "Edit",
    editLabel: (name) => `Edit ${name}`,
    remove: "Delete",
    removeLabel: (name) => `Delete ${name}`,
    removeAgent: "Delete Agent",
    removeAgentBody:
      "Future Runs won't be able to select this Agent. Active Runs will complete using their pinned version, and historical Task records remain intact.",
    removeSkill: "Delete Skill",
    removeSkillBody: "New Runs won't be able to discover or load this Skill.",
    removeSkillUsed: (agents) => `Currently referenced by: ${agents}.`,

    editTitle: (name) => `Edit ${name}`,
    versions:
      "Saving publishes a new version. In-flight Runs stay pinned to the version they started with.",
    name: "Name",
    engineBody:
      "Select the runtime that drives reasoning. Capabilities, permissions, and coordination behave identically across engines.",
    internalBody: "Run an internal Tenant Model managed by Aidash",
    externalBody: (vendor) => `Connect ${vendor}'s External Agent via ACP`,
    unsupported: (name) =>
      `This server can't run ${name}. Pick another engine to make this Agent work.`,
    choose: "Select…",
    noModel: "Register at least one internal Model before creating this Agent.",
    toConnections: "Go to Connections & Models",
    modelSlug: "Model identifier (optional)",
    modelSlugHint: (harness) =>
      `Exact model ID recognized by ${harness}. Leave blank to use ${harness}'s default.`,
    paidThrough: "Billing source",
    sharedPays:
      "In a Shared Tenant, all Runs bill through a Registry Connection — personal sign-ins are never used.",
    personalPays:
      "Personal OAuth profiles are available exclusively in your Personal Tenant.",
    fitting: (harness) => `Recommended for ${harness}`,
    others: "Other Connections & gateways",
    noConnection: (harness) =>
      `Configure an API key or gateway Connection compatible with ${harness}.`,
    notIsolated: (harness) =>
      `Personal subscriptions cannot run isolated for ${harness}. Select an API key or gateway Connection instead.`,
    planNeeded:
      "Connect your ChatGPT Plan in Connections & Models to run Codex without an API key.",
    planUnavailable:
      "ChatGPT Plan is unavailable on this deployment. Select an API key or gateway Connection instead.",
    signInNeeded: (harness) =>
      `Sign in to ${harness} to activate this Agent. Runs will pause until authentication completes.`,
    description: "Specialty summary",
    descriptionHint:
      "Shown to peer Agents when requesting help. Does not grant supervisory authority.",
    instructions: "System instructions",
    instructionsHint:
      "Define strengths, standards, and working style. Participants self-select work rather than taking fixed assignments.",
    noSkillsHere: "No Skills exist in this Tenant yet.",
    noPlugins: "No Plugins are currently enabled in this Tenant.",
    tools: "Built-in tools",
    create: "Create Agent",
    save: "Publish new version",

    skillNameHint: "Use lowercase letters, numbers, and single hyphens.",
    skillDescription: "Trigger condition",
    skillDescriptionHint:
      "Agents inspect this summary first to decide whether to load the full Skill.",
    skillInstructions: "Skill body",
    createSkill: "Create Skill",
  },
  {
    title: "エージェントとスキル",
    adminsOnly:
      "エージェントとスキルの編集はテナントオーナーと管理者のみ可能です。メンバーはタスクで利用できます。",
    agents: "エージェント",
    agentsBody:
      "実行エンジンに関係なく、すべてのエージェントは対等な参加者として動きます。指示役や統括役はありません。",
    newAgent: "エージェントを作成",
    noAgents: "エージェントが未登録です",
    noAgentsBody:
      "タスクを実行できるよう、最初のエージェントを作成してください。",
    skills: "スキル",
    skillsBody:
      "必要な場面でエージェントが読み込む手順書です。プラグインの有無や実行エンジンを問わず利用できます。",
    newSkill: "スキルを作成",
    noSkills: "スキルが未登録です",
    noSkillsBody: "複数エージェントで共有できる手順やノウハウを登録できます。",
    details: "設定とバインド済み機能",
    engine: "実行エンジン",
    model: "モデル",
    payer: "課金元",
    ownSignIn: "個人 OAuth 連携",
    ownPlan: "ChatGPT Plan",
    harnessChooses: "エンジンの既定モデル",
    version: "バージョン",
    plugins: "プラグイン",
    without: "無効化したツール",
    unknown: "利用不可",
    obstacles: {
      unsupported: "このサーバーでは使用不可",
      no_model: "モデルが削除済み",
      no_connection: "接続が未設定",
      connection_inactive: "接続が無効",
      not_isolated: "個人サブスクリプション不可（接続を使用）",
      sign_in: "サインインが必要",
    },
    edit: "編集",
    editLabel: (name) => `${name} を編集`,
    remove: "削除",
    removeLabel: (name) => `${name} を削除`,
    removeAgent: "エージェントを削除",
    removeAgentBody:
      "新規 Run ではこのエージェントを選択できなくなります。実行中の Run は開始時のバージョンで継続し、過去のタスク履歴も保持されます。",
    removeSkill: "スキルを削除",
    removeSkillBody: "次回以降の Run では、このスキルを参照できなくなります。",
    removeSkillUsed: (agents) => `参照中のエージェント: ${agents}`,

    editTitle: (name) => `${name} を編集`,
    versions:
      "保存すると新しいバージョンが発行されます。実行中の Run は開始時のバージョンで継続します。",
    name: "名前",
    engineBody:
      "推論を行う実行基盤を選びます。ツール権限や協調ルールはどのエンジンでも共通です。",
    internalBody: "このテナントの内部モデルを Aidash 上で実行",
    externalBody: (vendor) => `${vendor} の外部エージェントを ACP 経由で実行`,
    unsupported: (name) =>
      `このサーバーでは ${name} を実行できません。別のエンジンを選んでください。`,
    choose: "選択してください…",
    noModel:
      "内部モデル型エージェントを作成するには、先にモデルを登録してください。",
    toConnections: "接続とモデルの設定へ",
    modelSlug: "モデル ID（任意）",
    modelSlugHint: (harness) =>
      `${harness} が認識するモデル ID を指定します。空欄の場合は ${harness} の既定値が使われます。`,
    paidThrough: "課金元",
    sharedPays:
      "共有テナントではすべての Run がレジストリの接続で課金されます。個人サインインは使用されません。",
    personalPays: "個人 OAuth プロファイルは個人テナント内でのみ利用できます。",
    fitting: (harness) => `${harness} 推奨`,
    others: "その他の接続・ゲートウェイ",
    noConnection: (harness) =>
      `${harness} で利用可能な API キーまたはゲートウェイ接続を追加してください。`,
    notIsolated: (harness) =>
      `${harness} の個人サブスクリプションは資格情報を隔離して実行できません。API キーまたはゲートウェイ接続を選択してください。`,
    planNeeded:
      "API キーなしで Codex を実行するには、「接続とモデル」から ChatGPT Plan を連携してください。",
    planUnavailable:
      "この環境では ChatGPT Plan を利用できません。API キーまたはゲートウェイ接続を選択してください。",
    signInNeeded: (harness) =>
      `${harness} へのサインインが未完了です。認証が終わるまでこのエージェントは待機します。`,
    description: "得意領域の概要",
    descriptionHint:
      "他のエージェントが協力を求める際の参考になります。指示権限を与えるものではありません。",
    instructions: "指示プロンプト",
    instructionsHint:
      "行動方針や専門性を記述します。参加者はタスク内で自ら作業を選ぶため、固定の役割ではなく能力や進め方を書いてください。",
    noSkillsHere: "このテナントにはまだスキルが登録されていません。",
    noPlugins: "このテナントで有効化されたプラグインはありません。",
    tools: "標準ツール",
    create: "エージェントを作成",
    save: "新バージョンを保存",

    skillNameHint: "半角英小文字・数字・単一のハイフンのみ使用できます。",
    skillDescription: "適用条件",
    skillDescriptionHint:
      "エージェントはまずこの概要を読み、作業に合う場合のみ本文を読み込みます。",
    skillInstructions: "手順本文",
    createSkill: "スキルを作成",
  },
);
