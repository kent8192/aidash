import { useMutation, useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import { Alert, Loading, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import { desktop, desktopAvailable } from "../desktop";
import { useI18n, type CopyKey } from "../ui";
import { livePreviewTicketErrorKey } from "./model";

/**
 * A Live preview beside the conversation, which stays usable. Every view and
 * every new tab asks for its own one-time ticket, so its URL is never shown
 * as text. The frame needs no sandbox: the gateway serves it from another
 * origin and lets only this dashboard embed it.
 */
export const LivePreviewPane = ({
  run,
  livePreview,
  onClose,
}: {
  run: string;
  livePreview: string;
  onClose: () => void;
}) => {
  const { t } = useI18n();
  const availability = useQuery(queries.previewAvailability());
  return (
    <Sheet
      open
      modal={false}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <SheetContent
        closeLabel={t("livePreviewClose")}
        aria-describedby={undefined}
        onInteractOutside={(event) => event.preventDefault()}
        className="w-[min(720px,100vw)]"
      >
        <SheetHeader>
          <SheetTitle>{t("livePreviewTitle")}</SheetTitle>
          <p className="truncate font-mono text-[11px] text-faint">{run}</p>
        </SheetHeader>
        {!availability.data ? (
          availability.isError ? (
            <Alert retry={() => void availability.refetch()}>
              {t("filePreviewTicketError")}
            </Alert>
          ) : (
            <Loading />
          )
        ) : !availability.data.available ? (
          <Notice tone="warning">{t("livePreviewUnavailable")}</Notice>
        ) : desktopAvailable() ? (
          <DesktopPreview livePreview={livePreview} />
        ) : (
          <FramedPreview livePreview={livePreview} />
        )}
      </SheetContent>
    </Sheet>
  );
};

const FramedPreview = ({ livePreview }: { livePreview: string }) => {
  const { t } = useI18n();
  const [ticket, setTicket] = useState<{ url: string } | { error: CopyKey }>();
  const [attempt, setAttempt] = useState(0);
  const issued = useRef<{
    key: string;
    ticket: ReturnType<typeof api.livePreview.ticket>;
  }>(undefined);
  useEffect(() => {
    let left = false;
    // A ticket works once, so a repeated effect waits for the one it asked for.
    const key = `${livePreview}:${attempt}`;
    if (issued.current?.key !== key)
      issued.current = { key, ticket: api.livePreview.ticket(livePreview) };
    issued.current.ticket.then(
      ({ url }) => {
        if (!left) setTicket({ url });
      },
      (error: unknown) => {
        if (!left) setTicket({ error: livePreviewTicketErrorKey(error) });
      },
    );
    return () => {
      left = true;
    };
  }, [livePreview, attempt]);
  const newTab = useMutation({
    mutationFn: () => api.livePreview.ticket(livePreview),
    onSuccess: ({ url }) => {
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.target = "_blank";
      anchor.rel = "noopener noreferrer";
      anchor.click();
    },
  });
  if (!ticket) return <Loading>{t("filePreviewTicketLoading")}</Loading>;
  if ("error" in ticket)
    return (
      <Alert
        retry={() => {
          setTicket(undefined);
          setAttempt((value) => value + 1);
        }}
      >
        {t(ticket.error)}
      </Alert>
    );
  return (
    <>
      <iframe
        src={ticket.url}
        title={t("livePreviewTitle")}
        referrerPolicy="no-referrer"
        className="min-h-0 w-full flex-1 rounded-md border border-border bg-background"
      />
      <Button
        variant="outline"
        size="sm"
        type="button"
        className="w-fit"
        disabled={newTab.isPending}
        onClick={() => newTab.mutate()}
      >
        {t("filePreviewOpenInNewTab")}
      </Button>
      {newTab.isError && (
        <Alert>{t(livePreviewTicketErrorKey(newTab.error))}</Alert>
      )}
    </>
  );
};

const DesktopPreview = ({ livePreview }: { livePreview: string }) => {
  const { t } = useI18n();
  const open = useMutation({
    mutationFn: async () => {
      const { url } = await api.livePreview.ticket(livePreview);
      await desktop.openPreviewUrl(url);
    },
  });
  return (
    <>
      <Notice>{t("livePreviewDesktopBody")}</Notice>
      <Button
        variant="outline"
        size="sm"
        type="button"
        className="w-fit"
        disabled={open.isPending}
        onClick={() => open.mutate()}
      >
        {t("filePreviewOpenInBrowser")}
      </Button>
      {open.isError && (
        <Alert>{t(livePreviewTicketErrorKey(open.error))}</Alert>
      )}
    </>
  );
};
