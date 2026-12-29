import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Artifact, Plugin, PluginSource } from "../api/types";
import { FilterTabs } from "../components/filter-tabs";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { formClass, Hint, pairClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { groupArtifacts } from "../tasks/artifacts-model";
import { isPinnedGithubUrl, type PluginSearch } from "./model";

const text = localized(
  {
    title: "Bring in a Plugin",
    help: "Every source names one exact copy. Bringing it in only lets you test it; no Agent can use it until a person saves and enables it.",
    from: "Source",
    kinds: {
      github: "GitHub",
      marketplace: "Marketplace",
      artifact: "Artifact of a Task",
    },
    url: "Directory at one commit",
    urlHint:
      "https://github.com/OWNER/REPOSITORY/tree/COMMIT/PATH, with the full 40-digit commit. A branch or tag could change later.",
    urlInvalid: "Name a directory at a full commit, not at a branch or tag.",
    entry: "Marketplace ID",
    version: "Version",
    versionHint: "An exact version such as 1.4.0.",
    task: "Task",
    artifact: "Artifact",
    artifactHint: "Only folders appear: a Plugin is a folder of files.",
    choose: "Choose…",
    noFolders: "This Task has not published a folder.",
    add: "Bring in",
  },
  {
    title: "プラグインを取り込む",
    help: "どの取り込み元でも、内容の変わらない 1 つの版を指定します。取り込んだだけでは検査しかできず、人が保存して有効にするまでエージェントは使えません。",
    from: "取り込み元",
    kinds: {
      github: "GitHub",
      marketplace: "マーケットプレイス",
      artifact: "タスクのアーティファクト",
    },
    url: "コミットを指定したフォルダー",
    urlHint:
      "https://github.com/OWNER/REPOSITORY/tree/COMMIT/PATH の形で、40 桁のコミットを指定します。ブランチやタグは、あとから内容が変わるため使えません。",
    urlInvalid:
      "ブランチやタグではなく、40 桁のコミットのフォルダーを指定してください。",
    entry: "マーケットプレイスの ID",
    version: "版",
    versionHint: "1.4.0 のような正確な版を指定します。",
    task: "タスク",
    artifact: "アーティファクト",
    artifactHint:
      "プラグインはファイルをまとめたフォルダーなので、フォルダーだけを表示しています。",
    choose: "選択してください",
    noFolders: "このタスクは、フォルダーをまだ公開していません。",
    add: "取り込む",
  },
);

type Kind = PluginSource["kind"];
const kinds: readonly Kind[] = ["github", "marketplace", "artifact"];

/** Pins one exact copy from any source, so that it can be tested. */
export function AddPluginDialog({
  from,
  added,
  close,
}: {
  /** An Artifact version that the person chose in its Task. */
  from: PluginSearch;
  added: (plugin: Plugin) => void;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const [kind, setKind] = useState<Kind>(from.artifact ? "artifact" : "github");
  const [url, setUrl] = useState("");
  const [entry, setEntry] = useState({ id: "", version: "" });
  const [task, setTask] = useState(from.task ?? "");
  const [artifact, setArtifact] = useState(from.artifact ?? "");
  const [version, setVersion] = useState(from.version ?? 0);
  const sources: Record<Kind, PluginSource | null> = {
    github: isPinnedGithubUrl(url.trim())
      ? { kind: "github", url: url.trim() }
      : null,
    marketplace:
      entry.id.trim() && entry.version.trim()
        ? {
            kind: "marketplace",
            plugin_id: entry.id.trim(),
            version: entry.version.trim(),
          }
        : null,
    artifact:
      artifact && version
        ? { kind: "artifact", artifact_id: artifact, version }
        : null,
  };
  const source = sources[kind];
  const add = useMutation({
    mutationFn: (chosen: PluginSource) =>
      api.plugins.create(workspace.id, { source: chosen }),
    onSuccess: async (plugin) => {
      added(plugin);
      await client.invalidateQueries(queries.plugins(workspace.id));
    },
  });
  return (
    <Modal title={copy.title} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit(() => source && add.mutate(source))}
      >
        <Hint>{copy.help}</Hint>
        <FilterTabs
          label={copy.from}
          value={kind}
          onChange={setKind}
          options={kinds.map((value) => ({ value, label: copy.kinds[value] }))}
        />
        {kind === "github" && (
          <Field
            label={copy.url}
            hint={
              url.trim() && !source ? (
                <span className="text-destructive">{copy.urlInvalid}</span>
              ) : (
                copy.urlHint
              )
            }
          >
            <Input
              type="url"
              required
              value={url}
              aria-invalid={url.trim() !== "" && !source}
              autoComplete="off"
              spellCheck={false}
              onChange={(event) => setUrl(event.target.value)}
            />
          </Field>
        )}
        {kind === "marketplace" && (
          <div className={pairClass}>
            <Field label={copy.entry}>
              <Input
                required
                value={entry.id}
                autoComplete="off"
                spellCheck={false}
                className="font-mono"
                onChange={(event) =>
                  setEntry((known) => ({ ...known, id: event.target.value }))
                }
              />
            </Field>
            <Field label={copy.version} hint={copy.versionHint}>
              <Input
                required
                value={entry.version}
                autoComplete="off"
                spellCheck={false}
                className="font-mono"
                onChange={(event) =>
                  setEntry((known) => ({
                    ...known,
                    version: event.target.value,
                  }))
                }
              />
            </Field>
          </div>
        )}
        {kind === "artifact" && (
          <ArtifactFields
            task={task}
            artifact={artifact}
            version={version}
            chooseTask={(id) => {
              setTask(id);
              setArtifact("");
              setVersion(0);
            }}
            chooseArtifact={(id, newest) => {
              setArtifact(id);
              setVersion(newest);
            }}
            chooseVersion={setVersion}
          />
        )}
        <FormFooter
          label={copy.add}
          pending={add.isPending}
          disabled={!source}
          error={add.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}

type ChosenVersion = {
  artifact: string;
  version: number;
  chooseArtifact: (id: string, newest: number) => void;
  chooseVersion: (version: number) => void;
};
function ArtifactFields({
  task,
  chooseTask,
  ...chosen
}: ChosenVersion & { task: string; chooseTask: (id: string) => void }) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const tasks = useQuery(queries.tasks(workspace.id));
  const artifacts = useQuery({
    ...queries.artifacts(workspace.id, task, false),
    enabled: task !== "",
  });
  return (
    <>
      <Loaded query={tasks}>
        {(all) => (
          <Field label={copy.task}>
            <NativeSelect
              required
              value={task}
              onChange={(event) => chooseTask(event.target.value)}
            >
              <option value="">{copy.choose}</option>
              {all.map((entry) => (
                <option key={entry.id} value={entry.id}>
                  {entry.title}
                </option>
              ))}
            </NativeSelect>
          </Field>
        )}
      </Loaded>
      {task && (
        <Loaded query={artifacts}>
          {(all) => <FolderFields artifacts={all} {...chosen} />}
        </Loaded>
      )}
    </>
  );
}

function FolderFields({
  artifacts,
  artifact,
  version,
  chooseArtifact,
  chooseVersion,
}: ChosenVersion & { artifacts: Artifact[] }) {
  const copy = useCopy(text);
  const folders = groupArtifacts(
    artifacts.filter((entry) => entry.files_manifest !== null),
  );
  const chosen = folders.find((folder) => folder.id === artifact);
  if (folders.length === 0) return <Hint>{copy.noFolders}</Hint>;
  return (
    <div className="grid gap-4 sm:grid-cols-[minmax(0,1fr)_7rem]">
      <Field label={copy.artifact} hint={copy.artifactHint}>
        <NativeSelect
          required
          value={artifact}
          onChange={(event) => {
            const folder = folders.find(
              (entry) => entry.id === event.target.value,
            );
            chooseArtifact(
              event.target.value,
              folder?.versions[0].version ?? 0,
            );
          }}
        >
          <option value="">{copy.choose}</option>
          {folders.map((folder) => (
            <option key={folder.id} value={folder.id}>
              {folder.versions[0].name}
            </option>
          ))}
        </NativeSelect>
      </Field>
      <Field label={copy.version}>
        <NativeSelect
          required
          disabled={!chosen}
          value={version}
          onChange={(event) => chooseVersion(Number(event.target.value))}
        >
          {chosen?.versions.map((entry) => (
            <option key={entry.version} value={entry.version}>
              v{entry.version}
            </option>
          ))}
        </NativeSelect>
      </Field>
    </div>
  );
}
