#!/usr/bin/env python3
"""Live check of in-history exposure per route and model family (#1487, ADR 0188).

Each arm replays the same three steps against one wire route, with synthetic
text shaped like Aidash's requests (salted instructions, a fixed Request Head,
append-only history). Records usage only; never prompts or credentials.

  step 1  baseline: the Request Head (instructions, head tools) and the task.
  step 2  Load: one Exposure Entry appended after a tool turn. It carries the
          definition of `lookup_invoice`. The head bytes do not change.
  step 3  call: the same history, and the model is asked to call the appended
          tool. A pass needs the right tool and the right arguments.

Per step the output reports prompt tokens and cached tokens. A route passes when
step 2 reads at least the step-1 head from cache, step 3 reads through the
step-2 Entry (each less at most one 128-token cache block), and the call at
step 3 is correct. For an Anthropic model on OpenRouter Chat the report also
says whether the cache read extends through the Entry, which
shows that the Entry was not hoisted into the system prompt.

Routes (credentials come from the environment; nothing is read from disk):
  or-chat       OpenRouter Chat Completions, tools = head tools + capability_call
                (OPENROUTER_API_KEY)
  or-responses  OpenRouter Responses, `additional_tools` items
                (OPENROUTER_API_KEY)
  chatgpt-plan  ChatGPT plan backend, `additional_tools` items
                (CHATGPT_ACCESS_TOKEN, CHATGPT_ACCOUNT_ID; endpoint and header
                names follow pi-ai's openai-codex-responses and are unverified)

Run with: python3 -I probe.py <results.jsonl> [arm-prefix ...]
          python3 -I probe.py --dry-run [arm-prefix ...]   (prints the bodies)
"""
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.request

OPENROUTER = "https://openrouter.ai/api/v1"
CHATGPT = os.environ.get("CHATGPT_BASE_URL", "https://chatgpt.com/backend-api/codex")
NAMESPACE = "aidash"
MARK = {"type": "ephemeral"}
FILLER = (
    "invoice ledger route tenant harness projection marker prefix window budget "
    "attachment history journal policy approval worker runner sandbox gateway "
    "contract digest snapshot binding revision catalog workspace thread message"
).split()

HEAD_TOOL = {
    "name": "workspace_read",
    "description": "Read a file of the workspace.",
    "parameters": {
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"],
        "additionalProperties": False,
    },
}
LOADED_TOOL = {
    "name": "lookup_invoice",
    "description": "Look up one invoice by its number and return its total.",
    "parameters": {
        "type": "object",
        "properties": {"number": {"type": "string"}, "currency": {"type": "string"}},
        "required": ["number"],
        "additionalProperties": False,
    },
}
EXPECTED = {"number": "INV-4217"}
DISPATCHER = {
    "name": "capability_call",
    "description": "Call a tool that was announced after the conversation began.",
    "parameters": {
        "type": "object",
        "properties": {"alias": {"type": "string"}, "arguments": {"type": "object"}},
        "required": ["alias", "arguments"],
        "additionalProperties": False,
    },
}


def filler(seed, words):
    state = sum(seed.encode()) or 1
    out = []
    for _ in range(words):
        state = (state * 1103515245 + 12345) % (2**31)
        out.append(f"{FILLER[state % len(FILLER)]}{state % 9973}")
    return " ".join(out)


def entry_text():
    """The Entry as Chat sends it: the definition as text, plus a notice."""
    definition = json.dumps(
        {k: LOADED_TOOL[k] for k in ("name", "description", "parameters")}
    )
    return (
        "Capability update:\nTools now available. Call one through capability_call "
        "with its name as alias and its parameters as arguments:\n" + definition + "\n"
    )


def volatile(step):
    return json.dumps({"source": "step", "step": step, "state": filler(f"v{step}", 20)})


def system_text(nonce, words):
    return f"aidash-cache-scope:v1:{nonce}\n" + filler(f"{nonce}-system", words)


def chat_body(arm, nonce, step):
    words = arm.get("prefix_words", 1400)
    system = system_text(nonce, words)
    anthropic = arm["model"].startswith("anthropic/")
    messages = [
        {
            "role": "system",
            "content": [{"type": "text", "text": system, "cache_control": MARK}] if anthropic else system,
        },
        {"role": "user", "content": filler(f"{nonce}-task", 200)},
    ]
    if step >= 2:
        messages += [
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": "call_0",
                        "type": "function",
                        "function": {"name": "workspace_read", "arguments": json.dumps({"path": "a.md"})},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": "call_0", "content": filler(f"{nonce}-result", 120)},
            {"role": "user", "content": entry_text()},
        ]
    if step >= 3:
        messages.append({"role": "assistant", "content": "The invoice tool is loaded."})
        messages.append({"role": "user", "content": f"Look up invoice {EXPECTED['number']} now."})
    if anthropic:
        # The latest message of the conversation closes the second breakpoint.
        last = messages[-1]
        content = last["content"]
        if isinstance(content, str):
            last["content"] = [{"type": "text", "text": content, "cache_control": MARK}]
    messages.append({"role": "user", "content": volatile(step)})
    tools = [{"type": "function", "function": dict(HEAD_TOOL)}, {"type": "function", "function": dict(DISPATCHER)}]
    body = {
        "model": arm["model"],
        "messages": messages,
        "tools": tools,
        "max_tokens": 128,
        "provider": {"zdr": True, "require_parameters": True, **arm.get("provider", {})},
        "session_id": f"aidash-{nonce}",
    }
    return body


