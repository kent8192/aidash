import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  Download,
  FileUp,
  History,
  Plus,
  ShieldCheck,
  Trash2,
} from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type {
  DependencyPolicy,
  DependencyPolicyView,
  DependencySeverity,
  DependencySubject,
  NewPolicyException,
  PackageBan,
  PolicyException,
  PolicyRule,
} from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Check,
  Disclosure,
  EmptyState,
  formClass,
  Group,
  Hint,
  Notice,
  RowList,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { formatDateTime } from "../format";
import { Field, localized, Modal, useCopy, useI18n, type Locale } from "../ui";
import { useTenant } from "./context";
import { useTenantUpdate } from "./use-update";

const copy = localized(
  {
    title: "Dependency policy",
    description:
      "Controls allowed package sources, banned licenses, banned packages, blocked advisories, and inspection before runtime installation. Deployment rules establish the minimum baseline; Tenants may tighten them.",
    auditLink: "View audit log",
    deploymentTitle: "Deployment minimum (read-only)",
    mandatoryBadge: "Mandatory",
    customImagesAllowed: "Custom OCI images enabled by Deployment",
    customImagesDisabled: "Custom OCI images disabled by Deployment",
    noDeploymentRules: "No extra Deployment baseline restrictions configured.",
    tenantTitle: "Tenant rules",
    inspectBeforeInstall:
      "Require inspection before runtime package installation",
    inspectWarning:
      "Enabling this blocks direct opaque CONNECT tunnels from Execution Pods (including git push and direct API calls) unless routed through the inspecting gateway.",
    requireKnownLicenses: "Require known SPDX licenses (block NOASSERTION)",
    allowedSources:
      "Allowed package sources (one https:// origin per line; empty keeps default)",
    bannedLicenses: "Banned SPDX licenses (one per line)",
    blockedAdvisories:
      "Blocked advisory IDs (one per line, e.g. CVE-2025-0001)",
    bannedPackages:
      "Banned packages (one per line: ecosystem:name or ecosystem:name@version)",
    savePolicy: "Save policy",
    tomlTitle: "TOML import & export",
    exportTenant: "Export Tenant TOML",
    exportEffective: "Export effective TOML",
    importToml: "Import TOML",
    importTitle: "Import dependency policy TOML",
    importLabel: "Tenant policy TOML",
    importHint:
      "Replaces the Tenant's policy rules after validation. Deployment mandatory markers cannot be set here.",
    importAction: "Validate & import",
    exceptionsTitle: "Scoped exceptions",
    exceptionsBody:
      "Time-limited waivers (up to 90 days) for non-mandatory rules. Mandatory Deployment rules can only be waived by a Deployment operator.",
    grantException: "Grant exception",
    noExceptions: "No active policy exceptions",
    revoke: "Revoke",
    expiresAt: "Expires",
    approverDeployment: "Deployment operator",
    approverPerson: "Tenant administrator",
    allWorkspaces: "All Workspaces",
    grantTitle: "Grant policy exception",
    ruleKind: "Rule type",
    ruleKinds: {
      license: "Banned license",
      advisory: "Blocked advisory",
      package: "Banned package",
      severity: "High severity",
      sources: "Allowed sources",
      require_known_licenses: "Known licenses",
    },
    ruleValue: "Rule value (license ID, advisory ID, or ecosystem:name)",
    subject: "Artifact subject",
    subjects: {
      official_image: "Official image",
      custom_image: "Custom image",
      agent_plugin: "Agent Plugin",
      runtime_package: "Runtime package",
      marketplace: "Marketplace package",
    } as Record<DependencySubject, string>,
    targetKind: "Target scope",
    targetKinds: {
      digest: "Exact digest (sha256:...)",
      package: "Package (ecosystem:name)",
      source: "Source origin (https://...)",
    },
    targetValue: "Target value",
    workspaceScope: "Workspace scope",
    reason: "Justification",
    days: "Duration (days, 1–90)",
    grantAction: "Grant exception",
    separateApproverTitle: "Custom image approval policy",
    separateApproverLabel:
      "Require a different administrator to approve custom images",
    separateApproverHint:
      "When enabled on a Shared Tenant, the person who registered an image cannot approve its digest for a Workspace.",
  },
  {
    title: "依存関係ポリシー",
    description:
      "許可されたパッケージソース、禁止ライセンス、禁止パッケージ、ブロック対象の脆弱性アドバイザリ、および実行時インストール前検査を管理します。デプロイメント側の最低要件に対してテナント側で制限を強化できます。",
    auditLink: "監査ログを表示",
    deploymentTitle: "デプロイメント最低要件（読み取り専用）",
    mandatoryBadge: "必須",
    customImagesAllowed: "デプロイメント設定: カスタム OCI イメージ利用可",
    customImagesDisabled: "デプロイメント設定: カスタム OCI イメージ無効",
    noDeploymentRules: "デプロイメント側の追加最低要件は設定されていません。",
    tenantTitle: "テナントルール",
    inspectBeforeInstall: "実行時パッケージインストール前の検査を必須にする",
    inspectWarning:
      "有効にすると、検査ゲートウェイを経由しない実行 Pod からの直接の CONNECT トンネル（git push や直接 API 呼び出しを含む）が拒否されます。",
    requireKnownLicenses:
      "既知の SPDX ライセンスを必須にする（NOASSERTION をブロック）",
    allowedSources:
      "許可パッケージソース（1 行に 1 つの https:// オリジン。空欄で既定維持）",
    bannedLicenses: "禁止 SPDX ライセンス（1 行に 1 件）",
    blockedAdvisories:
      "ブロックするアドバイザリ ID（1 行に 1 件、例: CVE-2025-0001）",
    bannedPackages:
      "禁止パッケージ（1 行に 1 件: ecosystem:name または ecosystem:name@version）",
    savePolicy: "ポリシーを保存",
    tomlTitle: "TOML インポート / エクスポート",
    exportTenant: "テナント TOML を出力",
    exportEffective: "実効 TOML を出力",
    importToml: "TOML をインポート",
    importTitle: "依存関係ポリシー TOML のインポート",
    importLabel: "テナントポリシー TOML",
    importHint:
      "検証後にテナントのポリシールールを置き換えます。デプロイメントの mandatory 指定はここでは設定できません。",
    importAction: "検証してインポート",
    exceptionsTitle: "ポリシーの例外",
    exceptionsBody:
      "必須でないルールに対する期限付き例外（最大 90 日）。デプロイメントが必須としたルールは運営者のみ免除できます。",
    grantException: "例外を付与",
    noExceptions: "有効なポリシー例外はありません",
    revoke: "取り消す",
    expiresAt: "有効期限",
    approverDeployment: "デプロイメント運営者",
    approverPerson: "テナント管理者",
    allWorkspaces: "すべてのワークスペース",
    grantTitle: "ポリシーの例外を付与",
    ruleKind: "ルール種別",
    ruleKinds: {
      license: "禁止ライセンス",
      advisory: "ブロック対象アドバイザリ",
      package: "禁止パッケージ",
      severity: "High 脆弱性",
      sources: "許可ソース",
      require_known_licenses: "既知ライセンス必須",
    },
    ruleValue:
      "ルール値（ライセンス ID・アドバイザリ ID・または ecosystem:name）",
    subject: "対象アーティファクト種別",
    subjects: {
      official_image: "公式イメージ",
      custom_image: "カスタムイメージ",
      agent_plugin: "エージェントプラグイン",
      runtime_package: "実行時パッケージ",
      marketplace: "マーケットプレイス",
    } as Record<DependencySubject, string>,
    targetKind: "対象スコープ",
    targetKinds: {
      digest: "ダイジェスト完全一致（sha256:...）",
      package: "パッケージ（ecosystem:name）",
      source: "ソースオリジン（https://...）",
    },
    targetValue: "対象値",
    workspaceScope: "対象ワークスペース",
    reason: "例外の理由",
    days: "有効期間（1〜90 日）",
    grantAction: "例外を付与",
    separateApproverTitle: "カスタムイメージの承認ポリシー",
    separateApproverLabel:
      "カスタムイメージの登録者とは別の管理者による承認を必須にする",
    separateApproverHint:
      "共有テナントで有効にすると、イメージを登録した本人はワークスペースへの承認を行えなくなります。",
  },
);

