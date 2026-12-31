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
    title: "Grant advance consent",
    help: "Pre-authorize recurring calls from this Duty that match every criterion below until the expiration timestamp. All other calls still require manual approval.",
    noConnections: "No active Connections are available in this Workspace.",
    choose: "Select…",
    targetHint:
      "Exact target resource identifier. Wildcards (*) are not supported.",
    allow: "Grant advance consent",
    field: {
      connection_id: "Connection",
      destination: "Destination host",
      operation: "Operation",
      target: "Exact target",
      expires_at: "Expires at",
    },
    wrong: {
      connection_id: "Select an active Connection scoped to this Workspace.",
      destination: "Select a destination host allowed by this Connection.",
      operation: "Select an operation permitted by this Connection.",
      target: "Specify a single exact target without wildcards (*).",
      expires_at: "Choose an expiration within the next 365 days.",
    },
  },
  {
    title: "事前承認を設定",
    help: "以下のすべての条件に一致するこの定期タスクからの呼び出しを、有効期限まで自動許可します。条件外の呼び出しは通常どおり都度承認が必要です。",
    noConnections: "このワークスペースで利用可能な接続がありません。",
    choose: "選択してください…",
    targetHint:
      "操作対象を完全一致で指定してください。ワイルドカード（*）は使用できません。",
    allow: "事前承認を登録",
    field: {
      connection_id: "接続",
      destination: "送信先ホスト",
      operation: "操作",
      target: "対象リソース",
      expires_at: "有効期限",
    },
    wrong: {
      connection_id: "このワークスペースで利用可能な接続を選択してください。",
      destination: "接続で許可されているホストを選択してください。",
      operation: "接続で許可されている操作を選択してください。",
      target:
        "ワイルドカード（*）を使わず、単一の対象を正確に指定してください。",
      expires_at: "有効期限は 365 日以内に設定してください。",
    },
  },
);

const DEFAULT_LENGTH_MS = 30 * 86_400_000;

/** Allows one recurring external action of a Duty until a date. */
export const ConsentDialog = ({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) => {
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
};

const ConsentForm = ({
  duty,
  connections,
  close,
}: {
  duty: Duty;
  connections: Connection[];
  close: () => void;
}) => {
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
};
