#!/usr/bin/env node
"use strict";

/**
 * Deterministic ACP v1 fixture agent for the `acceptance` stage of `runner/acp.Dockerfile`.
 *
 * Installed ONLY in the non-production `acceptance` target as:
 *   - `node_modules/.bin/claude-agent-acp`
 *   - `node_modules/.bin/codex-acp`
 *   - `node_modules/.bin/agy`
 *
 * Speaks newline-delimited JSON-RPC 2.0 ACP v1 over stdin/stdout and executes the same
 * `SCENARIO:<name>` operations inside the Execution Pod environment without calling any
 * external vendor API.
 */

const childProcess = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");

const SCENARIO_RE = /SCENARIO:([A-Za-z0-9_.-]+)/;
const NONCE_RE = /NONCE:([A-Za-z0-9_.-]+)/;
const PARAM_RE = /PARAM:([A-Za-z0-9_.-]+)=([^\s]+)/g;

const send = (message) => {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
};

const reply = (id, result) => {
  send({ id, result });
};

const replyError = (id, code, message, data) => {
  const error = { code, message };
  if (data !== undefined) {
    error.data = data;
  }
  send({ id, error });
};

const update = (sessionId, fields) => {
  send({
    method: "session/update",
    params: { sessionId, update: fields },
  });
};

const buildConfigOptions = (currentModel, currentMode) => {
  const models = Array.from(
    new Set([
      currentModel,
      "fixture-model",
      "claude-sonnet",
      "gpt-5",
      "gemini-2.5",
    ]),
  );
  const modes = Array.from(
    new Set([currentMode, "default", "workspace-write", "auto"]),
  );
  return [
    {
      id: "model",
      name: "Model",
      category: "model",
      type: "select",
      currentValue: currentModel,
      options: models.map((value) => ({ value, name: value })),
    },
    {
      id: "mode",
      name: "Mode",
      category: "mode",
      type: "select",
      currentValue: currentMode,
      options: modes.map((value) => ({ value, name: value })),
    },
  ];
};

const extractPromptText = (params) => {
  const blocks = Array.isArray(params?.prompt) ? params.prompt : [];
  return blocks
    .map((block) => (typeof block?.text === "string" ? block.text : ""))
    .join("\n");
};

const parseDirectives = (promptText) => {
  const scenarioMatch = SCENARIO_RE.exec(promptText);
  const nonceMatch = NONCE_RE.exec(promptText);
  const params = {};
  for (const match of promptText.matchAll(PARAM_RE)) {
    params[match[1]] = match[2];
  }
  return {
    scenario: scenarioMatch ? scenarioMatch[1] : "smoke",
    nonce: nonceMatch ? nonceMatch[1] : "nonce",
    params,
  };
};

const runShell = (cwd, command, activeChildRef) =>
  new Promise((resolve) => {
    const child = childProcess.spawn("sh", ["-lc", command], {
      cwd,
      env: process.env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    activeChildRef.current = child;
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
    });
    child.on("close", (code, signal) => {
      activeChildRef.current = null;
      resolve({ code: code ?? (signal ? 128 : 0), signal, stdout, stderr });
    });
    child.on("error", (err) => {
      activeChildRef.current = null;
      resolve({ code: 1, signal: null, stdout, stderr: String(err) });
    });
  });

