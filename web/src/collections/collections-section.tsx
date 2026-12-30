import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { ChevronRight, Database, Plus } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { EmptyState, Hint, RowList } from "../components/patterns";
import { Button } from "../components/ui/button";
import { localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { CollectionDialog } from "./collection-dialog";

const text = localized(
  {
    about:
      "Structured data that people, Agents and Scripts of this Workspace share. A save names the version it changes, so nobody overwrites what they have not seen.",
    add: "New Collection",
    empty: "No Collections yet",
    emptyBody: "Create one for data that Tasks and Scripts should share.",
    rules: (count: number) => (count === 1 ? "1 Rule" : `${count} Rules`),
  },
  {
    about:
      "このワークスペースの人・エージェント・スクリプトが共有する、構造化されたデータです。保存するときは変更元の版を指定するので、見ていない変更を上書きすることはありません。",
    add: "新しいコレクション",
    empty: "コレクションはまだありません",
    emptyBody: "タスクやスクリプトで共有したいデータの置き場所を作れます。",
    rules: (count) => `ルール ${count} 件`,
  },
);

/** The structured data that the Workspace's people and Agents share. */
export function CollectionsSection() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const collections = useQuery(queries.collections(workspace.id));
  const [creating, setCreating] = useState(false);
  const add = (
    <Button type="button" size="sm" onClick={() => setCreating(true)}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <div className="flex min-w-0 flex-wrap items-start justify-between gap-3">
        <Hint className="flex-1 basis-72">{copy.about}</Hint>
        {(collections.data?.length ?? 0) > 0 && add}
      </div>
      <Loaded query={collections}>
        {(all) =>
          all.length === 0 ? (
            <EmptyState icon={<Database />} title={copy.empty} action={add}>
              {copy.emptyBody}
            </EmptyState>
          ) : (
            <RowList>
              {all.map((collection) => (
                <Link
                  key={collection.id}
                  to="/w/$ws/library/collections/$slug"
                  params={{ ws: workspace.id, slug: collection.slug }}
                  className="flex min-h-12 items-center gap-3 px-1 py-2 transition-colors duration-150 hover:bg-accent sm:px-2"
                >
                  <span className="min-w-0 flex-1 truncate text-[13px] font-medium">
                    {collection.label}{" "}
                    <span className="font-mono text-[11px] font-normal text-faint">
                      {collection.slug}
                    </span>
                  </span>
                  <span className="shrink-0 text-[11px] text-faint">
                    {copy.rules(collection.rules.length)}
                  </span>
                  <ChevronRight
                    aria-hidden
                    className="size-3.5 shrink-0 text-faint"
                  />
                </Link>
              ))}
            </RowList>
          )
        }
      </Loaded>
      {creating && <CollectionDialog close={() => setCreating(false)} />}
    </>
  );
}
