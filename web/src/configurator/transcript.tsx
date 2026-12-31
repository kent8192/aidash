import { ChevronRight } from "lucide-react";
import { memo, type ReactNode } from "react";
import {
  Alert,
  Facts,
  Loading,
  Notice,
  type Fact,
} from "../components/patterns";
import { messageOf } from "../api/errors";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatCountdown, formatDuration } from "../format";
import { cn } from "../lib/utils";
import { useTenantPeople } from "../people";
import { useTenant } from "../tenants/context";
import { JsonView, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { ActionCard, type Approval } from "./cards";
import { ChangeView } from "./change-view";
import { configuratorCopy } from "./copy";
import { changesByCall, mainArgument, resultLine } from "./model";
import type { ShownCall, ShownMessage } from "./turn";
import type { ConfiguratorSessionState } from "./use-session";

/** Everything said and done in a session, oldest first, as one stream. */
export const Transcript = ({
  state: { messages, live, unsent, since, failure, send, approve, approved },
}: {
  state: ConfiguratorSessionState;
}) => {
  const copy = useCopy(configuratorCopy);
  const idle = since === null;
  // Only the newest message can still ask for a payer.
  const open = idle && !live ? messages.at(-1)?.id : undefined;
  return (
    <>
      {messages.map((message) => (
        <MessageView
          key={message.id}
          message={message}
          reply={idle ? send : undefined}
          approved={approved}
          approve={message.id === open ? approve : undefined}
        />
      ))}
      {unsent !== null && <PromptView body={unsent} />}
      {live && (
        <MessageView
          message={live.message}
          reply={idle ? send : undefined}
          approved={approved}
          approve={idle && live.complete ? approve : undefined}
          growing={!live.complete && since !== null}
        />
      )}
      {since !== null && <Working since={since} />}
      {failure?.kind === "cut_off" && (
        <Notice tone="warning">{copy.cutOff}</Notice>
      )}
      {failure?.kind === "refused" && (
        <Alert>
          {copy.refused} {messageOf(failure.error)}
        </Alert>
      )}
    </>
  );
};

/** One line of the stream: a glyph in the gutter, and what it stands for. */
const Row = ({
  glyph,
  className,
  children,
}: {
  glyph: ReactNode;
  className?: string;
  children: ReactNode;
}) => {
  return (
    <div
      className={cn(
        "grid min-w-0 grid-cols-[1rem_minmax(0,1fr)] gap-x-1.5",
        className,
      )}
    >
      <span
        aria-hidden
        className="select-none text-center font-mono text-[13px] leading-[1.55]"
      >
        {glyph}
      </span>
      <div className="grid min-w-0 content-start gap-2">{children}</div>
    </div>
  );
};

const PromptView = ({ body, author }: { body: string; author?: string }) => {
  return (
    <Row
      glyph={<span className="font-semibold text-brand">❯</span>}
      className="-mx-2 rounded-md bg-raised px-2 py-1.5"
    >
      <p className="whitespace-pre-wrap text-[13px] leading-[1.55] text-foreground [overflow-wrap:anywhere]">
        {author && <span className="text-muted-foreground">{author}: </span>}
        {body}
      </p>
    </Row>
  );
};

/** A tool that ran: one line, what it changed, and the raw call on demand. */
const ToolCall = ({
  call,
  children,
}: {
  call: ShownCall;
  children: ReactNode;
}) => {
  const copy = useCopy(configuratorCopy);
  const { locale } = useI18n();
  const failed = call.status === "failed";
  const argument = mainArgument(call);
  const facts: Fact[] = [[copy.tool, call.name, true]];
  if (call.status !== "running")
    facts.push([
      copy.took,
      formatDuration(
        Date.parse(call.finished_at) - Date.parse(call.started_at),
        locale,
      ),
      true,
    ]);
  return (
    <Row
      glyph={
        <span
          className={cn(
            "mx-auto mt-[7px] block size-1.5 rounded-full",
            callDot[call.status],
          )}
        />
      }
    >
      <div className="min-w-0">
        <details className="group/call min-w-0">
          <summary className="flex w-fit max-w-full cursor-pointer list-none items-baseline gap-1.5 rounded-sm text-[13px] leading-[1.55] select-none [&::-webkit-details-marker]:hidden">
            <span className="shrink-0 font-medium">
              {copy.tools[call.name] ?? call.name}
            </span>
            {argument && (
              <span className="min-w-0 truncate font-mono text-xs text-muted-foreground">
                {argument}
              </span>
            )}
            <ChevronRight
              aria-hidden
              className="size-3.5 shrink-0 self-center text-faint transition-transform duration-150 group-open/call:rotate-90 motion-reduce:transition-none"
            />
          </summary>
          <div className="mb-1 mt-1.5 grid min-w-0 gap-2 border-l border-border pl-3">
            <Facts items={facts} />
            <Labelled label={copy.arguments}>
              <JsonView value={call.arguments} />
            </Labelled>
            {call.status !== "running" && (
              <Labelled label={copy.result}>
                <JsonView value={call.result} />
              </Labelled>
            )}
          </div>
        </details>
        <p
          className={cn(
            "flex gap-1.5 text-xs leading-5",
            failed ? "text-destructive" : "text-muted-foreground",
          )}
        >
          <span aria-hidden className="select-none font-mono text-faint">
            ⎿
          </span>
          <span className="min-w-0 [overflow-wrap:anywhere]">
            <Outcome call={call} />
          </span>
        </p>
      </div>
      {children}
    </Row>
  );
};

/** What a tool answered, in one line. */
const Outcome = ({ call }: { call: ShownCall }) => {
  const copy = useCopy(configuratorCopy);
  if (call.status === "running") return copy.running;
  const answer = resultLine(call.result);
  const words =
    answer && "count" in answer ? copy.found(answer.count) : answer?.text;
  return call.status === "failed"
    ? [copy.failed, words].filter(Boolean).join(": ")
    : (words ?? copy.done);
};

const Labelled = ({
  label,
  children,
}: {
  label: string;
  children: ReactNode;
}) => {
  return (
    <div className="grid min-w-0 gap-1">
      <span className="text-xs text-faint">{label}</span>
      {children}
    </div>
  );
};

/** Remembered, because a running turn draws the session again for each word. */
const MessageView = memo(
  ({
    message,
    reply,
    growing = false,
    ...approval
  }: {
    message: ShownMessage;
    /** Sends a prompt; missing while a turn runs. */
    reply?: (prompt: string) => void;
    /** Whether more of it is on its way. */
    growing?: boolean;
  } & Approval) => {
    const copy = useCopy(configuratorCopy);
    const { identity } = useTenant();
    const people = useTenantPeople();
    const { author_kind, author_id, body } = message;
    if (author_kind === "person")
      return (
        <PromptView
          body={body}
          author={
            author_id && author_id !== identity
              ? people.nameOf(author_id)
              : undefined
          }
        />
      );
    const { calls, others } = changesByCall(message);
    const system = author_kind === "system";
    return (
      <article
        aria-label={system ? copy.system : copy.configurator}
        // Screen readers wait for the whole message instead of every word.
        aria-busy={growing || undefined}
        className="grid min-w-0 gap-3"
      >
        {calls.map(({ call, diffs }) => (
          <ToolCall key={call.id} call={call}>
            {diffs.map((change, index) => (
              <ChangeView key={index} change={change} />
            ))}
          </ToolCall>
        ))}
        {others.length > 0 && (
          <Row glyph={null}>
            {others.map((change, index) => (
              <ChangeView key={index} change={change} />
            ))}
          </Row>
        )}
        {body && (
          <Row
            glyph={
              <span
                className={cn(
                  "mx-auto mt-[7px] block size-1.5 rounded-full",
                  system ? "bg-faint" : "bg-foreground",
                )}
              />
            }
          >
            <MarkdownText
              source={body}
              className={cn("text-[13px]", system && "text-muted-foreground")}
            />
          </Row>
        )}
        {message.action_cards.map((card, index) => (
          <Row key={index} glyph={null}>
            <ActionCard card={card} reply={reply} {...approval} />
          </Row>
        ))}
      </article>
    );
  },
);

const callDot: Record<ShownCall["status"], string> = {
  running: "animate-pulse bg-brand-mark motion-reduce:animate-none",
  succeeded: "bg-success",
  failed: "bg-destructive",
};

const Working = ({ since }: { since: number }) => {
  const copy = useCopy(configuratorCopy);
  const now = useNow(1_000);
  return (
    <Row
      glyph={
        <span className="mx-auto mt-[3px] block h-3.5 w-[7px] animate-pulse bg-brand-mark motion-reduce:animate-none" />
      }
    >
      <Loading className="py-0 leading-[1.55]">
        {copy.working(formatCountdown(Math.max(0, now - since)))}
      </Loading>
    </Row>
  );
};
