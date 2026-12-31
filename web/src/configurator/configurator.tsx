import { Sentences } from "../components/patterns";
import { Link } from "@tanstack/react-router";
import { ArrowDown, Check, ChevronDown, History, Plus } from "lucide-react";
import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { engineKindOf } from "../agents/engine";
import { EngineMark } from "../agents/engine-mark";
import { Loaded } from "../components/form";
import { Button } from "../components/ui/button";
import { NativeSelect } from "../components/ui/native-select";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { formatRelative } from "../format";
import { useTenantPeople } from "../people";
import { menuItem } from "../shell/styles";
import { useTenant } from "../tenants/context";
import { useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { BootstrapCard } from "./bootstrap-card";
import { Composer } from "./composer";
import { configuratorCopy } from "./copy";
import { engineKey, orderSessions } from "./model";
import { Transcript } from "./transcript";
import {
  NEW,
  useConfiguratorSession,
  type ConfiguratorSessionState,
} from "./use-session";

/**
 * The Tenant Configurator: one stream of what was asked, what was done and
 * what only a person can do.
 */
export const Configurator = ({
  input,
  wanted,
  open,
  title,
  actions,
}: {
  input: RefObject<HTMLTextAreaElement | null>;
  /** The session in the address, or one of the words for another one. */
  wanted: string;
  open: (session: string) => void;
  title: ReactNode;
  actions: ReactNode;
}) => {
  const copy = useCopy(configuratorCopy);
  const { tenant } = useTenant();
  const state = useConfiguratorSession(wanted, open);
  const { status, sessions, session, detail, messages, live, ready, since } =
    state;
  const scroller = useRef<HTMLDivElement>(null);
  const [atEnd, setAtEnd] = useState(true);
  const toEnd = () => {
    const element = scroller.current;
    if (element) element.scrollTop = element.scrollHeight;
  };
  // Follow the stream while the person is at its end, and only then.
  useLayoutEffect(() => {
    if (atEnd) toEnd();
  }, [atEnd, messages, live, state.unsent, since, state.failure]);
  // The setup card goes away under the focus, so the prompt takes it over.
  const wasReady = useRef(ready);
  useEffect(() => {
    if (ready && !wasReady.current && status.data) input.current?.focus();
    wasReady.current = ready;
  }, [ready, status.data, input]);

  const setUp = status.data?.bootstrap_required === true;
  const cardInStream = messages.some(({ action_cards }) =>
    action_cards.some(({ kind }) => kind === "bootstrap_connection"),
  );
  const empty =
    messages.length === 0 && !live && state.unsent === null && !state.failure;
  const send = (prompt: string) => {
    state.send(prompt);
    setAtEnd(true);
  };
  return (
    <>
      <header className="grid shrink-0 gap-1 border-b border-border px-4 pb-2 pt-1.5">
        <div className="flex min-h-8 items-center justify-between gap-2">
          {title}
          {actions}
        </div>
        <div className="-ml-2 flex min-w-0 flex-wrap items-center justify-between gap-2">
          <SessionMenu state={state} />
          <EnginePicker state={state} />
        </div>
      </header>
      <div className="relative flex min-h-0 flex-1 flex-col">
        <div
          ref={scroller}
          role="log"
          aria-label={copy.stream}
          className="min-h-0 flex-1 overflow-y-auto px-4 py-4"
          onScroll={({ currentTarget: element }) =>
            setAtEnd(
              element.scrollHeight - element.scrollTop - element.clientHeight <
                48,
            )
          }
        >
          <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-4">
            <Loaded query={status}>
              {() => (
                <>
                  {setUp && !cardInStream && <BootstrapCard />}
                  <Loaded<unknown>
                    query={
                      session === undefined || session === NEW
                        ? sessions
                        : detail
                    }
                  >
                    {() =>
                      empty ? (
                        !setUp && (
                          <Welcome
                            choose={(prompt) => {
                              state.setDraft(prompt);
                              input.current?.focus();
                            }}
                          />
                        )
                      ) : (
                        <Transcript state={{ ...state, send }} />
                      )
                    }
                  </Loaded>
                </>
              )}
            </Loaded>
          </div>
        </div>
        {!atEnd && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={toEnd}
            className="absolute bottom-3 left-1/2 -translate-x-1/2 shadow-overlay"
          >
            <ArrowDown aria-hidden />
            {copy.latest}
          </Button>
        )}
      </div>
      <div className="shrink-0 border-t border-border px-4 py-3">
        <Composer
          input={input}
          value={state.draft}
          change={state.setDraft}
          send={() => send(state.draft)}
          disabled={!ready || since !== null}
          notice={
            status.data && !ready ? (
              <>
                {copy.notReady}{" "}
                {!setUp && (
                  <Link
                    to="/t/$tenant/registry"
                    params={{ tenant: tenant.id }}
                    search={{ kind: "connections" }}
                    className="text-brand underline underline-offset-2"
                  >
                    {copy.toConnections}
                  </Link>
                )}
              </>
            ) : undefined
          }
        />
      </div>
    </>
  );
};

