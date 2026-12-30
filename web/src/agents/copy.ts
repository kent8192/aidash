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
    title: "Agents and Skills",
    adminsOnly:
      "Only the Tenant's Owners and Administrators change its Agents and Skills. Every Member can work with them.",
    agents: "Agents",
    agentsBody:
      "Every Agent is a peer, whichever engine it runs on. None of them leads a Task or hands out its work.",
    newAgent: "New Agent",
    noAgents: "No Agents yet",
    noAgentsBody: "Create one, so that Tasks have someone to do the work.",
    skills: "Skills",
    skillsBody:
      "An Agent reads a Skill when its work calls for it. Skills work with or without a Plugin, and on every engine.",
    newSkill: "New Skill",
    noSkills: "No Skills yet",
    noSkillsBody: "Write down a way of working that several Agents can use.",
    details: "Instructions and tools",
    engine: "Engine",
    model: "Model",
    payer: "Paid through",
    ownSignIn: "Your own sign-in",
    harnessChooses: "Its own default",
    version: "Version",
    plugins: "Plugins",
    without: "Without",
    unknown: "Not available any more",
    obstacles: {
      no_model: "Its model is gone",
      no_connection: "Needs a Connection",
      connection_inactive: "Its Connection is not active",
      sign_in: "Needs your sign-in",
    },
    edit: "Edit",
    editLabel: (name) => `Edit ${name}`,
    remove: "Delete",
    removeLabel: (name) => `Delete ${name}`,
    removeAgent: "Delete Agent",
    removeAgentBody:
      "No new Run can start with it. Runs that already started finish with the version they have, and past Tasks keep showing what it did.",
    removeSkill: "Delete Skill",
    removeSkillBody: "Agents can no longer read it from their next Run on.",
    removeSkillUsed: (agents) => `These Agents use it now: ${agents}.`,

    editTitle: (name) => `Edit ${name}`,
    versions:
      "Saving makes a new version. Runs that already started keep the version they have.",
    name: "Name",
    engineBody:
      "What does the thinking. Everything else about an Agent is the same on every engine.",
    internalBody: "A Model of this Tenant, inside Aidash",
    externalBody: (vendor) => `${vendor}'s own Agent, over ACP`,
    choose: "Choose…",
    noModel: "Add a model before you create an Agent on one.",
    toConnections: "Open Connections and models",
    modelSlug: "Model (optional)",
    modelSlugHint: (harness) =>
      `As ${harness} writes it. Left empty, ${harness} uses its default.`,
    paidThrough: "Paid through",
    sharedPays:
      "In a Shared Tenant every Run is paid through a Connection of its Registry, never through somebody's own sign-in.",
    personalPays: "Your own sign-in works only here, in your Personal Tenant.",
    fitting: (harness) => `Made for ${harness}`,
    others: "Other Connections and gateways",
    noConnection: (harness) =>
      `Add a Connection with an API key or a gateway that ${harness} can use.`,
    signInNeeded: (harness) =>
      `You have not signed in to ${harness} yet. The Agent waits until you do.`,
    description: "What it is good at",
    descriptionHint:
      "Other Agents read this when they look for help. It gives no authority over them.",
    instructions: "Instructions",
    instructionsHint:
      "How it should work. It chooses its own part of each Task, so describe skill and style, not a fixed job.",
    noSkillsHere: "This Tenant has no Skills yet.",
    noPlugins: "No Plugin is enabled in this Tenant.",
    tools: "Default tools",
    create: "Create Agent",
    save: "Save new version",

    skillNameHint: "Lowercase letters, digits and single hyphens.",
    skillDescription: "When to use it",
    skillDescriptionHint:
      "An Agent reads only this until the Skill fits its work.",
    skillInstructions: "Instructions",
    createSkill: "Create Skill",
  },
  {
    title: "エージェントとスキル",
    adminsOnly:
      "エージェントとスキルを変更できるのは、テナントのオーナーと管理者だけです。使うことはメンバー全員ができます。",
    agents: "エージェント",
    agentsBody:
      "どのエンジンで動くエージェントも対等です。タスクを率いたり、作業を割り振ったりする役はありません。",
    newAgent: "新しいエージェント",
    noAgents: "エージェントはまだありません",
    noAgentsBody: "作成すると、タスクに取り組めるようになります。",
    skills: "スキル",
    skillsBody:
      "エージェントは、作業に必要なときだけスキルを読みます。プラグインがなくても、どのエンジンでも使えます。",
    newSkill: "新しいスキル",
    noSkills: "スキルはまだありません",
    noSkillsBody: "複数のエージェントで使い回せる手順を書いておけます。",
    details: "指示とツール",
    engine: "エンジン",
    model: "モデル",
    payer: "支払い方法",
    ownSignIn: "あなた自身のサインイン",
    harnessChooses: "エージェント側の既定",
    version: "版",
    plugins: "プラグイン",
    without: "外したツール",
    unknown: "現在は利用できません",
    obstacles: {
      no_model: "モデルがありません",
      no_connection: "接続が必要",
      connection_inactive: "接続が使えません",
      sign_in: "サインインが必要",
    },
    edit: "編集",
    editLabel: (name) => `${name} を編集`,
    remove: "削除",
    removeLabel: (name) => `${name} を削除`,
    removeAgent: "エージェントを削除",
    removeAgentBody:
      "新しい Run では使えなくなります。すでに始まった Run はその版のまま最後まで動き、過去のタスクの記録も残ります。",
    removeSkill: "スキルを削除",
    removeSkillBody:
      "次の Run から、エージェントはこのスキルを読めなくなります。",
    removeSkillUsed: (agents) => `現在使っているエージェント: ${agents}`,

    editTitle: (name) => `${name} を編集`,
    versions:
      "保存すると新しい版になります。すでに始まった Run は、開始時の版のまま動きます。",
    name: "名前",
    engineBody:
      "考える部分をどこで動かすかです。それ以外は、どのエンジンでも変わりません。",
    internalBody: "このテナントのモデルを Aidash の中で動かします",
    externalBody: (vendor) => `${vendor} のエージェントを ACP で動かします`,
    choose: "選択してください",
    noModel:
      "内部モデルで動くエージェントを作る前に、モデルを追加してください。",
    toConnections: "接続とモデルを開く",
    modelSlug: "モデル（任意）",
    modelSlugHint: (harness) =>
      `${harness} での表記どおりに書きます。空のままにすると ${harness} の既定になります。`,
    paidThrough: "支払い方法",
    sharedPays:
      "共有テナントでは、どの Run の費用もレジストリの接続で支払います。個人のサインインが使われることはありません。",
    personalPays:
      "あなた自身のサインインを使えるのは、この個人用テナントの中だけです。",
    fitting: (harness) => `${harness} 向け`,
    others: "その他の接続とゲートウェイ",
    noConnection: (harness) =>
      `${harness} が使える API キーかゲートウェイの接続を追加してください。`,
    signInNeeded: (harness) =>
      `${harness} にまだサインインしていません。サインインするまで、このエージェントは待機します。`,
    description: "得意なこと",
    descriptionHint:
      "ほかのエージェントが協力相手を探すときに読みます。相手に指示する権限は生まれません。",
    instructions: "指示",
    instructionsHint:
      "作業の進め方を書きます。各タスクで何を受け持つかは自分で決めるので、固定の担当ではなく、技能や進め方を書いてください。",
    noSkillsHere: "このテナントにはまだスキルがありません。",
    noPlugins: "このテナントで有効なプラグインはありません。",
    tools: "既定のツール",
    create: "エージェントを作成",
    save: "新しい版として保存",

    skillNameHint: "半角の英小文字・数字と、単語をつなぐハイフンが使えます。",
    skillDescription: "使いどころ",
    skillDescriptionHint:
      "エージェントは、作業に合うスキルを選ぶまで、この説明だけを読みます。",
    skillInstructions: "手順",
    createSkill: "スキルを作成",
  },
);
