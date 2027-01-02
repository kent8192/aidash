import {
  Maximize,
  Minus,
  Pause,
  Play,
  Plus,
  SkipBack,
  SkipForward,
} from "lucide-react";
import type { ReactNode } from "react";
import { Button } from "../../components/ui/button";
import { NativeSelect } from "../../components/ui/native-select";
import { cn } from "../../lib/utils";
import { useCopy } from "../../ui";
import type { Canvas } from "./canvas";
import { graphCopy } from "./copy";
import { wireFades, type WireFade } from "./fading";
import { tickAt } from "./marks";
import { heldAt } from "./moment";
import { speeds, type Playback, type PlaybackAction } from "./playback";
import { layers, type Layer, type Story, type StoryEvent } from "./story";

/** Something that is on or off, such as a layer of the picture. */
export const pill =
  "inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md border border-transparent px-2 text-xs font-medium text-faint transition-colors duration-150 hover:bg-accent hover:text-foreground aria-pressed:bg-raised aria-pressed:text-foreground";

/** What the picture shows, and how large. It also explains the colours. */
export const Toolbar = ({
  story,
  at,
  shown,
  toggle,
  wireFade,
  setWireFade,
  view,
}: {
  story: Story;
  /** The moment that is shown. */
  at: number;
  shown: ReadonlySet<Layer>;
  toggle: (layer: Layer) => void;
  wireFade: WireFade;
  setWireFade: (wireFade: WireFade) => void;
  view: Pick<Canvas, "zoomBy" | "fit">;
}) => {
  const copy = useCopy(graphCopy);
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1 px-4 pt-2 md:px-6">
      <div
        role="group"
        aria-label={copy.layersLabel}
        className="-ml-2 flex min-w-0 flex-wrap gap-0.5"
      >
        {layers.map((layer) => (
          <button
            key={layer}
            type="button"
            aria-pressed={shown.has(layer)}
            onClick={() => toggle(layer)}
            className={cn(pill, "group/pill")}
          >
            <svg
              aria-hidden
              viewBox="-6 -6 12 12"
              className={`layer-${layer} size-3 fill-(--layer) opacity-35 group-aria-pressed/pill:opacity-100`}
            >
              <path d={tickAt(layer, 0, 0)} />
            </svg>
            {copy.layers[layer]}
            <span className="font-mono text-[11px] font-normal text-faint tabular">
              {layer === "claims"
                ? heldAt(story.nodes, at).length
                : story.events.filter((event) => event.layer === layer).length}
            </span>
          </button>
        ))}
      </div>
      <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-1">
        <label className="mr-2 flex min-w-0 items-center gap-1.5 whitespace-nowrap text-xs text-faint">
          <span className="truncate">{copy.wireFadeLabel}</span>
          <NativeSelect
            aria-label={copy.wireFadeLabel}
            value={wireFade}
            onChange={(event) => setWireFade(event.target.value as WireFade)}
            wrapperClassName="w-auto"
            className="h-7 text-xs"
          >
            {Object.keys(wireFades).map((option) => (
              <option key={option} value={option}>
                {copy.wireFadeOptions[option as WireFade]}
              </option>
            ))}
          </NativeSelect>
        </label>
        <IconButton label={copy.zoomOut} onClick={() => view.zoomBy(1 / 1.4)}>
          <Minus aria-hidden />
        </IconButton>
        <IconButton label={copy.zoomIn} onClick={() => view.zoomBy(1.4)}>
          <Plus aria-hidden />
        </IconButton>
        <IconButton label={copy.fit} onClick={view.fit}>
          <Maximize aria-hidden />
        </IconButton>
      </div>
    </div>
  );
};

/** Moves through the Task: step by step, from landmark to landmark, or live. */
export const Transport = ({
  story,
  playback,
  open,
  atEnd,
  act,
  previous,
  next,
  goTo,
}: {
  story: Story;
  playback: Playback;
  open: boolean;
  /** Whether the last moment is shown. */
  atEnd: boolean;
  act: (action: PlaybackAction) => void;
  /** The events around the moment that is shown. */
  previous: StoryEvent | undefined;
  next: StoryEvent | undefined;
  goTo: (event: StoryEvent) => void;
}) => {
  const copy = useCopy(graphCopy);
  const live = playback.mode === "live";
  const moving = live || playback.playing;
  return (
    <div
      role="group"
      aria-label={copy.controls}
      className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 px-4 pb-2 md:px-6"
    >
      <div className="flex items-center gap-1">
        <IconButton
          label={copy.previous}
          disabled={!previous}
          onClick={() => previous && goTo(previous)}
        >
          <SkipBack aria-hidden />
        </IconButton>
        <Button
          type="button"
          variant="outline"
          size="icon"
          aria-label={moving ? copy.pause : copy.play}
          title={moving ? copy.pause : copy.play}
          onClick={() => act({ do: "toggle" })}
        >
          {moving ? <Pause aria-hidden /> : <Play aria-hidden />}
        </Button>
        <IconButton
          label={copy.next}
          disabled={!next}
          onClick={() => next && goTo(next)}
        >
          <SkipForward aria-hidden />
        </IconButton>
      </div>
      <div role="group" aria-label={copy.speed} className="flex gap-0.5">
        {speeds.map((speed) => (
          <button
            key={speed}
            type="button"
            aria-pressed={playback.speed === speed}
            onClick={() => act({ do: "speed", speed })}
            className={cn(pill, "px-1.5 font-mono tabular")}
          >
            {speed}x
          </button>
        ))}
      </div>
      <div
        role="group"
        aria-label={copy.landmarks}
        // Fades out at its end, which says that there is more to scroll to.
        className="flex min-w-40 flex-1 gap-1 overflow-x-auto py-0.5 pr-6 [mask-image:linear-gradient(to_right,black_calc(100%-1.5rem),transparent)] [scrollbar-width:none]"
      >
        {story.landmarks.map(({ kind, number, event }) => (
          <button
            key={event.id}
            type="button"
            onClick={() => goTo(event)}
            className={`layer-${event.layer} inline-flex h-6 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-full border border-border-strong px-2.5 text-[11px] text-muted-foreground transition-colors duration-150 hover:bg-raised hover:text-foreground`}
          >
            <span aria-hidden className="size-1.5 rounded-full bg-(--layer)" />
            {copy.landmark(kind, number)}
          </button>
        ))}
      </div>
      {open ? (
        <Button
          type="button"
          variant={live ? "secondary" : "default"}
          size="sm"
          aria-pressed={live}
          title={live ? copy.following : undefined}
          onClick={() => act({ do: "live" })}
          className={cn(
            "rounded-full px-3",
            live && "bg-brand-soft text-brand hover:bg-brand-soft",
          )}
        >
          <span
            aria-hidden
            className={cn(
              "size-1.5 rounded-full bg-current",
              live && "animate-pulse motion-reduce:animate-none",
            )}
          />
          {live ? copy.live : copy.backToLive}
        </Button>
      ) : (
        <span className="text-xs text-faint">
          {atEnd ? copy.ended : copy.replay}
        </span>
      )}
    </div>
  );
};

const IconButton = ({
  label,
  disabled,
  onClick,
  children,
}: {
  label: string;
  disabled?: boolean;
  onClick: () => void;
  children: ReactNode;
}) => {
  return (
    <Button
      type="button"
      variant="ghost"
      size="icon"
      aria-label={label}
      title={label}
      disabled={disabled}
      onClick={onClick}
    >
      {children}
    </Button>
  );
};
