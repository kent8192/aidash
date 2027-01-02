import { useId, useState, type ReactNode } from "react";
import {
  Languages,
  Link2,
  LogOut,
  RefreshCw,
  Server,
  Settings2,
  SunMoon,
  UsersRound,
} from "lucide-react";
import { AccountEntries } from "@slots/account-menu";
import { Alert } from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { useServers } from "../desktop-servers";
import { cn } from "../lib/utils";
import { usePreferences } from "../preferences";
import { useSession } from "../session";
import { useTenant } from "../tenants/context";
import { tenantCopy } from "../tenants/copy";
import { CreateTenantDialog } from "../tenants/create-tenant";
import { useCopy, type Locale } from "../ui";
import { shellCopy } from "./copy";
import { InvitationDialog } from "./invitation-dialog";
import { McpClientsGroup } from "./mcp-clients";
import { serverCopy, ServersDialog } from "./server-list";
import { menuItem } from "./styles";

/** The first letters of up to two words, such as `KS` for "Kana Sato". */
const initials = (name: string): string => {
  const words = name.trim().split(/[\s._@-]+/u);
  return words
    .slice(0, 2)
    .map((word) => [...word][0] ?? "")
    .join("")
    .toUpperCase();
};
export const usePersonName = (): string => {
  const { session } = useSession();
  const copy = useCopy(shellCopy);
  return session.display_name ?? session.email ?? copy.unknownPerson;
};
export const AccountAvatar = ({
  name,
  large = false,
}: {
  name: string;
  large?: boolean;
}) => {
  return (
    <span
      aria-hidden
      className={cn(
        "grid shrink-0 place-items-center rounded-md bg-raised font-semibold tracking-wide text-foreground ring-1 ring-inset ring-border-strong",
        large ? "size-10 text-[13px]" : "size-[34px] text-[11.5px]",
      )}
    >
      {initials(name)}
    </span>
  );
};

const Group = ({
  label,
  icon: Icon,
  children,
}: {
  label: string;
  icon: typeof Languages;
  children: ReactNode;
}) => {
  return (
    <div className="grid gap-1.5 border-t border-border px-2 py-2.5">
      <span className="flex items-center gap-1.5 text-[11px] text-faint">
        <Icon aria-hidden className="size-3.5" />
        {label}
      </span>
      {children}
    </div>
  );
};

const preferences = ["dark", "light", "system"] as const;

/** The server that the desktop app works with, and the way to another one. */
const ServerGroup = ({ manage }: { manage: () => void }) => {
  const copy = useCopy(serverCopy);
  const servers = useServers();
  if (!servers?.active) return null;
  const { active, profiles, busy, error, connect } = servers;
  return (
    <Group label={copy.server} icon={Server}>
      <span className="min-w-0">
        <span className="block truncate">{active.name}</span>
        <span className="block truncate font-mono text-[11px] text-faint">
          {active.origin}
        </span>
      </span>
      {error && <Alert>{error}</Alert>}
      <div className="-mx-2 grid gap-px">
        <button
          type="button"
          disabled={busy}
          className={menuItem}
          onClick={() => void connect(active.id)}
        >
          <RefreshCw aria-hidden />
          {copy.reconnect}
        </button>
        {profiles
          .filter(({ id }) => id !== active.id)
          .map(({ id, name }) => (
            <button
              key={id}
              type="button"
              disabled={busy}
              className={menuItem}
              onClick={() => void connect(id)}
            >
              <Server aria-hidden />
              <span className="min-w-0 truncate">{copy.connectTo(name)}</span>
            </button>
          ))}
        <button type="button" className={menuItem} onClick={manage}>
          <Settings2 aria-hidden />
          {copy.manage}
        </button>
      </div>
    </Group>
  );
};

/**
 * Account menu body: who is signed in, the way to other people, language,
 * theme and log-out.
 */
