import type { RegistryKind } from "../api/queries";
import { localized } from "../ui";

export const registryCopy = localized<{
  kinds: Record<RegistryKind, string>;
  signIns: string;
  about: Record<RegistryKind, string>;
  shared: string;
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
      connections: "Connections",
      models: "Models",
    },
    signIns: "Your own sign-ins",
    about: {
      agents:
        "Every Agent is a peer, whichever engine it runs on. None of them leads a Task or hands out its work.",
      skills:
        "An Agent reads a Skill when its work calls for it. Skills work with or without a Plugin, and on every engine.",
      plugins:
        "A Plugin bundles Skills and MCP servers as one pinned copy, for internal Models and External Agents alike. Tests show what worked in isolation; only a person's decision lets Agents use it.",
      scripts:
        "A Script does the same thing every time and calls no model. People run it by hand, Agents use it as a tool, and Duties filter or fetch events with it.",
      connections:
        "Each one holds a credential and the limits that were set for it. A call that changes or discloses something still asks for consent.",
      models:
        "What Agents with an internal Model can run on. Dreaming and the Tenant Configurator use a Model from here too.",
    },
    shared: "Connections pay for everything that runs in this Tenant",
    sharedBody: (externalAgents) =>
      `API keys and gateways stored here power the internal Models and the External Agents (${externalAgents}) alike. Nobody's ChatGPT Plan or own sign-in is ever used in a Shared Tenant, not even when no Connection works.`,
    separator: ", ",
    membersOnly:
      "Only the Tenant's Owners and Administrators change the Registry. You can work with everything in it and run its Scripts.",
    search: "Find by name, description or engine",
    show: "What to show",
    all: "All",
    attention: "Needs attention",
    rest: "Everything else",
    add: "Add",
    adds: {
      agents: "New Agent",
      skills: "New Skill",
      plugins: "Bring in a Plugin",
      scripts: "New Script",
      connections: "Add a Connection",
      models: "Add a Model",
    },
    ask: "Ask the Tenant Configurator",
    empty: "The Registry is empty",
    emptyBody:
      "Agents, and what they work with, are shared by every Workspace of the Tenant. Describe what you need to the Tenant Configurator, or add things one by one.",
    noneOf: (kind) => `${kind}: none yet`,
    nothingFound: "Nothing matches. Try fewer words, or show everything.",
    gone: "What this address names is not in the Registry any more.",
    unread: (list, reason) => `${list}: ${reason}`,
    changed: "Changed just now",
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
      connections: "接続",
      models: "モデル",
    },
    signIns: "あなた自身のサインイン",
    about: {
      agents:
        "どのエンジンで動くエージェントも対等です。タスクを率いたり、作業を割り振ったりする役はありません。",
      skills:
        "エージェントは、作業に必要なときだけスキルを読みます。プラグインがなくても、どのエンジンでも使えます。",
      plugins:
        "プラグインは、スキルと MCP サーバーを 1 つの固定版にまとめたもので、内部モデルでも外部エージェントでも同じように使えます。検査で分かるのは、隔離した環境で何が動いたかだけです。エージェントが使えるようにするのは、人の判断です。",
      scripts:
        "モデルを使わず、毎回同じ処理をするプログラムです。人が手動で実行し、エージェントがツールとして使い、職務がイベントの選別や取得に使えます。",
      connections:
        "それぞれの接続は、認証情報と決められた範囲を持ちます。何かを変更したり外部に渡したりする呼び出しには、範囲内でも同意を求めます。",
      models:
        "内部モデルで動くエージェントが使えるモデルです。Dreaming と Tenant Configurator も、ここのモデルを使います。",
    },
    shared: "このテナントの費用は、すべて接続で支払います",
    sharedBody: (externalAgents) =>
      `ここに登録した API キーとゲートウェイを、内部モデルと外部エージェント（${externalAgents}）の両方が使います。共有テナントで個人の ChatGPT Plan やサインインが使われることは、使える接続がないときでもありません。`,
    separator: "、",
    membersOnly:
      "レジストリを変更できるのは、テナントのオーナーと管理者だけです。ここにあるものを使うことと、スクリプトを実行することは、メンバー全員ができます。",
    search: "名前・説明・エンジンで探す",
    show: "表示する種類",
    all: "すべて",
    attention: "対応が必要",
    rest: "その他",
    add: "追加",
    adds: {
      agents: "新しいエージェント",
      skills: "新しいスキル",
      plugins: "プラグインを取り込む",
      scripts: "新しいスクリプト",
      connections: "接続を追加",
      models: "モデルを追加",
    },
    ask: "Tenant Configurator に頼む",
    empty: "レジストリはまだ空です",
    emptyBody:
      "エージェントと、エージェントが使うものは、テナントのすべてのワークスペースで共有されます。必要なものを Tenant Configurator に伝えるか、1 つずつ追加してください。",
    noneOf: (kind) => `${kind}はまだありません`,
    nothingFound:
      "見つかりません。単語を減らすか、すべての種類を表示してください。",
    gone: "このアドレスが指すものは、レジストリにもうありません。",
    unread: (list, reason) => `${list}: ${reason}`,
    changed: "いま変更",
    edit: "編集",
    editNamed: (name) => `${name} を編集`,
    remove: "削除",
    removeNamed: (name) => `${name} を削除`,
  },
);
