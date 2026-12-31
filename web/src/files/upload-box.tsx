import { FileUp } from "lucide-react";
import { useId, useState } from "react";
import type { WorkspaceFile } from "../api/types";
import { Dot } from "../components/patterns";
import { ShareBar } from "../components/share-bar";
import { buttonVariants } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { formatBytes } from "../format";
import { cn } from "../lib/utils";
import { Field, localized, useCopy, useI18n } from "../ui";
import { isFolder } from "./model";
import { useUpload, type Upload } from "./use-upload";

const text = localized(
  {
    choose: "Select files",
    drop: "or drag & drop here",
    folder: "Target folder",
    folderHint:
      "Optional subdirectory (e.g. docs/specs). Leave blank for root.",
    folderInvalid: "Separate segments with /; . and .. are not permitted.",
    waiting: "Queued",
    checking: "Verifying",
    stored: "Uploaded",
    failed: "Upload failed",
    progress: "Upload queue",
  },
  {
    choose: "ファイルを選択",
    drop: "またはここにドラッグ＆ドロップ",
    folder: "保存先フォルダ",
    folderHint:
      "任意（例: docs/specs）。空欄にするとルート直下に保存されます。",
    folderInvalid: "/ 区切りで指定してください（. や .. は使用できません）。",
    waiting: "待機中",
    checking: "検証中",
    stored: "アップロード完了",
    failed: "失敗",
    progress: "アップロード状況",
  },
);

/** Adds files to the Workspace, by choosing or by dropping them. */
export const UploadBox = ({
  onStored,
}: {
  onStored?: (files: WorkspaceFile[]) => void;
}) => {
  const copy = useCopy(text);
  const input = useId();
  const { uploads, sending, send } = useUpload(onStored);
  const [folder, setFolder] = useState("");
  const [over, setOver] = useState(false);
  const valid = isFolder(folder);
  const ready = valid && !sending;
  const add = (files: FileList | null) => {
    if (ready && files?.length) send({ files: [...files], folder });
  };
  return (
    <div className="grid min-w-0 gap-3">
      <Field
        label={copy.folder}
        hint={
          valid ? (
            copy.folderHint
          ) : (
            <span className="text-destructive">{copy.folderInvalid}</span>
          )
        }
      >
        <Input
          value={folder}
          aria-invalid={!valid}
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setFolder(event.target.value)}
        />
      </Field>
      <div
        onDragOver={(event) => {
          event.preventDefault();
          setOver(true);
        }}
        onDragLeave={() => setOver(false)}
        onDrop={(event) => {
          event.preventDefault();
          setOver(false);
          add(event.dataTransfer.files);
        }}
        className={cn(
          "flex flex-wrap items-center gap-3 rounded-lg border border-dashed border-border-strong px-4 py-4 transition-colors duration-150",
          over && "border-brand-line bg-brand-soft",
        )}
      >
        <input
          id={input}
          type="file"
          multiple
          disabled={!ready}
          className="peer sr-only"
          onChange={(event) => {
            add(event.target.files);
            // Choosing the same file again has to count as a new choice.
            event.target.value = "";
          }}
        />
        <label
          htmlFor={input}
          className={cn(
            buttonVariants({ variant: "outline", size: "sm" }),
            "cursor-pointer peer-focus-visible:outline-2 peer-focus-visible:outline-offset-2 peer-focus-visible:outline-ring",
            !ready && "pointer-events-none opacity-45",
          )}
        >
          <FileUp aria-hidden />
          {copy.choose}
        </label>
        <span className="text-xs text-muted-foreground">{copy.drop}</span>
      </div>
      {uploads.length > 0 && (
        <ul aria-label={copy.progress} className="grid gap-1.5">
          {uploads.map((upload, index) => (
            <UploadRow key={index} upload={upload} />
          ))}
        </ul>
      )}
    </div>
  );
};

const UploadRow = ({ upload }: { upload: Upload }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { name, size, sent, stored, error } = upload;
  const state = error
    ? copy.failed
    : stored
      ? copy.stored
      : sent === 0
        ? copy.waiting
        : sent < size
          ? `${formatBytes(sent, locale)} / ${formatBytes(size, locale)}`
          : copy.checking;
  return (
    <li className="grid gap-1 text-xs">
      <span className="flex min-w-0 items-center gap-2">
        <Dot tone={error ? "danger" : stored ? "success" : "brand"} />
        <span className="min-w-0 flex-1 truncate">{name}</span>
        <span
          role="status"
          className="shrink-0 font-mono text-[11px] text-faint"
        >
          {state}
        </span>
      </span>
      {error ? (
        <span className="pl-3.5 text-destructive">{error}</span>
      ) : (
        !stored && (
          <ShareBar
            parts={[{ share: size ? sent / size : 0, tone: "brand" }]}
          />
        )
      )}
    </li>
  );
};
