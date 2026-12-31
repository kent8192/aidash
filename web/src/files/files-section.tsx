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
    add: "Upload files",
    addBody:
      "Shared input and reference files accessible to all Participants in this Workspace. Uploading to an existing path creates a new version. Task outputs appear as Artifacts inside each Task.",
    stored: "Workspace files",
    search: "Filter files by path",
    none: "No files match your filter.",
    empty: "No files uploaded yet",
    emptyBody: "Upload files below to attach them when creating Tasks.",
    path: "File path",
    version: "Rev",
    size: "Size",
    added: "Uploaded",
    download: "Download",
    downloadNamed: (path: string) => `Download ${path}`,
  },
  {
    add: "ファイルをアップロード",
    addBody:
      "タスクの入力・参照資料としてワークスペース全体で共有されます。同名パスへ再アップロードすると新バージョンが作成されます。タスクの生成物は各タスクの成果物に表示されます。",
    stored: "ワークスペースファイル",
    search: "ファイルパスで絞り込み",
    none: "条件に一致するファイルがありません。",
    empty: "ファイルはまだありません",
    emptyBody: "下のエリアからアップロードすると、タスク開始時に選択できます。",
    path: "ファイルパス",
    version: "版",
    size: "サイズ",
    added: "登録日時",
    download: "ダウンロード",
    downloadNamed: (path) => `${path} をダウンロード`,
  },
);

/** The files of the Workspace, to add to, open and download. */
export const FilesSection = () => {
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
};

const FileTable = ({
  files,
  open,
}: {
  files: WorkspaceFile[];
  open: (file: WorkspaceFile) => void;
}) => {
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
};
