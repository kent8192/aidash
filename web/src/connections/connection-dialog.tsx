import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type {
  Connection,
  ConnectionScope,
  CreatedConnection,
} from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint, Notice, pairClass } from "../components/patterns";
import { OutsidePage } from "../components/outside-page";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { HostsField } from "./hosts-field";
import {
  connectionLimits,
  NAME_MAX,
  newConnection,
  scopeOf,
  SERVICE_NAME,
} from "./model";
import { ScopeField } from "./scope-field";

const text = localized(
  {
    title: "Add a Connection",
    edit: (name: string) => `Edit ${name}`,
    help: "You decide once where this Connection may go, what it may do and which Workspaces use it. Their Tasks work within these limits.",
    editHelp:
      "A change applies from the next call on. The credential stays as it is.",
    name: "Name",
    nameHint: "No spaces, / ? or #. Scripts call it by this name.",
    provider: "Service",
    providerHint:
      "Such as anthropic, openai, google, openrouter, github or slack.",
    operations: "Operations it may do",
    operationsHint: "One per line, as the service names them.",
    credential: "Credential",
    credentialHint:
      "An API key or a token. Aidash stores it and never shows it again. Leave it empty when you sign in at the service.",
    add: "Add Connection",
    save: "Save Connection",
    authorize: "Sign in at the service",
    authorizeBody:
      "The Connection is stored but cannot be used yet. Sign in at the service to finish it.",
    done: "Done",
  },
  {
    title: "接続を追加",
    edit: (name) => `${name} を編集`,
    help: "通信できる宛先、行える操作、使えるワークスペースをここで決めます。それらのワークスペースのタスクは、この範囲の中で接続を使えます。",
    editHelp: "変更は次の呼び出しから適用されます。認証情報は変わりません。",
    name: "名前",
    nameHint: "空白と / ? # は使えません。スクリプトもこの名前で呼び出します。",
    provider: "サービス",
    providerHint: "anthropic、openai、google、openrouter、github、slack など",
    operations: "許可する操作",
    operationsHint: "サービス側の操作名を 1 行に 1 つ書きます。",
    credential: "認証情報",
    credentialHint:
      "API キーかトークンです。保存したあとは画面に表示されません。サービス側でサインインする場合は空のままにします。",
    add: "接続を追加",
    save: "接続を保存",
    authorize: "サービスでサインイン",
    authorizeBody:
      "接続を保存しましたが、まだ使えません。サービスでサインインすると完了します。",
    done: "閉じる",
  },
);

/**
 * An administrator's choice of where a credential may go, what it does and
 * which Workspaces it serves.
 */
export function ConnectionDialog({
  connection,
  close,
}: {
  /** The Connection to change; without one the dialog adds a new one. */
  connection?: Connection;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const [validHosts, setValidHosts] = useState(true);
  const [waiting, setWaiting] = useState<string>();
  const save = useMutation({
    mutationFn: ({
      form,
      scope,
    }: {
      form: FormData;
      scope: ConnectionScope;
    }): Promise<CreatedConnection> =>
      connection
        ? api.connections.update(
            tenant.id,
            connection.id,
            connectionLimits(form, scope),
          )
        : api.connections.create(tenant.id, newConnection(form, scope)),
    // The cache would keep the credential for minutes after the form is gone.
    gcTime: 0,
    onSuccess: async ({ authorization_url }) => {
      if (authorization_url) setWaiting(authorization_url);
      else close();
      await refreshRegistry(client, tenant.id, "connections", "models");
    },
  });
  if (waiting)
    return (
      <Modal title={copy.authorize} close={close}>
        <Notice role="status">{copy.authorizeBody}</Notice>
        <OutsidePage url={waiting}>{copy.authorize}</OutsidePage>
        <Button
          type="button"
          variant="ghost"
          className="justify-self-end"
          onClick={close}
        >
          {copy.done}
        </Button>
      </Modal>
    );
  return (
    <Modal
      title={connection ? copy.edit(connection.name) : copy.title}
      close={close}
      wide
    >
      <form
        className={formClass}
        onSubmit={onSubmit((form) => {
          const scope = scopeOf(form);
          if (scope) save.mutate({ form, scope });
        })}
      >
        <Hint>{connection ? copy.editHelp : copy.help}</Hint>
        <div className={pairClass}>
          <Field label={copy.name} hint={copy.nameHint}>
            <Input
              name="name"
              required
              maxLength={NAME_MAX}
              pattern={SERVICE_NAME}
              title={copy.nameHint}
              autoComplete="off"
              defaultValue={connection?.name}
            />
          </Field>
          <Field
            label={copy.provider}
            hint={connection ? undefined : copy.providerHint}
          >
            <Input
              name="provider"
              required
              autoComplete="off"
              defaultValue={connection?.provider}
              // Another service is another Connection.
              disabled={connection !== undefined}
            />
          </Field>
        </div>
        <div className={pairClass}>
          <HostsField
            initial={connection?.destinations}
            onValid={setValidHosts}
          />
          <Field label={copy.operations} hint={copy.operationsHint}>
            <Textarea
              name="operations"
              required
              rows={3}
              spellCheck={false}
              className="font-mono"
              defaultValue={connection?.operations.join("\n")}
            />
          </Field>
        </div>
        <ScopeField initial={connection?.workspace_scope} />
        {!connection && (
          <Field label={copy.credential} hint={copy.credentialHint}>
            <Input
              name="credential"
              type="password"
              autoComplete="off"
              spellCheck={false}
            />
          </Field>
        )}
        <FormFooter
          label={connection ? copy.save : copy.add}
          pending={save.isPending}
          disabled={!validHosts}
          error={save.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
