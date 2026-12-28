/**
 * One request to the shipped app, for the server's own test (`core_capabilities`
 * in `server`): there the App API is Aidash itself instead of the fake one.
 *
 * stdin: {"apiUrl", "token", "path", "form"?}; a `form` is posted.
 * stdout: {"status", "body"}
 */

import { createHandler } from "../../server.ts";

const visit = (await new Response(Deno.stdin.readable).json()) as {
  apiUrl: string;
  token: string;
  path: string;
  form?: Record<string, string>;
};
const response = await createHandler({ apiUrl: visit.apiUrl })(
  new Request(`http://reports.test${visit.path}`, {
    method: visit.form ? "POST" : "GET",
    headers: { "x-aidash-viewer-token": visit.token, "hx-request": "true" },
    body: visit.form && new URLSearchParams(visit.form),
  }),
);
console.log(
  JSON.stringify({ status: response.status, body: await response.text() }),
);
