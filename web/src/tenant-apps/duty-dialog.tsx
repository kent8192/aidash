import { useContext, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Alert, Hint, Loading } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "../components/ui/dialog";
import { useDutyStaffing } from "../duty-staffing";
import { DisplayState } from "../record-view";
import { ApiError } from "../transport";
import { useI18n } from "../ui";
import { createAppDuty, draftAppDuty } from "./api";
import { tenantAppsCopy } from "./copy";
import { whenLines, type DutyDraftRequest } from "./duty-draft";

function reasonOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * What an app's "set this up" opens: the Duty its template makes, in words,
 * and the Agent that carries it out. The app only fills in blanks; the person
 * reads the result and creates the Duty and its triggers as themselves.
 */
export function AppDutyDialog({
  placementId,
  request,
  onClose,
  onCreated,
}: {
  placementId: string;
  request: DutyDraftRequest;
  onClose: () => void;
  onCreated: (dutyId: string) => void;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const client = useQueryClient();
  const access = useContext(DisplayState)?.access;
  const draft = useQuery({
    queryKey: ["app-duty-draft", placementId, request],
    queryFn: () => draftAppDuty(placementId, request),
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
  });
  const staffing = useDutyStaffing({
    tenant: access?.kind === "subject" ? access.tenant : "",
    node: request.node,
    open: true,
  });
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  async function create() {
    const agent = staffing.agent;
    const shown = draft.data;
    if (busy || !shown || !agent || !staffing.ready) return;
    setBusy(true);
    setError("");
    try {
      const created = await staffing.run((fields) =>
        createAppDuty(placementId, {
          draft: request,
          template_version: shown.template_version,
          agent,
          ...fields,
        }),
      );
      await client.invalidateQueries({ queryKey: ["duties"] });
      onCreated(created.duty_id);
    } catch (reason) {
      if (
        reason instanceof ApiError &&
        reason.detail?.code === "DUTY_TEMPLATE_CHANGED"
      ) {
        await draft.refetch();
        setError(copy.dutyChanged);
      } else {
        setError(reasonOf(reason));
      }
    } finally {
      setBusy(false);
    }
  }

  const when = draft.data ? whenLines(draft.data, locale === "ja-JP") : [];
  return (
    <Dialog
      open
      onOpenChange={(next) => {
        if (!next && !busy) onClose();
      }}
    >
      <DialogContent className="max-w-xl" closeLabel={copy.dutyClose}>
        <DialogHeader>
          <DialogTitle>{draft.data?.name ?? copy.dutyTitle}</DialogTitle>
          <DialogDescription className="text-xs">
            {draft.data?.description ?? copy.dutyHelp}
          </DialogDescription>
        </DialogHeader>
        {draft.isPending && <Loading />}
        {draft.isError && (
          <Alert retry={() => void draft.refetch()} retryLabel={copy.retry}>
            {copy.dutyDraftFailed} {reasonOf(draft.error)}
          </Alert>
        )}
        {draft.data && (
          <div className="grid gap-3">
            <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 text-sm">
              <dt className="text-muted-foreground">{copy.dutyName}</dt>
              <dd className="font-medium">{draft.data.definition.title}</dd>
              <dt className="text-muted-foreground">Node</dt>
              <dd>{draft.data.node}</dd>
              <dt className="text-muted-foreground">{copy.dutyWhen}</dt>
              <dd>
                <ul className="grid gap-0.5">
                  {(when.length ? when : [copy.dutyManual]).map((line) => (
                    <li key={line}>{line}</li>
                  ))}
                </ul>
              </dd>
            </dl>
            <details className="rounded-md border border-border px-3 py-2 text-xs">
              <summary className="cursor-pointer font-medium">
                {copy.dutyInstructions}
              </summary>
              <p className="mt-2 whitespace-pre-wrap">
                {draft.data.definition.mission}
              </p>
              {draft.data.definition.procedure && (
                <p className="mt-2 whitespace-pre-wrap text-muted-foreground">
                  {draft.data.definition.procedure}
                </p>
              )}
            </details>
            {staffing.loading && <Loading />}
            {staffing.fields}
            <Hint>{copy.dutyAsYou}</Hint>
          </div>
        )}
        {error && <Alert>{error}</Alert>}
        <DialogFooter>
          <Button variant="ghost" disabled={busy} onClick={onClose}>
            {copy.dutyCancel}
          </Button>
          <Button
            disabled={
              busy || !draft.data || draft.isFetching || !staffing.ready
            }
            onClick={() => void create()}
          >
            {busy ? copy.dutyCreating : copy.dutyCreate}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
