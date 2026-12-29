import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { CreatedConnection } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint, Notice, pairClass } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import {
  isDestination,
  NAME_MAX,
  newConnection,
  parseList,
  SERVICE_NAME,
} from "./model";

const text = localized(
  {
    title: "Add a Connection",
    help: "You decide once where this Connection may go and what it may do. Every Task of this Workspace can use it within these limits.",
    name: "Name",
    nameHint: "No spaces, / ? or #. Scripts call it by this name.",
    provider: "Service",
    providerHint: "Such as openrouter, github or slack.",
    destinations: "Hosts it may reach",
    destinationsHint: "One per line, such as api.github.com.",
    destinationInvalid: (host: string) =>
      `“${host}” is not a host name. Leave out https:// and the path.`,
    operations: "Operations it may do",
    operationsHint: "One per line, as the service names them.",
    credential: "Credential",
    credentialHint:
      "An API key or a token. Aidash stores it and never shows it again. Leave it empty when you sign in at the service.",
    add: "Add Connection",
    authorize: "Sign in at the service",
    authorizeBody:
      "The Connection is stored but cannot be used yet. Sign in at the service to finish it.",
    done: "Done",
  },
  {
    title: "接続を追加",
    help: "この接続で通信できる宛先と、行える操作をここで決めます。このワークスペースのどのタスクも、この範囲の中で接続を使えます。",
    name: "名前",
    nameHint: "空白と / ? # は使えません。スクリプトもこの名前で呼び出します。",
    provider: "サービス",
    providerHint: "openrouter、github、slack など",
    destinations: "通信を許可するホスト",
    destinationsHint: "1 行に 1 つ書きます。例: api.github.com",
    destinationInvalid: (host) =>
      `「${host}」はホスト名ではありません。https:// やパスは付けないでください。`,
    operations: "許可する操作",
    operationsHint: "サービス側の操作名を 1 行に 1 つ書きます。",
    credential: "認証情報",
    credentialHint:
      "API キーかトークンです。保存したあとは画面に表示されません。サービス側でサインインする場合は空のままにします。",
    add: "接続を追加",
    authorize: "サービスでサインイン",
    authorizeBody:
      "接続を保存しましたが、まだ使えません。サービスでサインインすると完了します。",
    done: "閉じる",
  },
);

/** The Owner's one-time choice of where a credential may go and what it does. */
export function ConnectionDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const [destinations, setDestinations] = useState("");
  const [waiting, setWaiting] = useState<string>();
  const wrong = parseList(destinations).find((host) => !isDestination(host));
  const add = useMutation({
    mutationFn: (form: FormData): Promise<CreatedConnection> =>
      api.connections.create(workspace.id, newConnection(form)),
    onSuccess: async ({ authorization_url }) => {
      if (authorization_url) setWaiting(authorization_url);
      else close();
      await client.invalidateQueries(queries.connections(workspace.id));
    },
  });
  if (waiting)
    return (
      <Modal title={copy.authorize} close={close}>
        <Notice role="status">{copy.authorizeBody}</Notice>
        <div className="flex flex-wrap justify-end gap-2">
          <Button type="button" variant="ghost" onClick={close}>
            {copy.done}
          </Button>
          <Button asChild>
            <a href={waiting} target="_blank" rel="noopener noreferrer">
              {copy.authorize}
            </a>
          </Button>
        </div>
      </Modal>
    );
  return (
    <Modal title={copy.title} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => add.mutate(form))}
      >
        <Hint>{copy.help}</Hint>
        <div className={pairClass}>
          <Field label={copy.name} hint={copy.nameHint}>
            <Input
              name="name"
              required
              maxLength={NAME_MAX}
              pattern={SERVICE_NAME}
              title={copy.nameHint}
              autoComplete="off"
            />
          </Field>
          <Field label={copy.provider} hint={copy.providerHint}>
            <Input name="provider" required autoComplete="off" />
          </Field>
        </div>
        <div className={pairClass}>
          <Field
            label={copy.destinations}
            hint={
              wrong ? (
                <span className="text-destructive">
                  {copy.destinationInvalid(wrong)}
                </span>
              ) : (
                copy.destinationsHint
              )
            }
          >
            <Textarea
              name="destinations"
              required
              rows={3}
              value={destinations}
              aria-invalid={wrong !== undefined}
              spellCheck={false}
              className="font-mono"
              onChange={(event) => setDestinations(event.target.value)}
            />
          </Field>
          <Field label={copy.operations} hint={copy.operationsHint}>
            <Textarea
              name="operations"
              required
              rows={3}
              spellCheck={false}
              className="font-mono"
            />
          </Field>
        </div>
        <Field label={copy.credential} hint={copy.credentialHint}>
          <Input
            name="credential"
            type="password"
            autoComplete="off"
            spellCheck={false}
          />
        </Field>
        <FormFooter
          label={copy.add}
          pending={add.isPending}
          disabled={wrong !== undefined}
          error={add.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
