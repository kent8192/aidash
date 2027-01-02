import { localized } from "../ui";

export const tenantCopy = localized(
  {
    kinds: { personal: "Personal Tenant", shared: "Shared Tenant" },
    roles: {
      owner: "Owner",
      admin: "Administrator",
      member: "Member",
    },
    you: "you",
    save: "Save",
    saved: "Saved",
    done: "Done",

    // Settings
    nameOfTenant: "Tenant name",
    mcpClients: "MCP clients",
    mcpClientsBody:
      "Controls whether external MCP clients signed in via OAuth can access Workspaces in this Shared Tenant.",
    mcpClientsEnable: "Allow external MCP clients for this Shared Tenant",
    mcpClientsDisabledNote:
      "Disabling blocks /mcp access and OAuth selection for this Shared Tenant immediately without revoking existing client sessions.",
    workspaces: "Workspaces",
    workspacesBody:
      "Tasks, files, Memory, Collections, and Duties are strictly isolated within their Workspace.",
    newWorkspace: "Create Workspace",
    openWorkspace: "Open",
    openNamed: (workspace: string) => `Open ${workspace}`,
    noWorkspaces: "No Workspaces available",
    noWorkspacesBody:
      "Ask a Tenant Owner or Administrator to grant you access to a Workspace.",
    delete: "Delete Tenant",
    deleteBody:
      "Permanently deletes all Workspaces, Tasks, Artifacts, files, Memory, Registry items, and stored credentials in this Tenant. This action cannot be undone.",
    deleteTitle: (name: string) => `Delete ${name}`,
    deleteType: "Enter the Tenant name to confirm deletion",
    deleteAction: "Permanently delete",

    // Spending
    month: "Current billing period",
    monthBody: {
      personal: "Total spend across all Runs in your Workspaces this month.",
      shared:
        "Total spend across all Workspaces in this Tenant this month, regardless of requester.",
    },
    spendingOf: "Inspect Workspace",

    // Members
    membersTitle: "Members",
    membersBody:
      "All Members can access Open Workspaces and view their full Task and Artifact history, including items created before joining.",
    rolesHelp:
      "Administrators manage the Registry, Workspaces, and invitations. Owners also control role assignments, billing, and Tenant deletion.",
    joined: "Joined",
    roleOf: (name: string) => `Role for ${name}`,
    lastOwner: "A Tenant must always retain at least one Owner.",
    remove: "Remove",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "Access to all Workspaces in this Tenant will be revoked immediately. Duties requested by this member will pause until reassigned.",
    removeAction: "Remove member",
    leave: "Leave",
    leaveTitle: (tenant: string) => `Leave ${tenant}`,
    leaveBody:
      "You will immediately lose access to all Workspaces in this Tenant, and Duties you requested will pause until taken over. Rejoining requires a new invitation.",
    leaveAction: "Leave Tenant",
    invite: "Invite member",
    inviteTitle: "Invite to Tenant",
    inviteRole: "Assigned role",
    inviteRestricted: "Initial Restricted Workspaces",
    inviteOpenOnly:
      "Open Workspaces are accessible to all Members automatically.",
    inviteDisclosure:
      "I acknowledge that this person will be able to read all existing Tasks and Artifacts in the selected Workspaces, including prior history.",
    inviteHint:
      "To keep sensitive history private, work in a Restricted Workspace where this person is not added.",
    inviteAction: "Generate invitation",
    inviteReady: "Share this invitation link",
    inviteOnce:
      "Single-use link valid until the expiration date below. The recipient must confirm the same history disclosure before joining.",
    inviteExpires: "Valid until",

    // Accepting an invitation
    acceptOpening: "Tenant Invitation",
    acceptTitle: (tenant: string) => `Join ${tenant}`,
    acceptFrom: (inviter: string) => `Invited by ${inviter}.`,
    acceptBody:
      "This is a Shared Tenant where Members collaborate and share visibility within common Workspaces.",
    acceptRole: "Assigned role",
    acceptWorkspaces: "Included Workspaces",
    acceptUntil: "Expires",
    acceptDisclosure:
      "I acknowledge that anyone with access to a Workspace can view all its Tasks and Artifacts, including work created prior to joining, and that my future work there will be visible to them as well.",
    acceptPrivate:
      "Your Personal Tenant remains completely private, and none of your personal subscriptions will be used here.",
    acceptAction: "Accept & join",
    acceptGoneTitle: "Invitation unavailable",
    acceptGone:
      "This invitation has expired, was already redeemed, or is invalid. Please request a fresh link.",
    acceptLater: "Not now",

    // Creating one
    create: "Create Shared Tenant",
    createBody:
      "Collaborate across shared Workspaces with a unified Registry and team access. Starts with one Open Workspace. Keep private work in your Personal Tenant.",
    name: "Tenant name",
    createAction: "Create Tenant",
  },
  {
    kinds: { personal: "個人テナント", shared: "共有テナント" },
    roles: { owner: "オーナー", admin: "管理者", member: "メンバー" },
    you: "自分",
    save: "保存",
    saved: "保存しました",
    done: "完了",

    nameOfTenant: "テナント名",
    mcpClients: "MCP クライアント",
    mcpClientsBody:
      "OAuth でサインインした外部 MCP クライアントが、この共有テナント内のワークスペースへアクセスできるかを制御します。",
    mcpClientsEnable: "この共有テナントへの外部 MCP クライアント接続を許可する",
    mcpClientsDisabledNote:
      "無効にすると、既存のクライアントセッションを取り消すことなく、この共有テナントへの /mcp アクセスと OAuth での選択が即座にブロックされます。",
    workspaces: "ワークスペース",
    workspacesBody:
      "タスク、ファイル、メモリ、コレクション、定期タスクは作成したワークスペース単位で分離されます。",
    newWorkspace: "新規ワークスペース",
    openWorkspace: "開く",
    openNamed: (workspace) => `${workspace} を開く`,
    noWorkspaces: "アクセス可能なワークスペースがありません",
    noWorkspacesBody:
      "テナントのオーナーまたは管理者にワークスペースへの追加を依頼してください。",
    delete: "テナントを削除",
    deleteBody:
      "このテナント内の全ワークスペース（タスク・成果物・ファイル・メモリ）およびレジストリと認証情報を完全に削除します。この操作は取り消せません。",
    deleteTitle: (name) => `${name} を削除`,
    deleteType: "削除を確定するにはテナント名を入力してください",
    deleteAction: "完全に削除する",

    month: "今月の利用状況",
    monthBody: {
      personal:
        "自分のワークスペース内で実行された全 Run の今月分の利用量です。",
      shared:
        "依頼者にかかわらず、このテナント内の全ワークスペースで発生した今月分の利用量です。",
    },
    spendingOf: "対象ワークスペース",

    membersTitle: "メンバー",
    membersBody:
      "全メンバーが公開ワークスペースを利用でき、参加前の履歴を含むタスクと成果物を閲覧できます。",
    rolesHelp:
      "管理者はレジストリ・ワークスペース・招待を管理します。オーナーはこれに加え、ロール変更・請求管理・テナント削除の権限を持ちます。",
    joined: "参加日時",
    roleOf: (name) => `${name} のロール`,
    lastOwner: "テナントには最低 1 名のオーナーが必要です。",
    remove: "除外",
    removeTitle: (name) => `${name} を除外`,
    removeBody:
      "このテナント内の全ワークスペースへのアクセス権が即座に失効します。このメンバーが依頼した定期タスクは引き継がれるまで停止します。",
    removeAction: "テナントから除外",
    leave: "退出",
    leaveTitle: (tenant) => `${tenant} から退出`,
    leaveBody:
      "全ワークスペースへのアクセス権が即座に失効し、あなたが依頼した定期タスクは引き継がれるまで停止します。再参加には新しい招待が必要です。",
    leaveAction: "テナントから退出",
    invite: "メンバーを招待",
    inviteTitle: "テナントへ招待",
    inviteRole: "付与するロール",
    inviteRestricted: "参加させる限定公開ワークスペース",
    inviteOpenOnly: "公開ワークスペースは選択しなくても利用できます。",
    inviteDisclosure:
      "招待したユーザーが、参加前の履歴を含め対象ワークスペース内の全タスクと成果物を閲覧できることを了承します。",
    inviteHint:
      "過去の作業を非公開にしたい場合は、このユーザーを追加しない限定公開ワークスペースで作業してください。",
    inviteAction: "招待リンクを作成",
    inviteReady: "招待リンクを相手に共有してください",
    inviteOnce:
      "1 回限り有効なリンクです（有効期限は下記）。相手も参加時に同じ閲覧範囲への同意を行います。",
    inviteExpires: "有効期限",

    acceptOpening: "テナントへの招待",
    acceptTitle: (tenant) => `${tenant} に参加`,
    acceptFrom: (inviter) => `${inviter} さんからの招待です。`,
    acceptBody:
      "共有テナントでは、メンバー同士が共有ワークスペース内のタスクと成果物を閲覧・共同作業できます。",
    acceptRole: "割り当てロール",
    acceptWorkspaces: "対象ワークスペース",
    acceptUntil: "有効期限",
    acceptDisclosure:
      "ワークスペースのアクセス権を持つ全員が、参加前の履歴を含め全タスクと成果物を閲覧でき、自身の作業も同様に共有されることを了承します。",
    acceptPrivate:
      "あなたの個人テナントは非公開のまま保護され、個人のサブスクリプションがここで使われることもありません。",
    acceptAction: "同意して参加",
    acceptGoneTitle: "招待リンクが無効です",
    acceptGone:
      "有効期限が切れているか、すでに使用済み、または存在しない招待です。新しい招待リンクを依頼してください。",
    acceptLater: "後で確認する",

    create: "共有テナントを作成",
    createBody:
      "レジストリとメンバーを共有するチーム用テナントを作成します。初期状態で公開ワークスペースが 1 つ作成されます。個人作業は個人テナントをご利用ください。",
    name: "テナント名",
    createAction: "テナントを作成",
  },
);