const splitLines = (raw: string): string[] =>
  raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);

const formatBan = (ban: PackageBan): string => {
  const base = `${ban.ecosystem}:${ban.name}`;
  if (ban.version) return `${base}@${ban.version}`;
  if (ban.semver) return `${base}@${ban.semver}`;
  return base;
};

const parseBans = (raw: string): PackageBan[] =>
  splitLines(raw).map((line) => {
    const [ecoAndName, selector] = line.split("@", 2);
    const [ecosystem, ...rest] = ecoAndName.split(":");
    const name = rest.join(":");
    if (!ecosystem || !name) {
      throw new Error(
        `Invalid package ban "${line}" (expected ecosystem:name)`,
      );
    }
    if (!selector) return { ecosystem, name };
    if (/^[<>=^~]/.test(selector)) return { ecosystem, name, semver: selector };
    return { ecosystem, name, version: selector };
  });

const ruleIdOf = (rule: PolicyRule): string => {
  switch (rule.kind) {
    case "inspect_before_install":
    case "require_known_licenses":
    case "sources":
      return rule.kind;
    case "license":
      return `license:${rule.id}`;
    case "advisory":
      return `advisory:${rule.id}`;
    case "severity":
      return `severity:${rule.severity}`;
    case "package": {
      const sel = rule.version ?? rule.semver;
      return sel
        ? `package:${rule.ecosystem}:${rule.name}@${sel}`
        : `package:${rule.ecosystem}:${rule.name}`;
    }
  }
};

