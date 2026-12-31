import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Download } from "lucide-react";
import { queries } from "../api/queries";
import type { WorkspaceFile } from "../api/types";
import { Loaded } from "../components/form";
import { Button } from "../components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import { FilePreviewRenderer } from "../file-preview/file-preview";
import { resolveRelativeFilePath } from "../file-preview/relative-path";
import type { SiblingFileResolver } from "../file-preview/types";
import { saveFile } from "../save-file";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";

const text = localized({ download: "Download" }, { download: "ダウンロード" });

/** The newest version of one file of the Workspace, to read or download. */
export const FileViewer = ({
  file,
  files,
  close,
}: {
  file: WorkspaceFile;
  /** Where the images that a Markdown file names are looked for. */
  files: WorkspaceFile[];
  close: () => void;
}) => {
  const copy = useCopy(text);
  const { t } = useI18n();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const read = ({ id, version }: WorkspaceFile) =>
    queries.fileContent(workspace.id, id, version);
  const content = useQuery(read(file));
  const resolve: SiblingFileResolver = async (reference) => {
    const path = resolveRelativeFilePath(file.path, reference);
    const image = files.find((entry) => entry.path === path);
    return image
      ? {
          bytes: await client.fetchQuery(read(image)),
          mediaType: image.media_type,
          fileName: image.path,
        }
      : null;
  };
  return (
    <Sheet open onOpenChange={(open) => !open && close()}>
      <SheetContent
        closeLabel={t("close")}
        aria-describedby={undefined}
        className="w-[min(860px,100vw)] gap-0 p-0"
      >
        <SheetHeader className="flex-row flex-wrap items-center gap-x-3 gap-y-2 border-b border-border px-4 py-3 pr-12">
          <SheetTitle className="min-w-0 [overflow-wrap:anywhere]">
            {file.path}
          </SheetTitle>
          <span className="mr-auto font-mono text-xs text-faint">
            v{file.version}
          </span>
          {content.data && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => saveFile(content.data, file.path, file.media_type)}
            >
              <Download aria-hidden />
              {copy.download}
            </Button>
          )}
        </SheetHeader>
        <div className="grid min-h-0 flex-1 grid-cols-[minmax(0,1fr)] content-start gap-4 overflow-y-auto p-4">
          <Loaded query={content}>
            {(bytes) => (
              <FilePreviewRenderer
                bytes={bytes}
                mediaType={file.media_type}
                fileName={file.path}
                resolveRelativePath={resolve}
                onDownload={(shown) =>
                  saveFile(shown.bytes, shown.fileName, shown.mediaType)
                }
              />
            )}
          </Loaded>
        </div>
      </SheetContent>
    </Sheet>
  );
};
