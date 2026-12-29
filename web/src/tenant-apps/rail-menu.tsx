import { useState } from "react";
import { LayoutGrid, Pin, PinOff, Settings2 } from "lucide-react";
import { Button } from "../components/ui/button";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "../components/ui/tooltip";
import { cn } from "../lib/utils";
import { useI18n } from "../ui";
import { tenantAppsCopy } from "./copy";
import {
  isPlacementAccessibleInNode,
  sortRecentPlacements,
  type AppPlacement,
} from "./model";

function PlacementRow({
  placement,
  active,
  pinBusy,
  onOpen,
  onTogglePin,
  pinLabel,
  unpinLabel,
}: {
  placement: AppPlacement;
  active: boolean;
  pinBusy: boolean;
  onOpen: (placement: AppPlacement) => void;
  onTogglePin: (placement: AppPlacement) => void;
  pinLabel: string;
  unpinLabel: string;
}) {
  return (
    <div
      className={cn(
        "flex h-8 min-w-0 items-center gap-1 rounded-md px-1 transition-colors duration-150",
        active ? "bg-brand-soft" : "hover:bg-accent",
      )}
    >
      <button
        type="button"
        aria-current={active ? "page" : undefined}
        onClick={() => onOpen(placement)}
        className="flex min-w-0 flex-1 items-center gap-2 rounded-sm px-1.5 py-1 text-left text-[13px] text-foreground focus-visible:outline-2 focus-visible:outline-ring"
      >
        <span
          aria-hidden
          className={cn(
            "size-1.5 shrink-0 rounded-full",
            placement.pod_status === "running"
              ? "bg-success"
              : placement.pod_status === "withdrawn"
                ? "bg-destructive"
                : "bg-faint",
          )}
        />
        <span className="truncate">{placement.name}</span>
      </button>
      <button
        type="button"
        disabled={pinBusy}
        aria-pressed={placement.pinned}
        aria-label={`${placement.pinned ? unpinLabel : pinLabel}: ${placement.name}`}
        onClick={() => onTogglePin(placement)}
        className="grid size-6 shrink-0 place-items-center rounded-sm text-muted-foreground transition-colors hover:bg-raised hover:text-foreground disabled:opacity-45"
      >
        {placement.pinned ? (
          <PinOff aria-hidden className="size-3.5" />
        ) : (
          <Pin aria-hidden className="size-3.5" />
        )}
      </button>
    </div>
  );
}

/**
 * Apps rail popover listing accessible Node & Tenant Placements, recent opens,
 * and pin/unpin toggles.
 */