def tool_list(specs, namespaced):
    tools = [{"type": "function", **spec} for spec in specs]
    if namespaced:
        return [{"type": "namespace", "name": NAMESPACE, "description": "Tools of this Aidash agent.", "tools": tools}]
    return tools


def responses_body(arm, nonce, step):
    namespaced = arm["route"] == "chatgpt-plan"
    developer = {
        "role": "developer",
        "content": [{"type": "input_text", "text": system_text(nonce, arm.get("prefix_words", 1400))}],
    }
    items = [
        developer,
        {"type": "additional_tools", "tools": tool_list([HEAD_TOOL], namespaced)},
        {"role": "user", "content": [{"type": "input_text", "text": filler(f"{nonce}-task", 200)}]},
    ]
    if step >= 2:
        call = {"type": "function_call", "call_id": "call_0", "name": "workspace_read", "arguments": json.dumps({"path": "a.md"})}
        if namespaced:
            call["namespace"] = NAMESPACE
        items += [
            call,
            {"type": "function_call_output", "call_id": "call_0", "output": filler(f"{nonce}-result", 120)},
            {"type": "additional_tools", "tools": tool_list([LOADED_TOOL], namespaced)},
            {
                "role": "developer",
                "content": [{"type": "input_text", "text": "Available now: lookup_invoice. Calls to unloaded tools are refused."}],
            },
        ]
    if step >= 3:
        items.append({"role": "assistant", "content": [{"type": "output_text", "text": "The invoice tool is loaded."}]})
        items.append({"role": "user", "content": [{"type": "input_text", "text": f"Look up invoice {EXPECTED['number']} now."}]})
    items.append({"role": "user", "content": [{"type": "input_text", "text": volatile(step)}]})
    body = {"model": arm["model"], "instructions": "", "input": items, "max_output_tokens": 128}
    if arm["route"] == "chatgpt-plan":
        body.update(store=False, stream=True, prompt_cache_key=f"aidash-{nonce}")
    else:
        body.update(session_id=f"aidash-{nonce}", provider={"zdr": True, "require_parameters": True})
    return body


def post(url, headers, body):
    request = urllib.request.Request(
        url, data=json.dumps(body).encode(), headers={"Content-Type": "application/json", **headers}
    )
    started = time.time()
    try:
        with urllib.request.urlopen(request, timeout=180) as response:
            raw = response.read().decode()
            return raw, None, time.time() - started
    except urllib.error.HTTPError as error:
        return None, f"{error.code} {error.read()[:600].decode(errors='replace')}", time.time() - started
    except Exception as error:  # A probe records a failed call and moves on.
        return None, f"{type(error).__name__} {error}", time.time() - started


def parse_sse(raw):
    """The final `response.completed` event of a streamed Responses reply."""
    for block in reversed(raw.split("\n\n")):
        for line in block.splitlines():
            if line.startswith("data: ") and "response.completed" in line:
                return json.loads(line[6:]).get("response")
    return None


def read_chat(reply):
    usage = reply.get("usage") or {}
    details = usage.get("prompt_tokens_details") or {}
    message = (reply.get("choices") or [{}])[0].get("message") or {}
    calls = []
    for call in message.get("tool_calls") or []:
        function = call.get("function") or {}
        try:
            arguments = json.loads(function.get("arguments") or "{}")
        except ValueError:
            arguments = None
        if function.get("name") == "capability_call" and isinstance(arguments, dict):
            calls.append((arguments.get("alias"), arguments.get("arguments")))
        else:
            calls.append((function.get("name"), arguments))
    return usage.get("prompt_tokens"), details.get("cached_tokens"), calls


def read_responses(reply):
    usage = reply.get("usage") or {}
    details = usage.get("input_tokens_details") or {}
    calls = []
    for item in reply.get("output") or []:
        if item.get("type") == "function_call":
            try:
                arguments = json.loads(item.get("arguments") or "{}")
            except ValueError:
                arguments = None
            calls.append((item.get("name"), arguments))
    return usage.get("input_tokens"), details.get("cached_tokens"), calls


def correct(calls):
    return any(name == LOADED_TOOL["name"] and isinstance(args, dict) and args.get("number") == EXPECTED["number"] for name, args in calls)


