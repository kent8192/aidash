#!/usr/bin/env node
// Used by vendor sign-in in the isolated ACP job. Captures and validates the
// vendor OAuth authorization URL so the person completes sign-in in their own
// real browser and only the single-use loopback callback returns to this Pod.
const fs = require("node:fs");
const path = require("node:path");

const ALLOWED = {
  codex: [
    {
      origin: "https://auth.openai.com",
      paths: ["/oauth/authorize"],
      callbackPaths: ["/auth/callback"],
    },
  ],
  antigravity: [
    {
      origin: "https://accounts.google.com",
      paths: ["/o/oauth2/auth", "/o/oauth2/v2/auth"],
      callbackPaths: ["/auth/callback", "/oauth2callback"],
    },
  ],
  claude_code: [
    {
      origin: "https://claude.com",
      paths: ["/cai/oauth/authorize"],
      callbackPaths: ["/callback"],
    },
    {
      origin: "https://claude.ai",
      paths: ["/oauth/authorize"],
      callbackPaths: ["/callback"],
    },
  ],
};

const hasControl = (value) => {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
};

const challengeFile = process.env.AIDASH_ACP_AUTH_CHALLENGE_FILE;
const harness = process.env.AIDASH_ACP_AUTH_HARNESS;
const address = process.argv[2];
if (
  !challengeFile ||
  !path.isAbsolute(challengeFile) ||
  !harness ||
  !Object.prototype.hasOwnProperty.call(ALLOWED, harness) ||
  process.argv.length !== 3 ||
  !address ||
  address.length > 8192 ||
  hasControl(address)
) {
  process.exit(1);
}

let target;
try {
  target = new URL(address);
} catch {
  process.exit(1);
}
if (
  target.protocol !== "https:" ||
  target.username ||
  target.password ||
  target.hash
) {
  process.exit(1);
}

const rule = ALLOWED[harness].find(
  (entry) =>
    entry.origin === target.origin && entry.paths.includes(target.pathname),
);
if (!rule) {
  process.exit(1);
}

const seen = new Set();
for (const [key] of target.searchParams) {
  if (seen.has(key)) process.exit(1);
  seen.add(key);
}
if (target.searchParams.get("response_type") !== "code") {
  process.exit(1);
}
const state = target.searchParams.get("state");
const redirectRaw = target.searchParams.get("redirect_uri");
if (
  !state ||
  state.length > 512 ||
  hasControl(state) ||
  !redirectRaw ||
  redirectRaw.length > 1024 ||
  hasControl(redirectRaw)
) {
  process.exit(1);
}

let redirect;
try {
  redirect = new URL(redirectRaw);
} catch {
  process.exit(1);
}
const callbackPort = Number(redirect.port);
if (
  redirect.protocol !== "http:" ||
  redirect.username ||
  redirect.password ||
  redirect.search ||
  redirect.hash ||
  (redirect.hostname !== "localhost" && redirect.hostname !== "127.0.0.1") ||
  !Number.isInteger(callbackPort) ||
  callbackPort < 1024 ||
  callbackPort > 65535 ||
  !rule.callbackPaths.includes(redirect.pathname)
) {
  process.exit(1);
}

const payload = JSON.stringify({
  flow: "loopback_redirect",
  harness,
  authorization_url: target.href,
  callback_host: redirect.hostname,
  callback_port: callbackPort,
  callback_path: redirect.pathname,
  state,
});

try {
  const temp = `${challengeFile}.tmp.${process.pid}`;
  fs.writeFileSync(temp, payload, { mode: 0o600, flag: "wx" });
  try {
    fs.linkSync(temp, challengeFile);
  } finally {
    fs.unlinkSync(temp);
  }
} catch {
  process.exit(1);
}
