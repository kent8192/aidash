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
    title: "New Script",
    edit: (script: string) => `Edit ${script}`,
    versions:
      "Saving makes a new version once its examples pass. Duties and Runs that started keep the version they have.",
    name: "Name",
    nameHint: "Lowercase letters, digits, underscores and hyphens.",
    language: "Language",
    description: "What it does",
    descriptionHint: "Agents read this to decide whether to run it.",
    source: "Source",
    sourceHint:
      "It gets one JSON value on standard input and writes one to standard output. Through the aidash module it can do what you allow below.",
    tooLong: "A Script holds at most 64 KiB.",
    starterExample: "It returns its input",
    effectsHint: "Any other call is refused.",
    callsHint:
      "A Script calls a Connection at http://services.aidash.internal/<name>/… and Aidash adds its credentials.",
    noConnections: "No Connection of this Tenant works.",
    unfitName:
      "Its name does not fit into an address. Add it again under one word.",
    choose: "Choose…",
    types: "Types of the input and the output",
    typesHint:
      "Written as JSON Schemas; {} accepts any value. The examples have to fit them too.",
    inputSchema: "Input schema",
    outputSchema: "Output schema",
    running: "Running the examples…",
    create: "Create Script",
    save: "Save new version",
  },
  {
    title: "新しいスクリプト",
    edit: (script) => `${script} を編集`,
    versions:
      "動作例がすべて通ると、新しい版として保存されます。有効な職務と、すでに始まった Run は、今の版のまま動きます。",
    name: "名前",
    nameHint: "半角の英小文字、数字、アンダースコア、ハイフンが使えます。",
    language: "言語",
    description: "できること",
    descriptionHint:
      "エージェントは、この説明を読んで実行するかどうかを決めます。",
    source: "ソース",
    sourceHint:
      "標準入力から JSON の値を 1 つ受け取り、標準出力に 1 つ書き出します。aidash モジュールでは、下で許可した操作だけができます。",
    tooLong: "スクリプトは 64 KiB までです。",
    starterExample: "入力をそのまま返す",
    effectsHint: "選んでいない操作は拒否されます。",
    callsHint:
      "接続は http://services.aidash.internal/<名前>/… で呼び出します。認証情報は Aidash が付けます。",
    noConnections: "このテナントには使える接続がありません。",
    unfitName:
      "名前がアドレスに使えません。1 語の名前で接続を追加し直してください。",
    choose: "選択してください",
    types: "入力と出力の型",
    typesHint:
      "JSON Schema で書きます。{} はどんな値も受け付けます。動作例も、この型に合っている必要があります。",
    inputSchema: "入力のスキーマ",
    outputSchema: "出力のスキーマ",
    running: "動作例を実行しています…",
    create: "スクリプトを作成",
    save: "新しい版として保存",
  },
);

/** A program that people, Agents and Duties run without a model. */
export function ScriptDialog({
  script,
  close,
}: {
  /** The Script to change; without one the dialog makes a new one. */
  script?: Script;
  close: () => void;
}) {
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
}
