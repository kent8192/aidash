import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Connection } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Input } from "../components/ui/input";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { HostsField } from "./hosts-field";
import { parseList } from "./model";

const text = localized(
  {
    title: (name: string) => `Credential of ${name}`,
    help: "It goes straight from this form to the server, which stores it. No Agent, no log and no screen shows it again.",
    credential: (provider: string) => `API key or token of ${provider}`,
    save: "Store credential",
  },
  {
    title: (name) => `${name} の認証情報`,
    help: "このフォームからサーバーへ直接送られ、そのまま保管されます。エージェントやログに渡ることはなく、画面にも二度と表示されません。",
    credential: (provider) => `${provider} の API キーかトークン`,
    save: "認証情報を保存",
  },
);

/** Hands a secret from the person to the server, past every Agent. */
export function SecretForm({
  connection,
  saved,
  cancel,
}: {
  connection: { id: string; provider: string; hosts: string[] };
  saved: (connection: Connection) => void;
  cancel?: () => void;
}) {
  const copy = useCopy(text);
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
      <Field label={copy.credential(connection.provider)} hint={copy.help}>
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
}

/** Stores the first credential of a Connection, or another one. */
export function SecretDialog({
  connection,
  close,
}: {
  connection: Connection;
  close: () => void;
}) {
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
}
