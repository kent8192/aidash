/** What the data flows of one Script tool version look like to a person. */
export type FlowSourceState = {
  /** A Node name, or `tenant` for data of no Node. */
  source: string;
  label: string | null;
  approved: boolean;
  approved_by: string | null;
  approved_at: string | null;
};

export type DataFlowState = {
  /** `bell`, `collection:<name>` or `topic:<topic>`. */
  to: string;
  coverage: "visible" | "complete";
  read: string[];
  readers:
    | { kind: "requester" }
    | {
        kind: "people";
        people: { subject: string; display_name: string | null }[];
      };
  destination_exists: boolean;
  sources: FlowSourceState[];
};

export type ScriptDataFlows = {
  id: string;
  version: string;
  node: string;
  nodes: { name: string; label: string }[];
  may_approve: boolean;
  flows: DataFlowState[];
};

type Copy = Record<
  | "title"
  | "loading"
  | "runsIn"
  | "explain"
  | "onlyAdmins"
  | "complete"
  | "bell"
  | "collection"
  | "topic"
  | "tenantSource"
  | "readerRequester"
  | "readerPeople"
  | "noCollection"
  | "noSources"
  | "approved"
  | "notApproved"
  | "approve"
  | "approveLabel"
  | "withdraw"
  | "withdrawLabel"
  | "confirmTitle"
  | "confirm"
  | "published"
  | "cancel",
  string
>;

export const dataFlowsCopy: Record<"ja-JP" | "en-US", Copy> = {
  "ja-JP": {
    title: "Nodeの外から読むデータ",
    loading: "データの流れを読み込み中…",
    runsIn: "実行するNode",
    explain:
      "このツールは「{node}」で動きます。ほかのNodeのデータは、読み取り元と書き込み先の組を承認したものだけを使えます。承認はこのバージョンだけに効きます。",
    onlyAdmins: "承認できるのはテナント管理者だけです。",
    complete: "テナント全体が必要",
    bell: "依頼者への通知",
    collection: "コレクション「{name}」",
    topic: "イベント「{name}」",
    tenantSource: "テナント全体の予算",
    readerRequester: "読める人: 依頼者だけ",
    readerPeople: "読める人: {count}人",
    noCollection:
      "書き込み先のコレクションがまだありません。作成すると承認できます。",
    noSources: "ほかに読めるNodeはありません。",
    approved: "承認済み",
    notApproved: "未承認",
    approve: "承認する",
    approveLabel: "「{source}」から{to}への流れを承認する",
    withdraw: "取り消す",
    withdrawLabel: "「{source}」から{to}への承認を取り消す",
    confirmTitle: "データの流れを承認しますか？",
    confirm:
      "{tool} が「{source}」の {read} を読み、その結果を{to}に書けるようになります。",
    published:
      "書き込み先を読める人は、元のNodeを読めなくても結果を読めます。あとから書き込み先を読めるようになった人も同じです。",
    cancel: "キャンセル",
  },
  "en-US": {
    title: "Data from outside the Node",
    loading: "Loading data flows…",
    runsIn: "Runs in",
    explain:
      "This tool runs in “{node}”. It uses data of another Node only where that source was approved for that destination. An approval holds for this version only.",
    onlyAdmins: "Only a Tenant Administrator can approve.",
    complete: "Needs the whole Tenant",
    bell: "the requester’s notifications",
    collection: "the Collection “{name}”",
    topic: "the event “{name}”",
    tenantSource: "Budgets of the whole Tenant",
    readerRequester: "Read by: the requester only",
    readerPeople: "Read by: {count} people",
    noCollection:
      "The destination Collection does not exist yet. Create it to approve this.",
    noSources: "There is no other Node you can read.",
    approved: "Approved",
    notApproved: "Not approved",
    approve: "Approve",
    approveLabel: "Approve data from {source} to {to}",
    withdraw: "Withdraw",
    withdrawLabel: "Withdraw the approval from {source} to {to}",
    confirmTitle: "Approve this data flow?",
    confirm:
      "{tool} may then read {read} in {source} and write what it makes of it to {to}.",
    published:
      "Whoever can read the destination can read the result, even without access to the source Node. This includes people who get access later.",
    cancel: "Cancel",
  },
};

export function destinationName(to: string, copy: Copy): string {
  const split = to.indexOf(":");
  const kind = split < 0 ? to : to.slice(0, split);
  const name = split < 0 ? "" : to.slice(split + 1);
  if (kind === "collection") return copy.collection.replace("{name}", name);
  if (kind === "topic") return copy.topic.replace("{name}", name);
  return copy.bell;
}

export function sourceName(
  source: Pick<FlowSourceState, "source" | "label">,
  copy: Copy,
): string {
  if (source.source === "tenant") return copy.tenantSource;
  return source.label ?? source.source;
}