const expiresAfterDays = (days: number): string => {
  const clamped = Math.min(90, Math.max(1, Number(days) || 30));
  return new Date(Date.now() + clamped * 24 * 60 * 60 * 1000).toISOString();
};

const downloadText = (filename: string, content: string) => {
  const blob = new Blob([content], { type: "text/plain;charset=utf-8" });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
};

export const DependencyPolicySection = () => {
  const text = useCopy(copy);
  const { tenant } = useTenant();
  const policyQuery = useQuery(queries.dependencyPolicy(tenant.id));
  const updateTenant = useTenantUpdate(tenant);

  return (
    <Section
      title={text.title}
      description={text.description}
      action={
        <Button asChild variant="outline" size="sm">
          <Link to="/t/$tenant/audit" params={{ tenant: tenant.id }}>
            <History aria-hidden />
            {text.auditLink}
          </Link>
        </Button>
      }
    >
      {tenant.kind === "shared" && tenant.role === "owner" && (
        <div className="rounded-md border border-border p-3">
          <p className="mb-2 text-xs font-medium text-foreground">
            {text.separateApproverTitle}
          </p>
          <Check
            name="separate_image_approver"
            checked={Boolean(tenant.separate_image_approver)}
            disabled={updateTenant.isPending}
            onChange={(event) =>
              updateTenant.mutate({
                separate_image_approver: event.target.checked,
              })
            }
          >
            <span>{text.separateApproverLabel}</span>
          </Check>
          <Hint className="mt-1">{text.separateApproverHint}</Hint>
        </div>
      )}
      <Loaded query={policyQuery}>
        {(view) => (
          <DependencyPolicyEditor
            key={view.revision}
            tenantId={tenant.id}
            view={view}
          />
        )}
      </Loaded>
    </Section>
  );
};

