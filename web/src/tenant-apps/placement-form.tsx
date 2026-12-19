import { useId, useState, type FormEvent } from "react";
import {
  Alert,
  Disclosure,
  GroupChoice,
  Hint,
  HistoryRow,
  Notice,
  Pre,
  formClass,
  pairClass,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { ApiError } from "../transport";
import { useI18n } from "../ui";
import { tenantAppsCopy } from "./copy";
import {
  parseSettingsValidationErrors,
  type AppPlacement,
  type PlacementAuditEntry,
  type PlacementScope,
  type SettingsValidationError,
  type TenantAppSummary,
  type ViewerRestriction,
} from "./model";

export type PlacementFormSubmitValues = {
  app_id: string;
  scope: PlacementScope;
  node?: string | null;
  allowed_nodes: string[];
  name: string;
  settings: Record<string, unknown>;
  viewer_restriction: ViewerRestriction | null;
  expected_revision?: number;
};

function checkSchemaObject(
  value: unknown,
  schema: Record<string, unknown> | null | undefined,
): SettingsValidationError[] {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return [{ path: "/", message: "Settings must be a JSON object." }];
  }
  if (!schema) return [];
  const errors: SettingsValidationError[] = [];
  const record = value as Record<string, unknown>;
  const required = Array.isArray(schema.required) ? schema.required : [];
  for (const field of required) {
    if (typeof field === "string" && !(field in record)) {
      errors.push({
        path: `/${field}`,
        message: `Missing required field "${field}".`,
      });
    }
  }
  return errors;
}

/**
 * Create/edit form for an App Placement with JSON Schema settings editor,
 * structured validation error display, viewer narrowing, allowed Nodes
 * (for Tenant Placements), and audit history.
 */
