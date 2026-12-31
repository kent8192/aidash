import { useEffect, useMemo, useState, type ReactNode } from "react";
import { Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { cn } from "../lib/utils";
import { useI18n, type CopyKey } from "../ui";
import { imageMediaType, isPreviewImageType } from "./image.ts";
import { exceedsFilePreviewLimit, FILE_PREVIEW_BYTE_LIMIT } from "./limits.ts";
import {
  isHttpSafeUrl,
  parseMarkdown,
  type MarkdownBlock,
  type MarkdownInline,
} from "./markdown.ts";
import { FilePreviewLimitState } from "./states.tsx";
import { decodeUtf8 } from "./text.ts";
import type { FilePreviewVersion, SiblingFileResolver } from "./types.ts";

export interface MarkdownFilePreviewProps extends FilePreviewVersion {
  resolveRelativePath?: SiblingFileResolver;
  className?: string;
  onDownload?: (version: FilePreviewVersion) => void;
}

/**
 * Markdown without raw HTML: the parser drops HTML tags, external links are
 * plain text unless they are http/https, and images are sibling files of the
 * same Artifact version, found through the caller's resolver.
 */
export const MarkdownFilePreview = ({
  bytes,
  mediaType,
  fileName,
  resolveRelativePath,
  className,
  onDownload,
}: MarkdownFilePreviewProps) => {
  const { t } = useI18n();
  const decoded = useMemo(() => decodeUtf8(bytes), [bytes]);

  if (exceedsFilePreviewLimit(bytes)) {
    return (
      <FilePreviewLimitState
        version={{ bytes, mediaType, fileName }}
        onDownload={onDownload}
      />
    );
  }
  if (!decoded.ok) {
    return (
      <div className="grid min-w-0 gap-2">
        <Notice tone="warning">{t("filePreviewMarkdownNotUtf8")}</Notice>
        {onDownload && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="w-fit"
            onClick={() => onDownload({ bytes, mediaType, fileName })}
          >
            {t("filePreviewDownload")}
          </Button>
        )}
      </div>
    );
  }
  return (
    <MarkdownText
      source={decoded.text}
      resolveRelativePath={resolveRelativePath}
      className={className}
    />
  );
};

type RenderText = (text: string) => ReactNode;
const asWritten: RenderText = (text) => text;

/** Markdown a Run wrote, such as a message, an answer or a note. */
export const MarkdownText = ({
  source,
  resolveRelativePath,
  renderText = asWritten,
  className,
}: {
  source: string;
  resolveRelativePath?: SiblingFileResolver;
  /** Draws a piece of the text, such as one that names somebody. */
  renderText?: RenderText;
  className?: string;
}) => {
  const blocks = useMemo(() => parseMarkdown(source), [source]);
  return (
    <div
      className={cn(
        "grid min-w-0 gap-3 text-sm leading-relaxed [overflow-wrap:anywhere]",
        className,
      )}
    >
      {blocks.map((block, index) => (
        <MarkdownBlockView
          key={index}
          block={block}
          resolveRelativePath={resolveRelativePath}
          renderText={renderText}
        />
      ))}
    </div>
  );
};

const MarkdownBlockView = ({
  block,
  resolveRelativePath,
  renderText,
}: {
  block: MarkdownBlock;
  resolveRelativePath?: SiblingFileResolver;
  renderText: RenderText;
}) => {
  switch (block.kind) {
    case "heading": {
      const Tag = (["h1", "h2", "h3", "h4", "h5", "h6"] as const)[
        block.level - 1
      ];
      return (
        <Tag className="mt-2 font-semibold text-foreground first:mt-0">
          <InlineNodes
            nodes={block.children}
            resolveRelativePath={resolveRelativePath}
            renderText={renderText}
          />
        </Tag>
      );
    }
    case "paragraph":
      return (
        <p>
          <InlineNodes
            nodes={block.children}
            resolveRelativePath={resolveRelativePath}
            renderText={renderText}
          />
        </p>
      );
    case "code":
      return (
        <pre className="max-h-[60vh] overflow-auto rounded-md border border-border bg-raised p-3 font-mono text-xs leading-relaxed text-foreground">
          <code>{renderText(block.text)}</code>
        </pre>
      );
    case "list": {
      const items = block.items.map((item, index) => (
        <li key={index}>
          <InlineNodes
            nodes={item}
            resolveRelativePath={resolveRelativePath}
            renderText={renderText}
          />
        </li>
      ));
      return block.ordered ? (
        <ol className="grid list-decimal gap-1 pl-5">{items}</ol>
      ) : (
        <ul className="grid list-disc gap-1 pl-5">{items}</ul>
      );
    }
    case "blockquote":
      return (
        <blockquote className="border-l-2 border-border pl-3 text-muted-foreground">
          <div className="grid gap-2">
            {block.blocks.map((child, index) => (
              <MarkdownBlockView
                key={index}
                block={child}
                resolveRelativePath={resolveRelativePath}
                renderText={renderText}
              />
            ))}
          </div>
        </blockquote>
      );
    case "rule":
      return <hr className="border-border" />;
  }
};