export const AccountPanel = ({ onNavigate }: { onNavigate: () => void }) => {
  const copy = useCopy(shellCopy);
  const tenantWords = useCopy(tenantCopy);
  const { tenants } = useTenant();
  const servers = useServers();
  const [dialog, setDialog] = useState<"tenant" | "invitation" | "servers">();
  const close = () => setDialog(undefined);
  const { session, provider, logOut } = useSession();
  const { locale, setLocale, preference, setPreference } = usePreferences();
  const name = usePersonName();
  const themeGroup = useId();
  const [failed, setFailed] = useState(false);
  return (
    <div className="grid text-[13px]">
      <div className="flex items-center gap-2.5 px-2 pb-3 pt-1.5">
        <AccountAvatar name={name} large />
        <span className="min-w-0">
          <span className="block truncate font-medium">{name}</span>
          {session.email && session.email !== name && (
            <span className="block truncate font-mono text-[11px] text-faint">
              {session.email}
            </span>
          )}
        </span>
      </div>
      <div className="grid gap-px border-t border-border py-1.5">
        <button
          type="button"
          className={menuItem}
          onClick={() => setDialog("tenant")}
        >
          <UsersRound aria-hidden />
          {tenants.some(({ kind }) => kind === "shared")
            ? tenantWords.create
            : copy.useWithOthers}
        </button>
        {servers && (
          <button
            type="button"
            className={menuItem}
            onClick={() => setDialog("invitation")}
          >
            <Link2 aria-hidden />
            {copy.pasteInvitation}
          </button>
        )}
      </div>
      <ServerGroup manage={() => setDialog("servers")} />
      <Group label={copy.language} icon={Languages}>
        <label>
          <span className="sr-only">{copy.language}</span>
          <NativeSelect
            data-testid="language-selector"
            value={locale}
            onChange={(event) => setLocale(event.target.value as Locale)}
          >
            <option value="ja-JP">日本語</option>
            <option value="en-US">English</option>
          </NativeSelect>
        </label>
      </Group>
      <Group label={copy.theme} icon={SunMoon}>
        <fieldset className="inline-flex gap-0.5 self-start justify-self-start rounded-md border border-border bg-background p-0.5">
          <legend className="sr-only">{copy.theme}</legend>
          {preferences.map((value) => (
            <label
              key={value}
              className="relative inline-flex h-6 cursor-pointer items-center whitespace-nowrap rounded-sm px-2.5 text-xs text-muted-foreground transition-colors duration-150 hover:text-foreground has-[:checked]:bg-raised has-[:checked]:text-foreground has-[:checked]:ring-1 has-[:checked]:ring-inset has-[:checked]:ring-border-strong has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-ring"
            >
              <input
                type="radio"
                name={themeGroup}
                value={value}
                checked={preference === value}
                onChange={() => setPreference(value)}
                className="absolute inset-0 m-0 cursor-pointer appearance-none rounded-sm opacity-0"
              />
              {copy.themes[value]}
            </label>
          ))}
        </fieldset>
      </Group>
      <McpClientsGroup />
      <AccountEntries provider={provider ?? ""} />
      <div className="grid gap-px border-t border-border pt-1.5">
        {failed && (
          <p role="alert" className="px-2 py-1 text-xs text-destructive">
            {copy.logOutFailed}
          </p>
        )}
        {[false, true].map((allDevices) => (
          <button
            key={String(allDevices)}
            type="button"
            onClick={() => {
              setFailed(false);
              void logOut(allDevices).catch(() => setFailed(true));
            }}
            className="flex h-8 items-center gap-2.5 rounded-md px-2 text-left text-muted-foreground transition-colors duration-150 hover:bg-accent hover:text-foreground"
          >
            <LogOut aria-hidden className="size-3.5" />
            {allDevices ? copy.logOutEverywhere : copy.logOut}
          </button>
        ))}
      </div>
      {dialog === "tenant" && (
        <CreateTenantDialog close={close} onCreated={onNavigate} />
      )}
      {dialog === "invitation" && (
        <InvitationDialog close={close} opened={onNavigate} />
      )}
      {dialog === "servers" && <ServersDialog close={close} />}
    </div>
  );
};