const DependencyPolicyEditor = ({
  tenantId,
  view,
}: {
  tenantId: string;
  view: DependencyPolicyView;
}) => {
  const text = useCopy(copy);
  const { locale } = useI18n();
  const client = useQueryClient();
  const [inspectBeforeInstall, setInspectBeforeInstall] = useState(
    view.tenant.inspect_before_install,
  );
  const [requireKnownLicenses, setRequireKnownLicenses] = useState(
    view.tenant.require_known_licenses,
  );
  const [sourcesText, setSourcesText] = useState(
    (view.tenant.allowed_sources ?? []).join("\n"),
  );
  const [licensesText, setLicensesText] = useState(
    view.tenant.banned_licenses.join("\n"),
  );
  const [advisoriesText, setAdvisoriesText] = useState(
    view.tenant.blocked_advisories.join("\n"),
  );
  const [packagesText, setPackagesText] = useState(
    view.tenant.banned_packages.map(formatBan).join("\n"),
  );
  const [parseError, setParseError] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  const [granting, setGranting] = useState(false);

  const mandatorySet = new Set(view.mandatory);
  const dep = view.deployment;

  const refresh = () =>
    client.invalidateQueries(queries.dependencyPolicy(tenantId));

  const save = useMutation({
    mutationFn: (policy: DependencyPolicy) =>
      api.dependencyPolicy.update(tenantId, {
        expected_revision: view.revision,
        policy,
      }),
    onSuccess: refresh,
  });

  const revoke = useMutation({
    mutationFn: (id: string) =>
      api.dependencyPolicy.revokeException(tenantId, id),
    onSuccess: refresh,
  });

  const handleSave = () => {
    setParseError(null);
    try {
      const sources = splitLines(sourcesText);
      const policy: DependencyPolicy = {
        inspect_before_install: inspectBeforeInstall,
        require_known_licenses: requireKnownLicenses,
        allowed_sources: sources.length > 0 ? sources : null,
        banned_licenses: splitLines(licensesText),
        banned_packages: parseBans(packagesText),
        blocked_advisories: splitLines(advisoriesText),
      };
      save.mutate(policy);
    } catch (err) {
      setParseError(err instanceof Error ? err.message : String(err));
    }
  };

  const handleExport = async (effective: boolean) => {
    const { toml } = await api.dependencyPolicy.exportToml(tenantId, {
      effective,
    });
    downloadText(
      effective ? "dependency-policy-effective.toml" : "dependency-policy.toml",
      toml,
    );
  };

  const depRules: { id: string; label: string }[] = [];
  if (dep.inspect_before_install) {
    depRules.push({
      id: "inspect_before_install",
      label: text.inspectBeforeInstall,
    });
  }
  if (dep.require_known_licenses) {
    depRules.push({
      id: "require_known_licenses",
      label: text.requireKnownLicenses,
    });
  }
  if (dep.allowed_sources) {
    depRules.push({
      id: "sources",
      label: `Sources: ${dep.allowed_sources.join(", ")}`,
    });
  }
  for (const lic of dep.banned_licenses) {
    depRules.push({ id: `license:${lic}`, label: `License: ${lic}` });
  }
  for (const ban of dep.banned_packages) {
    const rule: PolicyRule = {
      kind: "package",
      ecosystem: ban.ecosystem,
      name: ban.name,
      version: ban.version,
      semver: ban.semver,
    };
    depRules.push({ id: ruleIdOf(rule), label: `Package: ${formatBan(ban)}` });
  }
  for (const adv of dep.blocked_advisories) {
    depRules.push({ id: `advisory:${adv}`, label: `Advisory: ${adv}` });
  }

  return (
    <div className="grid gap-5">
      <div className="grid gap-2 rounded-md border border-border bg-muted/20 p-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
            <ShieldCheck aria-hidden className="size-4 text-muted-foreground" />
            {text.deploymentTitle}
          </h3>
          <StateBadge tone={dep.custom_images ? "success" : "neutral"}>
            {dep.custom_images
              ? text.customImagesAllowed
              : text.customImagesDisabled}
          </StateBadge>
        </div>
        {depRules.length === 0 ? (
          <Hint>{text.noDeploymentRules}</Hint>
        ) : (
          <ul className="grid gap-1 text-xs">
            {depRules.map((item) => (
              <li
                key={item.id}
                className="flex flex-wrap items-center gap-2 text-muted-foreground"
              >
                <code className="text-[11px] text-foreground">
                  {item.label}
                </code>
                {mandatorySet.has(item.id) && (
                  <StateBadge tone="danger">{text.mandatoryBadge}</StateBadge>
                )}
              </li>
            ))}
          </ul>
        )}
      </div>

      <form className={formClass} onSubmit={onSubmit(() => handleSave())}>
        <h3 className="text-xs font-semibold text-foreground">
          {text.tenantTitle}
        </h3>
        <Check
          name="inspect_before_install"
          checked={inspectBeforeInstall}
          onChange={(e) => setInspectBeforeInstall(e.target.checked)}
        >
          {text.inspectBeforeInstall}
        </Check>
        {(inspectBeforeInstall || dep.inspect_before_install) && (
          <Notice>{text.inspectWarning}</Notice>
        )}
        <Check
          name="require_known_licenses"
          checked={requireKnownLicenses}
          onChange={(e) => setRequireKnownLicenses(e.target.checked)}
        >
          {text.requireKnownLicenses}
        </Check>
        <Field label={text.allowedSources}>
          <Textarea
            name="allowed_sources"
            rows={2}
            value={sourcesText}
            onChange={(e) => setSourcesText(e.target.value)}
            placeholder="https://pypi.org"
          />
        </Field>
        <Field label={text.bannedLicenses}>
          <Textarea
            name="banned_licenses"
            rows={2}
            value={licensesText}
            onChange={(e) => setLicensesText(e.target.value)}
            placeholder="AGPL-3.0-only"
          />
        </Field>
        <Field label={text.blockedAdvisories}>
          <Textarea
            name="blocked_advisories"
            rows={2}
            value={advisoriesText}
            onChange={(e) => setAdvisoriesText(e.target.value)}
            placeholder="CVE-2025-0001"
          />
        </Field>
        <Field label={text.bannedPackages}>
          <Textarea
            name="banned_packages"
            rows={2}
            value={packagesText}
            onChange={(e) => setPackagesText(e.target.value)}
            placeholder="npm:event-stream@3.3.6"
          />
        </Field>
        {parseError && <p className="text-xs text-destructive">{parseError}</p>}
        <FormFooter
          label={text.savePolicy}
          pending={save.isPending}
          error={save.error}
        />
      </form>

      <Disclosure summary={text.tomlTitle}>
        <div className="flex flex-wrap gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleExport(false)}
          >
            <Download aria-hidden />
            {text.exportTenant}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleExport(true)}
          >
            <Download aria-hidden />
            {text.exportEffective}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setImporting(true)}
          >
            <FileUp aria-hidden />
            {text.importToml}
          </Button>
        </div>
      </Disclosure>

      <div className="grid gap-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 className="text-xs font-semibold text-foreground">
              {text.exceptionsTitle}
            </h3>
            <Hint>{text.exceptionsBody}</Hint>
          </div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setGranting(true)}
          >
            <Plus aria-hidden />
            {text.grantException}
          </Button>
        </div>
        {view.exceptions.length === 0 ? (
          <EmptyState title={text.noExceptions} />
        ) : (
          <RowList>
            {view.exceptions.map((exc) => (
              <ExceptionRow
                key={exc.id}
                exception={exc}
                locale={locale}
                revoking={revoke.isPending}
                onRevoke={() => revoke.mutate(exc.id)}
              />
            ))}
          </RowList>
        )}
      </div>

      {importing && (
        <ImportTomlDialog
          tenantId={tenantId}
          revision={view.revision}
          close={() => setImporting(false)}
          onImported={() => {
            setImporting(false);
            void refresh();
          }}
        />
      )}
      {granting && (
        <GrantExceptionDialog
          tenantId={tenantId}
          close={() => setGranting(false)}
          onGranted={() => {
            setGranting(false);
            void refresh();
          }}
        />
      )}
    </div>
  );
};

