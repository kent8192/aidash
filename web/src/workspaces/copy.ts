import { localized } from "../ui";

export const workspaceCopy = localized(
  {
    create: "Create Workspace",
    createIn: (tenant: string) =>
      `Created inside ${tenant}, sharing its Registry. Tasks, files, and Memory remain isolated from other Workspaces.`,
    name: "Workspace name",
    access: "Access level",
    open: "Open",
    openBody:
      "All current and future Tenant Members can access this Workspace and view all its Tasks and Artifacts.",
    restricted: "Restricted",
    restrictedBody:
      "Accessible only to explicitly added Members. Administrators can see the Workspace exists but must join with an audit record before reading content.",
    createAction: "Create Workspace",
    nameOfWorkspace: "Workspace name",
    save: "Save",
    saved: "Saved",
    accessSave: "Update access",
    accessWidens:
      "I acknowledge that opening this Workspace exposes all prior Tasks and Artifacts to every Tenant Member.",
    accessNarrows:
      "Tenant Members not explicitly listed will lose access immediately, and Duties they requested will pause.",
    accessNeedsJoin:
      "Only an Administrator who is already a Member of this Workspace can switch it to Open, since doing so exposes all existing content.",
    dreamingBody:
      "Dreaming automatically distills reusable Memory notes after Tasks complete. Notes act as suggestions, and the model calls that write them count toward this Workspace's spending.",
    dreamingOn: "Enable Dreaming on completed Tasks",
    dreamingPersonal: "Enabled by default in Personal Tenants.",
    dreamingShared:
      "Disabled until an Administrator opts in. Once enabled, Dreaming may process any Member's Tasks in this Workspace.",
    dreamingAdminsOnly:
      "Only Tenant Owners and Administrators can modify this setting.",
    network: "Outbound network",
    networkPolicy: "Connection policy",
    networkPolicyHint:
      "Controls which external hosts sandboxed tools and agents in this Workspace can reach. Private and cluster-internal addresses are always blocked.",
    networkModes: {
      all: "Allow all hosts (default)",
      allowlist: "Allow listed hosts only",
      none: "Block all outbound connections",
    },
    networkHosts: "Allowed hosts",
    networkHostsHint:
      "Enter one hostname or wildcard per line (e.g. api.example.com or *.example.com). Do not include https:// or paths.",
    networkPreset: "Add standard package registries",
    networkInvalidHost: (host: string) =>
      `"${host}" is not a valid hostname or *.domain wildcard.`,
    networkNoHosts:
      'Enter at least one host, or choose "Block all outbound connections".',
    people: "Members",
    peopleRestricted:
      "Only the Members listed below can view Tasks and Artifacts here. Add any Member from the Tenant.",
    you: "you",
    joined: "Added",
    remove: "Remove",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "Access to Tasks, files, and Artifacts in this Workspace will end immediately, and their Duties here will pause until reassigned. Tenant membership is unaffected.",
    removeAction: "Remove from Workspace",
    leave: "Leave",
    leaveTitle: (name: string) => `Leave ${name}`,
    leaveBody:
      "You will immediately lose access to Tasks, files, and Artifacts here, and Duties you requested will pause until reassigned. You remain in the Tenant.",
    leaveAction: "Leave Workspace",
    add: "Add member",
    addTitle: "Add Member to Workspace",
    addWho: "Member",
    addChoose: "Select a Tenant Member",
    addNobody:
      "All Tenant Members are already in this Workspace. Invite new Members to the Tenant first.",
    addDisclosure:
      "I acknowledge that this person will be able to read all existing Tasks and Artifacts in this Workspace, including prior history.",
    addAction: "Add member",
    delete: "Delete Workspace",
    deleteBody:
      "Permanently deletes all Tasks, Artifacts, files, Memory notes, Collections, and Duties in this Workspace. The Tenant and Registry remain intact. This cannot be undone.",
    deleteTitle: (name: string) => `Delete ${name}`,
    deleteType: "Enter the Workspace name to confirm deletion",
    deleteAction: "Permanently delete",

    joinTitle: "Membership required",
    joinBody:
      "This is a Restricted Workspace. As a Tenant Administrator you can see its metadata, but joining is required before viewing Tasks, files, or Memory. Joining adds you to the Member list and records an audit entry.",
    joinDisclosure:
      "I acknowledge that joining grants me read access to all existing Tasks, Artifacts, and Memory notes in this Workspace, and that this action is logged.",
    joinAction: "Join Workspace",
    joinCreated: "Created",
  },
  {
    create: "新規ワークスペース",
    createIn: (tenant) =>
      `${tenant} 内に作成され、テナントのレジストリを共有します。タスク・ファイル・メモリは他のワークスペースから隔離されます。`,
    name: "ワークスペース名",
    access: "公開範囲",
    open: "公開",
    openBody:
      "今後参加する人を含め、テナントの全メンバーがタスクと成果物を閲覧・利用できます。",
    restricted: "限定公開",
    restrictedBody:
      "明示的に追加されたメンバーのみ閲覧できます。管理者は存在を確認できますが、中身を見るには監査記録付きで参加する必要があります。",
    createAction: "ワークスペースを作成",
    nameOfWorkspace: "ワークスペース名",
    save: "保存",
    saved: "保存しました",
    accessSave: "公開範囲を更新",
    accessWidens:
      "公開に切り替えると、過去のタスクと成果物がテナントの全メンバーに閲覧可能になることを了承します。",
    accessNarrows:
      "メンバー一覧に含まれない人は即座にアクセスできなくなり、その人が依頼した定期タスクも停止します。",
    accessNeedsJoin:
      "全コンテンツが公開されるため、公開へ変更できるのはこのワークスペースに参加済みの管理者のみです。",
    dreamingBody:
      "Dreaming はタスク完了後に再利用可能な知見をメモリノートとして抽出します。ノートは参考提案として扱われ、抽出のためのモデル呼び出しはこのワークスペースの利用量に含まれます。",
    dreamingOn: "完了タスクからの Dreaming を有効化",
    dreamingPersonal: "個人テナントでは既定で有効です。",
    dreamingShared:
      "管理者が有効化するまで無効です。有効にすると、このワークスペース内の全メンバーのタスクが抽出対象になります。",
    dreamingAdminsOnly: "この設定はテナントオーナーと管理者のみ変更できます。",
    network: "外部ネットワーク接続",
    networkPolicy: "接続ポリシー",
    networkPolicyHint:
      "このワークスペース内のサンドボックスやエージェントが接続できる外部ホストを制御します。プライベート IP やクラスタ内部アドレスは常に遮断されます。",
    networkModes: {
      all: "すべてのホストに接続（デフォルト）",
      allowlist: "許可リストのホストのみ接続",
      none: "外部への接続をすべて遮断",
    },
    networkHosts: "許可するホスト",
    networkHostsHint:
      "1 行に 1 つ、ホスト名またはワイルドカード（例: api.example.com、*.example.com）を入力してください。https:// やパスは含めないでください。",
    networkPreset: "標準パッケージレジストリを追加",
    networkInvalidHost: (host) =>
      `「${host}」は有効なホスト名または *.domain 形式ではありません。`,
    networkNoHosts:
      "許可するホストを 1 件以上入力するか、「外部への接続をすべて遮断」を選択してください。",
    people: "メンバー",
    peopleRestricted:
      "ここに記載されたメンバーのみがタスクと成果物を閲覧できます。テナント内の任意のメンバーを追加できます。",
    you: "自分",
    joined: "追加日時",
    remove: "除外",
    removeTitle: (name) => `${name} を除外`,
    removeBody:
      "このワークスペース内のタスク・ファイル・成果物へのアクセスが即座に失効し、依頼済みの定期タスクは引き継がれるまで停止します。テナント自体には所属したまま残ります。",
    removeAction: "ワークスペースから除外",
    leave: "退出",
    leaveTitle: (name) => `${name} から退出`,
    leaveBody:
      "このワークスペース内のタスク・ファイル・成果物へのアクセスが即座に失効し、あなたが依頼した定期タスクは引き継がれるまで停止します。テナント自体には所属したまま残ります。",
    leaveAction: "ワークスペースから退出",
    add: "メンバーを追加",
    addTitle: "ワークスペースへ追加",
    addWho: "対象メンバー",
    addChoose: "テナントメンバーを選択",
    addNobody:
      "テナント内の全メンバーが参加済みです。先にテナントへ新しいメンバーを招待してください。",
    addDisclosure:
      "追加するユーザーが、過去の履歴を含めこのワークスペース内の全タスクと成果物を閲覧できることを了承します。",
    addAction: "メンバーを追加",
    delete: "ワークスペースを削除",
    deleteBody:
      "このワークスペース内の全タスク・成果物・ファイル・メモリノート・コレクション・定期タスクを完全に削除します。テナントとレジストリは影響を受けません。この操作は取り消せません。",
    deleteTitle: (name) => `${name} を削除`,
    deleteType: "削除を確定するにはワークスペース名を入力してください",
    deleteAction: "完全に削除する",

    joinTitle: "ワークスペースへの参加が必要です",
    joinBody:
      "ここは限定公開ワークスペースです。テナント管理者として基本情報は確認できますが、タスク・ファイル・メモリを閲覧するには参加が必要です。参加するとメンバー一覧に表示され、監査ログに記録されます。",
    joinDisclosure:
      "参加することで過去の履歴を含め全タスク・成果物・メモリノートが閲覧可能になること、および参加操作が監査ログに記録されることを了承します。",
    joinAction: "同意して参加",
    joinCreated: "作成日時",
  },
);
