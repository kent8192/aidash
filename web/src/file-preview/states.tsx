import { Button } from "../components/ui/button";
import { Notice } from "../components/patterns";
import { useI18n, type CopyKey } from "../ui";
import type { FilePreviewVersion } from "./types.ts";

export interface FilePreviewStateProps {
  version: FilePreviewVersion;
  onDownload?: (version: FilePreviewVersion) => void;
}

/** Why this file is not shown here, with its download instead. */
const NoPreview = ({
  reason,
  tone,
  version,
  onDownload,
}: FilePreviewStateProps & { reason: CopyKey; tone?: "warning" }) => {
  const { t } = useI18n();
  return (
    <div className="grid min-w-0 gap-2">
      <Notice tone={tone}>{t(reason)}</Notice>
      {onDownload && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="w-fit"
          onClick={() => onDownload(version)}
        >
          {t("filePreviewDownload")}
        </Button>
      )}
    </div>
  );
};
export const FilePreviewLimitState = (props: FilePreviewStateProps) => {
  return (
    <NoPreview tone="warning" reason="filePreviewTooLargeBody" {...props} />
  );
};
export const FilePreviewUnsupportedState = (props: FilePreviewStateProps) => {
  return <NoPreview reason="filePreviewUnsupportedBody" {...props} />;
};
export const FilePreviewHtmlState = (props: FilePreviewStateProps) => {
  return <NoPreview reason="filePreviewHtmlBody" {...props} />;
};
