import { useQuery } from "@tanstack/react-query";
import { Play, Plus, SquareTerminal } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Script } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  Hint,
  MainColumn,
  Pre,
  RowList,
  ScreenHeader,
} from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { JsonView, localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { effectsText, scriptWords } from "./copy";
import { languageNames, scriptLabel } from "./model";
import { RunDialog } from "./run-dialog";
import { ScriptDialog } from "./script-dialog";

const text = localized(
  {
    title: "Scripts",
    about:
      "A Script does the same thing every time and calls no model. You can run it here, Agents can run it as a tool, and Duties use it to filter or fetch events.",
    add: "New Script",
    empty: "No Scripts yet",
    emptyBody: "Write one for a step that should never depend on a model.",
    run: "Run",
    runNamed: (script: string) => `Run ${script}`,
    details: "Source and examples",
    packages: "Packages",
  },
  {
    title: "スクリプト",
    about:
      "モデルを使わず、毎回同じ処理をするプログラムです。ここから実行できるほか、エージェントがツールとして使い、職務がイベントの選別や取得に使います。",
    add: "新しいスクリプト",
    empty: "スクリプトはまだありません",
    emptyBody: "モデルに任せたくない手順を、プログラムとして書いておけます。",
    run: "実行",
    runNamed: (script) => `${script} を実行`,
    details: "ソースと動作例",
    packages: "パッケージ",
  },
);

export function ScriptsPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const scripts = useQuery(queries.scripts(workspace.id));
  const [opened, setOpened] = useState<Script | "new">();
  const close = () => setOpened(undefined);
  const add = (
    <Button type="button" size="sm" onClick={() => setOpened("new")}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} actions={add} />
      <MainColumn>
        <Hint>{copy.about}</Hint>
        <Loaded query={scripts}>
          {(all) =>
            all.length === 0 ? (
              <EmptyState
                icon={<SquareTerminal />}
                title={copy.empty}
                action={add}
              >
                {copy.emptyBody}
              </EmptyState>
            ) : (
              <RowList>
                {all.map((script) => (
                  <ScriptRow
                    key={script.id}
                    script={script}
                    run={() => setOpened(script)}
                  />
                ))}
              </RowList>
            )
          }
        </Loaded>
      </MainColumn>
      {opened === "new" && <ScriptDialog close={close} />}
      {opened !== undefined && opened !== "new" && (
        <RunDialog script={opened} close={close} />
      )}
    </>
  );
}

function ScriptRow({ script, run }: { script: Script; run: () => void }) {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const packages = script.dependencies?.map(
    ({ ecosystem, name, version }) => `${name} ${version} (${ecosystem})`,
  );
  return (
    <article className="flex items-start gap-3 py-3">
      <div className="grid min-w-0 flex-1 gap-1">
        <h2 className="flex flex-wrap items-center gap-2 font-mono text-xs font-medium">
          {scriptLabel(script)}
          <Badge tone="neutral">{languageNames[script.language]}</Badge>
        </h2>
        <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {script.description}
        </p>
        <Facts
          items={[
            [words.mayDo, effectsText(words, script.declared_effects)],
            [words.lost, words.replay[script.replay]],
          ]}
        />
        <Disclosure summary={copy.details}>
          {packages && (
            <Facts items={[[copy.packages, packages.join(", "), true]]} />
          )}
          <Pre>{script.source}</Pre>
          <JsonView value={script.examples} />
        </Disclosure>
      </div>
      <Button
        type="button"
        variant="outline"
        size="sm"
        aria-label={copy.runNamed(scriptLabel(script))}
        onClick={run}
      >
        <Play aria-hidden />
        {copy.run}
      </Button>
    </article>
  );
}
