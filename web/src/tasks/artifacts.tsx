import { useQuery } from "@tanstack/react-query";
import { FileText } from "lucide-react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { Disclosure, EmptyState, Hint } from "../components/patterns";
import { formatBytes, formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { groupArtifacts, refOf, type ArtifactGroup } from "./artifacts-model";
import { useTask } from "./context";
import { ArtifactLinks } from "./message";

const text = localized(
  {
    help: "A published version never changes. An update is a new version, and results name the exact versions they use.",
    empty: "Nothing published yet",
    emptyBody:
      "Agents work in private folders and publish here what others should use.",
    older: (count: number) =>
      count === 1 ? "1 earlier version" : `${count} earlier versions`,
    by: (name: string) => `by ${name}`,
  },
  {
    help: "公開した版は変わりません。更新は新しい版になり、成果物は使った版を正確に指定します。",
    empty: "まだ何も公開されていません",
    emptyBody:
      "エージェントはそれぞれの作業領域で作業し、ほかの人が使うものをここに公開します。",
    older: (count) => `以前の版 ${count} 件`,
    by: (name) => `${name} が公開`,
  },
);

/** Every version the Task's Runs published. */
export function ArtifactsView() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const query = useQuery(queries.artifacts(workspace.id, task.id, open));
  return (
    <div className="grid max-w-4xl gap-4">
      <Hint>{copy.help}</Hint>
      <Loaded query={query}>
        {(artifacts) =>
          artifacts.length === 0 ? (
            <EmptyState icon={<FileText />} title={copy.empty}>
              {copy.emptyBody}
            </EmptyState>
          ) : (
            <ul className="grid divide-y divide-border border-y border-border">
              {groupArtifacts(artifacts).map((group) => (
                <ArtifactRow key={group.id} group={group} />
              ))}
            </ul>
          )
        }
      </Loaded>
    </div>
  );
}

function ArtifactRow({ group }: { group: ArtifactGroup }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { runName } = useTask();
  const [newest, ...older] = group.versions;
  return (
    <li className="grid min-w-0 gap-1.5 py-2.5">
      <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
        <ArtifactLinks refs={[{ ...refOf(newest), name: newest.name }]} />
        <span className="min-w-0 truncate text-xs text-muted-foreground">
          {copy.by(runName(newest.author_run_id))}
        </span>
        <span className="ml-auto font-mono text-[11px] text-faint tabular">
          {formatBytes(newest.size_bytes, locale)} ·{" "}
          {formatDateTime(newest.created_at, locale)}
        </span>
      </div>
      {older.length > 0 && (
        <Disclosure summary={copy.older(older.length)}>
          <ArtifactLinks
            refs={older.map((artifact) => ({
              ...refOf(artifact),
              name: artifact.name,
            }))}
          />
        </Disclosure>
      )}
    </li>
  );
}
