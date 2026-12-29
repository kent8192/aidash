import { FileText, Reply, Target } from "lucide-react";
import { memo, type ReactNode } from "react";
import type { ArtifactRef, Message } from "../api/types";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime, shortId } from "../format";
import { cn } from "../lib/utils";
import { localized, useCopy, useI18n } from "../ui";
import { boardTone } from "./board-model";
import { useTask } from "./context";
import { showMentions } from "./conversation-model";
import { taskWords } from "./copy";

const text = localized(
  {
    reply: "Reply",
    replyTo: (author: string) => `Reply to ${author}`,
    useAsGoal: "Use as Goal draft",
  },
  {
    reply: "返信",
    replyTo: (author) => `${author} に返信`,
    useAsGoal: "ゴールの下書きにする",
  },
);

/** Who wrote a Message: a person, a Run, or Aidash itself. */
export function useAuthorName(): (message: Message) => string {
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
}

/** The versions something refers to, each opening in the viewer. */
export function ArtifactLinks({
  refs,
  className,
}: {
  refs: readonly (ArtifactRef & { name?: string; note?: string })[];
  className?: string;
}) {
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
}

/** A person's words as they typed them, a Run's as the Markdown it writes. */
export function MessageBody({ message }: { message: Message }) {
  const { mentionName } = useTask();
  const body = showMentions(message.body, mentionName);
  return message.author_kind === "person" ? (
    <p className="whitespace-pre-wrap text-sm leading-relaxed [overflow-wrap:anywhere]">
      {body}
    </p>
  ) : (
    <MarkdownText source={body} />
  );
}

/** Who said what kind of thing when, above a Message or a Board entry. */
export function MessageMeta({
  message,
  showKind = true,
  children,
}: {
  message: Message;
  showKind?: boolean;
  children?: ReactNode;
}) {
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const authorName = useAuthorName();
  return (
    <header className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
      <span className="min-w-0 truncate text-[13px] font-semibold text-foreground">
        {authorName(message)}
      </span>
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
}

/** One Message of the conversation. */
export const MessageItem = memo(function MessageItem({
  message,
  answered,
  reply,
}: {
  message: Message;
  /** The Message it replies to. */
  answered?: Message;
  reply: (message: Message) => void;
}) {
  const copy = useCopy(text);
  const { open, requester, reviseGoal, mentionName } = useTask();
  const authorName = useAuthorName();
  return (
    <article className="grid min-w-0 gap-2 border-b border-border px-4 py-3.5 last:border-b-0 md:px-6">
      <MessageMeta message={message}>
        {open && (
          <span className="ml-auto flex gap-1">
            {requester && message.author_kind !== "system" && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => reviseGoal(message.body)}
              >
                <Target aria-hidden />
                <span className="max-sm:sr-only">{copy.useAsGoal}</span>
              </Button>
            )}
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
          </span>
        )}
      </MessageMeta>
      {answered && (
        <p className="truncate border-l-2 border-border-strong pl-2.5 text-xs text-muted-foreground">
          {authorName(answered)}: {showMentions(answered.body, mentionName)}
        </p>
      )}
      <MessageBody message={message} />
      <ArtifactLinks refs={message.artifact_refs} />
    </article>
  );
});
