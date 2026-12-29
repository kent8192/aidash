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
import { parseJson, prettyJson } from "../json";
import { JsonView, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { effectsText, scriptWords } from "./copy";
import { scriptLabel } from "./model";

const text = localized(
  {
    title: (script: string) => `Run ${script}`,
    help: "The Script runs in an isolated environment.",
    input: "Input (JSON)",
    run: "Run",
    running: "Running…",
    output: "Output",
  },
  {
    title: (script) => `${script} を実行`,
    help: "スクリプトは隔離した環境で動きます。",
    input: "入力（JSON）",
    run: "実行",
    running: "実行しています…",
    output: "出力",
  },
);

/** Runs one version of a Script and shows what it wrote. */
export function RunDialog({
  script,
  close,
}: {
  script: Script;
  close: () => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(scriptWords);
  const { workspace } = useWorkspace();
  const [value, setValue] = useState(
    prettyJson(script.examples[0]?.input ?? {}),
  );
  const [send] = useState(() => idempotentSender());
  const input = parseJson(value);
  const invoke = useMutation({
    mutationFn: (given: Json) => {
      const body = { version: script.version, input: given };
      return send(body, (idempotency_key) =>
        api.scripts.invoke(workspace.id, script.id, {
          ...body,
          idempotency_key,
        }),
      );
    },
  });
  return (
    <Modal title={copy.title(scriptLabel(script))} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit(() => input !== undefined && invoke.mutate(input))}
      >
        <Hint>{copy.help}</Hint>
        <Facts
          items={[[words.mayDo, effectsText(words, script.declared_effects)]]}
        />
        <JsonField
          label={copy.input}
          rows={6}
          value={value}
          onChange={setValue}
        />
        <FormFooter
          label={copy.run}
          pending={invoke.isPending}
          disabled={input === undefined}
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
}
