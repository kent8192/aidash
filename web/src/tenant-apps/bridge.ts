import {
  buildBridgeContext,
  isValidExpectedOrigin,
  validateBridgeMessage,
  type BridgeCookieDroppedMessage,
  type BridgeLocale,
  type BridgeOpenMessage,
  type BridgeTheme,
} from "./model";

export type BridgeContextInput = {
  theme: BridgeTheme;
  locale: BridgeLocale;
  node: string;
  placementId: string;
};

export type AppBridgeOptions = {
  getFrame: () => HTMLIFrameElement | null;
  expectedOrigin: string;
  onNavigate: (path: string) => void;
  onOpen: (message: BridgeOpenMessage) => void;
  onCookieDropped?: (message: BridgeCookieDroppedMessage) => void;
  onRejected?: (reason: string, origin: string) => void;
};

export type AppBridgeController = {
  sendContext: (context: BridgeContextInput) => void;
  dispose: () => void;
};

/**
 * Parent-side postMessage bridge controller for an embedded Tenant App frame.
 * Enforces strict origin equality and excludes settings from inbound context.
 */
export function createAppBridge(
  options: AppBridgeOptions,
): AppBridgeController {
  let disposed = false;

  const handleMessage = (event: MessageEvent) => {
    if (disposed) return;
    const frame = options.getFrame();
    if (!frame?.contentWindow) return;

    const result = validateBridgeMessage(
      { origin: event.origin, data: event.data, source: event.source },
      options.expectedOrigin,
      frame.contentWindow,
    );
    if (!result.ok) {
      options.onRejected?.(result.reason, event.origin);
      return;
    }

    if (result.message.type === "aidash:navigate") {
      options.onNavigate(result.message.path);
      return;
    }

    if (result.message.type === "aidash:cookie-dropped") {
      options.onCookieDropped?.(result.message);
      return;
    }

    options.onOpen(result.message);
  };

  window.addEventListener("message", handleMessage);

  return {
    sendContext(context) {
      if (disposed) return;
      if (!isValidExpectedOrigin(options.expectedOrigin)) return;
      const frame = options.getFrame();
      const targetWindow = frame?.contentWindow;
      if (!targetWindow) return;
      const payload = buildBridgeContext(context);
      targetWindow.postMessage(payload, options.expectedOrigin);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      window.removeEventListener("message", handleMessage);
    },
  };
}
