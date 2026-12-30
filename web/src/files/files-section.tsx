import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Download, FileText } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { messageOf } from "../api/errors";
import { queries } from "../api/queries";
import type { WorkspaceFile } from "../api/types";
import { Loaded } from "../components/form";
import { EmptyState, Section } from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Button } from "../components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { formatBytes, formatDateTime } from "../format";
import { saveFile } from "../save-file";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { FileViewer } from "./file-viewer";
import { findFiles } from "./model";
import { UploadBox } from "./upload-box";

const text = localized(
  {
    add: "Add files",
    addBody:
      "Reference and input files for Tasks. Every participant of this Workspace can use them. A file with a path that is taken becomes its next version. What Tasks produce appears as Artifacts in each Task.",
    stored: "Files in this Workspace",
    search: "Find a file by its path",
    none: "No file matches.",
    empty: "No files yet",
    emptyBody: "Add files above, then choose them when you start a Task.",
    path: "Path",
    version: "Version",
    size: "Size",
    added: "Added",
    download: "Download",
    downloadNamed: (path: string) => `Download ${path}`,
  },
  {
    add: "ファイルを追加",
    addBody:
      "タスクの入力や参考資料に使うファイルです。このワークスペースの参加者全員が使えます。同じパスに追加すると、そのファイルの新しい版になります。タスクが作ったものは、各タスクのアーティファクトに表示されます。",
    stored: "このワークスペースのファイル",
    search: "パスで探す",
    none: "一致するファイルがありません。",
    empty: "ファイルはまだありません",
    emptyBody:
      "上でファイルを追加すると、タスクを始めるときに選べるようになります。",
    path: "パス",
    version: "版",
    size: "サイズ",
    added: "追加日時",
    download: "ダウンロード",
    downloadNamed: (path) => `${path} をダウンロード`,
  },
);

/** The files of the Workspace, to add to, open and download. */
export function FilesSection() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const files = useQuery(queries.files(workspace.id));
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState<WorkspaceFile>();
  return (
    <>
      <Section title={copy.stored}>
        <Loaded query={files}>
          {(all) => {
            if (all.length === 0)
              return (
                <EmptyState icon={<FileText />} title={copy.empty}>
                  {copy.emptyBody}
                </EmptyState>
              );
            const shown = findFiles(all, query);
            return (
              <div className="grid min-w-0 gap-3">
                <SearchInput
                  label={copy.search}
                  value={query}
                  className="max-w-sm"
                  onChange={(event) => setQuery(event.target.value)}
                />
                {shown.length === 0 ? (
                  <p role="status" className="text-xs text-muted-foreground">
                    {copy.none}
                  </p>
                ) : (
                  <FileTable files={shown} open={setOpen} />
                )}
                {open && (
                  <FileViewer
                    file={open}
                    files={all}
                    close={() => setOpen(undefined)}
                  />
                )}
              </div>
            );
          }}
        </Loaded>
      </Section>
      <Section title={copy.add} description={copy.addBody}>
        <div className="max-w-[760px]">
          <UploadBox />
        </div>
      </Section>
    </>
  );
}

function FileTable({
  files,
  open,
}: {
  files: WorkspaceFile[];
  open: (file: WorkspaceFile) => void;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const download = useMutation({
    mutationFn: ({ id, version }: WorkspaceFile) =>
      client.fetchQuery(queries.fileContent(workspace.id, id, version)),
    onSuccess: (bytes, file) => saveFile(bytes, file.path, file.media_type),
    onError: (error) => toast.error(messageOf(error)),
  });
  return (
    <Table aria-label={copy.stored}>
      <TableHeader>
        <TableRow>
          <TableHead>{copy.path}</TableHead>
          <TableHead className="text-right">{copy.version}</TableHead>
          <TableHead className="text-right">{copy.size}</TableHead>
          <TableHead className="hidden @xl/main:table-cell">
            {copy.added}
          </TableHead>
          <TableHead>
            <span className="sr-only">{copy.download}</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {files.map((file) => (
          <TableRow key={file.id}>
            <TableCell className="min-w-40">
              <button
                type="button"
                className="text-left font-mono text-xs underline-offset-2 [overflow-wrap:anywhere] hover:underline"
                onClick={() => open(file)}
              >
                {file.path}
              </button>
            </TableCell>
            <TableCell className="text-right font-mono text-xs tabular">
              {file.version}
            </TableCell>
            <TableCell className="whitespace-nowrap text-right font-mono text-xs tabular">
              {formatBytes(file.size_bytes, locale)}
            </TableCell>
            <TableCell className="hidden whitespace-nowrap font-mono text-xs text-muted-foreground @xl/main:table-cell">
              {formatDateTime(file.created_at, locale)}
            </TableCell>
            <TableCell className="text-right">
              <Button
                type="button"
                variant="ghost"
                size="icon"
                title={copy.download}
                aria-label={copy.downloadNamed(file.path)}
                disabled={
                  download.isPending && download.variables.id === file.id
                }
                onClick={() => download.mutate(file)}
              >
                <Download aria-hidden />
              </Button>
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}
