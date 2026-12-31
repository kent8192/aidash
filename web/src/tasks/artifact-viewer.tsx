import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Download, Puzzle } from "lucide-react";
import { queries } from "../api/queries";
import type { Artifact, ArtifactRef } from "../api/types";
import { Loaded } from "../components/form";
import { Disclosure, Facts, Hint, type Fact } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import { FilePreviewRenderer } from "../file-preview/file-preview";
import type { SiblingFileResolver } from "../file-preview/types";
import { formatBytes, formatDateTime } from "../format";
import { saveFile } from "../save-file";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { isVersion, siblingArtifact } from "./artifacts-model";
import { useTask } from "./context";

const text = localized(
  {
    artifact: "Artifact",
    download: "Download",
    details: "Metadata",
    author: "Published by",
    published: "Timestamp",
    size: "Size",
    type: "Media type",
    digest: "SHA-256",
    input: "Input revision",
    range: "Completed range",
    files: (count: number) => (count === 1 ? "1 file" : `${count} files`),
    plugin: "Import as Plugin",
    missing: "This Artifact version isn't available in this Task.",
  },
  {
    artifact: "成果物",
    download: "ダウンロード",
    details: "メタデータ",
    author: "公開者",
    published: "公開日時",
    size: "サイズ",
    type: "メディアタイプ",
    digest: "SHA-256",
    input: "入力バージョン",
    range: "処理済み範囲",
    files: (count) => `ファイル ${count} 件`,
    plugin: "プラグインとして取り込む",
    missing: "指定されたバージョンの成果物はこのタスクに存在しません。",
  },
);

/** One exact version: its content, a download and where it came from. */
export const ArtifactViewer = ({
  artifact: ref,
  close,
}: {
  artifact: ArtifactRef;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const { t } = useI18n();
  const { workspace, administers } = useWorkspace();
  const { task, open, artifacts } = useTask();
  const known = artifacts.find((entry) => isVersion(entry, ref));
  // Only a version that the page has not heard of yet is asked for.
  const published = useQuery({
    ...queries.artifacts(workspace.id, task.id, open),
    enabled: !known,
  });
  const artifact =
    known ?? published.data?.find((entry) => isVersion(entry, ref));
  const content = useQuery(
    queries.artifactContent(workspace.id, ref.artifact_id, ref.version),
  );
  return (
    <Sheet open onOpenChange={(open) => !open && close()}>
      <SheetContent
        closeLabel={t("close")}
        aria-describedby={undefined}
        className="w-[min(860px,100vw)] gap-0 p-0"
      >
        <SheetHeader className="flex-row flex-wrap items-center gap-x-3 gap-y-2 border-b border-border px-4 py-3 pr-12">
          <SheetTitle className="min-w-0 [overflow-wrap:anywhere]">
            {artifact?.name ?? copy.artifact}
          </SheetTitle>
          <span className="mr-auto font-mono text-xs text-faint">
            v{ref.version}
          </span>
          {artifact?.files_manifest && administers && (
            <Button asChild variant="outline" size="sm">
              <Link
                to="/t/$tenant/registry"
                params={{ tenant: workspace.tenant_id }}
                search={{
                  kind: "plugins",
                  workspace: workspace.id,
                  task: artifact.task_id,
                  artifact: artifact.id,
                  version: artifact.version,
                }}
              >
                <Puzzle aria-hidden />
                {copy.plugin}
              </Link>
            </Button>
          )}
          {artifact && content.data && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() =>
                saveFile(content.data, artifact.name, artifact.media_type)
              }
            >
              <Download aria-hidden />
              {copy.download}
            </Button>
          )}
        </SheetHeader>
        <div className="grid min-h-0 flex-1 grid-cols-[minmax(0,1fr)] content-start gap-4 overflow-y-auto p-4">
          {artifact ? (
            <>
              {/* A folder has nothing to show but its files. */}
              <Disclosure
                summary={copy.details}
                open={artifact.files_manifest !== null || undefined}
              >
                <ArtifactFacts artifact={artifact} />
              </Disclosure>
              <Loaded query={content}>
                {(bytes) => <Preview artifact={artifact} bytes={bytes} />}
              </Loaded>
            </>
          ) : (
            <Loaded query={published}>
              {() => <Hint>{copy.missing}</Hint>}
            </Loaded>
          )}
        </div>
      </SheetContent>
    </Sheet>
  );
};

const Preview = ({
  artifact,
  bytes,
}: {
  artifact: Artifact;
  bytes: ArrayBuffer;
}) => {
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { artifacts } = useTask();
  const resolve: SiblingFileResolver = async (reference) => {
    const image = siblingArtifact(artifacts, artifact, reference);
    return (
      image && {
        bytes: await client.fetchQuery(
          queries.artifactContent(workspace.id, image.id, image.version),
        ),
        mediaType: image.media_type,
        fileName: image.name,
      }
    );
  };
  return (
    <FilePreviewRenderer
      bytes={bytes}
      mediaType={artifact.media_type}
      fileName={artifact.name}
      resolveRelativePath={resolve}
      onDownload={(file) => saveFile(file.bytes, file.fileName, file.mediaType)}
    />
  );
};

const ArtifactFacts = ({ artifact }: { artifact: Artifact }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { runName } = useTask();
  const { completed_range: range, files_manifest: files } = artifact;
  const facts: Fact[] = [
    [copy.author, runName(artifact.author_run_id)],
    [copy.published, formatDateTime(artifact.created_at, locale), true],
    [copy.size, formatBytes(artifact.size_bytes, locale), true],
    [copy.type, artifact.media_type, true],
    [copy.digest, artifact.sha256, true],
  ];
  if (artifact.input_version)
    facts.push([copy.input, artifact.input_version, true]);
  if (range)
    facts.push([
      copy.range,
      `${range.unit} ${range.from}–${range.through}`,
      true,
    ]);
  return (
    <>
      <Facts items={facts} />
      {files && (
        <div className="grid gap-1.5">
          <Hint>{copy.files(files.length)}</Hint>
          <ul className="grid max-h-60 gap-0.5 overflow-y-auto font-mono text-[11px] text-muted-foreground">
            {files.map((file) => (
              <li key={file.path} className="flex gap-3">
                <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                  {file.path}
                </span>
                <span className="shrink-0 text-faint">
                  {formatBytes(file.size_bytes, locale)}
                </span>
              </li>
            ))}
          </ul>
        </div>
      )}
    </>
  );
};
