/**
 * How the dashboard can show a file, if it can.
 * HTML has a kind of its own because opening it here would run its scripts
 * with the dashboard's authority, so a person can only download it.
 */
export type FilePreviewKind =
  | "image"
  | "video"
  | "svg"
  | "markdown"
  | "csv"
  | "xlsx"
  | "pdf"
  | "html"
  | "unsupported";

const imageMediaTypes = new Set([
  "image/png",
  "image/jpeg",
  "image/jpg",
  "image/gif",
  "image/webp",
]);

const markdownMediaTypes = new Set([
  "text/markdown",
  "text/x-markdown",
  "application/markdown",
]);

const csvMediaTypes = new Set([
  "text/csv",
  "application/csv",
  "application/x-csv",
]);

const htmlMediaTypes = new Set(["text/html", "application/xhtml+xml"]);

const xlsxMediaType =
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

const videoExtensions: Record<string, string> = {
  mp4: "video/mp4",
  m4v: "video/mp4",
  webm: "video/webm",
  ogv: "video/ogg",
  mov: "video/quicktime",
};

const extensionKinds: Record<string, FilePreviewKind> = {
  png: "image",
  jpg: "image",
  jpeg: "image",
  gif: "image",
  webp: "image",
  svg: "svg",
  md: "markdown",
  markdown: "markdown",
  csv: "csv",
  xlsx: "xlsx",
  htm: "html",
  html: "html",
  pdf: "pdf",
};

export function normalizeMediaType(mediaType: string): string {
  return mediaType.split(";", 1)[0]?.trim().toLowerCase() ?? "";
}

/** The lower-case extension without its dot, or an empty string. */
export function fileExtension(fileName: string): string {
  const base = fileName.split(/[\\/]/).pop() ?? "";
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) return "";
  return base.slice(dot + 1).toLowerCase();
}

export function videoMediaType(fileName: string, mediaType: string): string {
  const normalized = normalizeMediaType(mediaType);
  if (normalized.startsWith("video/")) return normalized;
  if (normalized && normalized !== "application/octet-stream") return "";
  return videoExtensions[fileExtension(fileName)] ?? "";
}

function kindForMediaType(mediaType: string): FilePreviewKind | null {
  if (htmlMediaTypes.has(mediaType)) return "html";
  if (mediaType === "application/pdf") return "pdf";
  if (mediaType === "image/svg+xml") return "svg";
  if (imageMediaTypes.has(mediaType)) return "image";
  if (mediaType.startsWith("video/")) return "video";
  if (markdownMediaTypes.has(mediaType)) return "markdown";
  if (csvMediaTypes.has(mediaType)) return "csv";
  if (mediaType === xlsxMediaType) return "xlsx";
  return null;
}

/**
 * Chooses a renderer from the media type and, when the media type is generic
 * or unknown, from the file name. A specific media type wins: a version
 * labelled `text/html` is never handed to the image renderer just because
 * its name ends in `.png`.
 */
export function classifyFilePreview(
  fileName: string,
  mediaType: string,
): FilePreviewKind {
  const normalized = normalizeMediaType(mediaType);
  const byMediaType = kindForMediaType(normalized);
  if (byMediaType) return byMediaType;
  if (videoMediaType(fileName, mediaType)) return "video";
  const byExtension = extensionKinds[fileExtension(fileName)];
  if (byExtension) return byExtension;
  return "unsupported";
}
