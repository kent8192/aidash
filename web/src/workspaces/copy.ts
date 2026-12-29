import { localized } from "../ui";

export const workspaceCopy = localized(
  {
    create: "New Shared Workspace",
    createBody:
      "Members of a Shared Workspace read every Task and Artifact in it, whenever they joined. Work that should stay private belongs in your Personal Workspace.",
    name: "Name",
    createAction: "Create Workspace",
    title: "Workspace",
    personalKind: "Personal Workspace",
    sharedKind: "Shared Workspace",
    ownerOnly: "Only the Owner can change these settings.",
    general: "General",
    save: "Save",
    saved: "Saved",
    dreaming: "Dreaming",
    dreamingBody:
      "After a Task ends, Aidash extracts reusable notes into Memory. The notes are suggestions, and extracting them is paid from this Workspace's Budget.",
    dreamingOn: "Learn from finished Tasks",
    dreamingPersonal: "On by default in a Personal Workspace.",
    dreamingShared:
      "Off until you turn it on. Notes can then draw on every Member's Tasks here.",
    members: "Members",
    membersBody:
      "Everyone here reads every Task and Artifact. Only the Owner manages Members, Connections, Budget and Dreaming.",
    membersPersonal:
      "Nobody else can join a Personal Workspace. Create a Shared Workspace to work with others.",
    owner: "Owner",
    member: "Member",
    you: "you",
    joined: "Joined",
    remove: "Remove",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "They lose access to every Task, file and Artifact here at once. Duties they requested stop until someone takes them over.",
    removeAction: "Remove Member",
    invite: "Invite someone",
    inviteTitle: "Invite to this Workspace",
    email: "Email address",
    inviteDisclosure:
      "I understand that this person will read every Task and Artifact already in this Workspace, including work from before they join.",
    inviteHint:
      "To share only future work, create a separate Shared Workspace instead.",
    inviteAction: "Create invitation",
    inviteReady: "Send this link to the person you invited",
    inviteOnce:
      "It works until the date below. They confirm the same disclosure before they join.",
    inviteExpires: "Expires",
    done: "Done",
    transfer: "Transfer ownership",
    transferBody:
      "The new Owner manages Members, Connections, Budget and Dreaming. You stay as a Member.",
    transferTo: "New Owner",
    transferChoose: "Choose a Member",
    transferNobody: "Invite someone before you transfer ownership.",
    transferAction: "Transfer ownership",
    delete: "Delete Workspace",
    deleteBody:
      "Deletes every Task, Artifact, file, note, Collection and credential in this Workspace. It cannot be undone.",
    deleteTitle: (name: string) => `Delete ${name}`,
    deleteType: "Type the Workspace name to confirm",
    deleteAction: "Delete for good",
    inviteTitleAccept: "Join a Shared Workspace",
    acceptBody:
      "You were invited to a Shared Workspace. Its Members read each other's work there.",
    acceptDisclosure:
      "I understand that every Member reads all Tasks and Artifacts in this Workspace, including work published before they joined, and that this applies to my work there too.",
    acceptPlan:
      "Your ChatGPT Plan and your Personal Workspace are never used or opened there.",
    acceptAction: "Join Workspace",
    acceptGone:
      "This invitation has expired or was already used. Ask the Owner for a new one.",
    acceptLater: "Not now",
  },
  {
    create: "共有ワークスペースを作成",
    createBody:
      "共有ワークスペースのメンバーは、参加した時期にかかわらず、中のタスクとアーティファクトをすべて読めます。非公開にしたい作業は個人用ワークスペースで行ってください。",
    name: "名前",
    createAction: "ワークスペースを作成",
    title: "ワークスペース",
    personalKind: "個人用ワークスペース",
    sharedKind: "共有ワークスペース",
    ownerOnly: "この設定を変更できるのはオーナーだけです。",
    general: "一般",
    save: "保存",
    saved: "保存しました",
    dreaming: "Dreaming",
    dreamingBody:
      "タスクが終わったあと、再利用できる知識をメモリーのノートとして抽出します。ノートは提案として扱われ、抽出の費用はこのワークスペースの予算から支払われます。",
    dreamingOn: "終了したタスクから学習する",
    dreamingPersonal: "個人用ワークスペースでは最初から有効です。",
    dreamingShared:
      "オーナーが有効にするまで動きません。有効にすると、メンバー全員のタスクが学習の対象になります。",
    members: "メンバー",
    membersBody:
      "メンバーは全員、中のタスクとアーティファクトをすべて読めます。メンバー、接続、予算、Dreaming を管理できるのはオーナーだけです。",
    membersPersonal:
      "個人用ワークスペースには誰も招待できません。ほかの人と作業するには共有ワークスペースを作成してください。",
    owner: "オーナー",
    member: "メンバー",
    you: "あなた",
    joined: "参加日",
    remove: "外す",
    removeTitle: (name) => `${name} を外す`,
    removeBody:
      "この人は、中のタスク、ファイル、アーティファクトをすぐに開けなくなります。この人が依頼した職務は、誰かが引き継ぐまで停止します。",
    removeAction: "メンバーから外す",
    invite: "招待する",
    inviteTitle: "このワークスペースに招待",
    email: "メールアドレス",
    inviteDisclosure:
      "この人が、参加前の作業も含めて、このワークスペースのタスクとアーティファクトをすべて読めるようになることを理解しました。",
    inviteHint:
      "これからの作業だけを共有したい場合は、別の共有ワークスペースを作成してください。",
    inviteAction: "招待を作成",
    inviteReady: "このリンクを招待した人に送ってください",
    inviteOnce:
      "下の期限まで使えます。相手も参加前に、同じ公開範囲を確認します。",
    inviteExpires: "期限",
    done: "閉じる",
    transfer: "所有権の移譲",
    transferBody:
      "新しいオーナーがメンバー、接続、予算、Dreaming を管理します。あなたはメンバーとして残ります。",
    transferTo: "新しいオーナー",
    transferChoose: "メンバーを選択",
    transferNobody: "所有権を移すには、先に誰かを招待してください。",
    transferAction: "所有権を移譲",
    delete: "ワークスペースの削除",
    deleteBody:
      "このワークスペースのタスク、アーティファクト、ファイル、ノート、コレクション、認証情報をすべて削除します。元に戻せません。",
    deleteTitle: (name) => `${name} を削除`,
    deleteType: "確認のためワークスペースの名前を入力してください",
    deleteAction: "完全に削除",
    inviteTitleAccept: "共有ワークスペースに参加",
    acceptBody:
      "共有ワークスペースに招待されています。メンバーは互いの作業を読むことができます。",
    acceptDisclosure:
      "メンバー全員が、参加前に公開されたものも含めて、このワークスペースのタスクとアーティファクトをすべて読めること、そしてここでの自分の作業も同じように読まれることを理解しました。",
    acceptPlan:
      "あなたの ChatGPT Plan や個人用ワークスペースが、そこで使われたり開かれたりすることはありません。",
    acceptAction: "参加する",
    acceptGone:
      "この招待は期限切れか、すでに使われています。オーナーに新しい招待を依頼してください。",
    acceptLater: "今は参加しない",
  },
);
