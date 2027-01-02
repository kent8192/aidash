import { useState } from "react";
import { api } from "../api/client";
import type { Script } from "../api/types";
import { Disclosure, Facts, Pre, type Fact } from "../components/patterns";
import { Actions, EditButton, RemoveButton } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { JsonView, localized, useCopy } from "../ui";
import { effectsText, scriptWords } from "./copy";
import { languageNames, scriptLabel } from "./model";
import { ScriptDialog } from "./script-dialog";

const text = localized(
  {
    language: "Runtime",
    source: "Source code & test cases",
    packages: "Dependencies",
    removeAction: "Delete Script tool",
    removeBody:
      "Agents will no longer be able to invoke it, and any Duty referencing it will pause. Past execution logs remain intact.",
  },
  {
    language: "ランタイム",
    source: "ソースコード・テストケース",
    packages: "依存パッケージ",
    removeAction: "スクリプトツールを削除",
    removeBody:
      "エージェントから呼び出せなくなり、このスクリプトを参照する定期タスクは停止します。過去の実行履歴は残ります。",
  },
);

/** One Script with all that it may do. */
export const ScriptDetails = ({ script }: { script: Script }) => {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const { tenant, administers } = useTenant();
  const [editing, setEditing] = useState(false);
  const name = scriptLabel(script);
  const facts: Fact[] = [
    [copy.language, languageNames[script.language]],
    [words.mayDo, effectsText(words, script.declared_effects)],
    [words.lost, words.replay[script.replay]],
  ];
  const packages = script.dependencies?.map(
    ({ ecosystem, name, version }) => `${name} ${version} (${ecosystem})`,
  );
  if (packages) facts.push([copy.packages, packages.join(", "), true]);
  return (
    <>
      <Facts items={facts} />
      <Disclosure summary={copy.source}>
        <Pre>{script.source}</Pre>
        <JsonView value={script.examples} />
      </Disclosure>
      {administers && (
        <Actions>
          <EditButton name={name} edit={() => setEditing(true)} />
          <RemoveButton
            name={name}
            label={copy.removeAction}
            kinds={["scripts"]}
            remove={() => api.scripts.remove(tenant.id, script.id)}
          >
            <p>{copy.removeBody}</p>
          </RemoveButton>
        </Actions>
      )}
      {editing && (
        <ScriptDialog script={script} close={() => setEditing(false)} />
      )}
    </>
  );
};