const executeScenario = async (
  sessionId,
  cwd,
  scenario,
  nonce,
  params,
  state,
) => {
  const runTool = async (callId, title, command) => {
    update(sessionId, {
      sessionUpdate: "tool_call",
      toolCallId: callId,
      title,
      kind: "execute",
      status: "in_progress",
    });
    const res = await runShell(cwd, command, state.activeChild);
    update(sessionId, {
      sessionUpdate: "tool_call_update",
      toolCallId: callId,
      status: res.code === 0 ? "completed" : "failed",
      rawOutput: {
        exit_code: res.code,
        stdout: res.stdout.slice(0, 4096),
        stderr: res.stderr.slice(0, 4096),
      },
    });
    return res;
  };

  if (scenario === "ac2_npm") {
    const res = await runTool(
      "acp-npm",
      "Install is-odd via npm",
      "npm init -y && npm install is-odd@3.0.1 && node -e \"console.log(require('is-odd')(3))\" > npm-check.txt",
    );
    return {
      ok: res.code === 0,
      detail: res.stdout.trim() || res.stderr.trim(),
    };
  }

  if (scenario === "ac3_uv") {
    const res = await runTool(
      "acp-uv",
      "Install python-pptx via uv",
      'uv venv && uv pip install python-pptx==1.0.2 && .venv/bin/python -c "import pptx; print(pptx.__version__)" > uv-check.txt',
    );
    return {
      ok: res.code === 0,
      detail: res.stdout.trim() || res.stderr.trim(),
    };
  }

  if (scenario === "ac4_apt") {
    const res = await runTool(
      "acp-apt",
      "Install jq via apt",
      "apt-get update && apt-get install -y --no-install-recommends jq && jq --version > apt-check.txt",
    );
    return {
      ok: res.code === 0,
      detail: res.stdout.trim() || res.stderr.trim(),
    };
  }

  if (scenario === "ac5_native") {
    const src = `#include <stdio.h>\nint main(void) { puts("${nonce}"); return 0; }\n`;
    fs.writeFileSync(path.join(cwd, "native.c"), src, "utf8");
    const res = await runTool(
      "acp-native",
      "Compile and run native binary",
      "cc -O2 -o native native.c && ./native > native.out",
    );
    return {
      ok: res.code === 0,
      detail: res.stdout.trim() || res.stderr.trim(),
    };
  }

  if (scenario === "ac12_archiveignore") {
    fs.writeFileSync(
      path.join(cwd, ".archiveignore"),
      "custom_ignored/\n!dist/keep.txt\n",
      "utf8",
    );
    const res = await runTool(
      "acp-ignore",
      "Populate archiveignore test tree",
      "mkdir -p dist build target .git env node_modules .venv __pycache__ custom_ignored keep_dir && " +
        "printf 'drop' > dist/drop.txt && printf 'keep' > dist/keep.txt && " +
        "printf 'drop' > build/a.o && printf 'drop' > target/a.bin && " +
        "printf 'git' > .git/HEAD && printf 'drop' > env/x && " +
        "printf 'drop' > node_modules/x && printf 'drop' > .venv/x && " +
        "printf 'drop' > __pycache__/x.pyc && printf 'drop' > custom_ignored/z && " +
        `printf '${nonce}' > keep_dir/kept.txt`,
    );
    return { ok: res.code === 0, detail: "archiveignore tree populated" };
  }

  if (scenario === "ac13_oauth_isolation") {
    const canary = params.canary || "CANARY_SECRET_TOKEN";
    const envLeak = Object.entries(process.env)
      .filter(
        ([, value]) => typeof value === "string" && value.includes(canary),
      )
      .map(([key]) => key);
    let profileReadable = false;
    try {
      if (fs.existsSync("/profile")) {
        fs.readdirSync("/profile");
        profileReadable = true;
      }
    } catch {
      profileReadable = false;
    }
    const procLeaks = [];
    try {
      for (const entry of fs.readdirSync("/proc")) {
        if (/^\d+$/.test(entry) && Number(entry) !== process.pid) {
          try {
            const envText = fs.readFileSync(`/proc/${entry}/environ`, "utf8");
            if (envText.includes(canary)) {
              procLeaks.push(entry);
            }
          } catch {
            // Unreadable peer /proc is expected under isolation.
          }
        }
      }
    } catch {
      // Ignore non-Linux test hosts.
    }
    const report = {
      harness: path.basename(process.argv[1] || "fixture-agent"),
      uid: typeof process.getuid === "function" ? process.getuid() : null,
      env_leak: envLeak,
      profile_readable: profileReadable,
      proc_leaks: procLeaks,
    };
    fs.writeFileSync(
      path.join(cwd, "isolation.json"),
      JSON.stringify(report, null, 2),
      "utf8",
    );
    return {
      ok: envLeak.length === 0 && !profileReadable && procLeaks.length === 0,
      detail: JSON.stringify(report),
    };
  }

  if (scenario === "ac14_egress") {
    const allowed = params.allowed || "https://allowed-echo.default.svc";
    const denied = params.denied || "https://denied-echo.default.svc";
    const res = await runTool(
      "acp-egress",
      "Verify Egress enforcement",
      `python3 -c "import json,urllib.request; ` +
        `check=lambda u: (True, urllib.request.urlopen(u, timeout=5).status) ` +
        `if True else None; ` +
        `def probe(u):\n` +
        `  try:\n` +
        `    with urllib.request.urlopen(u, timeout=5) as r: return {'ok': True, 'status': r.status}\n` +
        `  except Exception as e: return {'ok': False, 'error': str(e)}\n` +
        `open('egress.json','w').write(json.dumps({'allowed':probe('${allowed}'),'denied':probe('${denied}')}))"`,
    );
    return { ok: res.code === 0, detail: "egress probe completed" };
  }

  if (
    scenario === "ac18_save_retry" ||
    scenario === "ac20_corrupt" ||
    scenario === "ac10_pod_loss"
  ) {
    const stepTag = params.step || "v1";
    const target = path.join(cwd, "acp-state.txt");
    fs.writeFileSync(target, `${nonce}-${stepTag}\n`, "utf8");
    return { ok: true, detail: `wrote ${target}` };
  }

  if (scenario === "sleep") {
    const seconds = Math.min(60, Math.max(1, Number(params.seconds || "10")));
    const res = await runTool(
      "acp-sleep",
      "Sleep waiting for cancel",
      `sleep ${seconds}`,
    );
    return { ok: res.code === 0, detail: `sleep rc=${res.code}` };
  }

  // Default `smoke` scenario: write a deterministic marker inside cwd.
  fs.writeFileSync(
    path.join(cwd, "acp-smoke.txt"),
    `${scenario}:${nonce}\n`,
    "utf8",
  );
  return { ok: true, detail: `smoke ${nonce}` };
};

