import { useState } from "react";
import type { Artifact } from "../api/types";
import { Disclosure } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatBytes, formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { groupArtifacts, refOf, type ArtifactGroup } from "./artifacts-model";
import { useTask } from "./context";
import { ArtifactLinks } from "./message";

const text = localized(
  {
    older: (count: number) =>
      count === 1 ? "1 prior version" : `${count} prior versions`,
    all: (count: number) => `Show all (${count})`,
  },
  {
    older: (count) => `過去バージョン（${count} 件）`,
    all: (count) => `全 ${count} 件を表示`,
  },
);
const FIRST = 8;

/** Every version the Task's Runs published, the newest at the top. */
export const ArtifactList = ({ artifacts }: { artifacts: Artifact[] }) => {
  const copy = useCopy(text);
  const [all, setAll] = useState(false);
  const groups = groupArtifacts(artifacts);
  return (
    <>
      <ul className="grid divide-y divide-border border-y border-border">
        {groups.slice(0, all ? undefined : FIRST).map((group) => (
          <ArtifactRow key={group.id} group={group} />
        ))}
      </ul>
      {!all && groups.length > FIRST && (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="justify-self-start"
          onClick={() => setAll(true)}
        >
          {copy.all(groups.length)}
        </Button>
      )}
    </>
  );
};

const ArtifactRow = ({ group }: { group: ArtifactGroup }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { runName } = useTask();
  const [newest, ...older] = group.versions;
  return (
    <li className="grid min-w-0 gap-1 py-2">
      <ArtifactLinks refs={[{ ...refOf(newest), name: newest.name }]} />
      <p className="flex min-w-0 flex-wrap gap-x-2 text-[11px] text-faint">
        <span className="min-w-0 truncate text-muted-foreground">
          {runName(newest.author_run_id)}
        </span>
        <span className="font-mono tabular">
          {formatBytes(newest.size_bytes, locale)}
        </span>
        <time dateTime={newest.created_at} className="font-mono tabular">
          {formatDateTime(newest.created_at, locale)}
        </time>
      </p>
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
};
