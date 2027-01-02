import { Link } from "@tanstack/react-router";
import type { EnvironmentPodState, RunEnvironmentStatus } from "../api/types";
import { Disclosure, StateBadge } from "../components/patterns";
import { formatBytes, formatDateTime } from "../format";
import { historyOf } from "../tasks/model";
import { useCopy, useI18n, type StatusTone } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { monitoringCopy, unsavedReasons } from "./copy";

const podTone: Record<EnvironmentPodState, StatusTone> = {
  none: "neutral",
  starting: "brand",
  running: "success",
  idle: "neutral",
  releasing: "warning",
  gone: "neutral",
};

const shortDigest = (digest?: string | null) => {
  if (!digest) return null;
  const raw = digest.startsWith("sha256:") ? digest.slice(7) : digest;
  return `sha256:${raw.slice(0, 12)}`;
};

export const EnvironmentRows = ({
  environments,
}: {
  environments: readonly RunEnvironmentStatus[];
}) => {
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const reasonMap = locale.startsWith("ja")
    ? unsavedReasons.ja
    : unsavedReasons.en;

  return (
    <div className="max-h-96 divide-y overflow-y-auto">
      {environments.map((item) => {
        const {
          run,
          base_image,
          image_replaced_at,
          pod,
          os_packages,
          temporary_disk,
          storage,
          checkpoint,
          save,
          recovery,
        } = item;
        const pkgTotal =
          os_packages.installed + os_packages.upgraded + os_packages.removed;
        const digestShort = shortDigest(base_image?.digest);
        const reasonText =
          save.reason && save.reason in reasonMap
            ? reasonMap[save.reason as keyof typeof reasonMap]
            : undefined;
        const unsavedSince = save.unsaved_since ?? save.since ?? null;
        const showSaveFailure = save.state !== "saved";
        const showUnsavedPending =
          save.state === "saved" && unsavedSince !== null;

        return (
          <div key={run.run_id} className="grid gap-1.5 px-2 py-2.5 text-xs">
            <Link
              {...historyOf(workspace.id, run)}
              className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded px-1 py-0.5 hover:bg-accent"
            >
              <span className="mr-auto truncate font-medium">
                {run.task_title} · {run.agent_id}
              </span>
              {base_image && (
                <code
                  className="max-w-xs truncate text-[11px] text-muted-foreground"
                  title={
                    base_image.digest
                      ? `${base_image.name}@${base_image.digest}`
                      : base_image.name
                  }
                >
                  {base_image.name}
                  {digestShort ? ` (${digestShort})` : ""}
                </code>
              )}
              {base_image?.standing &&
                base_image.standing in copy.imageStandings && (
                  <StateBadge
                    tone={
                      base_image.standing === "retired" ? "warning" : "danger"
                    }
                  >
                    {
                      copy.imageStandings[
                        base_image.standing as keyof typeof copy.imageStandings
                      ]
                    }
                  </StateBadge>
                )}
              {base_image?.grace_until && (
                <span className="tabular text-[11px] text-warning">
                  {copy.imageGraceUntil(
                    formatDateTime(base_image.grace_until, locale),
                  )}
                </span>
              )}
              {image_replaced_at && (
                <span
                  className="text-[11px] text-warning"
                  title={base_image?.replaced_reason ?? undefined}
                >
                  {copy.imageReplaced}
                  {base_image?.replaced_reason
                    ? ` (${base_image.replaced_reason})`
                    : ""}
                </span>
              )}
              {pod.state !== "none" && (
                <StateBadge tone={podTone[pod.state]}>
                  {copy.podStates[pod.state]}
                </StateBadge>
              )}
              {pod.replacements > 0 && (
                <span className="tabular text-muted-foreground">
                  {copy.replacements(pod.replacements)}
                </span>
              )}
              {pod.state === "idle" && pod.idle_until && (
                <span className="tabular text-muted-foreground">
                  {copy.idleUntil(formatDateTime(pod.idle_until, locale))}
                </span>
              )}
              {temporary_disk && (
                <span
                  className="tabular text-muted-foreground"
                  title={
                    temporary_disk.root_bytes > 0
                      ? copy.diskRootNote(
                          formatBytes(temporary_disk.root_bytes, locale),
                        )
                      : undefined
                  }
                >
                  {copy.diskUse}{" "}
                  {formatBytes(temporary_disk.used_bytes, locale)} /{" "}
                  {formatBytes(temporary_disk.limit_bytes, locale)}
                </span>
              )}
              {storage.quota_bytes > 0 && (
                <span className="tabular text-muted-foreground">
                  {copy.storageUse} {formatBytes(storage.used_bytes, locale)} /{" "}
                  {formatBytes(storage.quota_bytes, locale)}
                </span>
              )}
              <span className="tabular text-muted-foreground">
                {copy.saved}{" "}
                {checkpoint
                  ? `${formatDateTime(checkpoint.saved_at, locale)} (${copy.purposes[checkpoint.purpose]})`
                  : "—"}
              </span>
              {recovery.status !== "none" && (
                <span
                  className={
                    recovery.gap ? "text-destructive" : "text-muted-foreground"
                  }
                >
                  {copy.recoveryStatuses[recovery.status]}
                  {recovery.at
                    ? ` (${formatDateTime(recovery.at, locale)})`
                    : ""}
                  {recovery.gap ? ` · ${copy.recoveryGap}` : ""}
                  {recovery.rebuild_needed ? ` · ${copy.rebuildNeeded}` : ""}
                </span>
              )}
            </Link>

            {base_image?.standing === "malware" && (
              <div className="px-1 text-destructive">
                {copy.imageMalwareScratchNote}
              </div>
            )}

            {showSaveFailure && (
              <div className="px-1 text-destructive">
                {reasonText ?? copy.failedSave}{" "}
                {save.state === "unsaved" && unsavedSince
                  ? checkpoint
                    ? copy.unsavedRecoverable(
                        formatDateTime(checkpoint.saved_at, locale),
                        formatDateTime(unsavedSince, locale),
                      )
                    : copy.unsavedSinceOnly(
                        formatDateTime(unsavedSince, locale),
                      )
                  : save.since
                    ? copy.saveRetrying(formatDateTime(save.since, locale))
                    : null}
              </div>
            )}

            {showUnsavedPending && unsavedSince && (
              <div className="px-1 text-warning">
                {copy.unsavedPending}:{" "}
                {checkpoint
                  ? copy.unsavedRecoverable(
                      formatDateTime(checkpoint.saved_at, locale),
                      formatDateTime(unsavedSince, locale),
                    )
                  : copy.unsavedSinceOnly(formatDateTime(unsavedSince, locale))}
              </div>
            )}

            {pkgTotal > 0 && (
              <Disclosure
                className="px-1"
                summary={copy.osPackages(
                  os_packages.installed,
                  os_packages.upgraded,
                  os_packages.removed,
                )}
              >
                <ul className="grid gap-1 text-[11px] text-muted-foreground">
                  {os_packages.recent.map((pkg, idx) => (
                    <li
                      key={`${pkg.manager}-${pkg.name}-${pkg.at}-${idx}`}
                      className="flex flex-wrap items-baseline gap-x-2"
                    >
                      <span className="font-medium text-foreground">
                        {copy.packageChanges[pkg.change]}
                      </span>
                      <code>{pkg.name}</code>
                      <span className="tabular">
                        {pkg.previous && pkg.version
                          ? `${pkg.previous} → ${pkg.version}`
                          : (pkg.version ?? pkg.previous ?? "—")}
                      </span>
                      <span className="text-faint">{pkg.manager}</span>
                      {pkg.source && (
                        <span className="truncate text-faint">
                          {pkg.source}
                        </span>
                      )}
                    </li>
                  ))}
                </ul>
              </Disclosure>
            )}
          </div>
        );
      })}
    </div>
  );
};
