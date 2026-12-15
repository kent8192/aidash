import type { LayerUsage } from "./generated/models/layerUsage";

export interface LayerStatusDisplay {
  tone: "notice" | "hint";
  text: string;
}

export function volumeStatusKey(
  status: LayerUsage["volume_status"],
): string | null {
  switch (status) {
    case "preserving":
      return "scratchLayerPreserving";
    case "unidentified":
      return "scratchLayerUnidentified";
    case "missing":
      return "scratchLayerMissing";
    default:
      return null;
  }
}

export function volumeStatusNotice(
  t: (key: string) => string,
  layer: Pick<LayerUsage, "volume_status" | "volume_reason" | "discarded_at">,
): LayerStatusDisplay | null {
  if (layer.discarded_at && layer.volume_status === "missing") return null;
  const key = volumeStatusKey(layer.volume_status);
  const reason = layer.volume_reason?.trim() || undefined;
  if (key) {
    return {
      tone: layer.volume_status === "missing" ? "hint" : "notice",
      text: t(key),
    };
  }
  if (layer.volume_status) {
    return {
      tone: "notice",
      text: reason ?? layer.volume_status,
    };
  }
  if (reason) {
    return {
      tone: "notice",
      text: reason,
    };
  }
  return null;
}

export function readableVersionText(
  t: (key: string) => string,
  layer: Pick<LayerUsage, "readable_version">,
): string | null {
  if (typeof layer.readable_version !== "boolean") return null;
  return layer.readable_version
    ? t("scratchLayerReadableAvailable")
    : t("scratchLayerReadableUnavailable");
}

export function showUnsavedNotice(
  layer: Pick<LayerUsage, "unsaved" | "discarded_at" | "volume_status">,
): boolean {
  return layer.unsaved && !layer.discarded_at && !layer.volume_status;
}

/** Why preserving a missing volume is blocked; retries continue (#1710). */
export function preservationBlockedText(
  t: (key: string) => string,
  layer: Pick<LayerUsage, "volume_status" | "preservation_blocked">,
): string | null {
  const reason = layer.preservation_blocked?.trim();
  if (layer.volume_status !== "preserving" || !reason) return null;
  return t("scratchLayerPreservationBlocked").replace("{reason}", reason);
}

/** A discarded missing volume keeps what preservation copied (#1710). */
export function discardKeys(layer: Pick<LayerUsage, "volume_status">): {
  confirm: string;
  discarded: string;
} {
  return layer.volume_status
    ? {
        confirm: "scratchLayerDiscardPreservingConfirm",
        discarded: "scratchLayerDiscardedPreserved",
      }
    : {
        confirm: "scratchLayerDiscardConfirm",
        discarded: "scratchLayerDiscarded",
      };
}
