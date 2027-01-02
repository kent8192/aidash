import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { idempotentSender } from "../api/errors";
import type { Json, Script } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import {
  Facts,
  formClass,
  Hint,
  Loading,
  Section,
} from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { parseJson, prettyJson } from "../json";
import { useTenant } from "../tenants/context";
import { Field, JsonView, localized, Modal, useCopy } from "../ui";
import { orderWorkspaces } from "../workspaces/model";
import { effectsText, scriptWords } from "./copy";
import { scriptLabel } from "./model";

const text = localized(
  {
    title: (script: string) => `Run ${script}`,
    help: "Executes inside an isolated sandbox.",
    place: "Target Workspace",
    placeHint: "Determines which Workspace data and permissions apply.",
    input: "Input payload (JSON)",
    run: "Execute",
    running: "Executing…",
    output: "Result",
  },
  {
    title: (script) => `${script} を実行`,
    help: "隔離されたサンドボックス環境で実行されます。",
    place: "対象ワークスペース",
    placeHint: "このワークスペースのデータおよび権限で実行されます。",
    input: "入力データ（JSON）",
    run: "実行",
    running: "実行中…",
    output: "実行結果",
  },
);

/** Runs one version of a Script and shows what it wrote. */
export const RunDialog = ({
  script,
  close,
}: {
  script: Script;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const { workspace, workspaces } = useTenant();
  const joined = orderWorkspaces(
    workspaces.filter(({ is_member }) => is_member),
  );
  const [ws, setWs] = useState(
    (workspace?.is_member ? workspace : joined[0])?.id,
  );
  const [value, setValue] = useState(
    prettyJson(script.examples[0]?.input ?? {}),
  );
  const [send] = useState(() => idempotentSender());
  const input = parseJson(value);
  const invoke = useMutation({
    mutationFn: ({ place, given }: { place: string; given: Json }) => {
      const body = { version: script.version, input: given };
      // The same input in another Workspace is another call.
      return send({ place, ...body }, (idempotency_key) =>
        api.scripts.invoke(place, script.id, { ...body, idempotency_key }),
      );
    },
  });
  return (
    <Modal title={copy.title(scriptLabel(script))} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit(() => {
          if (ws && input !== undefined)
            invoke.mutate({ place: ws, given: input });
        })}
      >
        <Hint>{copy.help}</Hint>
        <Facts
          items={[[words.mayDo, effectsText(words, script.declared_effects)]]}
        />
        {joined.length > 1 && (
          <Field label={copy.place} hint={copy.placeHint}>
            <NativeSelect
              value={ws}
              onChange={(event) => setWs(event.target.value)}
            >
              {joined.map(({ id, label }) => (
                <option key={id} value={id}>
                  {label}
                </option>
              ))}
            </NativeSelect>
          </Field>
        )}
        <JsonField
          label={copy.input}
          rows={6}
          value={value}
          onChange={setValue}
        />
        <FormFooter
          label={copy.run}
          pending={invoke.isPending}
          disabled={!ws || input === undefined}
          error={invoke.error}
          cancel={close}
        />
      </form>
      {invoke.isPending && <Loading>{copy.running}</Loading>}
      {invoke.data && (
        <Section title={copy.output} level={3}>
          <JsonView value={prettyJson(invoke.data.output)} />
        </Section>
      )}
    </Modal>
  );
};
