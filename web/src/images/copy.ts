import type { DependencyDecision, DependencySeverity } from "../api/types";
import { localized } from "../ui";

export const imageCopy = localized(
  {
    registerTitle: "Register custom OCI image",
    registerHint:
      "Build images outside Aidash and push them to a reachable OCI registry. Aidash imports and pins the digest, scans for malware and vulnerabilities, and evaluates your dependency policy.",
    nameLabel: "Image family name",
    nameHint:
      "Lowercase letters, digits, '.', '_' or '-' (1–63 chars). Re-registering the same name creates a new digest version.",
    referenceLabel: "OCI registry reference",
    referenceHint:
      "Example: ghcr.io/org/python-ml:1.4 or ghcr.io/org/python-ml@sha256:...",
    connectionLabel: "Registry credential Connection (optional)",
    connectionNone: "Public registry (anonymous pull)",
    connectionHint:
      "Only active Connections limited exclusively to the `image_import` operation are shown. Credentials are never exposed to Agents or Pods.",
    usernameLabel: "Registry username (optional)",
    usernameHint:
      "Required for Basic authentication registries or token endpoints that expect a username.",
    approveForLabel:
      "Automatically approve for Workspaces when clean (Personal Tenant)",
    registerAction: "Register & import",

    statuses: {
      importing: "Importing",
      held: "Held",
      inspecting: "Inspecting",
      ready: "Ready",
      rejected: "Rejected",
      failed: "Import failed",
    } as Record<string, string>,
    holdReasons: {
      monthly_volume: "Monthly inspection volume limit reached",
      new_digests: "Monthly new digest registration limit reached",
      concurrent_inspections: "Concurrent inspection limit reached",
      storage_quota: "Tenant storage quota reached",
    } as Record<string, string>,
    decisions: {
      allow: "Allowed",
      approval_required: "Approval required (High findings)",
      block: "Blocked by policy",
      reject_malware: "Rejected (Malware)",
    } as Record<DependencyDecision, string>,
    severities: {
      critical: "Critical",
      high: "High",
      medium: "Medium",
      low: "Low",
      negligible: "Negligible",
      unknown: "Unknown",
    } as Record<DependencySeverity, string>,
    withdrawals: {
      retired: "Retired",
      emergency: "Emergency revoked",
      malware: "Malware revoked",
    } as Record<"retired" | "emergency" | "malware", string>,

    disabledBanner: (reason: string) =>
      `Custom images are unavailable: ${reason}`,
    quotaSummary: (
      used: string,
      quota: string,
      regs: number,
      maxRegs: number,
    ) =>
      quota
        ? `Storage: ${used} / ${quota} · Monthly registrations: ${regs} / ${maxRegs}`
        : `Storage: ${used} · Monthly registrations: ${regs} / ${maxRegs}`,
    digest: "Pinned digest",
    sourceReference: "Source reference",
    platforms: "Platforms",
    size: "Size",
    visibility: "Registry visibility",
    publicImage: "Public (shared evidence)",
    privateImage: "Private (Tenant-only evidence)",
    pythonAvailable: "Python 3 available",
    pythonMissing: "No Python 3 (code_interpreter disabled)",
    lastUsed: "Last used",
    neverUsed: "Never used",
    auditLink: "Audit history",
    retry: "Retry import",
    recheck: "Re-run inspection",
    remove: "Remove image",
    removeTitle: (name: string) => `Remove ${name}`,
    removeBody:
      "Removes this image version from selection. Active Runs pinned to this digest continue until they finish, and stored bytes are reclaimed once no Run or checkpoint references them.",
    removeUsedByAgents: (names: string) =>
      `Agents currently configured with this image family: ${names}.`,
    removeAction: "Remove",

    approvalsTitle: "Workspace approvals",
    approvalsHint:
      "Registration grants no Workspace access. Approve the exact digest for each Workspace where Agents may use it.",
    approved: "Approved",
    notApproved: "Not approved",
    approve: "Approve for Workspace",
    withdrawApproval: "Withdraw approval",
    approveTitle: (name: string, ws: string) => `Approve ${name} for ${ws}`,
    approveDigestNote: (digest: string) => `Approving exact digest ${digest}.`,
    approveHighWarning:
      "This image has High-severity findings. Confirm every High advisory ID below before approving.",
    approveBlocked:
      "Cannot approve while inspection is pending, stale, blocked, or rejected.",
    approveAction: "Approve digest",

    inspectionTitle: "Inspection & findings",
    advisoriesFeed: "Advisory feed",
    rulesFeed: "Malware rules",
    scanVerdict: "Malware scan",
    validUntil: "Evidence valid until",
    downloadSbom: (platform: string) => `Download SBOM (${platform})`,
    noFindings: "No vulnerability or policy findings.",
    component: "Component",
    severity: "Severity",
    findingId: "Advisory / Rule",
    decision: "Decision",
    waived: "Waived",
  },
  {
    registerTitle: "カスタム OCI イメージを登録",
    registerHint:
      "イメージは Aidash 外でビルドし、到達可能な OCI レジストリへプッシュしてください。Aidash がダイジェストを固定して取り込み、マルウェア・脆弱性検査と依存関係ポリシー評価を行います。",
    nameLabel: "イメージファミリー名",
    nameHint:
      "小文字英数字・'.'・'_'・'-'（1〜63 文字）。同じ名前で再登録すると新しいダイジェスト版が作成されます。",
    referenceLabel: "OCI レジストリ参照",
    referenceHint:
      "例: ghcr.io/org/python-ml:1.4 または ghcr.io/org/python-ml@sha256:...",
    connectionLabel: "レジストリ認証用の接続（任意）",
    connectionNone: "パブリックレジストリ（匿名プル）",
    connectionHint:
      "`image_import` 操作のみを許可する有効な接続だけが表示されます。認証情報はエージェントや実行 Pod には一切渡されません。",
    usernameLabel: "レジストリユーザー名（任意）",
    usernameHint:
      "Basic 認証レジストリやユーザー名を要求するトークンエンドポイントで指定します。",
    approveForLabel:
      "検査通過時にワークスペースへ自動承認する（個人テナントのみ）",
    registerAction: "登録して取り込む",

    statuses: {
      importing: "取り込み中",
      held: "保留中",
      inspecting: "検査中",
      ready: "利用可能",
      rejected: "拒否",
      failed: "取り込み失敗",
    } as Record<string, string>,
    holdReasons: {
      monthly_volume: "月間検査データ量の上限に到達しました",
      new_digests: "月間新規ダイジェスト登録数の上限に到達しました",
      concurrent_inspections: "同時検査数の上限に到達しました",
      storage_quota: "テナントのストレージ上限に到達しました",
    } as Record<string, string>,
    decisions: {
      allow: "許可",
      approval_required: "承認が必要（High 検出あり）",
      block: "ポリシーによりブロック",
      reject_malware: "拒否（マルウェア検出）",
    } as Record<DependencyDecision, string>,
    severities: {
      critical: "Critical",
      high: "High",
      medium: "Medium",
      low: "Low",
      negligible: "Negligible",
      unknown: "Unknown",
    } as Record<DependencySeverity, string>,
    withdrawals: {
      retired: "廃止予定",
      emergency: "緊急失効",
      malware: "マルウェア失効",
    } as Record<"retired" | "emergency" | "malware", string>,

    disabledBanner: (reason) => `カスタムイメージは利用できません: ${reason}`,
    quotaSummary: (used, quota, regs, maxRegs) =>
      quota
        ? `使用容量: ${used} / ${quota} ・ 今月の新規登録: ${regs} / ${maxRegs}`
        : `使用容量: ${used} ・ 今月の新規登録: ${regs} / ${maxRegs}`,
    digest: "固定ダイジェスト",
    sourceReference: "登録元参照",
    platforms: "対応プラットフォーム",
    size: "サイズ",
    visibility: "公開区分",
    publicImage: "公開（検査証拠を共有）",
    privateImage: "非公開（テナント専用証拠）",
    pythonAvailable: "Python 3 あり",
    pythonMissing: "Python 3 なし（code_interpreter 無効）",
    lastUsed: "最終利用",
    neverUsed: "未使用",
    auditLink: "監査履歴",
    retry: "取り込みを再試行",
    recheck: "再検査を実行",
    remove: "イメージを削除",
    removeTitle: (name) => `${name} を削除`,
    removeBody:
      "このイメージバージョンを選択候補から除外します。実行中の Run は完了まで継続し、参照する Run やチェックポイントがなくなった時点で保存バイトが解放されます。",
    removeUsedByAgents: (names) =>
      `このイメージファミリーを指定中のエージェント: ${names}`,
    removeAction: "削除する",

    approvalsTitle: "ワークスペースごとの承認",
    approvalsHint:
      "登録だけではワークスペースから利用できません。使用するワークスペースごとに正確なダイジェストを承認してください。",
    approved: "承認済み",
    notApproved: "未承認",
    approve: "ワークスペースに承認",
    withdrawApproval: "承認を取り消す",
    approveTitle: (name, ws) => `${ws} で ${name} を承認`,
    approveDigestNote: (digest) => `ダイジェスト ${digest} を承認します。`,
    approveHighWarning:
      "このイメージには High 以上の検出があります。承認前に以下のすべてのアドバイザリ ID を確認してください。",
    approveBlocked:
      "検査中・期限切れ・ブロック・拒否状態のイメージは承認できません。",
    approveAction: "ダイジェストを承認",

    inspectionTitle: "検査結果と検出項目",
    advisoriesFeed: "脆弱性フィード",
    rulesFeed: "マルウェアルール",
    scanVerdict: "マルウェアスキャン",
    validUntil: "証拠の有効期限",
    downloadSbom: (platform) => `SBOM をダウンロード (${platform})`,
    noFindings: "脆弱性およびポリシー違反は検出されていません。",
    component: "コンポーネント",
    severity: "深刻度",
    findingId: "アドバイザリ / ルール",
    decision: "判定",
    waived: "例外適用",
  },
);
