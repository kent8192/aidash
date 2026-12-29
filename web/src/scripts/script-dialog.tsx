import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { NewScript, ScriptLanguage, ScriptReplay } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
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
import { parseJsonObject } from "../json";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { scriptWords } from "./copy";
import { ExampleFields } from "./example-fields";
import {
  examplesOf,
  fitsSource,
  languageNames,
  replaysFor,
  scriptEffects,
  sourceFor,
  starters,
  type ExampleDraft,
  type ScriptEffect,
} from "./model";

const text = localized(
  {
    title: "New Script",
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
    choose: "Choose…",
    types: "Types of the input and the output",
    typesHint:
      "Written as JSON Schemas; {} accepts any value. The examples have to fit them too.",
    inputSchema: "Input schema",
    outputSchema: "Output schema",
    running: "Running the examples…",
    create: "Create Script",
  },
  {
    title: "新しいスクリプト",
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
    choose: "選択してください",
    types: "入力と出力の型",
    typesHint:
      "JSON Schema で書きます。{} はどんな値も受け付けます。動作例も、この型に合っている必要があります。",
    inputSchema: "入力のスキーマ",
    outputSchema: "出力のスキーマ",
    running: "動作例を実行しています…",
    create: "スクリプトを作成",
  },
);

/** A program that people, Agents and Duties run without a model. */
export function ScriptDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const [language, setLanguage] = useState<ScriptLanguage>("python");
  const [source, setSource] = useState(starters.python);
  const [effects, setEffects] = useState<ScriptEffect[]>([]);
  const [replay, setReplay] = useState<ScriptReplay>();
  const [inputSchema, setInputSchema] = useState("{}");
  const [outputSchema, setOutputSchema] = useState("{}");
  const drafts = useRows<ExampleDraft>(() => [
    { name: copy.starterExample, input: "{}", ends: "output", expected: "{}" },
  ]);
  const create = useMutation({
    mutationFn: (script: NewScript) => api.scripts.create(workspace.id, script),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.scripts(workspace.id));
    },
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
    create.mutate({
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
    <Modal title={copy.title} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(submit)}>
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
          <Textarea name="description" required rows={2} maxLength={1024} />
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
              <Check
                key={effect}
                checked={effects.includes(effect)}
                onChange={(event) =>
                  setEffects((known) =>
                    event.target.checked
                      ? [...known, effect]
                      : known.filter((entry) => entry !== effect),
                  )
                }
              >
                {words.effects[effect]}
              </Check>
            ))}
          </div>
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
        {create.isPending && <Loading>{copy.running}</Loading>}
        <FormFooter
          label={copy.create}
          pending={create.isPending}
          disabled={!fits || !input_schema || !output_schema || !examples}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
