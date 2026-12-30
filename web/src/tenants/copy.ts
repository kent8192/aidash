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
    nameOfTenant: "Name of the Tenant",
    workspaces: "Workspaces",
    workspacesBody:
      "Tasks, files, Memory, Collections and Duties stay inside the Workspace they were made in.",
    newWorkspace: "New Workspace",
    openWorkspace: "Open",
    openNamed: (workspace: string) => `Open ${workspace}`,
    noWorkspaces: "No Workspace is open to you yet",
    noWorkspacesBody:
      "Ask an Owner or Administrator of this Tenant to add you to one.",
    delete: "Delete Tenant",
    deleteBody:
      "Deletes every Workspace of this Tenant with its Tasks, Artifacts, files and Memory, and the whole Registry with its credentials. It cannot be undone.",
    deleteTitle: (name: string) => `Delete ${name}`,
    deleteType: "Type the Tenant name to confirm",
    deleteAction: "Delete for good",

    // Budget
    month: "This month",
    monthBody: {
      personal: "Everything that Runs in your Workspaces spend.",
      shared:
        "Everything that Runs in the Workspaces of this Tenant spend, whoever asked for it.",
    },
    ownBudget: "Monthly Budget",
    ownBudgetBody:
      "When it is used up, no further call leaves until the next month or until you raise it. A Task can set a lower limit of its own.",
    budget: "Monthly Tenant Budget",
    budgetBody:
      "The highest of the limits. A Workspace and a Task can set a lower one of their own, and a call has to fit under all of them.",
    credits: "Credits each month",
    creditsHint: "Leave it empty for no limit.",
    budgetSave: "Save Budget",
    workspaceBudgets: "Workspace Budgets",
    workspaceBudgetsBody:
      "Optional. A Workspace without its own limit draws on the Tenant Budget.",
    limitOf: (workspace: string) => `Limit of ${workspace} each month`,
    saveLimit: (workspace: string) => `Save the limit of ${workspace}`,
    aboveTenant: "This is above the Tenant Budget, which stops work first.",
    noLimit: "No limit of its own",
    spendingOf: "Workspace to look at",

    // Members
    membersTitle: "Members",
    membersBody:
      "Everyone here uses the Open Workspaces and reads all their Tasks and Artifacts, also those from before they joined.",
    rolesHelp:
      "Administrators keep the Registry, the Budgets, the Workspaces and the people. Owners also give roles, pay for the Tenant and can delete it.",
    joined: "Joined",
    roleOf: (name: string) => `Role of ${name}`,
    lastOwner: "Every Tenant keeps at least one Owner.",
    remove: "Remove",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "They lose access to every Workspace of this Tenant at once. Duties they requested stop until someone takes them over.",
    removeAction: "Remove from the Tenant",
    leave: "Leave",
    leaveTitle: (tenant: string) => `Leave ${tenant}`,
    leaveBody:
      "You lose access to all of its Workspaces at once, and Duties you requested stop until someone takes them over. You come back only by a new invitation.",
    leaveAction: "Leave the Tenant",
    invite: "Invite someone",
    inviteTitle: "Invite to this Tenant",
    inviteRole: "Role",
    inviteRestricted: "Restricted Workspaces to add them to",
    inviteOpenOnly: "They can use every Open Workspace in any case.",
    inviteDisclosure:
      "I understand that this person will read every Task and Artifact already in these Workspaces, including work from before they join.",
    inviteHint:
      "To keep earlier work closed to them, move on in a Restricted Workspace that they are not added to.",
    inviteAction: "Create invitation",
    inviteReady: "Send this link to the person you invite",
    inviteOnce:
      "It works once and until the date below. They confirm the same disclosure before they join.",
    inviteExpires: "Expires",

    // Accepting an invitation
    acceptOpening: "Invitation",
    acceptTitle: (tenant: string) => `Join ${tenant}`,
    acceptFrom: (inviter: string) => `${inviter} invited you.`,
    acceptBody:
      "It is a Shared Tenant: its Members read each other's work in the Workspaces they share.",
    acceptRole: "Your role",
    acceptWorkspaces: "Workspaces",
    acceptUntil: "Good until",
    acceptDisclosure:
      "I understand that everyone who can open a Workspace there reads all its Tasks and Artifacts, including work published before they joined, and that this applies to my work there too.",
    acceptPrivate:
      "Your Personal Tenant stays closed to them, and none of your own subscriptions is ever used there.",
    acceptAction: "Join the Tenant",
    acceptGoneTitle: "This invitation no longer works",
    acceptGone:
      "It has expired, was already used, or was never issued. Ask for a new one.",
    acceptLater: "Not now",

    // Creating one
    create: "New Shared Tenant",
    createBody:
      "Work with other people in one or more Workspaces that share a Registry, Budgets and Members. It starts with an Open Workspace. What should stay private belongs in your Personal Tenant.",
    name: "Name",
    createAction: "Create Tenant",
  },
  {
    kinds: { personal: "個人用テナント", shared: "共有テナント" },
    roles: { owner: "オーナー", admin: "管理者", member: "メンバー" },
    you: "あなた",
    save: "保存",
    saved: "保存しました",
    done: "閉じる",

    nameOfTenant: "テナントの名前",
    workspaces: "ワークスペース",
    workspacesBody:
      "タスク、ファイル、メモリー、コレクション、職務は、作成したワークスペースの中だけで使われます。",
    newWorkspace: "ワークスペースを作成",
    openWorkspace: "開く",
    openNamed: (workspace) => `${workspace} を開く`,
    noWorkspaces: "開けるワークスペースはまだありません",
    noWorkspacesBody:
      "このテナントのオーナーか管理者に、追加を依頼してください。",
    delete: "テナントの削除",
    deleteBody:
      "このテナントのワークスペースを、タスク、アーティファクト、ファイル、メモリーごとすべて削除します。レジストリと認証情報も消えます。元に戻せません。",
    deleteTitle: (name) => `${name} を削除`,
    deleteType: "確認のためテナントの名前を入力してください",
    deleteAction: "完全に削除",

    month: "今月",
    monthBody: {
      personal: "あなたのワークスペースで動く Run の費用をすべて数えます。",
      shared:
        "このテナントのワークスペースで動く Run の費用を、依頼した人にかかわらずすべて数えます。",
    },
    ownBudget: "月間予算",
    ownBudgetBody:
      "使い切ると、翌月になるか予算を増やすまで、新しい呼び出しは行われません。タスクには、これより低い上限を個別に設定できます。",
    budget: "テナントの月間予算",
    budgetBody:
      "いちばん上の上限です。ワークスペースとタスクには、これより低い上限を個別に設定できます。呼び出しはすべての上限に収まる必要があります。",
    credits: "1 か月のクレジット",
    creditsHint: "空のままにすると、上限なしになります。",
    budgetSave: "予算を保存",
    workspaceBudgets: "ワークスペースの予算",
    workspaceBudgetsBody:
      "設定は任意です。個別の上限がないワークスペースは、テナントの予算から支払います。",
    limitOf: (workspace) => `${workspace} の月間上限`,
    saveLimit: (workspace) => `${workspace} の上限を保存`,
    aboveTenant:
      "テナントの予算を超えています。先にテナントの上限で作業が止まります。",
    noLimit: "個別の上限なし",
    spendingOf: "表示するワークスペース",

    membersTitle: "メンバー",
    membersBody:
      "メンバーは全員、オープンなワークスペースを使えます。参加前のものも含めて、中のタスクとアーティファクトをすべて読めます。",
    rolesHelp:
      "管理者は、レジストリ、予算、ワークスペース、メンバーを管理します。オーナーはそれに加えて、役割の割り当て、支払い、テナントの削除を行えます。",
    joined: "参加日",
    roleOf: (name) => `${name} の役割`,
    lastOwner: "テナントには、オーナーが必ず 1 人以上必要です。",
    remove: "外す",
    removeTitle: (name) => `${name} を外す`,
    removeBody:
      "この人は、このテナントのワークスペースをすぐに開けなくなります。この人が依頼した職務は、誰かが引き継ぐまで停止します。",
    removeAction: "テナントから外す",
    leave: "退出",
    leaveTitle: (tenant) => `${tenant} から退出`,
    leaveBody:
      "このテナントのワークスペースをすぐに開けなくなり、あなたが依頼した職務は、誰かが引き継ぐまで停止します。戻るには、新しい招待が必要です。",
    leaveAction: "テナントから退出",
    invite: "招待する",
    inviteTitle: "このテナントに招待",
    inviteRole: "役割",
    inviteRestricted: "追加する制限付きワークスペース",
    inviteOpenOnly: "オープンなワークスペースは、選ばなくても使えます。",
    inviteDisclosure:
      "この人が、参加前の作業も含めて、これらのワークスペースのタスクとアーティファクトをすべて読めるようになることを理解しました。",
    inviteHint:
      "これまでの作業を見せたくない場合は、この人を追加しない制限付きワークスペースで続けてください。",
    inviteAction: "招待を作成",
    inviteReady: "このリンクを招待する人に送ってください",
    inviteOnce:
      "使えるのは一度だけで、下の期限までです。相手も参加前に、同じ公開範囲を確認します。",
    inviteExpires: "期限",

    acceptOpening: "招待",
    acceptTitle: (tenant) => `${tenant} に参加`,
    acceptFrom: (inviter) => `${inviter} さんから招待されています。`,
    acceptBody:
      "共有テナントです。メンバーは、共有するワークスペースで互いの作業を読むことができます。",
    acceptRole: "あなたの役割",
    acceptWorkspaces: "ワークスペース",
    acceptUntil: "期限",
    acceptDisclosure:
      "ワークスペースを開ける人は全員、参加前に公開されたものも含めて、中のタスクとアーティファクトをすべて読めること、そしてそこでの自分の作業も同じように読まれることを理解しました。",
    acceptPrivate:
      "あなたの個人用テナントが開かれることも、あなた自身のサブスクリプションがそこで使われることもありません。",
    acceptAction: "参加する",
    acceptGoneTitle: "この招待は使えません",
    acceptGone:
      "期限が切れたか、すでに使われたか、発行されていない招待です。新しい招待を依頼してください。",
    acceptLater: "今は参加しない",

    create: "共有テナントを作成",
    createBody:
      "レジストリ、予算、メンバーを共有するワークスペースで、ほかの人と作業できます。最初にオープンなワークスペースが 1 つ作られます。非公開にしたい作業は個人用テナントで行ってください。",
    name: "名前",
    createAction: "テナントを作成",
  },
);
