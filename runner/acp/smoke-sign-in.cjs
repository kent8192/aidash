// Run inside the built worker without network or user credentials.
// Exercises OAuth loopback challenge capture and single-use callback injection
// across Codex, Antigravity, and Claude Code without VNC, X11, or Chromium.
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const { spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const { setTimeout: pause } = require("node:timers/promises");

const EXPECTED = {
  codex: {
    origin: "https://auth.openai.com",
    path: "/oauth/authorize",
    callbackHost: "127.0.0.1",
    callbackPath: "/auth/callback",
  },
  antigravity: {
    origin: "https://accounts.google.com",
    path: "/o/oauth2/auth",
    callbackHost: "localhost",
    callbackPath: "/auth/callback",
  },
  claude_code: {
    origin: "https://claude.com",
    path: "/cai/oauth/authorize",
    callbackHost: "localhost",
    callbackPath: "/callback",
  },
};

const acp = "/usr/local/bin/aidash-acp";
const probe = spawnSync(acp, ["--capabilities"], {
  encoding: "utf8",
  timeout: 5000,
});
assert.equal(probe.status, 0);
const { protocol_version, capabilities } = JSON.parse(probe.stdout);
assert.match(protocol_version, /^1(?:\.(?:0|[1-9][0-9]*)){2}$/);
assert.ok(protocol_version.split(".").every((n) => Number(n) <= 0xffffffff));
assert.ok(
  Array.isArray(capabilities) &&
    capabilities.every((c) => typeof c === "string"),
);
for (const name of ["account_sign_in", "job_files", "acp_process"]) {
  assert.ok(capabilities.includes(name));
}
assert.equal(
  fs.existsSync("/usr/bin/python3"),
  true,
  "python3 stdlib runtime must ship in the ACP image for Agent Plugins 1.0.0 stdio MCP servers",
);
assert.equal(
  spawnSync("/usr/bin/python3", ["-c", "import json"], { timeout: 5000 })
    .status,
  0,
  "python3 stdlib json import failed inside ACP image",
);
for (const pkgTool of [
  "/usr/bin/pip",
  "/usr/bin/pip3",
  "/usr/local/bin/uv",
  "/usr/local/bin/uvx",
]) {
  assert.equal(
    fs.existsSync(pkgTool),
    false,
    `${pkgTool} must not ship in the ACP image`,
  );
}
const sample = Buffer.from("acp-smoke-file");
const digest = crypto.createHash("sha256").update(sample).digest("hex");
const staged = spawnSync(
  acp,
  ["files", "stage", "smoke/input.txt", String(sample.length), digest],
  {
    input: sample,
    timeout: 5000,
  },
);
assert.equal(staged.status, 0, "stage failed inside ACP image");
const manifestOut = spawnSync(acp, ["files", "manifest"], {
  encoding: "utf8",
  timeout: 5000,
});
assert.equal(manifestOut.status, 0, "manifest failed inside ACP image");
const entries = JSON.parse(manifestOut.stdout);
assert.equal(entries.length, 1);
assert.equal(entries[0].path, "smoke/input.txt");
assert.equal(entries[0].digest, digest);
const fetched = spawnSync(
  acp,
  ["files", "fetch", "smoke/input.txt", String(sample.length), digest],
  {
    timeout: 5000,
  },
);
assert.equal(fetched.status, 0, "fetch failed inside ACP image");
assert.deepEqual(fetched.stdout, sample);
fs.rmSync("/work/smoke", { recursive: true, force: true });
const helper = "account-sign-in";

const runHelper = (arg, input) => {
  return spawnSync(acp, [helper, arg], {
    input: input === undefined ? undefined : JSON.stringify(input),
    encoding: "utf8",
    timeout: 5000,
  });
};

const waitForChallenge = async (worker) => {
  for (let i = 0; i < 120; i += 1) {
    if (worker.exitCode !== null) {
      throw Error("Sign-in worker exited before publishing an OAuth challenge");
    }
    const probe = runHelper("--read-challenge");
    if (probe.status === 0) {
      return JSON.parse(probe.stdout);
    }
    await pause(100);
  }
  throw Error("OAuth challenge was not published in time");
};

const exercise = async (harness) => {
  const worker = spawn(acp, [helper], {
    env: {
      ...process.env,
      AIDASH_ACP_HTTPS_PROXY: "http://192.0.2.20:3128",
    },
    stdio: ["pipe", "pipe", "inherit"],
  });
  // "exit" can fire before stdout is drained; "close" waits for the full reply.
  const closed = once(worker, "close");
  let output = "";
  worker.stdout.setEncoding("utf8").on("data", (chunk) => (output += chunk));
  worker.stdin.end(
    JSON.stringify({
      job: {
        harness,
        timeout_seconds: 25,
        request: { operation: "authenticate" },
      },
    }),
  );

  try {
    const challenge = await waitForChallenge(worker);
    const expected = EXPECTED[harness];
    assert.equal(challenge.flow, "loopback_redirect");
    assert.equal(challenge.harness, harness);
    assert.equal(challenge.callback_host, expected.callbackHost);
    assert.equal(challenge.callback_path, expected.callbackPath);
    assert.ok(
      Number.isInteger(challenge.callback_port) &&
        challenge.callback_port >= 1024 &&
        challenge.callback_port <= 65535,
    );
    const authUrl = new URL(challenge.authorization_url);
    assert.equal(authUrl.origin, expected.origin);
    assert.equal(authUrl.pathname, expected.path);
    const state = authUrl.searchParams.get("state");
    assert.ok(state && state.length > 0);

    const base = `http://${challenge.callback_host}:${challenge.callback_port}${challenge.callback_path}`;
    for (const bad of [
      `${base}?error=access_denied&state=wrong-state`,
      `${base}?code=abc&error=access_denied&state=${encodeURIComponent(state)}`,
      `${base}?code=abc&state=${encodeURIComponent(state)}&access_token=forbidden`,
      `http://127.0.0.1:${challenge.callback_port}/wrong?error=access_denied&state=${encodeURIComponent(state)}`,
    ]) {
      const rejected = runHelper("--deliver-callback", { callback_url: bad });
      assert.equal(
        rejected.status,
        3,
        `expected invalid callback rejection for ${harness}: ${bad}`,
      );
    }

    const validCallback = `${base}?error=access_denied&state=${encodeURIComponent(state)}`;
    const delivered = runHelper("--deliver-callback", {
      callback_url: validCallback,
    });
    assert.equal(
      delivered.status,
      0,
      `callback delivery failed for ${harness}`,
    );
    assert.deepEqual(JSON.parse(delivered.stdout), { delivered: true });

    // A second delivery must be rejected even if the process is still settling.
    const replay = runHelper("--deliver-callback", {
      callback_url: validCallback,
    });
    assert.notEqual(replay.status, 0);

    const [code] = await closed;
    assert.equal(code, 0);
    const reply = JSON.parse(output);
    assert.equal(reply.status, "failed");
    assert.equal(reply.prompt_queued, false);
    assert.deepEqual(reply.records, []);
  } finally {
    if (worker.exitCode === null) worker.kill();
  }
};

(async () => {
  for (const harness of ["codex", "antigravity", "claude_code"]) {
    await exercise(harness);
  }
  console.log(
    "The sign-in worker captured OAuth challenges and relayed loopback callbacks for codex, antigravity, and claude_code without VNC or Chromium.",
  );
})().catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
