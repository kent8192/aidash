import { Check, Copy } from "lucide-react";
import { useMemo, useState } from "react";
import { toast } from "sonner";
import { messageOf } from "../api/errors";
import { FilterTabs } from "../components/filter-tabs";
import { Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { localized, useCopy } from "../ui";
import { formatJson } from "./json-format.ts";
import { linesOf, readText } from "./text.ts";
import type { FilePreviewVersion } from "./types.ts";

const text = localized(
  {
    copy: "Copy text",
    copied: "Copied",
    lines: (count: number) => `${count} lines`,
    formatted: "Formatted JSON",
    raw: "Raw",
    binary: "This file contains binary data and can't be shown as text.",
  },
  {
    copy: "テキストをコピー",
    copied: "コピーしました",
    lines: (count) => `全 ${count} 行`,
    formatted: "整形表示",
    raw: "原文",
    binary: "バイナリデータを含むためテキストとして表示できません。",
  },
);

const shapes = ["formatted", "raw"] as const;

/** A text file as it was written, line by line. Nothing in it is run. */
export const TextFilePreview = ({
  bytes,
  fileName,
  kind,
}: FilePreviewVersion & { kind: "json" | "text" }) => {
  const copy = useCopy(text);
  const raw = useMemo(() => readText(bytes), [bytes]);
  const formatted = useMemo(
    () => (kind === "json" && raw !== null ? formatJson(raw) : null),
    [kind, raw],
  );
  const [shape, setShape] = useState<(typeof shapes)[number]>("formatted");
  const [copied, setCopied] = useState<string>();
  const shown = shape === "formatted" ? (formatted ?? raw) : raw;
  const lines = useMemo(() => linesOf(shown ?? ""), [shown]);
  if (shown === null) return <Notice tone="warning">{copy.binary}</Notice>;
  const isCopied = copied === shown;
  const write = async () => {
    try {
      await navigator.clipboard.writeText(shown);
      setCopied(shown);
    } catch (error) {
      // Refused, or not offered at all outside a secure origin.
      toast.error(messageOf(error));
    }
  };
  return (
    <div className="grid min-w-0 gap-2">
      <div className="flex flex-wrap items-center gap-2">
        {formatted !== null && (
          <FilterTabs
            label={fileName}
            value={shape}
            onChange={setShape}
            options={shapes.map((value) => ({ value, label: copy[value] }))}
          />
        )}
        <span className="ml-auto font-mono text-[11px] text-faint tabular">
          {copy.lines(lines.length)}
        </span>
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => void write()}
        >
          {isCopied ? <Check aria-hidden /> : <Copy aria-hidden />}
          {isCopied ? copy.copied : copy.copy}
        </Button>
      </div>
      <Lines lines={lines} />
    </div>
  );
};

const BLOCK = 200;
const LINE_HEIGHT = 18;
/** So many blocks at first, and again whenever someone nears their end. */
const BLOCKS = 50;
const NEAR_END = 2_000;
/**
 * The browser only lays out the blocks of lines that are in view. The others
 * come while someone scrolls, because a file can hold millions of lines.
 */
const Lines = ({ lines }: { lines: string[] }) => {
  const digits = String(lines.length).length;
  const [most, setMost] = useState(BLOCKS);
  const blocks = Math.ceil(lines.length / BLOCK);
  return (
    <div
      onScroll={({
        currentTarget: { scrollHeight, scrollTop, clientHeight },
      }) => {
        if (most < blocks && scrollHeight - scrollTop - clientHeight < NEAR_END)
          setMost(most + BLOCKS);
      }}
      className="max-h-[70vh] overflow-auto rounded-md border border-border bg-raised py-2 font-mono text-xs"
    >
      {Array.from({ length: Math.min(blocks, most) }, (_, block) => {
        const start = block * BLOCK;
        const own = lines.slice(start, start + BLOCK);
        const height = own.length * LINE_HEIGHT;
        return (
          <div
            key={block}
            className="flex w-max min-w-full"
            style={{
              contentVisibility: "auto",
              containIntrinsicSize: `auto 100% auto ${height}px`,
              lineHeight: `${LINE_HEIGHT}px`,
            }}
          >
            <pre
              aria-hidden
              className="sticky left-0 shrink-0 select-none border-r border-border bg-raised px-3 text-right text-faint"
            >
              <span
                className="inline-block"
                style={{ minWidth: `${digits}ch` }}
              >
                {own.map((_, index) => start + index + 1).join("\n")}
              </span>
            </pre>
            <pre className="px-3 text-foreground">{own.join("\n")}</pre>
          </div>
        );
      })}
    </div>
  );
};