const main = () => {
  // Support `agy acp` invocation where argv[2] === "acp".
  const invokedAs = path.basename(process.argv[1] || "fixture-agent");
  const state = {
    sessionId: "acp-fixture-session-1",
    cwd: process.cwd(),
    model: "fixture-model",
    mode: "auto",
    cancelled: false,
    activeChild: { current: null },
  };

  const rl = readline.createInterface({
    input: process.stdin,
    crlfDelay: Infinity,
  });

  rl.on("line", async (rawLine) => {
    const line = rawLine.trim();
    if (!line) {
      return;
    }
    let msg;
    try {
      msg = JSON.parse(line);
    } catch (error) {
      replyError(null, -32700, `parse error: ${error.message}`);
      return;
    }

    const { id, method, params } = msg;

    if (method === "initialize") {
      reply(id, {
        protocolVersion: 1,
        agentCapabilities: {
          loadSession: true,
          sessionCapabilities: { resume: {} },
          mcpCapabilities: { http: true, sse: false },
        },
        agentInfo: {
          name: `aidash-acp-fixture:${invokedAs}`,
          version: "1.0.0",
        },
        authMethods: [{ id: "gateway", name: "Aidash Gateway", type: "agent" }],
      });
      return;
    }

    if (method === "authenticate") {
      reply(id, {});
      return;
    }

    if (method === "session/new") {
      if (params?.cwd) {
        state.cwd = params.cwd;
      }
      reply(id, {
        sessionId: state.sessionId,
        configOptions: buildConfigOptions(state.model, state.mode),
      });
      return;
    }

    if (method === "session/resume" || method === "session/load") {
      if (params?.sessionId) {
        state.sessionId = params.sessionId;
      }
      if (params?.cwd) {
        state.cwd = params.cwd;
      }
      reply(id, {
        configOptions: buildConfigOptions(state.model, state.mode),
      });
      return;
    }

    if (method === "session/set_config_option") {
      if (params?.configId === "model" && typeof params?.value === "string") {
        state.model = params.value;
      } else if (
        params?.configId === "mode" &&
        typeof params?.value === "string"
      ) {
        state.mode = params.value;
      }
      reply(id, {
        configOptions: buildConfigOptions(state.model, state.mode),
      });
      return;
    }

    if (method === "session/cancel") {
      state.cancelled = true;
      if (state.activeChild.current) {
        state.activeChild.current.kill("SIGTERM");
      }
      return;
    }

    if (method === "session/prompt") {
      state.cancelled = false;
      const promptText = extractPromptText(params);
      const {
        scenario,
        nonce,
        params: scenarioParams,
      } = parseDirectives(promptText);
      try {
        const outcome = await executeScenario(
          state.sessionId,
          state.cwd,
          scenario,
          nonce,
          scenarioParams,
          state,
        );
        update(state.sessionId, {
          sessionUpdate: "agent_message_chunk",
          content: {
            type: "text",
            text: JSON.stringify({
              scenario,
              nonce,
              ok: outcome.ok,
              detail: outcome.detail,
            }),
          },
        });
        reply(id, { stopReason: state.cancelled ? "cancelled" : "end_turn" });
      } catch (error) {
        replyError(id, -32000, `scenario ${scenario} failed: ${error.message}`);
      }
      return;
    }

    if (id !== undefined) {
      replyError(id, -32601, `method not found: ${method}`);
    }
  });
};

main();
