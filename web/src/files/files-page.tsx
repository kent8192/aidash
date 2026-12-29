import { useQuery } from "@tanstack/react-query";
import { FileText } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import {
  EmptyState,
  MainColumn,
  ScreenHeader,
  Section,
} from "../components/patterns";
import { SearchInput } from "../components/search-input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { formatBytes, formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { findFiles } from "./model";
import { UploadBox } from "./upload-box";

const text = localized(
  {
    title: "Files",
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
  },
  {
    title: "ファイル",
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
  },
);

export function FilesPage() {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const files = useQuery(queries.files(workspace.id));
  const [query, setQuery] = useState("");
  return (
    <>
      <ScreenHeader title={copy.title} />
      <MainColumn wide>
        <Section title={copy.add} description={copy.addBody}>
          <div className="max-w-[760px]">
            <UploadBox />
          </div>
        </Section>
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
                    <p className="text-xs text-muted-foreground">{copy.none}</p>
                  ) : (
                    <Table aria-label={copy.stored}>
                      <TableHeader>
                        <TableRow>
                          <TableHead>{copy.path}</TableHead>
                          <TableHead className="text-right">
                            {copy.version}
                          </TableHead>
                          <TableHead className="text-right">
                            {copy.size}
                          </TableHead>
                          <TableHead>{copy.added}</TableHead>
                        </TableRow>
                      </TableHeader>
                      <TableBody>
                        {shown.map((file) => (
                          <TableRow key={file.id}>
                            <TableCell className="font-mono text-xs [overflow-wrap:anywhere]">
                              {file.path}
                            </TableCell>
                            <TableCell className="text-right font-mono text-xs tabular">
                              {file.version}
                            </TableCell>
                            <TableCell className="whitespace-nowrap text-right font-mono text-xs tabular">
                              {formatBytes(file.size_bytes, locale)}
                            </TableCell>
                            <TableCell className="whitespace-nowrap font-mono text-xs text-muted-foreground">
                              {formatDateTime(file.created_at, locale)}
                            </TableCell>
                          </TableRow>
                        ))}
                      </TableBody>
                    </Table>
                  )}
                </div>
              );
            }}
          </Loaded>
        </Section>
      </MainColumn>
    </>
  );
}
