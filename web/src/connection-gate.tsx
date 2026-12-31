import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useEffect, useMemo, useState, type ReactNode } from "react";
import { messageOf } from "./api/errors";
import { Loading } from "./components/patterns";
import { desktop, desktopAvailable, type DesktopSettings } from "./desktop";
import { ServersContext, type Servers } from "./desktop-servers";
import { AuthCard } from "./shell/auth-card";
import { serverCopy, ServerList } from "./shell/server-list";
import { selectConnection } from "./transport";
import { useCopy } from "./ui";

/**
 * The desktop app works with one of several servers; its screens open once one
 * is chosen. A browser has only the server that it was loaded from.
 */
export const ConnectionGate = ({ children }: { children: ReactNode }) => {
  return desktopAvailable() ? (
    <DesktopGate>{children}</DesktopGate>
  ) : (
    <>{children}</>
  );
};

const DesktopGate = ({ children }: { children: ReactNode }) => {
  const copy = useCopy(serverCopy);
  const client = useQueryClient();
  const navigate = useNavigate();
  const [settings, setSettings] = useState<DesktopSettings | null>(null);
  const [active, setActive] = useState<string | null>(null);
  const [generation, setGeneration] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    void desktop
      .settings()
      .then((value) => {
        if (cancelled) return;
        setSettings(value);
        const profile = value.profiles.find((p) => p.id === value.selected);
        selectConnection(profile ?? null);
        setActive(profile?.id ?? null);
      })
      .catch((reason: unknown) => {
        if (cancelled) return;
        setSettings({ profiles: [], selected: null });
        setError(messageOf(reason));
      });
    return () => {
      cancelled = true;
    };
  }, []);
  const servers = useMemo((): Servers => {
    /** Runs one change at a time and says why it did not work. */
    const attempt = async (change: () => Promise<void>) => {
      setBusy(true);
      setError(null);
      try {
        await change();
      } catch (reason) {
        setError(messageOf(reason));
      } finally {
        setBusy(false);
      }
    };
    const connect = async (id: string) => {
      // Fence the old renderer and its requests before awaiting native work.
      setActive(null);
      selectConnection(null);
      await client.cancelQueries();
      client.clear();
      await desktop.select(id);
      const value = await desktop.settings();
      setSettings(value);
      const profile = value.profiles.find((p) => p.id === id);
      selectConnection(profile ?? null);
      // The open address names a Workspace of the server that was left.
      if (id !== active) await navigate({ to: "/", replace: true });
      setActive(profile?.id ?? null);
      setGeneration((value) => value + 1);
    };
    const profiles = settings?.profiles ?? [];
    return {
      profiles,
      active: profiles.find(({ id }) => id === active) ?? null,
      busy,
      error,
      connect: (id) => attempt(() => connect(id)),
      add: (name, origin) =>
        attempt(async () => connect((await desktop.save(name, origin)).id)),
      remove: (id) =>
        attempt(async () => {
          if (id === active) {
            setActive(null);
            selectConnection(null);
            await client.cancelQueries();
            client.clear();
          }
          await desktop.remove(id);
          setSettings(await desktop.settings());
        }),
    };
  }, [settings, active, busy, error, client, navigate]);
  return (
    <ServersContext value={servers}>
      {servers.active ? (
        <div className="flex min-h-0 flex-1 flex-col" key={generation}>
          {children}
        </div>
      ) : (
        <AuthCard title={copy.connectTitle}>
          {settings ? (
            <>
              <p className="text-muted-foreground">{copy.connectBody}</p>
              <ServerList />
            </>
          ) : (
            <Loading />
          )}
        </AuthCard>
      )}
    </ServersContext>
  );
};
