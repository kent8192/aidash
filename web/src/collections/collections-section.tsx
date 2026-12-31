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
      "Structured, versioned Records shared across people, Agents, and Scripts in this Workspace. Optimistic version checks prevent accidental overwrites.",
    add: "Create Collection",
    empty: "No Collections yet",
    emptyBody:
      "Create a Collection to store structured data shared by Tasks and Scripts.",
    rules: (count: number) => (count === 1 ? "1 rule" : `${count} rules`),
  },
  {
    about:
      "このワークスペース内のメンバー・エージェント・スクリプトが共有する構造化データです。バージョン指定による楽観ロックで意図しない上書きを防ぎます。",
    add: "コレクションを作成",
    empty: "コレクションがありません",
    emptyBody: "タスクやスクリプト間で共有する構造化データを管理できます。",
    rules: (count) => `ルール ${count} 件`,
  },
);

/** The structured data that the Workspace's people and Agents share. */
export const CollectionsSection = () => {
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
};
