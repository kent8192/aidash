import { localized } from "../ui";

export const workspaceCopy = localized(
  {
    create: "New Workspace",
    createIn: (tenant: string) =>
      `It belongs to ${tenant} and uses the Registry and the Budget of that Tenant. Tasks, files and Memory of other Workspaces stay out of it.`,
    name: "Name",
    access: "Who can open it",
    open: "Open",
    openBody:
      "Every Member of the Tenant, also those who join later, reads all its Tasks and Artifacts.",
    restricted: "Restricted",
    restrictedBody:
      "Only the people added to it read its Tasks and Artifacts. Administrators see that it exists and have to join before they read anything.",
    budget: "Monthly Workspace Budget",
    budgetHint:
      "Optional, in credits. Left empty, it draws on the Tenant Budget alone.",
    createAction: "Create Workspace",
    nameOfWorkspace: "Name of the Workspace",
    save: "Save",
    saved: "Saved",
    accessSave: "Save access",
    accessWidens:
      "I agree that all Members of the Tenant can then read every earlier Task and Artifact in it.",
    accessNarrows:
      "Members who were not added to it lose access at once, and Duties they requested stop.",
    accessNeedsJoin:
      "Only an administrator who has joined this Workspace can open it to everyone, because that shows them everything in it.",
    dreamingBody:
      "Dreaming: after a Task ends, Aidash extracts reusable notes into Memory. The notes are suggestions, and extracting them is paid from the Budgets of this Workspace and its Tenant.",
    dreamingOn: "Learn from finished Tasks",
    dreamingPersonal: "On by default in a Personal Tenant.",
    dreamingShared:
      "Off until an administrator turns it on. Notes can then draw on every person's Tasks here.",
    dreamingAdminsOnly:
      "Only the Tenant's Owners and Administrators can change this.",
    people: "People",
    peopleRestricted:
      "Only these people read the Tasks and Artifacts here. Add anyone from the Tenant.",
    you: "you",
    joined: "Added",
    remove: "Remove",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "They lose access to every Task, file and Artifact here at once. Duties they requested here stop until someone takes them over. They stay in the Tenant.",
    removeAction: "Remove from the Workspace",
    leave: "Leave",
    leaveTitle: (name: string) => `Leave ${name}`,
    leaveBody:
      "You lose access to every Task, file and Artifact here at once. Duties you requested here stop until someone takes them over. You stay in the Tenant.",
    leaveAction: "Leave the Workspace",
    add: "Add someone",
    addTitle: "Add to this Workspace",
    addWho: "Person",
    addChoose: "Choose a Member of the Tenant",
    addNobody:
      "Everyone in the Tenant is here already. Invite more people to the Tenant first.",
    addDisclosure:
      "I understand that this person will read every Task and Artifact already in this Workspace, including work from before today.",
    addAction: "Add person",
    delete: "Delete Workspace",
    deleteBody:
      "Deletes every Task, Artifact, file, note, Collection and Duty in this Workspace. The Tenant and its Registry stay. It cannot be undone.",
    deleteTitle: (name: string) => `Delete ${name}`,
    deleteType: "Type the Workspace name to confirm",
    deleteAction: "Delete for good",

    joinTitle: "You have not joined this Workspace",
    joinBody:
      "It is Restricted. As an administrator of its Tenant you see its name and its Budget, but no Task, file or note until you join it. Its people see you in their list then, and the membership log records that you added yourself.",
    joinDisclosure:
      "I understand that joining opens every Task, Artifact and note in this Workspace to me, including work from before today, and that this is recorded.",
    joinAction: "Join Workspace",
    joinCreated: "Created",
    joinBudget: "Monthly Budget",
    joinNoBudget: "No limit of its own",
    credits: (amount: string) => `${amount} credits`,
  },
  {
    create: "ワークスペースを作成",
    createIn: (tenant) =>
      `${tenant} に作られ、このテナントのレジストリと予算を使います。ほかのワークスペースのタスク、ファイル、メモリーは入りません。`,
    name: "名前",
    access: "開ける人",
    open: "オープン",
    openBody:
      "あとから参加した人も含めて、テナントのメンバー全員が、中のタスクとアーティファクトをすべて読めます。",
    restricted: "制限付き",
    restrictedBody:
      "追加した人だけが、中のタスクとアーティファクトを読めます。管理者にも存在は見えますが、参加するまで中身は読めません。",
    budget: "ワークスペースの月間予算",
    budgetHint:
      "任意です（単位: クレジット）。空のままにすると、テナントの予算だけが上限になります。",
    createAction: "ワークスペースを作成",
    nameOfWorkspace: "ワークスペースの名前",
    save: "保存",
    saved: "保存しました",
    accessSave: "公開範囲を保存",
    accessWidens:
      "これまでのタスクとアーティファクトが、テナントのメンバー全員に公開されることに同意します。",
    accessNarrows:
      "追加されていないメンバーは、すぐに開けなくなります。その人が依頼した職務も停止します。",
    accessNeedsJoin:
      "オープンにすると中身がすべて公開されるため、変更できるのは、このワークスペースに参加している管理者だけです。",
    dreamingBody:
      "Dreaming は、タスクが終わったあと、再利用できる知識をメモリーのノートとして抽出します。ノートは提案として扱われ、抽出の費用はこのワークスペースとテナントの予算から支払われます。",
    dreamingOn: "終了したタスクから学習する",
    dreamingPersonal: "個人用テナントでは最初から有効です。",
    dreamingShared:
      "管理者が有効にするまで動きません。有効にすると、ここで作業する全員のタスクが学習の対象になります。",
    dreamingAdminsOnly: "変更できるのは、テナントのオーナーと管理者だけです。",
    people: "メンバー",
    peopleRestricted:
      "ここのタスクとアーティファクトを読めるのは、この一覧の人だけです。テナントの人なら誰でも追加できます。",
    you: "あなた",
    joined: "追加日",
    remove: "外す",
    removeTitle: (name) => `${name} を外す`,
    removeBody:
      "この人は、中のタスク、ファイル、アーティファクトをすぐに開けなくなります。ここで依頼した職務は、誰かが引き継ぐまで停止します。テナントのメンバーとしては残ります。",
    removeAction: "ワークスペースから外す",
    leave: "退出",
    leaveTitle: (name) => `${name} から退出`,
    leaveBody:
      "中のタスク、ファイル、アーティファクトをすぐに開けなくなります。ここで依頼した職務は、誰かが引き継ぐまで停止します。テナントのメンバーとしては残ります。",
    leaveAction: "ワークスペースから退出",
    add: "人を追加",
    addTitle: "このワークスペースに追加",
    addWho: "追加する人",
    addChoose: "テナントのメンバーを選択",
    addNobody:
      "テナントの全員がすでに追加されています。先にテナントへ招待してください。",
    addDisclosure:
      "この人が、これまでの作業も含めて、このワークスペースのタスクとアーティファクトをすべて読めるようになることを理解しました。",
    addAction: "追加する",
    delete: "ワークスペースの削除",
    deleteBody:
      "このワークスペースのタスク、アーティファクト、ファイル、ノート、コレクション、職務をすべて削除します。テナントとレジストリは残ります。元に戻せません。",
    deleteTitle: (name) => `${name} を削除`,
    deleteType: "確認のためワークスペースの名前を入力してください",
    deleteAction: "完全に削除",

    joinTitle: "このワークスペースにはまだ参加していません",
    joinBody:
      "制限付きのワークスペースです。テナントの管理者として名前と予算は見えますが、参加するまでタスク、ファイル、ノートは読めません。参加すると、ここの人の一覧にあなたが表示され、自分で参加したことがメンバーの記録に残ります。",
    joinDisclosure:
      "参加すると、これまでの作業も含めて、このワークスペースのタスク、アーティファクト、ノートをすべて読めるようになること、そしてそれが記録されることを理解しました。",
    joinAction: "参加する",
    joinCreated: "作成日",
    joinBudget: "月間予算",
    joinNoBudget: "個別の上限なし",
    credits: (amount) => `${amount} クレジット`,
  },
);