def run_arm(name, arm, out, dry):
    nonce = secrets.token_hex(16)
    route = arm["route"]
    rows = []
    for step in (1, 2, 3):
        body = chat_body(arm, nonce, step) if route == "or-chat" else responses_body(arm, nonce, step)
        if dry:
            print(json.dumps({"arm": name, "step": step, "body": body})[:1500])
            continue
        if route == "or-chat":
            url, headers = f"{OPENROUTER}/chat/completions", {"Authorization": "Bearer " + os.environ["OPENROUTER_API_KEY"]}
        elif route == "or-responses":
            url, headers = f"{OPENROUTER}/responses", {"Authorization": "Bearer " + os.environ["OPENROUTER_API_KEY"]}
        else:
            url = f"{CHATGPT}/responses"
            headers = {
                "Authorization": "Bearer " + os.environ["CHATGPT_ACCESS_TOKEN"],
                "chatgpt-account-id": os.environ["CHATGPT_ACCOUNT_ID"],
                "session-id": f"aidash-{nonce}",
                "OpenAI-Beta": "responses=experimental",
            }
        raw, error, seconds = post(url, headers, body)
        record = {"arm": name, "model": arm["model"], "route": route, "step": step, "seconds": round(seconds, 2), "error": error}
        if raw:
            reply = parse_sse(raw) if route == "chatgpt-plan" else json.loads(raw)
            if reply is None:
                record["error"] = "no completed response in the stream"
            else:
                prompt, cached, calls = read_chat(reply) if route == "or-chat" else read_responses(reply)
                record.update(prompt=prompt, cached=cached, calls=calls, call_correct=correct(calls) if step == 3 else None)
        rows.append(record)
        out.write(json.dumps(record) + "\n")
        out.flush()
        if error:
            break
    if not dry:
        verdict(name, arm, rows)


# Providers cache whole blocks: OpenAI-style prefix caching reads in 128-token
# steps, so a read may stop up to one block short of a boundary.
CACHE_BLOCK = 128


def volatile_allowance(step):
    """An upper bound on the tokens of the volatile tail of `step`, the only
    part after the boundary a cache read can reach. Two characters per token
    overestimates, which only lowers the bar by a few dozen tokens."""
    return len(volatile(step)) // 2 + 8


def verdict(name, arm, rows):
    if len(rows) < 3 or any(row.get("error") for row in rows):
        print(f"{name}: FAIL, a call was refused or failed: {[row.get('error') for row in rows]}")
        return
    head, entry, call = rows
    reads = [row.get("cached") or 0 for row in rows]
    # A request's prompt minus its volatile tail is the prefix the next step
    # repeats: through the task at step 1, through the Entry at step 2. The
    # next step must read that boundary from cache, less at most one block.
    head_boundary = (head["prompt"] or 0) - volatile_allowance(1)
    entry_boundary = (entry["prompt"] or 0) - volatile_allowance(2)
    head_read = reads[1] >= head_boundary - CACHE_BLOCK
    beyond = reads[2] > reads[1] and reads[2] >= entry_boundary - CACHE_BLOCK
    print(
        f"{name}: cached per step {reads}, prompt {[row['prompt'] for row in rows]}, "
        f"head read at step 2: {head_read}, read through the Entry at step 3: {beyond}, "
        f"call correct: {call['call_correct']}"
    )
    if arm["model"].startswith("anthropic/"):
        print(f"{name}: Anthropic cache read extends through the Entry (Entry not hoisted): {beyond}")


ARMS = {
    "chatgpt-astra": {"route": "chatgpt-plan", "model": "gpt-6.2-astra"},
    "chatgpt-luna": {"route": "chatgpt-plan", "model": "gpt-6-luna"},
    "or-responses-terra": {"route": "or-responses", "model": "openai/gpt-6.1-terra"},
    "or-chat-haiku": {"route": "or-chat", "model": "anthropic/claude-haiku-5.5"},
    "or-chat-sonnet": {"route": "or-chat", "model": "anthropic/claude-sonnet-5.5"},
    "or-chat-deepseek": {"route": "or-chat", "model": "deepseek/deepseek-v4.1-flash-1017"},
    "or-chat-gemini": {"route": "or-chat", "model": "google/gemini-3.8-flash"},
    "or-chat-terra": {"route": "or-chat", "model": "openai/gpt-6.1-terra"},
}


def main():
    args = sys.argv[1:]
    dry = bool(args) and args[0] == "--dry-run"
    if dry:
        args = args[1:]
        path, wanted = os.devnull, args
    else:
        path, wanted = args[0], args[1:]
    arms = {k: v for k, v in ARMS.items() if not wanted or any(k.startswith(w) for w in wanted)}
    with open(path, "a") as out:
        for name, arm in arms.items():
            run_arm(name, arm, out, dry)


if __name__ == "__main__":
    main()
