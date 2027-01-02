import { Link } from "@tanstack/react-router";
import { Ellipsis, FileText, Reply, Target } from "lucide-react";
import { memo, useState, type ReactNode } from "react";
import type { ArtifactRef, BoardEntry, Message } from "../api/types";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime, shortId } from "../format";
import { cn } from "../lib/utils";
import { McpProvenance } from "../mcp/provenance";
import { menuItem } from "../shell/styles";
import { localized, useCopy, useI18n } from "../ui";
import { boardTone, hasNewerVersion } from "./board-model";
import { ClaimNow } from "./claims";
import { useTask } from "./context";
import { bodyParts, showMentions } from "./conversation-model";
import { taskWords } from "./copy";
import { isWorking } from "./model";
import { RunName } from "./run-name";

const text = localized(
  {
    reply: "Reply",
    replyTo: (author: string) => `Reply to ${author}`,
    more: (author: string) => `Message actions for ${author}`,
    useAsGoal: "Draft Goal revision from message",
    replies: (count: number) => (count === 1 ? "1 reply" : `${count} replies`),
    newer: (version: number) => `v${version} available`,
  },
  {
    reply: "返信",
    replyTo: (author) => `${author} に返信`,
    more: (author) => `${author} のメッセージ操作`,
    useAsGoal: "この内容をゴール改訂案に使う",
    replies: (count) => `${count} 件の返信`,
    newer: (version) => `最新版 v${version} あり`,
  },
);

/** Who wrote a Message: a person, a Run, or Aidash itself. */
export const useAuthorName = (): ((message: Message) => string) => {
  const words = useCopy(taskWords);
  const { runName, personName } = useTask();
  return (message) => {
    switch (message.author_kind) {
      case "run":
        return runName(message.author_id);
      case "person":
        return personName(message.author_id);
      case "system":
        return words.aidash;
    }
  };
};

/** The versions something refers to, each opening in the viewer. */
export const ArtifactLinks = ({
  refs,
  className,
}: {
  refs: readonly (ArtifactRef & { name?: string; note?: string })[];
  className?: string;
}) => {
  const { artifacts, showArtifact } = useTask();
  if (refs.length === 0) return null;
  return (
    <ul className={cn("flex min-w-0 flex-wrap gap-1.5", className)}>
      {refs.map((ref) => {
        const name =
          ref.name ??
          artifacts.find((artifact) => artifact.id === ref.artifact_id)?.name ??
          shortId(ref.artifact_id);
        return (
          <li
            key={`${ref.artifact_id}@${ref.version}`}
            className="min-w-0 max-w-full"
          >
            <button
              type="button"
              onClick={() => showArtifact(ref)}
              className="inline-flex h-6 max-w-full items-center gap-1.5 rounded-md border border-border-strong bg-surface px-2 text-xs text-foreground transition-colors duration-150 hover:bg-raised"
            >
              <FileText aria-hidden className="size-3 shrink-0 text-faint" />
              <span className="min-w-0 truncate">{name}</span>
              <span className="shrink-0 font-mono text-[11px] text-faint">
                v{ref.version}
              </span>
              {ref.note && (
                <span className="shrink-0 text-[11px] text-warning">
                  {ref.note}
                </span>
              )}
            </button>
          </li>
        );
      })}
    </ul>
  );
};

/** Somebody a Message is for, by name. */
export const MentionPill = ({ name }: { name: string }) => {
  return (
    <span className="inline-block max-w-full rounded bg-brand/15 px-1 font-medium text-brand">
      @{name}
    </span>
  );
};

/** A person's words as they typed them, a Run's as the Markdown it writes. */
export const MessageText = ({
  message,
  nameOf,
}: {
  message: Message;
  /** `null` for an id that stands for nobody known here. */
  nameOf: (id: string) => string | null;
}) => {
  const withPills = (text: string): ReactNode =>
    bodyParts(message, nameOf, text).map((part, index) =>
      "text" in part ? (
        part.text
      ) : (
        <MentionPill key={index} name={part.mention} />
      ),
    );
  return message.author_kind === "person" ? (
    <p className="whitespace-pre-wrap text-sm leading-relaxed [overflow-wrap:anywhere]">
      {withPills(message.body)}
    </p>
  ) : (
    <MarkdownText source={message.body} renderText={withPills} />
  );
};
/** The same inside the page of its Task. */
export const MessageBody = ({ message }: { message: Message }) => {
  const { mentionName } = useTask();
  return <MessageText message={message} nameOf={mentionName} />;
};

export const OriginalMessage = ({ id }: { id: string }) => {
  const { task } = useTask();
  const words = useCopy(taskWords);
  return (
    <Link
      to="/w/$ws/tasks/$task"
      params={{ ws: task.workspace_id, task: task.id }}
      search={{ message: id }}
      className="relative z-10 text-xs text-brand underline underline-offset-4"
    >
      {words.original}
    </Link>
  );
};

