import { useRef, useState, type ChangeEvent } from "react";
import {
  Boxes,
  ExternalLink,
  Pencil,
  Plus,
  Trash2,
  Upload,
} from "lucide-react";
import {
  Alert,
  Check,
  EmptyState,
  Facts,
  Hint,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "../components/ui/dialog";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { DataFlows } from "../data-flows";
import { cn } from "../lib/utils";
import { useI18n } from "../ui";
import { AppDeclaredEffects } from "./app-effects";
import { tenantAppsCopy } from "./copy";
import {
  isPublishable,
  type AppPlacement,
  type AppVersion,
  type PlacementAuditEntry,
  type TenantAppSummary,
} from "./model";
import {
  PlacementForm,
  type PlacementFormSubmitValues,
} from "./placement-form";
import { PublishDialog, type PublishAppInput } from "./publish";
import { TrialDialog, type OpenTrialInput } from "./trial";

function podTone(status: AppPlacement["pod_status"]) {
  switch (status) {
    case "running":
      return "success" as const;
    case "starting":
    case "draining":
      return "warning" as const;
    case "withdrawn":
    case "failed":
      return "danger" as const;
    default:
      return "neutral" as const;
  }
}

/**
 * Settings -> Apps administration view: installed versions, Serving Version
 * selector (separate from approval), `always_on` priority toggle, withdraw
 * confirmation ("unavailable within 60s, data retained"), and Placements CRUD.
 */
export function TenantAppsAdminPage({
  apps,
  node,
  availableNodes,
  assignableGroups,
  canManageTenantPlacements,
  auditByPlacement = {},
  onSelectServingVersion,
  onToggleAlwaysOn,
  onWithdrawVersion,
  onTryVersion,
  onPublishVersion,
  onCreatePlacement,
  onUpdatePlacement,
  onDeletePlacement,
  onOpenPlacement,
  onInstallFile,
}: {
  apps: readonly TenantAppSummary[];
  node: string;
  availableNodes: readonly string[];
  assignableGroups: readonly string[];
  canManageTenantPlacements: boolean;
  auditByPlacement?: Record<string, readonly PlacementAuditEntry[]>;
  onSelectServingVersion: (appId: string, version: string) => Promise<void>;
  onToggleAlwaysOn: (appId: string, alwaysOn: boolean) => Promise<void>;
  onWithdrawVersion: (
    appId: string,
    version: string,
    reason?: string,
  ) => Promise<void>;
  /** Opens the trial and shows it. */
  onTryVersion: (
    app: TenantAppSummary,
    version: AppVersion,
    input: OpenTrialInput,
  ) => Promise<void>;
  onPublishVersion: (
    appId: string,
    version: string,
    input: PublishAppInput,
  ) => Promise<void>;
  onCreatePlacement: (values: PlacementFormSubmitValues) => Promise<void>;
  onUpdatePlacement: (
    placementId: string,
    values: PlacementFormSubmitValues,
  ) => Promise<void>;
  onDeletePlacement: (placementId: string) => Promise<void>;
  onOpenPlacement: (placement: AppPlacement) => void;
  onInstallFile?: (file: File) => Promise<void>;
}) {
  const { locale, local } = useI18n();
  const copy = tenantAppsCopy[locale];
  const fileInputRef = useRef<HTMLInputElement>(null);

  const [selectedAppId, setSelectedAppId] = useState(apps[0]?.id ?? "");
  const [servingChoice, setServingChoice] = useState<string>("");
  const [busyAction, setBusyAction] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [actionError, setActionError] = useState("");
  const [withdrawTarget, setWithdrawTarget] = useState<AppVersion | null>(null);
  const [withdrawReason, setWithdrawReason] = useState("");
  const [trialTarget, setTrialTarget] = useState<AppVersion | null>(null);
  const [publishTarget, setPublishTarget] = useState<AppVersion | null>(null);
  const [notice, setNotice] = useState("");
  const [placementDialog, setPlacementDialog] = useState<
    | { mode: "closed" }
    | { mode: "create" }
    | { mode: "edit"; placement: AppPlacement }
  >({ mode: "closed" });

  const selectedApp =
    apps.find((app) => app.id === selectedAppId) ?? apps[0] ?? undefined;
  const approvedVersions =
    selectedApp?.versions.filter(
      (version) => version.approved && !version.withdrawn,
    ) ?? [];
  const effectiveServingChoice =
    servingChoice &&
    approvedVersions.some((version) => version.version === servingChoice)
      ? servingChoice
      : (selectedApp?.serving?.version ?? approvedVersions[0]?.version ?? "");

  const podLabel = (status: AppPlacement["pod_status"]) =>
    ({
      stopped: copy.statusStopped,
      starting: copy.statusStarting,
      running: copy.statusRunning,
      draining: copy.statusDraining,
      withdrawn: copy.statusWithdrawn,
      failed: copy.statusFailed,
    })[status];

  const handleInstall = async (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (!file || !onInstallFile) return;
    setInstalling(true);
    setActionError("");
    try {
      await onInstallFile(file);
    } catch (error) {
      setActionError(error instanceof Error ? error.message : String(error));
    } finally {
      setInstalling(false);
    }
  };

  const applyServingVersion = async () => {
    if (!selectedApp || !effectiveServingChoice || busyAction) return;
    setBusyAction(true);
    setActionError("");
    try {
      await onSelectServingVersion(selectedApp.id, effectiveServingChoice);
    } catch (error) {
      setActionError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyAction(false);
    }
  };

  const toggleAlwaysOn = async (checked: boolean) => {
    if (!selectedApp || busyAction) return;
    setBusyAction(true);
    setActionError("");
    try {
      await onToggleAlwaysOn(selectedApp.id, checked);
    } catch (error) {
      setActionError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyAction(false);
    }
  };

  const confirmWithdraw = async () => {
    if (!selectedApp || !withdrawTarget || busyAction) return;
    setBusyAction(true);
    setActionError("");
    try {
      await onWithdrawVersion(
        selectedApp.id,
        withdrawTarget.version,
        withdrawReason,
      );
      setWithdrawTarget(null);
      setWithdrawReason("");
    } catch (error) {
      setActionError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyAction(false);
    }
  };

  const removePlacement = async (placement: AppPlacement) => {
    if (busyAction) return;
    setBusyAction(true);
    setActionError("");
    try {
      await onDeletePlacement(placement.id);
    } catch (error) {
      setActionError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyAction(false);
    }
  };

  return (
    <section
      aria-label={copy.adminTitle}
      className="flex h-full min-h-0 flex-1 flex-col bg-background"
    >
      <ScreenHeader
        title={copy.adminTitle}
        description={copy.adminDescription}
        actions={
          onInstallFile && (
            <>
              <input
                ref={fileInputRef}
                type="file"
                accept=".tar,.tar.gz,.tgz,.zip"
                aria-label={copy.installFromFile}
                tabIndex={-1}
                className="sr-only"
                onChange={(event) => void handleInstall(event)}
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={installing}
                onClick={() => fileInputRef.current?.click()}
              >
                <Upload aria-hidden />
                {installing ? copy.installing : copy.installFromFile}
              </Button>
            </>
          )
        }
      />

      {apps.length === 0 ? (
        <div className="p-6">
          <EmptyState
            icon={<Boxes aria-hidden />}
            title={copy.noInstalledApps}
            action={
              onInstallFile && (
                <Button
                  type="button"
                  size="sm"
                  disabled={installing}
                  onClick={() => fileInputRef.current?.click()}
                >
                  <Upload aria-hidden />
                  {copy.installFromFile}
                </Button>
              )
            }
          />
        </div>
      ) : (
        <div className="flex min-h-0 flex-1 flex-col lg:grid lg:grid-cols-[260px_minmax(0,1fr)] lg:overflow-hidden">
          <nav
            aria-label={copy.installedApps}
            className="shrink-0 overflow-y-auto border-b border-border bg-surface p-2 lg:border-b-0 lg:border-r"
          >
            <ul className="grid gap-1">
              {apps.map((app) => {
                const active = selectedApp?.id === app.id;
                return (
                  <li key={app.id}>
                    <button
                      type="button"
                      aria-current={active ? "page" : undefined}
                      onClick={() => {
                        setSelectedAppId(app.id);
                        setNotice("");
                        setServingChoice("");
                        setActionError("");
                      }}
                      className={cn(
                        "flex w-full flex-col gap-1 rounded-md px-2.5 py-2 text-left transition-colors duration-150",
                        active
                          ? "bg-brand-soft text-foreground"
                          : "text-muted-foreground hover:bg-accent hover:text-foreground",
                      )}
                    >
                      <div className="flex min-w-0 items-center justify-between gap-2">
                        <span className="truncate text-[13px] font-medium text-foreground">
                          {local(app.name) || app.id}
                        </span>
                        <Badge tone="neutral">
                          {app.source === "builtin"
                            ? copy.sourceBuiltin
                            : copy.sourceMarketplace}
                        </Badge>
                      </div>
                      <div className="flex items-center justify-between gap-2 text-[11px] text-faint">
                        <span className="font-mono">
                          {app.serving ? `v${app.serving.version}` : "—"}
                        </span>
                        <span>{app.placements.length}</span>
                      </div>
                    </button>
                  </li>
                );
              })}
            </ul>
          </nav>

          {selectedApp && (
            <MainColumn wide>
              {actionError && <Alert>{actionError}</Alert>}
              {notice && <Notice role="status">{notice}</Notice>}
              {selectedApp.upstream_update && (
                <Notice tone="info">
                  {copy.updateAvailable(
                    selectedApp.upstream_update.app_id,
                    selectedApp.upstream_update.from,
                    selectedApp.upstream_update.latest,
                  )}{" "}
                  {selectedApp.upstream_update.mergeable
                    ? copy.updateMerge
                    : copy.updateNotMergeable}
                </Notice>
              )}

              <Section
                title={local(selectedApp.name) || selectedApp.id}
                description={local(selectedApp.description)}
                action={
                  <div className="flex items-center gap-2">
                    <Badge tone="neutral">
                      {selectedApp.source === "builtin"
                        ? copy.sourceBuiltin
                        : copy.sourceMarketplace}
                    </Badge>
                    {selectedApp.serving && (
                      <StateBadge
                        tone={podTone(selectedApp.serving.pod_status)}
                      >
                        {podLabel(selectedApp.serving.pod_status)}
                      </StateBadge>
                    )}
                  </div>
                }
              >
                <div className="grid gap-4 rounded-md border border-border bg-surface p-4">
                  <div className="grid gap-2">
                    <label
                      htmlFor="tenant-app-serving-version"
                      className="text-xs font-semibold text-foreground"
                    >
                      {copy.servingVersion}
                    </label>
                    {selectedApp.source === "builtin" ? (
                      <Notice tone="info">
                        {copy.servingVersionBuiltinHelp}{" "}
                        {selectedApp.serving && (
                          <span className="font-mono">
                            (v{selectedApp.serving.version})
                          </span>
                        )}
                      </Notice>
                    ) : approvedVersions.length === 0 ? (
                      <Hint>{copy.noApprovedVersions}</Hint>
                    ) : (
                      <div className="flex flex-wrap items-center gap-2">
                        <NativeSelect
                          id="tenant-app-serving-version"
                          wrapperClassName="w-52"
                          value={effectiveServingChoice}
                          disabled={busyAction}
                          onChange={(event) =>
                            setServingChoice(event.target.value)
                          }
                        >
                          {approvedVersions.map((version) => (
                            <option
                              key={version.version}
                              value={version.version}
                            >
                              v{version.version}
                              {selectedApp.serving?.version === version.version
                                ? ` (${copy.serving})`
                                : ""}
                            </option>
                          ))}
                        </NativeSelect>
                        <Button
                          type="button"
                          size="sm"
                          disabled={
                            busyAction ||
                            !effectiveServingChoice ||
                            effectiveServingChoice ===
                              selectedApp.serving?.version
                          }
                          onClick={() => void applyServingVersion()}
                        >
                          {copy.applyServingVersion}
                        </Button>
                      </div>
                    )}
                    {selectedApp.source === "marketplace" && (
                      <Hint>{copy.servingVersionHelp}</Hint>
                    )}
                  </div>

                  <div className="border-t border-border pt-3">
                    <Check
                      checked={selectedApp.serving?.always_on ?? false}
                      disabled={busyAction || !selectedApp.serving}
                      onChange={(event) =>
                        void toggleAlwaysOn(event.target.checked)
                      }
                    >
                      <span className="font-medium text-foreground">
                        {copy.alwaysOn}
                      </span>
                    </Check>
                    <Hint className="mt-1 pl-5">{copy.alwaysOnHelp}</Hint>
                  </div>
                </div>
              </Section>

              <Section
                title={copy.placements}
                action={
                  <Button
                    type="button"
                    size="sm"
                    onClick={() => setPlacementDialog({ mode: "create" })}
                  >
                    <Plus aria-hidden />
                    {copy.newPlacement}
                  </Button>
                }
              >
                {selectedApp.placements.length === 0 ? (
                  <EmptyState title={copy.noPlacements} />
                ) : (
                  <RowList>
                    {selectedApp.placements.map((placement) => (
                      <div
                        key={placement.id}
                        className="grid gap-3 py-3 sm:flex sm:items-start sm:justify-between"
                      >
                        <div className="grid min-w-0 gap-2">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="text-[13px] font-semibold text-foreground">
                              {placement.name}
                            </span>
                            <Badge tone="neutral">
                              {placement.scope === "tenant"
                                ? copy.scopeTenant
                                : `${copy.scopeNode}: ${placement.node ?? ""}`}
                            </Badge>
                            <StateBadge tone={podTone(placement.pod_status)}>
                              {podLabel(placement.pod_status)}
                            </StateBadge>
                          </div>
                          <Facts
                            items={[
                              [copy.origin, placement.origin, true],
                              [copy.revision, `r${placement.revision}`, true],
                            ]}
                          />
                        </div>
                        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            onClick={() => onOpenPlacement(placement)}
                          >
                            <ExternalLink aria-hidden />
                            {copy.open}
                          </Button>
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            onClick={() =>
                              setPlacementDialog({ mode: "edit", placement })
                            }
                          >
                            <Pencil aria-hidden />
                            {copy.editPlacement}
                          </Button>
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            disabled={busyAction}
                            aria-label={`${copy.deletePlacement}: ${placement.name}`}
                            onClick={() => void removePlacement(placement)}
                          >
                            <Trash2 aria-hidden />
                          </Button>
                        </div>
                      </div>
                    ))}
                  </RowList>
                )}
              </Section>

              <Section title={copy.versions}>
                <div className="grid gap-3">
                  {selectedApp.versions.map((version) => {
                    const isServing =
                      selectedApp.serving?.version === version.version;
                    return (
                      <article
                        key={version.version}
                        className="grid gap-3 rounded-md border border-border bg-surface p-4"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-mono text-sm font-semibold text-foreground">
                              v{version.version}
                            </span>
                            {isServing && (
                              <Badge tone="brand">{copy.serving}</Badge>
                            )}
                            {version.withdrawn ? (
                              <Badge tone="danger">{copy.withdrawn}</Badge>
                            ) : version.approved ? (
                              <Badge tone="success">{copy.approved}</Badge>
                            ) : (
                              <Badge tone="warning">
                                {copy.pendingApproval}
                              </Badge>
                            )}
                          </div>
                          {selectedApp.source === "marketplace" &&
                            !version.withdrawn && (
                              <div className="flex items-center gap-1.5">
                                {!isServing && (
                                  <Button
                                    type="button"
                                    variant="outline"
                                    size="sm"
                                    aria-label={`${copy.trial}: v${version.version}`}
                                    disabled={busyAction}
                                    onClick={() => setTrialTarget(version)}
                                  >
                                    {copy.trial}
                                  </Button>
                                )}
                                {isPublishable(selectedApp, version) && (
                                  <Button
                                    type="button"
                                    variant="outline"
                                    size="sm"
                                    aria-label={`${copy.publish}: v${version.version}`}
                                    disabled={busyAction}
                                    onClick={() => {
                                      setNotice("");
                                      setPublishTarget(version);
                                    }}
                                  >
                                    {copy.publish}
                                  </Button>
                                )}
                                {version.approved && (
                                  <Button
                                    type="button"
                                    variant="destructive"
                                    size="sm"
                                    disabled={busyAction}
                                    onClick={() => {
                                      setWithdrawReason("");
                                      setWithdrawTarget(version);
                                    }}
                                  >
                                    {copy.withdraw}
                                  </Button>
                                )}
                              </div>
                            )}
                        </div>
                        {(version.listing || version.customized_from) && (
                          <Facts
                            items={[
                              ...(version.listing
                                ? [
                                    [
                                      copy.fromListing,
                                      `${version.listing.package_id}@${version.listing.version} (${version.listing.owner_tenant})`,
                                      true,
                                    ] as const,
                                  ]
                                : []),
                              ...(version.customized_from
                                ? [
                                    [
                                      copy.customizedFrom,
                                      version.customized_from,
                                      true,
                                    ] as const,
                                  ]
                                : []),
                            ]}
                          />
                        )}
                        <AppDeclaredEffects
                          appId={selectedApp.id}
                          declaredEffects={version.declared_effects}
                          bundledTools={version.bundled_tools}
                          compact
                        />
                        {version.approved &&
                          !version.withdrawn &&
                          version.bundled_tools
                            .filter((tool) => tool.data_flows?.length)
                            .map((tool) => (
                              <DataFlows
                                key={tool.name}
                                toolId={`${selectedApp.id}.${tool.name}`}
                                version={version.version}
                              />
                            ))}
                      </article>
                    );
                  })}
                </div>
              </Section>
            </MainColumn>
          )}
        </div>
      )}

      {selectedApp && trialTarget && (
        <TrialDialog
          app={selectedApp}
          version={trialTarget}
          node={node}
          open={(input) => onTryVersion(selectedApp, trialTarget, input)}
          onClose={() => setTrialTarget(null)}
        />
      )}

      {selectedApp && publishTarget && (
        <PublishDialog
          version={publishTarget}
          publish={async (input) => {
            await onPublishVersion(
              selectedApp.id,
              publishTarget.version,
              input,
            );
            setPublishTarget(null);
            setNotice(copy.published);
          }}
          onClose={() => setPublishTarget(null)}
        />
      )}

      <Dialog
        open={withdrawTarget !== null}
        onOpenChange={(open) => {
          if (!open) setWithdrawTarget(null);
        }}
      >
        <DialogContent closeLabel={copy.close}>
          <DialogHeader>
            <DialogTitle>{copy.withdrawTitle}</DialogTitle>
            <DialogDescription>
              <span className="font-mono">
                {selectedApp?.id}@{withdrawTarget?.version}
              </span>
            </DialogDescription>
          </DialogHeader>
          {withdrawTarget && (
            <div className="grid gap-3">
              <Notice tone="warning">{copy.withdrawBody}</Notice>
              <div className="grid gap-1.5">
                <label
                  htmlFor="withdraw-reason-input"
                  className="text-xs font-medium text-muted-foreground"
                >
                  {copy.withdrawReason}
                </label>
                <Input
                  id="withdraw-reason-input"
                  value={withdrawReason}
                  disabled={busyAction}
                  onChange={(event) => setWithdrawReason(event.target.value)}
                />
              </div>
            </div>
          )}
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={busyAction}
              onClick={() => setWithdrawTarget(null)}
            >
              {copy.cancel}
            </Button>
            <Button
              type="button"
              variant="destructive"
              size="sm"
              disabled={busyAction}
              onClick={() => void confirmWithdraw()}
            >
              {copy.confirmWithdraw}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog
        open={placementDialog.mode !== "closed"}
        onOpenChange={(open) => {
          if (!open) setPlacementDialog({ mode: "closed" });
        }}
      >
        <DialogContent className="max-w-2xl" closeLabel={copy.close}>
          <DialogHeader>
            <DialogTitle>
              {placementDialog.mode === "edit"
                ? copy.editPlacement
                : copy.newPlacement}
            </DialogTitle>
          </DialogHeader>
          {placementDialog.mode !== "closed" && (
            <PlacementForm
              apps={apps}
              initialAppId={selectedApp?.id}
              placement={
                placementDialog.mode === "edit"
                  ? placementDialog.placement
                  : undefined
              }
              node={node}
              availableNodes={availableNodes}
              assignableGroups={assignableGroups}
              canManageTenantPlacements={canManageTenantPlacements}
              auditEntries={
                placementDialog.mode === "edit"
                  ? (auditByPlacement[placementDialog.placement.id] ?? [])
                  : []
              }
              onCancel={() => setPlacementDialog({ mode: "closed" })}
              onSubmit={async (values) => {
                if (placementDialog.mode === "edit") {
                  await onUpdatePlacement(placementDialog.placement.id, values);
                } else {
                  await onCreatePlacement(values);
                }
                setPlacementDialog({ mode: "closed" });
              }}
            />
          )}
        </DialogContent>
      </Dialog>
    </section>
  );
}
