import { connectionOrigin } from "../transport";

/** Per server and person, because ids mean nothing on another server. */
const storageKey = (identity: string) =>
  `aidash-workspace:${connectionOrigin()}:${identity}`;
export function rememberedWorkspace(identity: string): string | null {
  return localStorage.getItem(storageKey(identity));
}
export function rememberWorkspace(identity: string, workspace: string): void {
  localStorage.setItem(storageKey(identity), workspace);
}
