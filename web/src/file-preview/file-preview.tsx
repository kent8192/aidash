import { cn } from "../lib/utils";
import { useEffect, useState } from "react";
import { ImageFilePreview } from "./image-preview.tsx";
import { exceedsFilePreviewLimit } from "./limits.ts";
import { MarkdownFilePreview } from "./markdown-preview.tsx";
import { PdfFilePreview } from "./pdf-preview.tsx";
import { classifyFilePreview, videoMediaType } from "./preview-kind.ts";
import { SpreadsheetFilePreview } from "./spreadsheet-preview.tsx";
import {
  FilePreviewHtmlState,
  FilePreviewLimitState,
  FilePreviewUnsupportedState,
} from "./states.tsx";
import { TextFilePreview } from "./text-preview.tsx";
import type { FilePreviewVersion, SiblingFileResolver } from "./types.ts";

export interface FilePreviewRendererProps extends FilePreviewVersion {
  /**
   * Resolves Markdown images to sibling files of the same Artifact version.
   * Without it, Markdown images show their alt text with a note.
   */
  resolveRelativePath?: SiblingFileResolver;
  onDownload?: (version: FilePreviewVersion) => void;
  className?: string;
}

/**
 * The one dispatcher for file previews. Every branch either renders the file or
 * explains why it is not shown here; none shows bytes that are no text as text.
 */
export const FilePreviewRenderer = ({
  bytes,
  mediaType,
  fileName,
  resolveRelativePath,
  onDownload,
  className,
}: FilePreviewRendererProps) => {
  const version: FilePreviewVersion = { bytes, mediaType, fileName };
  const kind = classifyFilePreview(fileName, mediaType);

  switch (kind) {
    case "video":
      return exceedsFilePreviewLimit(bytes) ? (
        <FilePreviewLimitState version={version} onDownload={onDownload} />
      ) : (
        <VideoFilePreview {...version} className={className} />
      );
    case "image":
    case "svg":
      if (exceedsFilePreviewLimit(bytes)) {
        return (
          <div className={cn("min-w-0", className)}>
            <FilePreviewLimitState version={version} onDownload={onDownload} />
          </div>
        );
      }
      return (
        <ImageFilePreview
          bytes={bytes}
          mediaType={mediaType}
          fileName={fileName}
          className={className}
          onDownload={onDownload}
        />
      );
    case "markdown":
      if (exceedsFilePreviewLimit(bytes)) {
        return (
          <div className={cn("min-w-0", className)}>
            <FilePreviewLimitState version={version} onDownload={onDownload} />
          </div>
        );
      }
      return (
        <MarkdownFilePreview
          bytes={bytes}
          mediaType={mediaType}
          fileName={fileName}
          resolveRelativePath={resolveRelativePath}
          className={className}
          onDownload={onDownload}
        />
      );
    case "csv":
    case "tsv":
    case "xlsx":
      return (
        <SpreadsheetFilePreview
          kind={kind}
          bytes={bytes}
          mediaType={mediaType}
          fileName={fileName}
          className={className}
          onDownload={onDownload}
        />
      );
    case "json":
    case "text":
      return (
        <div className={cn("min-w-0", className)}>
          {exceedsFilePreviewLimit(bytes) ? (
            <FilePreviewLimitState version={version} onDownload={onDownload} />
          ) : (
            <TextFilePreview {...version} kind={kind} />
          )}
        </div>
      );
    case "pdf":
      return (
        <div className={cn("min-w-0", className)}>
          {exceedsFilePreviewLimit(bytes) ? (
            <FilePreviewLimitState version={version} onDownload={onDownload} />
          ) : (
            <PdfFilePreview bytes={bytes} />
          )}
        </div>
      );
    case "html":
      return (
        <div className={cn("min-w-0", className)}>
          <FilePreviewHtmlState version={version} onDownload={onDownload} />
        </div>
      );
    case "unsupported":
      return (
        <div className={cn("min-w-0", className)}>
          <FilePreviewUnsupportedState
            version={version}
            onDownload={onDownload}
          />
        </div>
      );
  }
};

const VideoFilePreview = ({
  bytes,
  mediaType,
  fileName,
  className,
}: FilePreviewVersion & { className?: string }) => {
  const [url, setUrl] = useState<string>();
  useEffect(() => {
    let live = true;
    let src: string | undefined;
    void Promise.resolve().then(() => {
      if (!live) return;
      src = URL.createObjectURL(
        new Blob([bytes], { type: videoMediaType(fileName, mediaType) }),
      );
      setUrl(src);
    });
    return () => {
      live = false;
      if (src) URL.revokeObjectURL(src);
    };
  }, [bytes, fileName, mediaType]);
  if (!url) return null;
  // A preview plays the exact bytes, including any embedded caption tracks.
  return (
    // eslint-disable-next-line jsx-a11y/media-has-caption
    <video
      src={url}
      aria-label={fileName}
      controls
      playsInline
      preload="metadata"
      className={cn("max-h-[70vh] w-full rounded-md object-contain", className)}
    />
  );
};
