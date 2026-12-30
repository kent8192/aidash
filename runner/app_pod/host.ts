/**
 * Deno App Server host launched by runner/app_pod/supervisor.py (#1658).
 *
 * Loads `<pkg_dir>/<entry>` (default `server.ts`), validates its web-standard
 * `export default { fetch(request) }` handler, and serves requests over a
 * private Unix domain socket so outbound `--allow-net` stays pinned strictly
 * to `api.aidash.internal` with no loopback TCP listener needed.
 */

const STRIPPED_RESPONSE_HEADERS = [
  "x-aidash-viewer-token",
  "x-aidash-run-token",
  "x-aidash-internal-token",
  "x-aidash-credential",
  "x-aidash-placement-token",
  "x-aidash-viewer-id",
];

function joinPath(base: string, rel: string): string {
  const cleanBase = base.replace(/\/+$/, "");
  const cleanRel = rel.replace(/^\/+/, "");
  return `${cleanBase}/${cleanRel}`;
}

function fileUrlFromAbsolutePath(absPath: string): string {
  const normalized = absPath.startsWith("/") ? absPath : `/${absPath}`;
  const encoded = normalized
    .split("/")
    .map((segment) => encodeURIComponent(segment))
    .join("/");
  return `file://${encoded}`;
}

function stripInternalHeaders(response: Response): Response {
  const headers = new Headers(response.headers);
  for (const name of STRIPPED_RESPONSE_HEADERS) {
    headers.delete(name);
  }
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

async function resolveEntryUrl(pkgDir: string, entry: string): Promise<string> {
  if (!entry || entry.startsWith("/") || entry.includes("\0")) {
    throw new Error(`Invalid app entry path: ${entry}`);
  }
  if (entry.split("/").some((part) => part === "..")) {
    throw new Error(`App entry must not traverse parent directories: ${entry}`);
  }
  const realPkg = await Deno.realPath(pkgDir);
  const candidate = joinPath(realPkg, entry);
  const realEntry = await Deno.realPath(candidate);
  const prefix = realPkg.endsWith("/") ? realPkg : `${realPkg}/`;
  if (!realEntry.startsWith(prefix)) {
    throw new Error(`App entry escapes package directory: ${entry}`);
  }
  return fileUrlFromAbsolutePath(realEntry);
}

async function main(): Promise<void> {
  const [pkgDir, sockPath, entryArg] = Deno.args;
  if (!pkgDir || !sockPath) {
    console.error("usage: host.ts <pkg_dir> <sock_path> [entry]");
    Deno.exit(2);
  }
  const entry = entryArg || "server.ts";
  const entryUrl = await resolveEntryUrl(pkgDir, entry);
  const mod = await import(entryUrl);
  const handler = mod?.default?.fetch;
  if (typeof handler !== "function") {
    throw new Error(
      `App module ${entry} must export default { fetch(request) }`,
    );
  }

  Deno.serve(
    {
      path: sockPath,
      onListen: () => {
        console.log("READY");
      },
    },
    async (request: Request): Promise<Response> => {
      try {
        const response = await handler(request);
        if (!(response instanceof Response)) {
          return new Response("App Server returned an invalid response.", {
            status: 502,
            headers: { "content-type": "text/plain; charset=utf-8" },
          });
        }
        return stripInternalHeaders(response);
      } catch (error) {
        console.error(error);
        return new Response("App Server failed to handle the request.", {
          status: 500,
          headers: { "content-type": "text/plain; charset=utf-8" },
        });
      }
    },
  );
}

if (import.meta.main) {
  await main();
}
