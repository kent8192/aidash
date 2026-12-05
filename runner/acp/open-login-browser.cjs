#!/usr/bin/env node
// Used by vendor sign-in in the isolated job. Chromium's DevTools endpoint
// listens in the same network namespace, so OAuth can return to the adapter.
const http = require("node:http");

const port = Number(process.env.AIDASH_ACP_AUTH_BROWSER_PORT);
const address = process.argv[2];
if (
  !Number.isInteger(port) ||
  port < 1 ||
  port > 65535 ||
  process.argv.length !== 3 ||
  address.length > 8192
) {
  process.exit(1);
}

let target;
try {
  target = new URL(address);
} catch {
  process.exit(1);
}
if (target.protocol !== "https:" || target.username || target.password) {
  process.exit(1);
}

const request = http.request(
  {
    hostname: "127.0.0.1",
    port,
    method: "PUT",
    path: `/json/new?${encodeURIComponent(target.href)}`,
  },
  (response) => {
    response.resume();
    process.exitCode = response.statusCode === 200 ? 0 : 1;
  },
);
request.setTimeout(3000, () => request.destroy());
request.on("error", () => {
  process.exitCode = 1;
});
request.end();
