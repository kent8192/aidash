import { Server, Trash2 } from "lucide-react";
import { useState } from "react";
import { Alert, Hint, Loading, RowList } from "../components/patterns";
import { onSubmit } from "../components/form";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { forgetsSignIn, useServers } from "../desktop-servers";
import { Field, localized, Modal, useCopy } from "../ui";

export const serverCopy = localized(
  {
    server: "Server",
    manage: "Manage servers…",
    title: "Servers",
    connectTitle: "Connect to an Aidash server",
    connectBody:
      "Select a saved server or add a new one. Remote servers require HTTPS.",
    connected: "Connected",
    connecting: "Connecting…",
    reconnect: "Reconnect",
    connect: "Connect",
    connectTo: (name: string) => `Connect to ${name}`,
    remove: (name: string) => `Remove ${name}`,
    add: "Add server",
    name: "Label",
    url: "Server URL",
    save: "Save & connect",
    change: "Switch",
    changeServer: "Switch server",
    forgets:
      "HTTP connections do not persist credentials — you will need to sign in again after restarting the app.",
  },
  {
    server: "接続先サーバー",
    manage: "サーバーを管理…",
    title: "接続先サーバー",
    connectTitle: "Aidash サーバーへ接続",
    connectBody:
      "保存済みのサーバーを選ぶか、新しく登録してください。ローカル以外への接続には HTTPS が必要です。",
    connected: "接続中",
    connecting: "接続中…",
    reconnect: "再接続",
    connect: "接続",
    connectTo: (name) => `${name} に接続`,
    remove: (name) => `${name} を削除`,
    add: "サーバーを追加",
    name: "表示名",
    url: "サーバー URL",
    save: "保存して接続",
    change: "切替",
    changeServer: "サーバーを切り替え",
    forgets:
      "HTTP 接続では認証情報が保存されないため、アプリ再起動時に再度サインインが必要です。",
  },
);

/** Every saved server, and a form for another one. */
export const ServerList = () => {
  const copy = useCopy(serverCopy);
  const servers = useServers();
  const [name, setName] = useState("");
  const [origin, setOrigin] = useState("http://127.0.0.1:8080");
  if (!servers) return null;
  const { profiles, active, busy, error, connect, add, remove } = servers;
  return (
    <>
      {error && <Alert>{error}</Alert>}
      {busy && <Loading>{copy.connecting}</Loading>}
      {profiles.length > 0 && (
        <RowList>
          {profiles.map((profile) => (
            <div key={profile.id} className="flex items-center gap-2 py-2.5">
              <span className="min-w-0 flex-1">
                <strong className="block truncate text-[13px] font-medium">
                  {profile.name}
                </strong>
                <span className="block truncate font-mono text-[11px] text-faint">
                  {profile.origin}
                </span>
              </span>
              {profile.id === active?.id ? (
                <span className="text-xs text-success">{copy.connected}</span>
              ) : (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-label={copy.connectTo(profile.name)}
                  disabled={busy}
                  onClick={() => void connect(profile.id)}
                >
                  {copy.connect}
                </Button>
              )}
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="size-7"
                aria-label={copy.remove(profile.name)}
                disabled={busy}
                onClick={() => void remove(profile.id)}
              >
                <Trash2 aria-hidden />
              </Button>
            </div>
          ))}
        </RowList>
      )}
      <form
        className="grid gap-3"
        aria-label={copy.add}
        onSubmit={onSubmit(() => void add(name, origin))}
      >
        <Field label={copy.name}>
          <Input
            required
            maxLength={80}
            value={name}
            onChange={(event) => setName(event.target.value)}
          />
        </Field>
        <Field label={copy.url}>
          <Input
            required
            type="url"
            value={origin}
            className="font-mono"
            onChange={(event) => setOrigin(event.target.value)}
          />
        </Field>
        <Button type="submit" disabled={busy} className="justify-self-start">
          {copy.save}
        </Button>
      </form>
    </>
  );
};

export const ServersDialog = ({ close }: { close: () => void }) => {
  const copy = useCopy(serverCopy);
  return (
    <Modal title={copy.title} close={close}>
      <ServerList />
    </Modal>
  );
};

/**
 * Says which server a card before sign-in speaks of, with a way to another
 * one. A browser shows it in its address bar.
 */
export const ServerNote = () => {
  const copy = useCopy(serverCopy);
  const servers = useServers();
  const [changing, setChanging] = useState(false);
  if (!servers?.active) return null;
  const { active } = servers;
  return (
    <div className="grid gap-2 border-t border-border pt-4">
      <div className="flex min-w-0 items-center gap-2.5">
        <Server aria-hidden className="size-4 shrink-0 text-faint" />
        <span className="min-w-0 flex-1">
          <span className="block truncate text-[13px]">{active.name}</span>
          <span className="block truncate font-mono text-[11px] text-faint">
            {active.origin}
          </span>
        </span>
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label={copy.changeServer}
          onClick={() => setChanging(true)}
        >
          {copy.change}
        </Button>
      </div>
      {forgetsSignIn(active) && <Hint>{copy.forgets}</Hint>}
      {changing && <ServersDialog close={() => setChanging(false)} />}
    </div>
  );
};