const InlineNodes = ({
  nodes,
  resolveRelativePath,
  renderText,
}: {
  nodes: MarkdownInline[];
  resolveRelativePath?: SiblingFileResolver;
  renderText: RenderText;
}) => {
  return (
    <>
      {nodes.map((node, index) => {
        switch (node.kind) {
          case "text":
            return <span key={index}>{renderText(node.text)}</span>;
          case "strong":
            return <strong key={index}>{renderText(node.text)}</strong>;
          case "em":
            return <em key={index}>{renderText(node.text)}</em>;
          case "code":
            return (
              <code
                key={index}
                className="rounded bg-raised px-1 py-0.5 font-mono text-[0.9em]"
              >
                {renderText(node.text)}
              </code>
            );
          case "link":
            return isHttpSafeUrl(node.href) ? (
              <a
                key={index}
                href={node.href}
                target="_blank"
                rel="noopener noreferrer"
                className="text-brand underline underline-offset-2"
              >
                {renderText(node.text)}
              </a>
            ) : (
              <span key={index}>{renderText(node.text)}</span>
            );
          case "image":
            return (
              <MarkdownImage
                key={`${node.path}:${index}`}
                path={node.path}
                alt={node.alt}
                resolveRelativePath={resolveRelativePath}
              />
            );
          case "image-refused":
            return (
              <ImageRefusal
                key={index}
                alt={node.alt}
                note="filePreviewMarkdownImageRefused"
              />
            );
        }
      })}
    </>
  );
};

const MarkdownImage = ({
  path,
  alt,
  resolveRelativePath,
}: {
  path: string;
  alt: string;
  resolveRelativePath?: SiblingFileResolver;
}) => {
  const [state, setState] = useState<
    | { status: "pending" }
    | { status: "ready"; url: string }
    | { status: "refused"; note: CopyKey }
  >({ status: "pending" });

  useEffect(() => {
    let cancelled = false;
    let objectUrl: string | undefined;
    void Promise.resolve()
      .then(() => resolveRelativePath?.(path) ?? null)
      .then((version) => {
        if (cancelled) return;
        if (!version) {
          setState({
            status: "refused",
            note: "filePreviewMarkdownImageMissing",
          });
          return;
        }
        if (version.bytes.byteLength > FILE_PREVIEW_BYTE_LIMIT) {
          setState({
            status: "refused",
            note: "filePreviewMarkdownImageTooLarge",
          });
          return;
        }
        if (!isPreviewImageType(version.mediaType, version.fileName || path)) {
          setState({
            status: "refused",
            note: "filePreviewMarkdownImageNotImage",
          });
          return;
        }
        objectUrl = URL.createObjectURL(
          new Blob([version.bytes], {
            type: imageMediaType(version.mediaType, version.fileName || path),
          }),
        );
        setState({ status: "ready", url: objectUrl });
      })
      .catch(() => {
        if (!cancelled) {
          setState({
            status: "refused",
            note: "filePreviewMarkdownImageMissing",
          });
        }
      });
    return () => {
      cancelled = true;
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    };
  }, [path, resolveRelativePath]);

  if (state.status === "pending") {
    return <span className="text-muted-foreground">{alt || path}</span>;
  }
  if (state.status === "refused") {
    return <ImageRefusal alt={alt || path} note={state.note} />;
  }
  return (
    <img
      src={state.url}
      alt={alt}
      className="my-1 max-h-[60vh] w-auto max-w-full rounded-md border border-border bg-background object-contain"
    />
  );
};

const ImageRefusal = ({ alt, note }: { alt: string; note: CopyKey }) => {
  const { t } = useI18n();
  return (
    <span className="text-muted-foreground">
      {alt} <span className="text-faint">({t(note)})</span>
    </span>
  );
};
