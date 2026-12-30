import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Connection, Duty, NewAdvanceConsent } from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Alert,
  formClass,
  Hint,
  Notice,
  pairClass,
} from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { workingConnections } from "../connections/model";
import { Field, localized, Modal, useCopy } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import {
  ADVANCE_CONSENT_MAX_MS,
  localInput,
  unboundedFields,
  type AdvanceConsentField,
} from "./model";

const text = localized<{
  title: string;
  help: string;
  noConnections: string;
  choose: string;
  targetHint: string;
  allow: string;
  field: Record<AdvanceConsentField, string>;
  wrong: Record<AdvanceConsentField, string>;
}>(
  {
    title: "Consent in advance",
    help: "Calls of this Duty that match every line below run without asking again until the end date. Any other call still waits for consent.",
    noConnections:
      "No Connection works in this Workspace, so there is nothing to consent to.",
    choose: "Choose…",
    targetHint:
      "The one thing it may act on, exactly as the call names it. Patterns are not possible.",
    allow: "Allow until then",
    field: {
      connection_id: "Connection",
      destination: "Host",
      operation: "Operation",
      target: "Target",
      expires_at: "Ends",
    },
    wrong: {
      connection_id: "Choose a Connection that this Workspace can use.",
      destination: "Choose a host the Connection may reach.",
      operation: "Choose an operation the Connection may do.",
      target: "Name one exact target, without *.",
      expires_at: "Choose an end within the next 365 days.",
    },
  },
  {
    title: "事前に同意する",
    help: "この職務の呼び出しのうち、下のすべての項目が一致するものを、期限まで確認なしで実行します。それ以外の呼び出しには、これまでどおり同意が必要です。",
    noConnections:
      "このワークスペースには使える接続がないため、同意する対象がありません。",
    choose: "選択してください",
    targetHint:
      "操作の対象を 1 つだけ、呼び出しに書かれるとおりに入力します。パターンは使えません。",
    allow: "期限まで許可する",
    field: {
      connection_id: "接続",
      destination: "宛先ホスト",
      operation: "操作",
      target: "対象",
      expires_at: "期限",
    },
    wrong: {
      connection_id: "このワークスペースで使える接続を選んでください。",
      destination: "接続に許可されているホストを選んでください。",
      operation: "接続に許可されている操作を選んでください。",
      target: "対象を 1 つだけ正確に書いてください。* は使えません。",
      expires_at: "期限は 365 日以内にしてください。",
    },
  },
);

const DEFAULT_LENGTH_MS = 30 * 86_400_000;

/** Allows one recurring external action of a Duty until a date. */
export function ConsentDialog({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  return (
    <Modal title={copy.title} close={close}>
      <Loaded query={connections}>
        {(all) => {
          const working = workingConnections(all);
          return working.length === 0 ? (
            <Notice>{copy.noConnections}</Notice>
          ) : (
            <ConsentForm duty={duty} connections={working} close={close} />
          );
        }}
      </Loaded>
    </Modal>
  );
}

function ConsentForm({
  duty,
  connections,
  close,
}: {
  duty: Duty;
  connections: Connection[];
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const now = useNow(60_000);
  const [connectionId, setConnectionId] = useState("");
  const [wrong, setWrong] = useState<AdvanceConsentField[]>([]);
  const connection = connections.find((entry) => entry.id === connectionId);
  const allow = useMutation({
    mutationFn: (consent: NewAdvanceConsent) =>
      api.duties.consentInAdvance(workspace.id, duty.id, consent),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.duties(workspace.id));
    },
  });
  const submit = (form: FormData) => {
    const value = (field: AdvanceConsentField) =>
      String(form.get(field)).trim();
    const consent: NewAdvanceConsent = {
      connection_id: connectionId,
      destination: value("destination"),
      operation: value("operation"),
      target: value("target"),
      expires_at: new Date(value("expires_at")).toISOString(),
    };
    const problems = unboundedFields(consent, connection, now);
    setWrong(problems);
    if (problems.length === 0) allow.mutate(consent);
  };
  const choice = (
    field: "destination" | "operation",
    options: string[] = [],
  ) => (
    <Field label={copy.field[field]}>
      <NativeSelect
        // Another Connection allows other values.
        key={connectionId}
        name={field}
        required
        defaultValue=""
        disabled={!connection}
      >
        <option value="">{copy.choose}</option>
        {options.map((option) => (
          <option key={option} value={option}>
            {option}
          </option>
        ))}
      </NativeSelect>
    </Field>
  );
  return (
    <form className={formClass} onSubmit={onSubmit(submit)}>
      <Hint>{copy.help}</Hint>
      <Field label={copy.field.connection_id}>
        <NativeSelect
          required
          value={connectionId}
          onChange={(event) => setConnectionId(event.target.value)}
        >
          <option value="">{copy.choose}</option>
          {connections.map((entry) => (
            <option key={entry.id} value={entry.id}>
              {entry.name}
            </option>
          ))}
        </NativeSelect>
      </Field>
      <div className={pairClass}>
        {choice("destination", connection?.destinations)}
        {choice("operation", connection?.operations)}
      </div>
      <Field label={copy.field.target} hint={copy.targetHint}>
        <Input
          name="target"
          required
          autoComplete="off"
          spellCheck={false}
          className="font-mono"
        />
      </Field>
      <Field label={copy.field.expires_at}>
        <Input
          name="expires_at"
          type="datetime-local"
          required
          min={localInput(now)}
          max={localInput(now + ADVANCE_CONSENT_MAX_MS)}
          defaultValue={localInput(now + DEFAULT_LENGTH_MS)}
        />
      </Field>
      {wrong.length > 0 && (
        <Alert>
          <ul className="grid gap-0.5">
            {wrong.map((field) => (
              <li key={field}>{copy.wrong[field]}</li>
            ))}
          </ul>
        </Alert>
      )}
      <FormFooter
        label={copy.allow}
        pending={allow.isPending}
        error={allow.error}
        cancel={close}
      />
    </form>
  );
}
