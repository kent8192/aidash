import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { Check, Disclosure, Hint } from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Button } from "../components/ui/button";
import { formatBytes } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { findFiles } from "./model";
import { UploadBox } from "./upload-box";

/** Rows drawn at once; a search narrows down to the others. */
const SHOWN = 200;

const text = localized(
  {
    chosen: (count: number) =>
      count === 1 ? "1 file selected" : `${count} files selected`,
    search: "Filter files by path",
    chooseAll: (count: number) =>
      count === 1 ? "Select match" : `Select all ${count} matches`,
    clear: "Clear selection",
    none: "No files match your filter.",
    empty: "No files uploaded to this Workspace yet.",
    more: (count: number) =>
      `${count} more files available. Refine your search to view them.`,
    add: "Upload files from device",
  },
  {
    chosen: (count) => `${count} 件を選択中`,
    search: "ファイルパスで絞り込み",
    chooseAll: (count) => `一致した ${count} 件をすべて選択`,
    clear: "選択解除",
    none: "条件に一致するファイルがありません。",
    empty: "このワークスペースにはまだファイルがアップロードされていません。",
    more: (count) => `ほか ${count} 件あります。検索で絞り込んでください。`,
    add: "端末からファイルをアップロード",
  },
);

/** Chooses files of the Workspace by id, or uploads new ones and chooses them. */
export const FilePicker = ({
  chosen,
  choose,
}: {
  chosen: string[];
  /** Takes a function, as a finished upload adds to the newest choice. */
  choose: (change: (chosen: string[]) => string[]) => void;
}) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const files = useQuery(queries.files(workspace.id));
  const [query, setQuery] = useState("");
  const add = (ids: string[]) =>
    choose((known) => [...new Set([...known, ...ids])]);
  return (
    <div className="grid min-w-0 gap-2.5">
      <Loaded query={files}>
        {(all) => {
          if (all.length === 0) return <Hint>{copy.empty}</Hint>;
          const matches = findFiles(all, query);
          return (
            <>
              <div className="flex flex-wrap items-center gap-2">
                <SearchInput
                  label={copy.search}
                  value={query}
                  className="min-w-40 flex-1"
                  onChange={(event) => setQuery(event.target.value)}
                />
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={matches.length === 0}
                  onClick={() => add(matches.map((file) => file.id))}
                >
                  {copy.chooseAll(matches.length)}
                </Button>
              </div>
              <div className="grid max-h-44 content-start gap-1 overflow-y-auto rounded-md border border-border p-2">
                {matches.length === 0 && <Hint>{copy.none}</Hint>}
                {matches.slice(0, SHOWN).map((file) => (
                  <Check
                    key={file.id}
                    checked={chosen.includes(file.id)}
                    onChange={(event) =>
                      event.target.checked
                        ? add([file.id])
                        : choose((known) =>
                            known.filter((id) => id !== file.id),
                          )
                    }
                  >
                    {file.path}{" "}
                    <span className="font-mono text-[11px] text-faint">
                      {formatBytes(file.size_bytes, locale)}
                    </span>
                  </Check>
                ))}
                {matches.length > SHOWN && (
                  <Hint>{copy.more(matches.length - SHOWN)}</Hint>
                )}
              </div>
            </>
          );
        }}
      </Loaded>
      {chosen.length > 0 && (
        <p className="flex items-center gap-2 text-xs text-muted-foreground">
          <span role="status">{copy.chosen(chosen.length)}</span>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            onClick={() => choose(() => [])}
          >
            {copy.clear}
          </Button>
        </p>
      )}
      <Disclosure summary={copy.add}>
        <UploadBox onStored={(stored) => add(stored.map((file) => file.id))} />
      </Disclosure>
    </div>
  );
};
