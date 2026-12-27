import { useId, useState, type FormEvent } from "react";
import {
  Alert,
  Hint,
  Notice,
  Pre,
  Disclosure,
  formClass,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "../components/ui/dialog";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import type { Theme } from "../theme";
import { ApiError } from "../transport";
import { useI18n } from "../ui";
import { tenantAppsCopy } from "./copy";
import { TenantAppHost } from "./host";
import {
  normalizeAppSubPath,
  parseSettingsValidationErrors,
  type AppPlacement,
  type AppVersion,
  type BridgeRouteMessage,
  type TenantAppSummary,
} from "./model";

export type OpenTrialInput = {
  placement_id?: string;
  node?: string;
  settings: Record<string, unknown>;
};

const message = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

/** Asks where a version that is not in service is to be tried. */
export function TrialDialog({
  app,
  version,
  node,
  open,
  onClose,
}: {
  app: TenantAppSummary;
  version: AppVersion;
  node: string;
  open: (input: OpenTrialInput) => Promise<void>;
  onClose: () => void;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const id = useId();
  const [place, setPlace] = useState(app.placements[0]?.id ?? "");
  const settingsOf = (placement: string) =>
    JSON.stringify(
      app.placements.find((value) => value.id === placement)?.settings ?? {},
      null,
      2,
    );
  const [settings, setSettings] = useState(() => settingsOf(place));
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState<string[]>([]);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (busy) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(settings);
    } catch {
      setErrors([copy.settingsParseError]);
      return;
    }
    setBusy(true);
    setErrors([]);
    try {
      await open({
        ...(place ? { placement_id: place } : { node }),
        settings: parsed as Record<string, unknown>,
      });
    } catch (error) {
      const invalid =
        error instanceof ApiError
          ? parseSettingsValidationErrors(error.detail)
          : [];
      setErrors(
        invalid.length
          ? invalid.map((value) => `${value.path}: ${value.message}`)
          : [message(error)],
      );
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(shown) => !shown && onClose()}>
      <DialogContent closeLabel={copy.close}>
        <DialogHeader>
          <DialogTitle>{copy.trialTitle}</DialogTitle>
          <DialogDescription>
            <span className="font-mono">
              {app.id}@{version.version}
            </span>
          </DialogDescription>
        </DialogHeader>
        <form className={formClass} onSubmit={(event) => void submit(event)}>
          <Notice tone="info">{copy.trialHelp}</Notice>
          <div className="grid gap-1.5">
            <label
              htmlFor={`${id}-place`}
              className="text-xs font-medium text-muted-foreground"
            >
              {copy.trialPlace}
            </label>
            <NativeSelect
              id={`${id}-place`}
              value={place}
              disabled={busy}
              onChange={(event) => {
                setPlace(event.target.value);
                setSettings(settingsOf(event.target.value));
              }}
            >
              {app.placements.map((placement) => (
                <option key={placement.id} value={placement.id}>
                  {placement.name}
                </option>
              ))}
              {node && (
                <option value="">
                  {copy.scopeNode}: {node}
                </option>
              )}
            </NativeSelect>
          </div>
          <div className="grid gap-1.5">
            <label
              htmlFor={`${id}-settings`}
              className="text-xs font-medium text-muted-foreground"
            >
              {copy.settingsJson}
            </label>
            <Textarea
              id={`${id}-settings`}
              value={settings}
              disabled={busy}
              spellCheck={false}
              onChange={(event) => setSettings(event.target.value)}
              className="min-h-28 font-mono text-xs"
            />
            <Hint>{copy.trialSettingsHelp}</Hint>
            {version.settings_schema && (
              <Disclosure summary={copy.settingsSchema}>
                <Pre>{JSON.stringify(version.settings_schema, null, 2)}</Pre>
              </Disclosure>
            )}
          </div>
          {errors.length > 0 && <Alert>{errors.join("\n")}</Alert>}
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={onClose}
            >
              {copy.cancel}
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={busy || (!place && !node)}
            >
              {copy.trialOpen}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/** A version shown read-only, with the button that puts it into service. */
export function AppTrial({
  placement,
  approved,
  node,
  theme,
  serve,
  onOpenTarget,
  onClose,
}: {
  /** What opening the trial answered: a place only this person sees. */
  placement: AppPlacement;
  approved: boolean;
  node: string;
  theme: Theme;
  serve: () => Promise<void>;
  onOpenTarget: (message: BridgeRouteMessage) => void;
  onClose: () => void;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const [subPath, setSubPath] = useState("/");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const putIntoService = async () => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await serve();
    } catch (reason) {
      setError(message(reason));
      setBusy(false);
    }
  };
  return (
    <div className="flex h-full min-h-0 flex-1 flex-col bg-background">
      <div className="shrink-0 border-b border-border px-3 py-2 md:px-4">
        <Notice tone="info">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="grid gap-0.5">
              <strong className="font-semibold">{copy.trialBanner}</strong>
              <span>{approved ? copy.trialHelp : copy.trialNotApproved}</span>
            </div>
            <Button
              type="button"
              size="sm"
              disabled={busy || !approved}
              onClick={() => void putIntoService()}
            >
              {copy.trialServe}
            </Button>
          </div>
        </Notice>
        {error && <Alert>{error}</Alert>}
      </div>
      <TenantAppHost
        placement={placement}
        node={placement.node ?? node}
        subPath={subPath}
        theme={theme}
        locale={locale}
        readOnly
        onNavigate={(path) => setSubPath(normalizeAppSubPath(path) ?? "/")}
        onOpenTarget={onOpenTarget}
        onBack={onClose}
      />
    </div>
  );
}
