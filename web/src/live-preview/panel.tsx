import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { statusOf } from "../api/errors";
import { queries } from "../api/queries";
import type { LivePreview } from "../api/types";
import { ConfirmDialog } from "../components/form";
import { Facts, Hint, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import { useNow } from "../use-now";
import { useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import {
  formatDuration,
  livePreviewIsActive,
  livePreviewIsViewable,
  livePreviewState,
  livePreviewStateKey,
  livePreviewStopReasonKey,
  livePreviewTone,
  mayStopLivePreview,
  remainingSeconds,
} from "./model";
import { LivePreviewPane } from "./pane";

/** One Run's Live preview; shows nothing while the Run has none. */
export const LivePreviewPanel = ({ run }: { run: string }) => {
  const { t } = useI18n();
  const { workspace } = useWorkspace();
  const client = useQueryClient();
  const query = useQuery(queries.livePreview(workspace.id, run));
  const [viewing, setViewing] = useState(false);
  const [stopping, setStopping] = useState(false);
  const stop = useMutation({
    mutationFn: () => api.livePreview.stop(run),
    onSuccess: async () => {
      setStopping(false);
      await client.invalidateQueries(queries.livePreview(workspace.id, run));
    },
  });
  const preview = query.data?.live_preview;
  if (!preview || statusOf(query.error) === 404) return null;
  const state = livePreviewState(preview.state);
  return (
    <section
      aria-label={t("livePreviewTitle")}
      className="grid min-w-0 gap-2.5 rounded-md border border-border bg-surface p-3"
    >
      <div className="flex flex-wrap items-center gap-2">
        <h4 className="text-xs font-semibold">{t("livePreviewTitle")}</h4>
        <StateBadge tone={livePreviewTone[state]}>
          {t(livePreviewStateKey(state))}
        </StateBadge>
        <span className="ml-auto flex flex-wrap gap-2">
          {livePreviewIsViewable(state) && (
            <Button
              variant="outline"
              size="sm"
              type="button"
              onClick={() => setViewing(true)}
            >
              {t("livePreviewView")}
            </Button>
          )}
          {mayStopLivePreview(query.data?.may_stop === true, state) && (
            <Button
              variant="ghost"
              size="sm"
              type="button"
              onClick={() => setStopping(true)}
            >
              {t("livePreviewStop")}
            </Button>
          )}
        </span>
      </div>
      {query.isError && <Hint>{t("livePreviewStatusUnavailable")}</Hint>}
      {state === "stopped" && (
        <Hint>{t(livePreviewStopReasonKey(preview.stop_reason))}</Hint>
      )}
      {state === "stale" && <Hint>{t("livePreviewStaleHelp")}</Hint>}
      {livePreviewIsActive(state) && <Limits preview={preview} />}
      {viewing && (
        <LivePreviewPane
          run={run}
          livePreview={preview.id}
          onClose={() => setViewing(false)}
        />
      )}
      {stopping && (
        <ConfirmDialog
          title={t("livePreviewStopConfirm")}
          label={t("livePreviewStop")}
          pending={stop.isPending}
          error={stop.error}
          confirm={() => stop.mutate()}
          close={() => setStopping(false)}
        >
          <p>{t("livePreviewStopBody")}</p>
        </ConfirmDialog>
      )}
    </section>
  );
};

const Limits = ({ preview }: { preview: LivePreview }) => {
  const { t } = useI18n();
  const now = useNow(1_000);
  return (
    <Facts
      items={[
        [
          t("livePreviewRemaining"),
          formatDuration(remainingSeconds(preview.expires_at, now)),
          true,
        ],
        [
          t("livePreviewLimitsLabel"),
          `${formatDuration(preview.idle_seconds)} / ${formatDuration(preview.absolute_seconds)}`,
          true,
        ],
      ]}
    />
  );
};
