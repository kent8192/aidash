import { createContext, useContext } from "react";
import type { ConnectionProfile } from "./desktop";

/** The servers that this installation of the desktop app knows. */
export type Servers = {
  profiles: ConnectionProfile[];
  /** The one that every screen works with; `null` while none is chosen. */
  active: ConnectionProfile | null;
  busy: boolean;
  /** Why the last change did not work. */
  error: string | null;
  /** Leaves the open server for another one, or connects to it again. */
  connect: (id: string) => Promise<void>;
  /** Saves a server and connects to it. */
  add: (name: string, origin: string) => Promise<void>;
  remove: (id: string) => Promise<void>;
};
export const ServersContext = createContext<Servers | null>(null);
/** `null` in a browser, which works with the server that it was loaded from. */
export const useServers = (): Servers | null => {
  return useContext(ServersContext);
};
/**
 * Without HTTPS the app keeps no credential on disk, so a sign-in ends with
 * the app.
 */
export const forgetsSignIn = ({ origin }: ConnectionProfile): boolean => {
  return origin.startsWith("http:");
};
