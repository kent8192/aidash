import { Link } from "@tanstack/react-router";
import { ArrowUpRight } from "lucide-react";
import { useMemo, useState } from "react";
import type { ConfiguratorDiff, ConfiguratorDiffField } from "../api/types";
import { cn } from "../lib/utils";
import { useTenant } from "../tenants/context";
import { useCopy, useI18n } from "../ui";
import { configuratorCopy } from "./copy";
import {
  codeTokens,
  diffLines,
  isCode,
  readableField,
  registryKindOf,
  type CodeToken,
  type DiffLine,
} from "./model";

const PREVIEW_LINES = 12;

const mark = { created: "+", updated: "~", removed: "−" } as const;
const markColor = {
  created: "text-success",
  updated: "text-warning",
  removed: "text-destructive",
} as const;

/** What one tool call changed about one item, field by field. */
export function ChangeView({ change }: { change: ConfiguratorDiff }) {
  const copy = useCopy(configuratorCopy);
  const { locale } = useI18n();
  const title = copy.changes[change.change](copy.kinds[change.target_kind]);
  return (
    <section
      aria-label={`${title}: ${change.label}`}
      className="min-w-0 overflow-hidden rounded-md border border-border bg-background"
    >
      <header className="flex min-w-0 items-center gap-2 px-2.5 py-1.5 text-xs">
        <span
          aria-hidden
          className={cn("w-2 font-mono font-medium", markColor[change.change])}
        >
          {mark[change.change]}
        </span>
        <span className="shrink-0 text-muted-foreground">{title}</span>
        <span className="min-w-0 flex-1 truncate font-medium text-foreground">
          {change.label}
        </span>
        {change.change !== "removed" && <ItemLink change={change} />}
      </header>
      {change.fields.length > 0 && (
        <dl className="border-t border-border py-1">
          {change.fields.map((entry) => (
            <FieldView
              key={entry.field}
              change={readableField(entry, locale)}
              code={isCode(change, entry.field)}
            />
          ))}
        </dl>
      )}
    </section>
  );
}

const linkClass =
  "-my-1 inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors duration-150 hover:bg-accent hover:text-foreground";
/** The screen where people find what was changed. */
function ItemLink({
  change: { target_kind, target_id, label },
}: {
  change: ConfiguratorDiff;
}) {
  const copy = useCopy(configuratorCopy);
  const { tenant } = useTenant();
  const shared = {
    params: { tenant: tenant.id },
    className: linkClass,
    "aria-label": copy.open(label),
    children: <ArrowUpRight aria-hidden className="size-3.5" />,
  };
  const item = target_id ?? undefined;
  const kind = registryKindOf(target_kind);
  if (kind)
    return (
      <Link to="/t/$tenant/registry" search={{ kind, item }} {...shared} />
    );
  return target_kind === "budget" ? (
    <Link to="/t/$tenant/spending" {...shared} />
  ) : (
    <Link
      to="/t/$tenant/settings"
      search={target_kind === "workspace" ? { workspace: item } : {}}
      {...shared}
    />
  );
}

function FieldView({
  change: { field, before, after },
  code,
}: {
  change: ConfiguratorDiffField;
  code: boolean;
}) {
  const copy = useCopy(configuratorCopy);
  const [all, setAll] = useState(false);
  const lines = useMemo(() => diffLines(before, after), [before, after]);
  const shown = all ? lines : lines.slice(0, PREVIEW_LINES);
  const hidden = lines.length - shown.length;
  return (
    <div className="grid min-w-0 sm:grid-cols-[9.5rem_minmax(0,1fr)]">
      <dt className="truncate px-2.5 font-mono text-[11px] leading-5 text-faint">
        {field}
      </dt>
      <dd className="min-w-0 font-mono text-xs leading-5">
        {shown.map((line, index) =>
          line.kind === "skipped" ? (
            <p key={index} className="px-2 text-[11px] text-faint">
              ⋯ {copy.skipped(line.count)}
            </p>
          ) : (
            <LineView key={index} line={line} code={code} />
          ),
        )}
        {hidden > 0 && (
          <button
            type="button"
            className="px-2 text-[11px] text-brand hover:underline"
            onClick={() => setAll(true)}
          >
            {copy.showAll(hidden)}
          </button>
        )}
      </dd>
    </div>
  );
}

const lineLook = {
  same: { Tag: "span", sign: " ", row: "", ink: "text-faint" },
  removed: {
    Tag: "del",
    sign: "−",
    row: "bg-destructive-soft",
    ink: "text-destructive",
  },
  added: {
    Tag: "ins",
    sign: "+",
    row: "bg-success-soft",
    ink: "text-success",
  },
} as const;

function LineView({
  line: { kind, text },
  code,
}: {
  line: Exclude<DiffLine, { kind: "skipped" }>;
  code: boolean;
}) {
  const { Tag, sign, row, ink } = lineLook[kind];
  return (
    <Tag className={cn("flex gap-2 px-2 no-underline", row)}>
      <span aria-hidden className={cn("w-2 shrink-0 select-none", ink)}>
        {sign}
      </span>
      <span
        className={cn(
          "min-w-0 whitespace-pre-wrap [overflow-wrap:anywhere]",
          kind === "same" ? "text-muted-foreground" : "text-foreground",
        )}
      >
        {code ? <Code line={text} /> : text}
      </span>
    </Tag>
  );
}

const tokenInk: Record<CodeToken["kind"], string | undefined> = {
  plain: undefined,
  comment: "text-faint",
  string: "text-warning",
  keyword: "text-brand",
  number: "text-warning",
};
function Code({ line }: { line: string }) {
  return codeTokens(line).map(({ kind, text }, index) => (
    <span key={index} className={tokenInk[kind]}>
      {text}
    </span>
  ));
}
