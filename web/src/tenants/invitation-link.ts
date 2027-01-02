/** What a pasted text says about an invitation. */
type PastedInvitation =
  | { kind: "here"; token: string }
  /** It was issued by another server than the one that is connected. */
  | { kind: "elsewhere"; origin: string }
  | { kind: "none" };

/**
 * Reads the link of an invitation. The desktop app has no address bar, so
 * there the link is pasted into the app instead.
 */
export const readInvitation = (
  text: string,
  origin: string,
): PastedInvitation => {
  const url = URL.parse(text.trim());
  const token = /^\/invitations\/([^/]+)\/?$/.exec(url?.pathname ?? "")?.[1];
  if (!url || !token || !/^https?:$/.test(url.protocol))
    return { kind: "none" };
  return url.origin === origin
    ? { kind: "here", token: decodeURIComponent(token) }
    : { kind: "elsewhere", origin: url.origin };
};
