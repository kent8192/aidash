/**
 * One file's bytes, as the caller read them. A preview never fetches anything
 * itself, so it cannot show more than the person was allowed to read.
 */
export interface FilePreviewVersion {
  readonly bytes: ArrayBuffer;
  readonly mediaType: string;
  readonly fileName: string;
}

/**
 * Finds an image a Markdown file refers to among the files of the same
 * Artifact version. The reference is the path as written, without surrounding
 * whitespace. The callback returns `null` for anything else: a file of another
 * version would show something other than what the person opened.
 */
export type SiblingFileResolver = (
  relativePath: string,
) => FilePreviewVersion | null | Promise<FilePreviewVersion | null>;
