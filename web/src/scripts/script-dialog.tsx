import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type ChangeEvent } from "react";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import type {
  NewScript,
  Script,
  ScriptLanguage,
  ScriptReplay,
} from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import {
  Check,
  Disclosure,
  formClass,
  Group,
  Hint,
  Loading,
  pairClass,
} from "../components/patterns";
import { useRows } from "../components/rows";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { isServiceName, workingConnections } from "../connections/model";
import { parseJsonObject, prettyJson } from "../json";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { scriptWords } from "./copy";
import { ExampleFields } from "./example-fields";
import {
  callEffect,
  draftOf,
  examplesOf,
  fitsSource,
  languageNames,
  replaysFor,
  scriptEffects,
  scriptLabel,
  sourceFor,
  starters,
  type ExampleDraft,
} from "./model";

const text = localized(
  {
    title: "Create Script tool",
    edit: (script: string) => `Edit ${script}`,
    versions:
      "Publishes a new version once all test cases pass. Active Duties and in-flight Runs stay pinned to their current version.",
    name: "Identifier",
    nameHint: "Lowercase letters, digits, underscores, and hyphens.",
    language: "Runtime",
    description: "Summary",
    descriptionHint:
      "Shown to Agents when deciding whether to invoke this tool.",
    source: "Source code",
    sourceHint:
      "Reads one JSON value from stdin and writes one JSON value to stdout. The aidash SDK exposes only the capabilities checked below.",
    tooLong: "Script source cannot exceed 64 KiB.",
    starterExample: "Echo input unchanged",
    effectsHint: "Unchecked capabilities are blocked at runtime.",
    callsHint:
      "Invoke Connections via http://services.aidash.internal/<name>/… — Aidash injects credentials automatically.",
    noConnections: "No active Connections are available in this Tenant.",
    unfitName:
      "Connection name isn't URL-safe. Re-register it as a single valid identifier.",
    choose: "Select…",
    types: "Input & output JSON Schemas",
    typesHint:
      "Standard JSON Schema definitions; {} accepts any value. Test cases are validated against these schemas.",
    inputSchema: "Input schema",
    outputSchema: "Output schema",
    running: "Verifying test cases…",
    create: "Create Script tool",
    save: "Publish new version",
  },
  {
    title: "スクリプトツールを作成",
    edit: (script) => `${script} を編集`,
    versions:
      "全テストケースに合格すると新バージョンとして保存されます。稼働中の定期タスクと実行中の Run は既存バージョンを維持します。",
    name: "識別子",
    nameHint: "半角英小文字・数字・アンダースコア・ハイフンのみ使用できます。",
    language: "ランタイム",
    description: "概要",
    descriptionHint:
      "エージェントがこのツールを呼び出すべきか判断する際の説明になります。",
    source: "ソースコード",
    sourceHint:
      "標準入力から JSON を 1 つ受け取り、標準出力へ JSON を 1 つ返します。aidash SDK では下で許可した権限のみ利用できます。",
    tooLong: "ソースコードは 64 KiB 以内にしてください。",
    starterExample: "入力をそのまま返す",
    effectsHint: "チェックしていない権限は実行時にブロックされます。",
    callsHint:
      "接続は http://services.aidash.internal/<接続名>/… 宛てに呼び出します（認証情報は Aidash が自動付与）。",
    noConnections: "このテナントに利用可能な接続がありません。",
    unfitName:
      "接続名に URL で使えない文字が含まれています。英数字の単一識別子で再登録してください。",
    choose: "選択してください…",
    types: "入出力 JSON Schema",
    typesHint:
      "JSON Schema 形式で定義します（{} は任意の値を許可）。テストケースもこのスキーマで検証されます。",
    inputSchema: "入力スキーマ",
    outputSchema: "出力スキーマ",
    running: "テストケースを検証中…",
    create: "スクリプトツールを作成",
    save: "新バージョンを保存",
  },
);