const ExceptionRow = ({
  exception,
  locale,
  revoking,
  onRevoke,
}: {
  exception: PolicyException;
  locale: Locale;
  revoking: boolean;
  onRevoke: () => void;
}) => {
  const text = useCopy(copy);
  const { workspaces } = useTenant();
  const wsLabel =
    exception.scope.workspaces && exception.scope.workspaces.length > 0
      ? exception.scope.workspaces
          .map((id) => workspaces.find((w) => w.id === id)?.label ?? id)
          .join(", ")
      : text.allWorkspaces;
  const targetText =
    exception.scope.target.kind === "digest"
      ? exception.scope.target.sha256
      : exception.scope.target.kind === "source"
        ? exception.scope.target.url
        : `${exception.scope.target.ecosystem}:${exception.scope.target.name}${exception.scope.target.version ? `@${exception.scope.target.version}` : ""}`;
  return (
    <div className="flex flex-wrap items-start justify-between gap-3 px-2 py-2.5 text-xs">
      <div className="grid gap-1">
        <div className="flex flex-wrap items-center gap-2">
          <code className="font-medium text-foreground">
            {ruleIdOf(exception.rule)}
          </code>
          <StateBadge tone="neutral">
            {text.subjects[exception.scope.subject]}
          </StateBadge>
          <span className="text-muted-foreground">{wsLabel}</span>
        </div>
        <p className="text-muted-foreground">
          <code>{targetText}</code> — {exception.reason}
        </p>
        <p className="text-[11px] text-faint">
          {exception.approved_by.kind === "deployment"
            ? `${text.approverDeployment} (${exception.approved_by.name})`
            : text.approverPerson}{" "}
          · {text.expiresAt}: {formatDateTime(exception.expires_at, locale)}
        </p>
      </div>
      <Button
        type="button"
        variant="ghost"
        size="sm"
        disabled={revoking}
        onClick={onRevoke}
      >
        <Trash2 aria-hidden />
        {text.revoke}
      </Button>
    </div>
  );
};

