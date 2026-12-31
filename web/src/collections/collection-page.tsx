import { useQuery } from "@tanstack/react-query";
import { Link, useParams } from "@tanstack/react-router";
import { Plus } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Collection, CollectionRecord, RuleKind } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  Hint,
  MainColumn,
  ScreenHeader,
} from "../components/patterns";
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
import { formatDateTime, shortId } from "../format";
import { usePeople } from "../people";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { ruleWords } from "./copy";
import { cellText, findRecords, recordFields } from "./model";
import { RecordDialog } from "./record-dialog";

const COLUMNS = 6;
/** Rows drawn at first, and with each further step. */
const STEP = 200;

const text = localized(
  {
    title: "Collections",
    missing: "Collection not found",
    missingBody:
      "This Collection may have been deleted, or the URL is invalid.",
    add: "Add Record",
    rules: "Rules",
    search: "Filter Records",
    empty: "No Records yet",
    emptyBody:
      "Records can be added here manually or by Agents and Script tools.",
    none: "No Records match your filter.",
    version: "Rev",
    updated: "Last updated",
    by: "Updated by",
    open: "Inspect",
    more: (count: number) => `Load ${count} more`,
    shown: (count: number, total: number) =>
      `Showing ${count} of ${total} Records`,
  },
  {
    title: "コレクション",
    missing: "コレクションが見つかりません",
    missingBody: "削除されたか、URL が正しくありません。",
    add: "レコードを追加",
    rules: "ルール",
    search: "レコードを絞り込み",
    empty: "レコードはまだありません",
    emptyBody:
      "手動での登録に加え、エージェントやスクリプトツールからも追加できます。",
    none: "条件に一致するレコードがありません。",
    version: "版",
    updated: "最終更新",
    by: "更新者",
    open: "開く",
    more: (count) => `さらに ${count} 件を読み込む`,
    shown: (count, total) => `${total} 件中 ${count} 件を表示`,
  },
);

export const CollectionPage = () => {
  const copy = useCopy(text);
  const { ws, slug } = useParams({
    from: "/signed-in/w/$ws/library/collections/$slug",
  });
  const collections = useQuery(queries.collections(ws));
  return (
    <Loaded query={collections}>
      {(all) => {
        const collection = all.find((entry) => entry.slug === slug);
        return collection ? (
          <Records key={collection.id} collection={collection} />
        ) : (
          <>
            <ScreenHeader title={copy.title} />
            <MainColumn>
              <EmptyState title={copy.missing}>{copy.missingBody}</EmptyState>
            </MainColumn>
          </>
        );
      }}
    </Loaded>
  );
};

const Records = ({ collection }: { collection: Collection }) => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const records = useQuery(queries.records(workspace.id, collection.slug));
  const [query, setQuery] = useState("");
  const [room, setRoom] = useState(STEP);
  const [editing, setEditing] = useState<CollectionRecord | "new">();
  const add = (
    <Button type="button" size="sm" onClick={() => setEditing("new")}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader
        title={
          <Link
            to="/w/$ws/library"
            params={{ ws: workspace.id }}
            search={{ kind: "collections" }}
            activeProps={{ "aria-current": undefined }}
            className="underline-offset-4 hover:underline"
          >
            {copy.title}
          </Link>
        }
        section={collection.label}
        meta={collection.slug}
        actions={add}
      />
      <MainColumn wide>
        <div className="grid gap-2">
          {collection.rules.length > 0 && (
            <Disclosure summary={`${copy.rules} (${collection.rules.length})`}>
              <Rules collection={collection} />
            </Disclosure>
          )}
        </div>
        <Loaded query={records}>
          {(all) => {
            if (all.length === 0)
              return (
                <EmptyState title={copy.empty} action={add}>
                  {copy.emptyBody}
                </EmptyState>
              );
            const found = findRecords(all, query);
            return (
              <div className="grid min-w-0 gap-3">
                <SearchInput
                  label={copy.search}
                  value={query}
                  className="max-w-sm"
                  onChange={(event) => {
                    setQuery(event.target.value);
                    setRoom(STEP);
                  }}
                />
                {found.length === 0 ? (
                  <Hint>{copy.none}</Hint>
                ) : (
                  <RecordTable
                    label={collection.label}
                    fields={recordFields(
                      collection.rules,
                      all.map((record) => record.data),
                      COLUMNS,
                    )}
                    records={found.slice(0, room)}
                    open={setEditing}
                  />
                )}
                {found.length > room && (
                  <div className="flex flex-wrap items-center gap-3">
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => setRoom(room + STEP)}
                    >
                      {copy.more(Math.min(STEP, found.length - room))}
                    </Button>
                    <Hint>{copy.shown(room, found.length)}</Hint>
                  </div>
                )}
              </div>
            );
          }}
        </Loaded>
      </MainColumn>
      {editing && (
        <RecordDialog
          collection={collection}
          record={editing === "new" ? null : editing}
          close={() => setEditing(undefined)}
        />
      )}
    </>
  );
};

const Rules = ({ collection }: { collection: Collection }) => {
  const words = useCopy(ruleWords);
  const { workspace } = useWorkspace();
  const collections = useQuery(queries.collections(workspace.id)).data;
  const describe = (kind: RuleKind): string => {
    if (kind === "required") return words.required;
    if (kind === "unique") return words.unique;
    if ("type" in kind) return words.types[kind.type];
    const { target_collection_id: id } = kind.reference;
    const target = collections?.find((entry) => entry.id === id);
    return `${words.reference}: ${target?.label ?? shortId(id)}`;
  };
  return (
    <Facts
      items={collection.rules.map(
        (rule) =>
          [
            <code key="field">{rule.field_path}</code>,
            describe(rule.kind),
          ] as const,
      )}
    />
  );
};

const RecordTable = ({
  label,
  fields,
  records,
  open,
}: {
  label: string;
  fields: string[];
  records: CollectionRecord[];
  open: (record: CollectionRecord) => void;
}) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { isMember, nameOf } = usePeople();
  return (
    <Table aria-label={label}>
      <TableHeader>
        <TableRow>
          {fields.map((field) => (
            <TableHead key={field} className="font-mono">
              {field}
            </TableHead>
          ))}
          <TableHead className="text-right">{copy.version}</TableHead>
          <TableHead>{copy.updated}</TableHead>
          <TableHead>{copy.by}</TableHead>
          <TableHead>
            <span className="sr-only">{copy.open}</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {records.map((record) => (
          <TableRow key={record.id}>
            {fields.map((field) => (
              <TableCell key={field} className="max-w-64 truncate">
                {cellText(record.data[field])}
              </TableCell>
            ))}
            <TableCell className="text-right font-mono text-xs">
              {record.version}
            </TableCell>
            <TableCell className="whitespace-nowrap font-mono text-xs text-muted-foreground">
              {formatDateTime(record.updated_at, locale)}
            </TableCell>
            <TableCell className="max-w-40 truncate text-xs text-muted-foreground">
              {isMember(record.updated_by)
                ? nameOf(record.updated_by)
                : shortId(record.updated_by)}
            </TableCell>
            <TableCell className="text-right">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                aria-label={`${copy.open}: ${cellText(record.data[fields[0]]) || shortId(record.id)}`}
                onClick={() => open(record)}
              >
                {copy.open}
              </Button>
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
};