const Welcome = ({ choose }: { choose: (prompt: string) => void }) => {
  const copy = useCopy(configuratorCopy);
  const { tenant } = useTenant();
  return (
    <div className="grid gap-4">
      <div className="grid gap-1.5">
        <h3 className="text-[15px] font-semibold tracking-tight">
          {copy.welcome}
        </h3>
        <p className="max-w-[68ch] text-[13px] leading-relaxed text-muted-foreground">
          <Sentences of={[copy.welcomeBody, copy.privacy[tenant.kind]]} />
        </p>
        <p className="max-w-[68ch] text-[13px] leading-relaxed text-muted-foreground">
          {copy.brakes}
        </p>
      </div>
      <ul className="grid gap-px">
        {copy.examples[tenant.kind].map((example) => (
          <li key={example}>
            <button
              type="button"
              className="-mx-2 flex w-[calc(100%+1rem)] gap-2 rounded-md px-2 py-1.5 text-left text-[13px] text-foreground transition-colors duration-150 hover:bg-raised"
              onClick={() => choose(example)}
            >
              <span aria-hidden className="font-mono text-faint">
                ❯
              </span>
              {example}
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
};

const SessionMenu = ({
  state: { sessions, session, detail, choose },
}: {
  state: ConfiguratorSessionState;
}) => {
  const copy = useCopy(configuratorCopy);
  const { locale } = useI18n();
  const { identity } = useTenant();
  const people = useTenantPeople();
  const now = useNow(30_000);
  const [open, setOpen] = useState(false);
  const pick = (next: string) => {
    choose(next);
    setOpen(false);
  };
  const title = detail.data?.session.title || copy.newSession;
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        aria-label={`${copy.sessions}: ${title}`}
        className="inline-flex h-7 min-w-0 max-w-full items-center gap-1.5 rounded-md px-2 text-xs text-muted-foreground transition-colors duration-150 hover:bg-accent hover:text-foreground aria-expanded:bg-accent aria-expanded:text-foreground"
      >
        <History aria-hidden className="size-3.5 shrink-0" />
        <span className="max-w-44 truncate">{title}</span>
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-faint" />
      </PopoverTrigger>
      <PopoverContent
        align="start"
        className="max-h-[min(60vh,440px)] w-[min(360px,calc(100vw-1.5rem))] overflow-y-auto p-1.5"
      >
        <button type="button" className={menuItem} onClick={() => pick(NEW)}>
          <Plus aria-hidden />
          <span className="flex-1">{copy.newSession}</span>
          {session === NEW && <Check aria-hidden className="text-brand" />}
        </button>
        <Loaded query={sessions}>
          {(all) =>
            all.length > 0 && (
              <div className="mt-1 grid gap-px border-t border-border pt-1">
                {orderSessions(all).map((entry) => (
                  <button
                    key={entry.id}
                    type="button"
                    aria-current={entry.id === session ? "true" : undefined}
                    className={menuItem}
                    onClick={() => pick(entry.id)}
                  >
                    <span className="grid min-w-0 flex-1 text-left">
                      <span className="truncate">
                        {entry.title || copy.newSession}
                      </span>
                      <span className="flex gap-2 truncate text-[11px] text-faint">
                        {formatRelative(entry.updated_at, now, locale)}
                        {entry.created_by !== identity && (
                          <span className="truncate">
                            {copy.startedBy(people.nameOf(entry.created_by))}
                          </span>
                        )}
                      </span>
                    </span>
                    {entry.id === session && (
                      <Check aria-hidden className="text-brand" />
                    )}
                  </button>
                ))}
              </div>
            )
          }
        </Loaded>
      </PopoverContent>
    </Popover>
  );
};

/** What the Configurator itself runs on, from the next prompt on. */
const EnginePicker = ({
  state: { status, engine, pickEngine },
}: {
  state: ConfiguratorSessionState;
}) => {
  const copy = useCopy(configuratorCopy);
  const options = status.data?.available_engines ?? [];
  if (!engine) return null;
  const group = (label: string, internal: boolean) => {
    const entries = options.filter(
      (option) => (option.engine.kind === "internal_model") === internal,
    );
    return (
      entries.length > 0 && (
        <optgroup label={label}>
          {entries.map((option) => (
            <option
              key={engineKey(option.engine)}
              value={engineKey(option.engine)}
            >
              {option.label}
            </option>
          ))}
        </optgroup>
      )
    );
  };
  return (
    <span className="flex min-w-0 items-center gap-2">
      <EngineMark kind={engineKindOf(engine.engine)} className="size-3.5" />
      <NativeSelect
        aria-label={copy.engine}
        value={engineKey(engine.engine)}
        wrapperClassName="w-auto max-w-44"
        className="h-7 truncate text-xs"
        onChange={(event) =>
          pickEngine(
            options.find(
              (option) => engineKey(option.engine) === event.target.value,
            )?.engine,
          )
        }
      >
        {group(copy.internalModels, true)}
        {group(copy.externalAgents, false)}
      </NativeSelect>
    </span>
  );
};
