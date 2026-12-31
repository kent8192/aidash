import { useRouterState } from "@tanstack/react-router";
import { X } from "lucide-react";
import { useEffect, useEffectEvent, useRef, type RefObject } from "react";
import { Button } from "../components/ui/button";
import { Sheet, SheetContent, SheetTitle } from "../components/ui/sheet";
import { useCopy, useI18n } from "../ui";
import { useMedia } from "../use-media";
import { Configurator } from "./configurator";
import { configuratorCopy } from "./copy";

type Panel = {
  input: RefObject<HTMLTextAreaElement | null>;
  /** The session in the address, or one of the words for another one. */
  wanted: string;
  open: (session: string) => void;
  close: () => void;
};

/**
 * The Tenant Configurator beside the Registry, so that what it changes
 * shows there at once. Without the room for both it covers the screen.
 */
export const ConfiguratorPanel = (panel: Panel) => {
  const hasRoom = useMedia("(min-width: 1280px)");
  return hasRoom ? <Docked {...panel} /> : <Drawer {...panel} />;
};

const Docked = ({ input, wanted, open, close }: Panel) => {
  const copy = useCopy(configuratorCopy);
  const { t } = useI18n();
  useEffect(() => input.current?.focus(), [input]);
  return (
    // Escape is a shortcut for the button that closes the panel.
    // eslint-disable-next-line jsx-a11y/no-noninteractive-element-interactions
    <aside
      aria-label={copy.title}
      className="flex w-[440px] shrink-0 flex-col border-l border-border bg-background"
      onKeyDown={({ key, defaultPrevented, nativeEvent }) => {
        // A menu or the list of commands takes the first Escape for itself.
        if (key === "Escape" && !defaultPrevented && !nativeEvent.isComposing)
          close();
      }}
    >
      <Configurator
        input={input}
        wanted={wanted}
        open={open}
        title={
          <h2 className="text-[13px] font-semibold tracking-tight">
            {copy.title}
          </h2>
        }
        actions={
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="size-7"
            aria-label={t("close")}
            title={t("close")}
            onClick={close}
          >
            <X aria-hidden />
          </Button>
        }
      />
    </aside>
  );
};

const Drawer = ({ input, wanted, open, close }: Panel) => {
  const copy = useCopy(configuratorCopy);
  const { t } = useI18n();
  const pathname = useRouterState({
    select: ({ location }) => location.pathname,
  });
  // A link in the session leads to a screen that lies under the drawer.
  const leave = useEffectEvent(close);
  const opened = useRef(pathname);
  useEffect(() => {
    if (opened.current !== pathname) leave();
  }, [pathname]);
  return (
    <Sheet open onOpenChange={(open) => !open && close()}>
      <SheetContent
        side="right"
        closeLabel={t("close")}
        aria-describedby={undefined}
        className="w-[min(560px,100vw)] gap-0 p-0"
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          input.current?.focus();
        }}
        onEscapeKeyDown={(event) => {
          // Escape first ends a conversion or closes the list of commands.
          const listed =
            event.target instanceof Element &&
            event.target.hasAttribute("aria-activedescendant");
          if (event.isComposing || listed) event.preventDefault();
        }}
      >
        <Configurator
          input={input}
          wanted={wanted}
          open={open}
          title={
            <SheetTitle className="text-[13px] tracking-tight">
              {copy.title}
            </SheetTitle>
          }
          // The sheet's own button to close it stands here.
          actions={<span className="size-7" />}
        />
      </SheetContent>
    </Sheet>
  );
};
