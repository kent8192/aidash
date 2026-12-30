import { useEffect, useRef, useState } from "react";
import { ArrowLeft, ExternalLink, RefreshCw } from "lucide-react";
import { Alert, Loading, Notice, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import type { Theme } from "../theme";
import { useI18n, type Locale } from "../ui";
import { issueAppPlacementTicket } from "./api";
import { createAppBridge, type AppBridgeController } from "./bridge";
import { tenantAppsCopy } from "./copy";
import { AppDutyDialog } from "./duty-dialog";
import { draftRequest, type DutyDraftRequest } from "./duty-draft";
import {
  APP_IFRAME_SANDBOX,
  appTicketErrorKey,
  isSafeAppOrigin,
  normalizeAppSubPath,
  opensPage,
  type AppPlacement,
  type BridgeCookieDroppedMessage,
  type BridgeOpenMessage,
  type BridgeRouteMessage,
} from "./model";

export type TenantAppHostProps = {
  placement: AppPlacement;
  node: string;
  subPath?: string;
  theme: Theme;
  locale: Locale;
  dashboardOrigin?: string;
  cookieDropped?: boolean;
  /** A trial: the app may open pages here, but no dialog that creates something. */
  readOnly?: boolean;
  onNavigate: (subPath: string) => void;
  onOpenTarget: (message: BridgeRouteMessage) => void;
  onBack?: () => void;
  onRejectedBridgeMessage?: (reason: string, origin: string) => void;
};

type TicketState =
  | { status: "loading" }
  | { status: "ready"; url: string }
  | { status: "error"; kind: ReturnType<typeof appTicketErrorKey> };

function podStatusTone(status: AppPlacement["pod_status"]) {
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

function openTicketInNewTab(url: string) {
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.target = "_blank";
  anchor.rel = "noopener noreferrer";
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
}

function TenantAppFrame({
  placement,
  node,
  currentSubPath,
  theme,
  locale,
  cookieDropped = false,
  readOnly = false,
  onNavigate,
  onOpenTarget,
  onBack,
  onRejectedBridgeMessage,
}: {
  placement: AppPlacement;
  node: string;
  currentSubPath: string;
  theme: Theme;
  locale: Locale;
  cookieDropped?: boolean;
  /** A trial: the app may open pages here, but no dialog that creates something. */
  readOnly?: boolean;
  onNavigate: (subPath: string) => void;
  onOpenTarget: (message: BridgeRouteMessage) => void;
  onBack?: () => void;
  onRejectedBridgeMessage?: (reason: string, origin: string) => void;
}) {
  const { locale: uiLocale } = useI18n();
  const copy = tenantAppsCopy[uiLocale];
  const iframeRef = useRef<HTMLIFrameElement>(null);
  const bridgeRef = useRef<AppBridgeController | null>(null);
  const openingNewTabRef = useRef(false);
  const callbacksRef = useRef<{
    onNavigate: (subPath: string) => void;
    onOpen: (message: BridgeOpenMessage) => void;
    onCookieDropped: (message: BridgeCookieDroppedMessage) => void;
    onRejectedBridgeMessage?: (reason: string, origin: string) => void;
    reopen: () => void;
  }>({
    onNavigate,
    onOpen: () => {},
    onCookieDropped: () => {},
    onRejectedBridgeMessage,
    reopen: () => {},
  });
  const issuedRef = useRef<{
    key: string;
    promise: Promise<{ url: string }>;
  } | null>(null);

  // What the frame shows: where it was opened, then what it reports.
  const shownPathRef = useRef(currentSubPath);

  const [retryToken, setRetryToken] = useState(0);
  const [ticket, setTicket] = useState<TicketState>(
    placement.pod_status === "withdrawn"
      ? { status: "error", kind: "withdrawn" }
      : { status: "loading" },
  );
  const [frameLoads, setFrameLoads] = useState(0);
  const [showCookieHint, setShowCookieHint] = useState(false);
  const [frameCookieDropped, setFrameCookieDropped] = useState(false);
  const [cookieDropPath, setCookieDropPath] = useState<string | null>(null);
  const [openingNewTab, setOpeningNewTab] = useState(false);
  const [newTabError, setNewTabError] = useState("");

  const [dutyRequest, setDutyRequest] = useState<DutyDraftRequest | null>(null);

  const handleOpen = (message: BridgeOpenMessage) => {
    if (opensPage(message)) onOpenTarget(message);
    else if (readOnly) setNewTabError(copy.trialReadOnly);
    // A dialog the person is reading is theirs: the app cannot swap it.
    else setDutyRequest((shown) => shown ?? draftRequest(message, node));
  };

  const openInNewTab = async (overrideSubPath?: string) => {
    if (
      openingNewTabRef.current ||
      placement.pod_status === "withdrawn" ||
      (ticket.status === "error" && ticket.kind === "withdrawn")
    ) {
      return;
    }
    openingNewTabRef.current = true;
    setOpeningNewTab(true);
    setNewTabError("");
    try {
      const response = await issueAppPlacementTicket(placement.id, {
        subPath: overrideSubPath ?? cookieDropPath ?? currentSubPath,
      });
      openTicketInNewTab(response.url);
    } catch (error) {
      const kind = appTicketErrorKey(error);
      setNewTabError(
        kind === "withdrawn"
          ? copy.withdrawnBody
          : kind === "access_denied"
            ? copy.accessDenied
            : kind === "not_found"
              ? copy.notFound
              : kind === "unavailable"
                ? copy.unavailable
                : copy.genericError,
      );
    } finally {
      openingNewTabRef.current = false;
      setOpeningNewTab(false);
    }
  };

  const handleCookieDropped = (message: BridgeCookieDroppedMessage) => {
    setFrameCookieDropped(true);
    if (message.path !== undefined) {
      setCookieDropPath(message.path);
    }
    if (message.reason === "open_new_tab") {
      void openInNewTab(message.path);
    }
  };

  // The app tells every path it shows, also one it went back to itself. Only a
  // new one is a step for the dashboard's history.
  const handleNavigate = (path: string) => {
    const shown = normalizeAppSubPath(path);
    if (shown === null || shown === shownPathRef.current) return;
    shownPathRef.current = shown;
    onNavigate(shown);
  };

  const reopen = () => {
    if (placement.pod_status === "withdrawn") return;
    issuedRef.current = null;
    setFrameLoads(0);
    setShowCookieHint(false);
    setFrameCookieDropped(false);
    setCookieDropPath(null);
    setNewTabError("");
    setTicket({ status: "loading" });
    setRetryToken((value) => value + 1);
  };

  useEffect(() => {
    callbacksRef.current = {
      onNavigate: handleNavigate,
      onOpen: handleOpen,
      onCookieDropped: handleCookieDropped,
      onRejectedBridgeMessage,
      reopen,
    };
  });

  useEffect(() => {
    if (placement.pod_status === "withdrawn") return;
    let cancelled = false;
    const key = `${placement.id}:${placement.serving_version ?? ""}:${retryToken}`;
    if (issuedRef.current?.key !== key) {
      issuedRef.current = {
        key,
        promise: issueAppPlacementTicket(placement.id, {
          subPath: shownPathRef.current,
        }),
      };
    }
    void issuedRef.current.promise.then(
      (response) => {
        if (!cancelled) setTicket({ status: "ready", url: response.url });
      },
      (error: unknown) => {
        if (!cancelled) {
          setTicket({ status: "error", kind: appTicketErrorKey(error) });
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, [
    placement.id,
    placement.pod_status,
    placement.serving_version,
    retryToken,
  ]);

  useEffect(() => {
    const bridge = createAppBridge({
      getFrame: () => iframeRef.current,
      expectedOrigin: placement.origin,
      onNavigate: (path) => callbacksRef.current.onNavigate(path),
      onOpen: (message) => callbacksRef.current.onOpen(message),
      onCookieDropped: (message) =>
        callbacksRef.current.onCookieDropped(message),
      onRejected: (reason, origin) =>
        callbacksRef.current.onRejectedBridgeMessage?.(reason, origin),
    });
    bridgeRef.current = bridge;
    return () => {
      bridge.dispose();
      if (bridgeRef.current === bridge) bridgeRef.current = null;
    };
  }, [placement.origin]);

  useEffect(() => {
    if (frameLoads === 0) return;
    bridgeRef.current?.sendContext({
      theme,
      locale,
      node,
      placementId: placement.id,
    });
  }, [frameLoads, theme, locale, node, placement.id]);

  // Back and Forward change the address without the app: the frame opens again
  // at that path. A new frame, unlike a new address in the old one, adds no step
  // to the browser's history, so Forward still works.
  useEffect(() => {
    if (currentSubPath === shownPathRef.current) return;
    shownPathRef.current = currentSubPath;
    callbacksRef.current.reopen();
  }, [currentSubPath]);

  const handleLoad = () => {
    // Each document in the frame, such as the app after its waiting page, gets
    // the context itself.
    setFrameLoads((count) => count + 1);
  };

  const statusLabel = {
    stopped: copy.statusStopped,
    starting: copy.statusStarting,
    running: copy.statusRunning,
    draining: copy.statusDraining,
    withdrawn: copy.statusWithdrawn,
    failed: copy.statusFailed,
  }[placement.pod_status];

  const errorMessage =
    ticket.status === "error"
      ? ticket.kind === "access_denied"
        ? copy.accessDenied
        : ticket.kind === "not_found"
          ? copy.notFound
          : ticket.kind === "unavailable"
            ? copy.unavailable
            : ticket.kind === "cookie_dropped"
              ? copy.cookieDropBody
              : copy.genericError
      : "";

  const displayCookieFallback =
    cookieDropped ||
    showCookieHint ||
    frameCookieDropped ||
    (ticket.status === "error" && ticket.kind === "cookie_dropped");

  return (
    <section
      aria-label={placement.name}
      className="flex min-h-0 min-w-0 flex-1 flex-col bg-background"
    >
      <header className="flex min-h-11 shrink-0 flex-wrap items-center gap-2 border-b border-border bg-surface px-3 py-1.5 md:px-4">
        {onBack && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={onBack}
            aria-label={copy.backToDashboard}
          >
            <ArrowLeft aria-hidden />
            <span className="max-sm:sr-only">{copy.backToDashboard}</span>
          </Button>
        )}
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <h1 className="truncate text-[13px] font-semibold text-foreground">
            {placement.name}
          </h1>
          <StateBadge tone={podStatusTone(placement.pod_status)}>
            {statusLabel}
          </StateBadge>
          {placement.serving_version && (
            <span className="hidden truncate font-mono text-[11px] text-faint sm:inline">
              v{placement.serving_version}
            </span>
          )}
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {!displayCookieFallback && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => setShowCookieHint(true)}
            >
              {copy.cookieDropHint}
            </Button>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={
              openingNewTab ||
              placement.pod_status === "withdrawn" ||
              (ticket.status === "error" && ticket.kind === "withdrawn")
            }
            onClick={() => void openInNewTab()}
          >
            <ExternalLink aria-hidden />
            {openingNewTab ? copy.openingNewTab : copy.openInNewTab}
          </Button>
        </div>
      </header>

      {displayCookieFallback && (
        <div className="shrink-0 border-b border-border px-3 py-2 md:px-4">
          <Notice tone="warning" role="status">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="grid gap-0.5">
                <strong className="font-semibold text-warning">
                  {copy.cookieDropTitle}
                </strong>
                <span>{copy.cookieDropBody}</span>
              </div>
              <div className="flex shrink-0 items-center gap-1.5">
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  disabled={
                    placement.pod_status === "withdrawn" ||
                    (ticket.status === "error" && ticket.kind === "withdrawn")
                  }
                  onClick={reopen}
                >
                  <RefreshCw aria-hidden />
                  {copy.reload}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={
                    openingNewTab ||
                    placement.pod_status === "withdrawn" ||
                    (ticket.status === "error" && ticket.kind === "withdrawn")
                  }
                  onClick={() => void openInNewTab()}
                >
                  <ExternalLink aria-hidden />
                  {openingNewTab ? copy.openingNewTab : copy.openInNewTab}
                </Button>
              </div>
            </div>
          </Notice>
        </div>
      )}

      {newTabError && (
        <div className="shrink-0 border-b border-border px-3 py-2 md:px-4">
          <Alert>{newTabError}</Alert>
        </div>
      )}

      <div className="relative flex min-h-0 flex-1 flex-col">
        {ticket.status === "error" && ticket.kind === "withdrawn" ? (
          <div className="flex flex-1 items-center justify-center p-6">
            <div className="grid max-w-md gap-3 rounded-lg border border-destructive/30 bg-surface p-5">
              <h2 className="text-sm font-semibold text-destructive">
                {copy.withdrawnTitle}
              </h2>
              <p className="text-xs leading-relaxed text-muted-foreground">
                {copy.withdrawnBody}
              </p>
            </div>
          </div>
        ) : ticket.status === "error" && ticket.kind !== "cookie_dropped" ? (
          <div className="flex flex-1 items-center justify-center p-6">
            <div className="grid max-w-md gap-3">
              <Alert retry={reopen} retryLabel={copy.retry}>
                {errorMessage}
              </Alert>
            </div>
          </div>
        ) : ticket.status === "loading" ? (
          <div className="flex flex-1 flex-col items-center justify-center gap-2 p-6">
            <Loading>
              {placement.pod_status === "starting"
                ? copy.startingPod
                : copy.loadingTicket}
            </Loading>
          </div>
        ) : ticket.status === "ready" ? (
          <>
            {(frameLoads === 0 || placement.pod_status === "starting") && (
              <div
                role="status"
                className="flex shrink-0 items-center justify-between gap-2 border-b border-border bg-raised/70 px-4 py-2 text-xs text-muted-foreground"
              >
                <span>{copy.startingPod}</span>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  onClick={reopen}
                >
                  <RefreshCw aria-hidden />
                  {copy.reload}
                </Button>
              </div>
            )}
            <iframe
              ref={iframeRef}
              src={ticket.url}
              title={placement.name}
              sandbox={APP_IFRAME_SANDBOX}
              referrerPolicy="no-referrer"
              onLoad={handleLoad}
              className="min-h-0 w-full flex-1 border-0 bg-background"
            />
          </>
        ) : null}
      </div>
      {dutyRequest && (
        <AppDutyDialog
          placementId={placement.id}
          request={dutyRequest}
          onClose={() => setDutyRequest(null)}
          onCreated={(id) => {
            setDutyRequest(null);
            onOpenTarget({
              type: "aidash:open",
              target: "duty",
              id,
              params: { node: dutyRequest.node },
            });
          }}
        />
      )}
    </section>
  );
}

/**
 * Sandboxed iframe host for an embedded Tenant App Placement.
 * Enforces per-Placement origin isolation, strict `sandbox`, origin-checked
 * `postMessage` bridge syncing theme/locale without settings, and cookie-drop fallback.
 */
export function TenantAppHost(props: TenantAppHostProps) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const dashboardOrigin =
    props.dashboardOrigin ??
    (typeof window !== "undefined" ? window.location.origin : "");

  if (!isSafeAppOrigin(props.placement.origin, dashboardOrigin)) {
    return (
      <section
        aria-label={props.placement.name}
        className="flex min-h-0 flex-1 items-center justify-center p-6"
      >
        <div className="max-w-md">
          <Alert>{copy.invalidOrigin}</Alert>
        </div>
      </section>
    );
  }

  return (
    <TenantAppFrame
      key={`${props.placement.id}:${props.placement.origin}:${props.placement.serving_version ?? ""}:${props.placement.pod_status === "withdrawn" ? "withdrawn" : "active"}`}
      placement={props.placement}
      node={props.node}
      currentSubPath={props.subPath ?? "/"}
      theme={props.theme}
      locale={props.locale}
      cookieDropped={props.cookieDropped}
      readOnly={props.readOnly}
      onNavigate={props.onNavigate}
      onOpenTarget={props.onOpenTarget}
      onBack={props.onBack}
      onRejectedBridgeMessage={props.onRejectedBridgeMessage}
    />
  );
}