/** A program that people, Agents and Duties run without a model. */
export const ScriptDialog = ({
  script,
  close,
}: {
  /** The Script to change; without one the dialog makes a new one. */
  script?: Script;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const [language, setLanguage] = useState(script?.language ?? "python");
  const [source, setSource] = useState(script?.source ?? starters.python);
  const [ticked, setTicked] = useState(script?.declared_effects ?? []);
  const [replay, setReplay] = useState(script?.replay);
  const [inputSchema, setInputSchema] = useState(
    prettyJson(script?.input_schema ?? {}),
  );
  const [outputSchema, setOutputSchema] = useState(
    prettyJson(script?.output_schema ?? {}),
  );
  const drafts = useRows<ExampleDraft>(
    () =>
      script?.examples.map(draftOf) ?? [
        {
          name: copy.starterExample,
          input: "{}",
          ends: "output",
          expected: "{}",
        },
      ],
  );
  const save = useMutation({
    mutationFn: (written: NewScript) =>
      script
        ? api.scripts.update(tenant.id, script.id, written)
        : api.scripts.create(tenant.id, written),
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "scripts");
    },
  });
  const connections = useQuery(registry.connections(tenant.id));
  const callable = workingConnections(connections.data ?? []).filter(
    ({ name }) => isServiceName(name),
  );
  // A Connection that went away meanwhile takes its tick with it.
  const effects = [
    ...scriptEffects,
    ...callable.map(({ name }) => callEffect(name)),
  ].filter((effect) => ticked.includes(effect));
  const tick = (effect: string) => ({
    checked: effects.includes(effect),
    onChange: (event: ChangeEvent<HTMLInputElement>) =>
      setTicked((known) =>
        event.target.checked
          ? [...known, effect]
          : known.filter((entry) => entry !== effect),
      ),
  });
  const fits = fitsSource(source);
  const replays = replaysFor(effects);
  // Allowing it to write withdraws the claim that it changes nothing.
  const chosen = replays.find((entry) => entry === replay);
  const input_schema = parseJsonObject(inputSchema);
  const output_schema = parseJsonObject(outputSchema);
  const examples = examplesOf(drafts.rows);
  const submit = (form: FormData) => {
    if (!chosen || !input_schema || !output_schema || !examples) return;
    save.mutate({
      name: String(form.get("name")).trim(),
      description: String(form.get("description")).trim(),
      language,
      source,
      declared_effects: effects,
      replay: chosen,
      input_schema,
      output_schema,
      examples,
    });
  };
  return (
    <Modal
      title={script ? copy.edit(scriptLabel(script)) : copy.title}
      close={close}
      wide
    >
      <form className={formClass} onSubmit={onSubmit(submit)}>
        {script && <Hint>{copy.versions}</Hint>}
        <div className={pairClass}>
          <Field label={copy.name} hint={copy.nameHint}>
            <Input
              name="name"
              required
              maxLength={128}
              pattern="[a-z][a-z0-9_\-]*"
              title={copy.nameHint}
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
              defaultValue={script?.name}
            />
          </Field>
          <Field label={copy.language}>
            <NativeSelect
              value={language}
              onChange={(event) => {
                const next = event.target.value as ScriptLanguage;
                setLanguage(next);
                setSource(sourceFor(next, source));
              }}
            >
              {Object.entries(languageNames).map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </NativeSelect>
          </Field>
        </div>
        <Field label={copy.description} hint={copy.descriptionHint}>
          <Textarea
            name="description"
            required
            rows={2}
            maxLength={1024}
            defaultValue={script?.description}
          />
        </Field>
        <Field
          label={copy.source}
          hint={
            fits ? (
              copy.sourceHint
            ) : (
              <span className="text-destructive">{copy.tooLong}</span>
            )
          }
        >
          <Textarea
            required
            rows={14}
            value={source}
            aria-invalid={!fits}
            spellCheck={false}
            className="font-mono text-xs"
            onChange={(event) => setSource(event.target.value)}
          />
        </Field>
        <Group legend={words.mayDo}>
          <Hint>{copy.effectsHint}</Hint>
          <div className="grid gap-2 sm:grid-cols-2">
            {scriptEffects.map((effect) => (
              <Check key={effect} {...tick(effect)}>
                {words.effects[effect]}
              </Check>
            ))}
          </div>
          <Loaded query={connections}>
            {(all) => {
              const working = workingConnections(all);
              return working.length === 0 ? (
                <Hint>{copy.noConnections}</Hint>
              ) : (
                <>
                  <Hint>{copy.callsHint}</Hint>
                  <div className="grid gap-2 sm:grid-cols-2">
                    {working.map(({ id, name }) => (
                      <Check
                        key={id}
                        disabled={!isServiceName(name)}
                        {...tick(callEffect(name))}
                      >
                        {words.calls(name)}
                        {!isServiceName(name) && (
                          <span className="block text-xs">
                            {copy.unfitName}
                          </span>
                        )}
                      </Check>
                    ))}
                  </div>
                </>
              );
            }}
          </Loaded>
          <Field label={words.lost}>
            <NativeSelect
              required
              value={chosen ?? ""}
              onChange={(event) =>
                setReplay(event.target.value as ScriptReplay)
              }
            >
              <option value="" disabled>
                {copy.choose}
              </option>
              {replays.map((entry) => (
                <option key={entry} value={entry}>
                  {words.replay[entry]}
                </option>
              ))}
            </NativeSelect>
          </Field>
        </Group>
        <ExampleFields examples={drafts} />
        <Disclosure summary={copy.types}>
          <Hint>{copy.typesHint}</Hint>
          <div className={pairClass}>
            <JsonField
              object
              label={copy.inputSchema}
              rows={6}
              value={inputSchema}
              onChange={setInputSchema}
            />
            <JsonField
              object
              label={copy.outputSchema}
              rows={6}
              value={outputSchema}
              onChange={setOutputSchema}
            />
          </div>
        </Disclosure>
        {save.isPending && <Loading>{copy.running}</Loading>}
        <FormFooter
          label={script ? copy.save : copy.create}
          pending={save.isPending}
          disabled={!fits || !input_schema || !output_schema || !examples}
          error={save.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
