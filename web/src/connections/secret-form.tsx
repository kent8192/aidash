import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Connection } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Sentences } from "../components/patterns";
import { Input } from "../components/ui/input";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { HostsField } from "./hosts-field";
import { parseList, providerLimitNote } from "./model";

const text = localized(
  {
    title: (name: string) => `Credential for ${name}`,
    help: "Submitted directly to the server and stored write-only. Never visible to Agents, logs, or the UI again.",
    credential: (provider: string) => `${provider} API key or token`,
    save: "Save credential",
  },
  {
    title: (name) => `${name} の認証情報を設定`,
    help: "サーバーへ直接送信され、書き込み専用で暗号化保管されます。エージェント・ログ・画面に表示されることはありません。",
    credential: (provider) => `${provider} の API キーまたはトークン`,
    save: "認証情報を保存",
  },
);

/** Hands a secret from the person to the server, past every Agent. */
export const SecretForm = ({
  connection,
  saved,
  cancel,
}: {
  connection: { id: string; provider: string; hosts: string[] };
  saved: (connection: Connection) => void;
  cancel?: () => void;
}) => {
  const copy = useCopy(text);
  const limitNote = useCopy(providerLimitNote);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const [validHosts, setValidHosts] = useState(true);
  const save = useMutation({
    mutationFn: (form: FormData) =>
      api.connections.setSecret(tenant.id, connection.id, {
        credential: String(form.get("credential")),
        destinations: parseList(String(form.get("destinations"))),
      }),
    // The cache would keep the secret for minutes after the form is gone.
    gcTime: 0,
    onSuccess: async (updated) => {
      saved(updated);
      await refreshRegistry(client, tenant.id, "connections", "models");
    },
  });
  return (
    <form
      className="grid min-w-0 gap-3"
      onSubmit={onSubmit((form) => save.mutate(form))}
    >
      <Field
        label={copy.credential(connection.provider)}
        hint={<Sentences of={[copy.help, limitNote]} />}
      >
        <Input
          name="credential"
          type="password"
          required
          autoComplete="off"
          spellCheck={false}
        />
      </Field>
      <HostsField initial={connection.hosts} onValid={setValidHosts} />
      <FormFooter
        label={copy.save}
        pending={save.isPending}
        disabled={!validHosts}
        error={save.error}
        cancel={cancel}
      />
    </form>
  );
};

/** Stores the first credential of a Connection, or another one. */
export const SecretDialog = ({
  connection,
  close,
}: {
  connection: Connection;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const { id, provider, destinations, name } = connection;
  return (
    <Modal title={copy.title(name)} close={close}>
      <SecretForm
        connection={{ id, provider, hosts: destinations }}
        saved={close}
        cancel={close}
      />
    </Modal>
  );
};