export function AppsRailMenu({
  placements,
  node,
  activePlacementId,
  onOpenPlacement,
  onTogglePin,
  onMenuOpen,
  onManageApps,
  buttonClassName,
}: {
  placements: readonly AppPlacement[];
  node: string;
  activePlacementId?: string;
  onOpenPlacement: (placement: AppPlacement) => void;
  onTogglePin: (placement: AppPlacement) => Promise<void> | void;
  onMenuOpen?: () => void;
  onManageApps?: () => void;
  buttonClassName?: string;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const [open, setOpen] = useState(false);
  const [pinningId, setPinningId] = useState<string | null>(null);

  const accessible = placements.filter((placement) =>
    isPlacementAccessibleInNode(placement, node),
  );
  const nodePlacements = accessible.filter(
    (placement) => placement.scope === "node",
  );
  const tenantPlacements = accessible.filter(
    (placement) => placement.scope === "tenant",
  );
  const recentPlacements = sortRecentPlacements(accessible).slice(0, 5);

  const handleOpenChange = (nextOpen: boolean) => {
    setOpen(nextOpen);
    if (nextOpen) onMenuOpen?.();
  };

  const handleOpenPlacement = (placement: AppPlacement) => {
    setOpen(false);
    onOpenPlacement(placement);
  };

  const handleTogglePin = async (placement: AppPlacement) => {
    setPinningId(placement.id);
    try {
      await onTogglePin(placement);
    } finally {
      setPinningId(null);
    }
  };

  return (
    <Popover open={open} onOpenChange={handleOpenChange}>
      <Tooltip>
        <TooltipTrigger asChild>
          <PopoverTrigger asChild>
            <button
              type="button"
              aria-label={copy.apps}
              className={cn(
                "relative grid size-10 shrink-0 place-items-center rounded-md text-muted-foreground transition-colors duration-150 hover:bg-surface hover:text-foreground aria-expanded:bg-surface aria-expanded:text-foreground [&_svg]:size-[18px]",
                activePlacementId && "bg-raised text-brand",
                buttonClassName,
              )}
            >
              <LayoutGrid aria-hidden strokeWidth={1.75} />
            </button>
          </PopoverTrigger>
        </TooltipTrigger>
        <TooltipContent side="right">{copy.apps}</TooltipContent>
      </Tooltip>
      <PopoverContent
        side="right"
        align="start"
        sideOffset={14}
        className="w-72 p-1.5"
        aria-label={copy.appsMenu}
      >
        <div className="flex items-center justify-between gap-2 px-2 pb-1.5 pt-1">
          <span className="text-[13px] font-semibold text-foreground">
            {copy.apps}
          </span>
          {node && (
            <span className="truncate font-mono text-[11px] text-faint">
              {node}
            </span>
          )}
        </div>

        {accessible.length === 0 ? (
          <p className="px-2 py-3 text-xs text-muted-foreground">
            {copy.noApps}
          </p>
        ) : (
          <div className="grid max-h-[60vh] gap-2 overflow-y-auto py-1">
            {recentPlacements.length > 0 && (
              <div className="grid gap-0.5">
                <p className="px-2 text-[11px] font-medium text-faint">
                  {copy.recentApps}
                </p>
                {recentPlacements.map((placement) => (
                  <PlacementRow
                    key={`recent-${placement.id}`}
                    placement={placement}
                    active={placement.id === activePlacementId}
                    pinBusy={pinningId === placement.id}
                    onOpen={handleOpenPlacement}
                    onTogglePin={(item) => void handleTogglePin(item)}
                    pinLabel={copy.pin}
                    unpinLabel={copy.unpin}
                  />
                ))}
              </div>
            )}

            {nodePlacements.length > 0 && (
              <div className="grid gap-0.5 border-t border-border pt-1.5">
                <p className="px-2 text-[11px] font-medium text-faint">
                  {copy.nodeApps}
                </p>
                {nodePlacements.map((placement) => (
                  <PlacementRow
                    key={placement.id}
                    placement={placement}
                    active={placement.id === activePlacementId}
                    pinBusy={pinningId === placement.id}
                    onOpen={handleOpenPlacement}
                    onTogglePin={(item) => void handleTogglePin(item)}
                    pinLabel={copy.pin}
                    unpinLabel={copy.unpin}
                  />
                ))}
              </div>
            )}

            {tenantPlacements.length > 0 && (
              <div className="grid gap-0.5 border-t border-border pt-1.5">
                <p className="px-2 text-[11px] font-medium text-faint">
                  {copy.tenantApps}
                </p>
                {tenantPlacements.map((placement) => (
                  <PlacementRow
                    key={placement.id}
                    placement={placement}
                    active={placement.id === activePlacementId}
                    pinBusy={pinningId === placement.id}
                    onOpen={handleOpenPlacement}
                    onTogglePin={(item) => void handleTogglePin(item)}
                    pinLabel={copy.pin}
                    unpinLabel={copy.unpin}
                  />
                ))}
              </div>
            )}
          </div>
        )}

        {onManageApps && (
          <div className="mt-1 border-t border-border pt-1">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="w-full justify-start"
              onClick={() => {
                setOpen(false);
                onManageApps();
              }}
            >
              <Settings2 aria-hidden />
              {copy.manageApps}
            </Button>
          </div>
        )}
      </PopoverContent>
    </Popover>
  );
}

/** Individual rail icon buttons for pinned Placements (spec #1658 decision 32). */
export function PinnedAppButtons({
  placements,
  node,
  activePlacementId,
  onOpenPlacement,
  buttonClassName,
}: {
  placements: readonly AppPlacement[];
  node: string;
  activePlacementId?: string;
  onOpenPlacement: (placement: AppPlacement) => void;
  buttonClassName?: string;
}) {
  const pinned = placements.filter(
    (placement) =>
      placement.pinned && isPlacementAccessibleInNode(placement, node),
  );
  if (pinned.length === 0) return null;

  return (
    <>
      {pinned.map((placement) => {
        const active = placement.id === activePlacementId;
        const monogram = placement.name.trim().slice(0, 1).toUpperCase() || "A";
        return (
          <Tooltip key={placement.id}>
            <TooltipTrigger asChild>
              <button
                type="button"
                aria-label={placement.name}
                aria-current={active ? "page" : undefined}
                onClick={() => onOpenPlacement(placement)}
                className={cn(
                  "relative grid size-10 shrink-0 place-items-center rounded-md text-xs font-semibold text-muted-foreground transition-colors duration-150 hover:bg-surface hover:text-foreground",
                  active &&
                    "bg-raised text-brand before:absolute before:inset-y-[11px] before:-left-2 before:w-0.5 before:rounded-r-sm before:bg-brand-mark hover:bg-raised hover:text-brand",
                  buttonClassName,
                )}
              >
                <span aria-hidden className="font-mono">
                  {monogram}
                </span>
              </button>
            </TooltipTrigger>
            <TooltipContent side="right">{placement.name}</TooltipContent>
          </Tooltip>
        );
      })}
    </>
  );
}