export const AddressBadges = ({
  message,
  runName,
}: {
  message: Message;
  runName: (id: string) => string | null;
}) => {
  const words = useCopy(taskWords);
  const { recipient_run_ids: ids, priority, reason } = message;
  if (!ids?.length && (!priority || priority === "normal")) return null;
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-xs">
      {ids?.map((id) => (
        <Badge key={id} tone="brand" title={id} className="max-w-full">
          <span className="truncate">@{runName(id) ?? id}</span> ·{" "}
          {id.slice(-8)}
        </Badge>
      ))}
      {priority === "urgent" && !ids?.length && !message.reply_to_id && (
        <Badge tone="brand">{words.allParticipants}</Badge>
      )}
      {priority && priority !== "normal" && (
        <Badge tone={priority === "urgent" ? "danger" : "warning"}>
          {words.priority[priority]}
        </Badge>
      )}
      {reason && (
        <span className="text-muted-foreground [overflow-wrap:anywhere]">
          {reason}
        </span>
      )}
    </div>
  );
};

/** Who said what kind of thing when, above a Message or a Board entry. */
const MessageMeta = ({
  message,
  showKind = true,
  children,
}: {
  message: Message;
  showKind?: boolean;
  children?: ReactNode;
}) => {
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const authorName = useAuthorName();
  return (
    <header className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
      <span className="min-w-0 truncate text-[13px] font-semibold text-foreground">
        {message.author_kind === "run" ? (
          <RunName id={message.author_id} />
        ) : (
          authorName(message)
        )}
      </span>
      {message.mcp_client && <McpProvenance provenance={message.mcp_client} />}
      {showKind && message.board_kind && (
        <Badge tone={boardTone[message.board_kind]}>
          {words.board[message.board_kind]}
        </Badge>
      )}
      <time
        dateTime={message.created_at}
        className="font-mono text-[11px] text-faint"
      >
        {formatDateTime(message.created_at, locale)}
      </time>
      {children}
    </header>
  );
};

/** What few people need for a Message, out of the way of the rest. */
const MoreActions = ({ message }: { message: Message }) => {
  const copy = useCopy(text);
  const { reviseGoal } = useTask();
  const authorName = useAuthorName();
  const [open, setOpen] = useState(false);
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          className="size-7"
          aria-label={copy.more(authorName(message))}
        >
          <Ellipsis aria-hidden />
        </Button>
      </PopoverTrigger>
      <PopoverContent align="end" className="w-60 p-1">
        <button
          type="button"
          className={menuItem}
          onClick={() => {
            setOpen(false);
            reviseGoal(message.body);
          }}
        >
          <Target aria-hidden />
          {copy.useAsGoal}
        </button>
      </PopoverContent>
    </Popover>
  );
};

/** One Message of the conversation. */
export const MessageItem = memo(
  ({
    message,
    answered,
    entry,
    reply,
  }: {
    message: Message;
    /** The Message it replies to. */
    answered?: Message;
    /** What is true now about what it names, while the Board is in view. */
    entry?: BoardEntry;
    reply: (message: Message) => void;
  }) => {
    const copy = useCopy(text);
    const { open, requester, mentionName, runName, task } = useTask();
    const canReply =
      message.author_kind !== "run" ||
      task.runs.some(
        (run) =>
          run.id === message.author_id &&
          run.role_kind === "participant" &&
          isWorking(run),
      );
    const authorName = useAuthorName();
    return (
      <article
        id={`message-${message.id}`}
        tabIndex={-1}
        className="grid min-w-0 gap-2 border-b border-border px-4 py-3.5 last:border-b-0 focus:bg-brand-soft md:px-6"
      >
        <MessageMeta message={message}>
          {open && (
            <span className="ml-auto flex gap-1">
              {canReply && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  aria-label={copy.replyTo(authorName(message))}
                  onClick={() => reply(message)}
                >
                  <Reply aria-hidden />
                  <span className="max-sm:sr-only">{copy.reply}</span>
                </Button>
              )}
              {requester && message.author_kind !== "system" && (
                <MoreActions message={message} />
              )}
            </span>
          )}
        </MessageMeta>
        <AddressBadges message={message} runName={runName} />
        {answered && (
          <p className="truncate border-l-2 border-border-strong pl-2.5 text-xs text-muted-foreground">
            {authorName(answered)}: {showMentions(answered, mentionName)}
          </p>
        )}
        {entry?.claim && <ClaimNow claim={entry.claim} />}
        <MessageBody message={message} />
        <ArtifactLinks
          refs={
            entry?.artifacts.map((artifact) => ({
              ...artifact,
              note: hasNewerVersion(artifact)
                ? copy.newer(artifact.newest_version)
                : undefined,
            })) ?? message.artifact_refs
          }
        />
        {entry && entry.replies > 0 && (
          <p className="text-[11px] text-faint">
            {copy.replies(entry.replies)}
          </p>
        )}
      </article>
    );
  },
);
