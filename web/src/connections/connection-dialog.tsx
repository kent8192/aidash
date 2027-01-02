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
import {
  formClass,
  Hint,
  Notice,
  pairClass,
  Sentences,
} from "../components/patterns";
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
  providerLimitNote,
  scopeOf,
  SERVICE_NAME,
} from "./model";
import { ScopeField } from "./scope-field";

const text = localized(
  {
    title: "Add Connection",
    edit: (name: string) => `Edit ${name}`,
    help: "Configure allowed destinations, permitted operations, and Workspace scope. Tasks in those Workspaces operate strictly within these boundaries.",
    editHelp:
      "Updates take effect on the next outbound call. The stored credential remains unchanged.",
    name: "Connection name",
    nameHint:
      "No spaces, /, ?, or #. Scripts reference this Connection by name.",
    provider: "Provider",
    providerHint:
      "e.g. anthropic, openai, google, openrouter, github, or slack.",
    operations: "Permitted operations",
    operationsHint: "One operation identifier per line.",
    credential: "Credential",
    credentialHint:
      "API key or access token (write-only; never shown again after saving). Leave blank for OAuth connections.",
    add: "Create Connection",
    save: "Save changes",
    authorize: "Authorize with provider",
    authorizeBody:
      "Connection created, but OAuth authorization is still required before it can be used.",
    done: "Done",
  },
  {
    title: "接続を追加",
    edit: (name) => `${name} を編集`,
    help: "許可する宛先ホスト・操作・利用範囲のワークスペースを設定します。対象ワークスペースのタスクはこの範囲内で通信します。",
    editHelp:
      "変更は次の呼び出しから反映されます。登録済みの認証情報は維持されます。",
    name: "接続名",
    nameHint:
      "空白や / ? # は使用できません。スクリプトからの呼び出し名になります。",
    provider: "プロバイダ",
    providerHint: "anthropic、openai、google、openrouter、github、slack など",
    operations: "許可する操作",
    operationsHint: "サービス側の操作名を 1 行に 1 つ入力してください。",
    credential: "認証情報",
    credentialHint:
      "API キーまたはトークン（保存後は再表示されません）。OAuth で連携する場合は空欄のままにしてください。",
    add: "接続を作成",
    save: "変更を保存",
    authorize: "プロバイダで認証",
    authorizeBody:
      "接続は作成されましたが、利用を開始するには外部サービスでの認証完了が必要です。",
    done: "完了",
  },
);

/**
 * An administrator's choice of where a credential may go, what it does and
 * which Workspaces it serves.
 */
export const ConnectionDialog = ({
  connection,
  close,
}: {
  /** The Connection to change; without one the dialog adds a new one. */
  connection?: Connection;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const limitNote = useCopy(providerLimitNote);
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
          <Field
            label={copy.credential}
            hint={<Sentences of={[copy.credentialHint, limitNote]} />}
          >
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
};