export function PlacementForm({
  apps,
  initialAppId,
  placement,
  node,
  availableNodes,
  assignableGroups,
  canManageTenantPlacements,
  auditEntries = [],
  onSubmit,
  onCancel,
}: {
  apps: readonly TenantAppSummary[];
  initialAppId?: string;
  placement?: AppPlacement;
  node: string;
  availableNodes: readonly string[];
  assignableGroups: readonly string[];
  canManageTenantPlacements: boolean;
  auditEntries?: readonly PlacementAuditEntry[];
  onSubmit: (values: PlacementFormSubmitValues) => Promise<void>;
  onCancel: () => void;
}) {
  const { locale, local } = useI18n();
  const copy = tenantAppsCopy[locale];
  const formId = useId();

  const [appId, setAppId] = useState(
    placement?.app_id ?? initialAppId ?? apps[0]?.id ?? "",
  );
  const [scope, setScope] = useState<PlacementScope>(
    placement?.scope ?? "node",
  );
  const [name, setName] = useState(placement?.name ?? "");
  const [allowedNodes, setAllowedNodes] = useState<string[]>(
    placement?.allowed_nodes ?? [],
  );
  const [subjects, setSubjects] = useState(
    placement?.viewer_restriction?.subjects.join(", ") ?? "",
  );
  const [groups, setGroups] = useState<string[]>(
    placement?.viewer_restriction?.groups ?? [],
  );
  const [settingsText, setSettingsText] = useState(() =>
    JSON.stringify(placement?.settings ?? {}, null, 2),
  );
  const [validationErrors, setValidationErrors] = useState<
    SettingsValidationError[]
  >([]);
  const [submitError, setSubmitError] = useState("");
  const [busy, setBusy] = useState(false);

  const selectedApp = apps.find((app) => app.id === appId);
  const servingVersion = selectedApp?.versions.find(
    (version) => version.version === selectedApp.serving?.version,
  );
  const schema =
    servingVersion?.settings_schema ??
    selectedApp?.versions[0]?.settings_schema ??
    null;

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (busy || !appId || !name.trim()) return;

    let parsed: unknown;
    try {
      parsed = JSON.parse(settingsText);
    } catch (error) {
      setValidationErrors([
        {
          path: "/",
          message:
            error instanceof Error
              ? `${copy.settingsParseError} (${error.message})`
              : copy.settingsParseError,
        },
      ]);
      return;
    }

    const clientErrors = checkSchemaObject(parsed, schema);
    if (clientErrors.length > 0) {
      setValidationErrors(clientErrors);
      return;
    }

    setValidationErrors([]);
    setSubmitError("");
    setBusy(true);

    const parsedSubjects = subjects
      .split(",")
      .map((entry) => entry.trim())
      .filter(Boolean);
    const viewerRestriction: ViewerRestriction | null =
      parsedSubjects.length === 0 && groups.length === 0
        ? null
        : { subjects: parsedSubjects, groups };

    try {
      await onSubmit({
        app_id: appId,
        scope,
        node: scope === "node" ? (placement?.node ?? node) : null,
        allowed_nodes: scope === "tenant" ? allowedNodes : [],
        name: name.trim(),
        settings: parsed as Record<string, unknown>,
        viewer_restriction: viewerRestriction,
        expected_revision: placement?.revision,
      });
    } catch (error) {
      if (error instanceof ApiError) {
        const structured = parseSettingsValidationErrors(error.detail);
        if (structured.length > 0) {
          setValidationErrors(structured);
        } else {
          setSubmitError(error.message);
        }
      } else {
        setSubmitError(error instanceof Error ? error.message : String(error));
      }
    } finally {
      setBusy(false);
    }
  };

  return (
    <form className={formClass} onSubmit={(event) => void handleSubmit(event)}>
      <div className={pairClass}>
        <div className="grid gap-1.5">
          <label
            htmlFor={`${formId}-app`}
            className="text-xs font-medium text-muted-foreground"
          >
            {copy.placementApp}
          </label>
          <NativeSelect
            id={`${formId}-app`}
            value={appId}
            disabled={busy || placement !== undefined}
            onChange={(event) => setAppId(event.target.value)}
          >
            {apps.map((app) => (
              <option key={app.id} value={app.id}>
                {local(app.name) || app.id}
              </option>
            ))}
          </NativeSelect>
        </div>

        <div className="grid gap-1.5">
          <label
            htmlFor={`${formId}-scope`}
            className="text-xs font-medium text-muted-foreground"
          >
            {copy.placementScope}
          </label>
          <NativeSelect
            id={`${formId}-scope`}
            value={scope}
            disabled={
              busy || placement !== undefined || !canManageTenantPlacements
            }
            onChange={(event) => setScope(event.target.value as PlacementScope)}
          >
            <option value="node">{copy.scopeNode}</option>
            {canManageTenantPlacements && (
              <option value="tenant">{copy.scopeTenant}</option>
            )}
          </NativeSelect>
        </div>
      </div>

      <div className="grid gap-1.5">
        <label
          htmlFor={`${formId}-name`}
          className="text-xs font-medium text-muted-foreground"
        >
          {copy.placementName}
        </label>
        <Input
          id={`${formId}-name`}
          required
          value={name}
          disabled={busy}
          onChange={(event) => setName(event.target.value)}
          placeholder="Invoice review queue"
        />
      </div>

      {scope === "tenant" && availableNodes.length > 0 && (
        <div
          className="grid gap-1.5"
          role="group"
          aria-label={copy.allowedNodes}
        >
          <span className="text-xs font-medium text-muted-foreground">
            {copy.allowedNodes}
          </span>
          <GroupChoice
            groups={[...availableNodes]}
            selected={allowedNodes}
            disabled={busy}
            change={setAllowedNodes}
          />
          <Hint>{copy.allowedNodesHelp}</Hint>
        </div>
      )}

      <div className="grid gap-2 rounded-md border border-border bg-surface p-3">
        <span className="text-xs font-semibold text-foreground">
          {copy.viewerNarrowing}
        </span>
        <div className="grid gap-1.5">
          <label
            htmlFor={`${formId}-subjects`}
            className="text-xs font-medium text-muted-foreground"
          >
            {copy.viewerSubjects}
          </label>
          <Input
            id={`${formId}-subjects`}
            value={subjects}
            disabled={busy}
            onChange={(event) => setSubjects(event.target.value)}
            placeholder="alice, bob"
            className="font-mono text-xs"
          />
        </div>
        {assignableGroups.length > 0 && (
          <div
            className="grid gap-1.5"
            role="group"
            aria-label={copy.viewerGroups}
          >
            <span className="text-xs font-medium text-muted-foreground">
              {copy.viewerGroups}
            </span>
            <GroupChoice
              groups={[...assignableGroups]}
              selected={groups}
              disabled={busy}
              change={setGroups}
            />
          </div>
        )}
        <Hint>{copy.viewerNarrowingHelp}</Hint>
      </div>

      <div className="grid gap-1.5">
        <label
          htmlFor={`${formId}-settings`}
          className="text-xs font-medium text-muted-foreground"
        >
          {copy.settingsJson}
        </label>
        <Textarea
          id={`${formId}-settings`}
          value={settingsText}
          disabled={busy}
          spellCheck={false}
          aria-invalid={validationErrors.length > 0 || undefined}
          onChange={(event) => setSettingsText(event.target.value)}
          className="min-h-36 font-mono text-xs"
        />
        <Notice tone="info">{copy.settingsHelp}</Notice>
        {schema && (
          <Disclosure summary={copy.settingsSchema}>
            <Pre>{JSON.stringify(schema, null, 2)}</Pre>
          </Disclosure>
        )}
      </div>

      {validationErrors.length > 0 && (
        <Alert>
          <div className="grid gap-1">
            <strong className="font-semibold">
              {copy.settingsValidationErrors}
            </strong>
            <ul className="list-disc pl-4">
              {validationErrors.map((err, index) => (
                <li key={`${err.path}-${index}`}>
                  <span className="font-mono">{err.path}</span>: {err.message}
                </li>
              ))}
            </ul>
          </div>
        </Alert>
      )}

      {submitError && <Alert>{submitError}</Alert>}

      {placement && (
        <Disclosure summary={copy.auditHistory}>
          {auditEntries.length === 0 ? (
            <Hint>{copy.noAuditHistory}</Hint>
          ) : (
            <div className="divide-y divide-border border-y border-border">
              {auditEntries.map((entry) => (
                <HistoryRow
                  key={entry.id}
                  summary={
                    <span>
                      <span className="font-mono text-[11px] text-muted-foreground">
                        {entry.actor}
                      </span>{" "}
                      — {entry.summary}
                    </span>
                  }
                  time={entry.changed_at}
                >
                  <Hint>
                    {entry.settings_changed ? "settings" : ""}
                    {entry.settings_changed && entry.restriction_changed
                      ? ", "
                      : ""}
                    {entry.restriction_changed ? "viewers" : ""}
                  </Hint>
                </HistoryRow>
              ))}
            </div>
          )}
        </Disclosure>
      )}

      <div className="flex flex-wrap items-center justify-end gap-2 pt-2">
        <Button
          type="button"
          variant="ghost"
          size="sm"
          disabled={busy}
          onClick={onCancel}
        >
          {copy.cancel}
        </Button>
        <Button
          type="submit"
          size="sm"
          disabled={busy || !appId || !name.trim()}
        >
          {busy ? copy.saving : placement ? copy.save : copy.create}
        </Button>
      </div>
    </form>
  );
}