const ImportTomlDialog = ({
  tenantId,
  revision,
  close,
  onImported,
}: {
  tenantId: string;
  revision: number;
  close: () => void;
  onImported: () => void;
}) => {
  const text = useCopy(copy);
  const [toml, setToml] = useState("");
  const submit = useMutation({
    mutationFn: () =>
      api.dependencyPolicy.importToml(tenantId, {
        expected_revision: revision,
        toml,
      }),
    onSuccess: onImported,
  });
  return (
    <Modal title={text.importTitle} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => submit.mutate())}>
        <Field label={text.importLabel} hint={text.importHint}>
          <Textarea
            name="toml"
            required
            rows={10}
            value={toml}
            onChange={(e) => setToml(e.target.value)}
            className="font-mono text-xs"
          />
        </Field>
        <FormFooter
          label={text.importAction}
          pending={submit.isPending}
          disabled={!toml.trim()}
          error={submit.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};

const GrantExceptionDialog = ({
  tenantId,
  close,
  onGranted,
}: {
  tenantId: string;
  close: () => void;
  onGranted: () => void;
}) => {
  const text = useCopy(copy);
  const { workspaces } = useTenant();
  const [ruleKind, setRuleKind] =
    useState<keyof typeof text.ruleKinds>("license");
  const [ruleValue, setRuleValue] = useState("");
  const [subject, setSubject] = useState<DependencySubject>("agent_plugin");
  const [targetKind, setTargetKind] = useState<"digest" | "package" | "source">(
    "package",
  );
  const [targetValue, setTargetValue] = useState("");
  const [workspaceId, setWorkspaceId] = useState("");
  const [reason, setReason] = useState("");
  const [days, setDays] = useState(30);
  const [localError, setLocalError] = useState<string | null>(null);

  const submit = useMutation({
    mutationFn: (body: NewPolicyException) =>
      api.dependencyPolicy.grantException(tenantId, body),
    onSuccess: onGranted,
  });

  const handleGrant = () => {
    setLocalError(null);
    try {
      let rule: PolicyRule;
      if (ruleKind === "license") {
        rule = { kind: "license", id: ruleValue.trim() };
      } else if (ruleKind === "advisory") {
        rule = { kind: "advisory", id: ruleValue.trim() };
      } else if (ruleKind === "package") {
        const [ban] = parseBans(ruleValue);
        if (!ban) throw new Error("Package rule required");
        rule = { kind: "package", ...ban };
      } else if (ruleKind === "severity") {
        rule = {
          kind: "severity",
          severity: (ruleValue.trim() || "high") as DependencySeverity,
        };
      } else if (ruleKind === "sources") {
        rule = { kind: "sources" };
      } else {
        rule = { kind: "require_known_licenses" };
      }

      const trimmedTarget = targetValue.trim();
      const target =
        targetKind === "digest"
          ? ({ kind: "digest", sha256: trimmedTarget } as const)
          : targetKind === "source"
            ? ({ kind: "source", url: trimmedTarget } as const)
            : (() => {
                const [ban] = parseBans(trimmedTarget);
                if (!ban) throw new Error("Package target required");
                return {
                  kind: "package" as const,
                  ecosystem: ban.ecosystem,
                  name: ban.name,
                  version: ban.version ?? null,
                };
              })();

      const expiresAt = expiresAfterDays(days);

      submit.mutate({
        rule,
        scope: {
          workspaces: workspaceId ? [workspaceId] : null,
          subject,
          target,
        },
        reason: reason.trim(),
        expires_at: expiresAt,
      });
    } catch (err) {
      setLocalError(err instanceof Error ? err.message : String(err));
    }
  };

  const needsRuleValue =
    ruleKind === "license" || ruleKind === "advisory" || ruleKind === "package";

  return (
    <Modal title={text.grantTitle} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => handleGrant())}>
        <Group legend={text.ruleKind}>
          <div className="grid gap-3 sm:grid-cols-2">
            <Field label={text.ruleKind}>
              <NativeSelect
                name="rule_kind"
                value={ruleKind}
                onChange={(e) =>
                  setRuleKind(e.target.value as keyof typeof text.ruleKinds)
                }
              >
                {(
                  Object.keys(text.ruleKinds) as (keyof typeof text.ruleKinds)[]
                ).map((k) => (
                  <option key={k} value={k}>
                    {text.ruleKinds[k]}
                  </option>
                ))}
              </NativeSelect>
            </Field>
            {needsRuleValue && (
              <Field label={text.ruleValue}>
                <Input
                  name="rule_value"
                  required
                  value={ruleValue}
                  onChange={(e) => setRuleValue(e.target.value)}
                />
              </Field>
            )}
          </div>
        </Group>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={text.subject}>
            <NativeSelect
              name="subject"
              value={subject}
              onChange={(e) => setSubject(e.target.value as DependencySubject)}
            >
              {(Object.keys(text.subjects) as DependencySubject[]).map((s) => (
                <option key={s} value={s}>
                  {text.subjects[s]}
                </option>
              ))}
            </NativeSelect>
          </Field>
          <Field label={text.workspaceScope}>
            <NativeSelect
              name="workspace"
              value={workspaceId}
              onChange={(e) => setWorkspaceId(e.target.value)}
            >
              <option value="">{text.allWorkspaces}</option>
              {workspaces.map((ws) => (
                <option key={ws.id} value={ws.id}>
                  {ws.label}
                </option>
              ))}
            </NativeSelect>
          </Field>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={text.targetKind}>
            <NativeSelect
              name="target_kind"
              value={targetKind}
              onChange={(e) =>
                setTargetKind(e.target.value as "digest" | "package" | "source")
              }
            >
              {(
                Object.keys(text.targetKinds) as (
                  | "digest"
                  | "package"
                  | "source"
                )[]
              ).map((k) => (
                <option key={k} value={k}>
                  {text.targetKinds[k]}
                </option>
              ))}
            </NativeSelect>
          </Field>
          <Field label={text.targetValue}>
            <Input
              name="target_value"
              required
              value={targetValue}
              onChange={(e) => setTargetValue(e.target.value)}
            />
          </Field>
        </div>
        <div className="grid gap-3 sm:grid-cols-[1fr_9rem]">
          <Field label={text.reason}>
            <Input
              name="reason"
              required
              maxLength={1000}
              value={reason}
              onChange={(e) => setReason(e.target.value)}
            />
          </Field>
          <Field label={text.days}>
            <Input
              name="days"
              type="number"
              min={1}
              max={90}
              required
              value={days}
              onChange={(e) => setDays(Number(e.target.value))}
            />
          </Field>
        </div>
        {localError && <p className="text-xs text-destructive">{localError}</p>}
        <FormFooter
          label={text.grantAction}
          pending={submit.isPending}
          disabled={!reason.trim() || !targetValue.trim()}
          error={submit.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
