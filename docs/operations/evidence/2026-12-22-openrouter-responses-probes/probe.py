#!/usr/bin/env python3
"""Live parity check of OpenRouter Responses against Chat (#2139, ADR 0251).

Bodies follow what Aidash's adapters send (`provider/wire.rs`): the salted
instructions lead the conversation, history is append-only, one volatile user
message ends it, and cache markers sit on the instructions, the end of the
Stable Prefix and, on GPT-5.6 and later, the end of the previous step. Every
call asks for ZDR routes unless an arm says otherwise. Text is synthetic. The
output holds usage, call names and verdict fields, never prompts or the key.

Groups of arms:
  cache      the same synthetic history over both APIs, step by step
  lead       #1199: instructions top-level, or in the leading developer item
  salt       a request repeated under another Tenant Cache Salt
  loop       streamed tool loop with real calls and replayed reasoning
  format     strict structured output
  audio      each audio format Aidash can send, over both APIs
  tool-media an image or a clip that a tool returned, in the user message
             right after its result
  repeat     one request eight times, to see whether usage is always reported
  server-tool  a Provider tool in a loop, over both APIs
  provider-tool  an OpenRouter server tool and the replay of its item
  image      each image format Aidash can send, over both APIs
  exposure   #1487: tools appended mid-conversation as `additional_tools`

Run with: python3 -I probe.py <results.jsonl> [group[:model-substring] ...]
Audio and image arms read <dir of results>/audio/secret.<format> and
<dir of results>/image/blue.<format>; README.md shows how to make them.
"""
import base64
import concurrent.futures as futures
import json
import os
import pathlib
import random
import secrets
import sys
import threading
import time
import urllib.error
import urllib.request

BASE = "https://openrouter.ai/api/v1"
# No call starts once the `usage.cost` of the replies read so far adds up to this.
# It is not a limit on what is billed: up to WORKERS calls already sent come on
# top, and a call whose reply is lost or names no cost counts as zero.
SPEND_CEILING = float(os.environ.get("PROBE_CEILING", "1.0"))
WORKERS = 20
PEOPLE = "Ada Bruno Clara Diego Elena Farid Greta Hiro Ines Jonas Kavya Leo Mara Nils Olga Pavel".split()
ACTIONS = (
    "reviewed the invoice from", "moved the delivery date for", "wrote the summary of", "answered the question about",
    "approved the budget for", "found a small mistake in", "asked for a second look at", "closed the ticket about",
)
THINGS = (
    "the spring catalogue", "the harbour warehouse", "the training room", "the travel plan", "the quarterly report",
    "the office move", "the supplier contract", "the visitor guide", "the storage shelves", "the team calendar",
)
DAYS = "Monday Tuesday Wednesday Thursday Friday".split()

LUNA56 = "openai/gpt-5.6-luna"
LUNA = "openai/gpt-6-luna"
TERRA = "openai/gpt-6.1-terra"
SOL = "openai/gpt-6.2-sol"
ASTRA = "openai/gpt-6.3-astra"
HAIKU = "anthropic/claude-haiku-5.5"
SONNET = "anthropic/claude-sonnet-5.6"
FLASH = "google/gemini-3.8-flash"
HYDROGEN = "google/gemini-4-hydrogen"
# One older generation of each family that names no version in its prefix.
HAIKU45 = "anthropic/claude-haiku-4.5"
LITE = "google/gemini-3.1-flash-lite"
AUDIO_FORMATS = ("wav", "mp3", "m4a", "ogg", "webm", "aac", "flac")

lock = threading.Lock()
spent = 0.0


class Stopped(Exception):
    pass


def text(seed, words):
    """Plain office notes. Random tokens would be shorter to write, but Claude
    Sonnet 5.6 refuses them as suspected ciphertext on either API."""
    rng = random.Random(seed)
    out = []
    while len(out) < words:
        out += (
            f"On {rng.choice(DAYS)} {rng.choice(PEOPLE)} {rng.choice(ACTIONS)} {rng.choice(THINGS)} "
            f"and spent {rng.randint(2, 59)} minutes on it."
        ).split()
    return " ".join(out[:words])


def tool(name, description):
    return {
        "name": name,
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": False,
        },
    }


TOOLS = [tool("read_file", "Read one file. " + text("read", 30))] + [
    tool(f"tool_{i:02d}", text(f"tool-{i}", 40)) for i in range(7)
]
LOADED = {
    "name": "lookup_invoice",
    "description": "Look up one invoice by its number and return its total.",
    "parameters": {
        "type": "object",
        "properties": {"number": {"type": "string"}},
        "required": ["number"],
        "additionalProperties": False,
    },
}


def explicit(model):
    return model.startswith(("anthropic/", "openai/gpt-5.6", "openai/gpt-6"))


def explicit_only(model):
    return model.startswith(("openai/gpt-5.6", "openai/gpt-6"))


# A conversation is a list of plain items; each API renders them its own way.
#   ("user", [texts])  ("assistant", text)  ("calls", [(id, name, args)], reasoning)
#   ("tool", id, text)  ("tools", [specs])  ("activity", [provider items])  ("media", part)
#   ("tool-media", label, part): what a tool returned. It follows the "tool" item
#   as a user message, because the adapter never puts media inside a result.
MARKABLE = ("user", "tool", "tool-media", "assistant")


def marks(model, items):
    """Positions the adapter marks: the end of the prefix and, in explicit
    mode, where the previous step's prefix ended."""
    if not explicit(model):
        return set()
    last = [i for i, item in enumerate(items) if item[0] in MARKABLE]
    if not last:
        return set()
    found = {last[-1]}
    turns = [i for i, item in enumerate(items) if item[0] in ("calls", "assistant")]
    if explicit_only(model) and turns:
        before = [i for i in last if i < turns[-1]]
        if before:
            found.add(before[-1])
    return found


def chat(model, system, items, volatile, tools):
    def part(value, marked):
        block = {"type": "text", "text": value}
        if marked:
            block["cache_control"] = {"type": "ephemeral"}
        return block

    marked = marks(model, items)
    messages = [{"role": "system", "content": [part(system, True)] if explicit(model) else system}]
    for i, item in enumerate(items):
        kind, on = item[0], i in marked
        if kind == "user":
            parts = [part(value, False) for value in item[1]]
            if on:
                parts[-1] = part(item[1][-1], True)
            messages.append({"role": "user", "content": parts})
        elif kind == "assistant":
            messages.append({"role": "assistant", "content": [part(item[1], True)] if on else item[1]})
        elif kind == "calls":
            message = {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {"id": c[0], "type": "function", "function": {"name": c[1], "arguments": c[2]}} for c in item[1]
                ],
            }
            if item[2]:
                message["reasoning_details"] = item[2]
            messages.append(message)
        elif kind == "tool":
            content = [part(item[2], True)] if on else item[2]
            messages.append({"role": "tool", "tool_call_id": item[1], "content": content})
        elif kind == "media":
            messages.append({"role": "user", "content": [item[1]]})
        elif kind == "tool-media":
            messages.append({"role": "user", "content": [part(item[1], on), item[2]]})
        else:
            raise ValueError(f"Chat has no {kind} item")
    if volatile:
        messages.append({"role": "user", "content": volatile})
    body = {"model": model, "messages": messages}
    if tools:
        body["tools"] = [{"type": "function", "function": spec} for spec in tools]
    return body


def responses(model, system, items, volatile, tools, lead=True, role=None):
    def part(value, marked):
        block = {"type": "input_text", "text": value}
        if marked:
            block["prompt_cache_breakpoint"] = {"mode": "explicit"}
        return block

    marked = marks(model, items)
    out = []
    if lead:
        out.append({"role": "developer", "content": [part(system, explicit(model))]})
    for i, item in enumerate(items):
        kind, on = item[0], i in marked
        if kind == "user":
            parts = [part(value, False) for value in item[1]]
            if on:
                parts[-1] = part(item[1][-1], True)
            out.append({"role": "user", "content": parts})
        elif kind == "assistant":
            out.append({"role": "assistant", "content": [part(item[1], on)]})
        elif kind == "calls":
            out.extend(item[2] or [])
            out.extend(
                {"type": "function_call", "call_id": c[0], "name": c[1], "arguments": c[2]} for c in item[1]
            )
        elif kind == "tool":
            output = [part(item[2], on)] if explicit(model) else item[2]
            out.append({"type": "function_call_output", "call_id": item[1], "output": output})
        elif kind == "tools":
            entry = {"type": "additional_tools", "tools": [{"type": "function", **spec} for spec in item[1]]}
            out.append({**entry, "role": role} if role else entry)
        elif kind == "activity":
            out.extend(item[1])
        elif kind == "media":
            out.append({"role": "user", "content": [item[1]]})
        elif kind == "tool-media":
            out.append({"role": "user", "content": [part(item[1], on), item[2]]})
    if volatile:
        out.append({"role": "user", "content": [part(volatile, False)]})
    body = {
        "model": model,
        "instructions": "" if lead else system,
        "input": out,
        "truncation": "disabled",
    }
    if tools:
        body["tools"] = [{"type": "function", **spec} for spec in tools]
    return body


def finish(body, api, session, cap, stream=False, effort=None, zdr=True, provider=None):
    body["plugins"] = [{"id": "context-compression", "enabled": False}]
    body["provider"] = {**({"zdr": True} if zdr else {}), "require_parameters": True, **(provider or {})}
    body["session_id"] = session
    body["max_tokens" if api == "chat" else "max_output_tokens"] = cap
    if explicit_only(body["model"]):
        body["prompt_cache_options"] = {"mode": "explicit"}
    if effort == "none":
        body["reasoning"] = {"enabled": False}
    elif effort:
        body["reasoning"] = {"effort": effort}
    if stream:
        body["stream"] = True
        if api == "chat":
            body["stream_options"] = {"include_usage": True}
    return body


def post(api, body):
    request = urllib.request.Request(
        f"{BASE}/{'chat/completions' if api == 'chat' else 'responses'}",
        data=json.dumps(body).encode(),
        headers={
            "Authorization": "Bearer " + os.environ["OPENROUTER_API_KEY"],
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=240) as response:
            raw = response.read().decode()
    except urllib.error.HTTPError as error:
        detail = error.read()[:700].decode(errors="replace")
        return None, None, f"{error.code} {detail}"
    except Exception as error:  # A probe records a failed call and moves on.
        return None, None, f"{type(error).__name__} {error}"
    if not body.get("stream"):
        reply = json.loads(raw)
        return reply, None, None
    events = []
    for line in raw.splitlines():
        if line.startswith("data: ") and line != "data: [DONE]":
            events.append(json.loads(line[6:]))
    return assemble(api, events), stream_facts(api, events), None


def assemble(api, events):
    """The final reply of a stream, in the shape of an unstreamed one."""
    if api == "responses":
        for event in reversed(events):
            if event.get("type") in ("response.completed", "response.done", "response.incomplete", "response.failed"):
                return event["response"]
        return {"error": events[-1] if events else "empty stream"}
    message = {"content": "", "tool_calls": {}, "reasoning_details": {}}
    reply = {"choices": [{"message": message}]}
    for event in events:
        reply.update({key: event[key] for key in ("id", "provider", "usage", "error") if event.get(key)})
        for choice in event.get("choices") or []:
            delta = choice.get("delta") or {}
            message["content"] += delta.get("content") or ""
            for call in delta.get("tool_calls") or []:
                slot = message["tool_calls"].setdefault(call.get("index", 0), {"id": "", "function": {"name": "", "arguments": ""}})
                slot["id"] = call.get("id") or slot["id"]
                function = call.get("function") or {}
                slot["function"]["name"] += function.get("name") or ""
                slot["function"]["arguments"] += function.get("arguments") or ""
            for detail in delta.get("reasoning_details") or []:
                key = (detail.get("index", 0), detail.get("type"))
                slot = message["reasoning_details"].setdefault(key, {})
                for name, value in detail.items():
                    if name in ("text", "summary", "data") and isinstance(value, str):
                        slot[name] = slot.get(name, "") + value
                    elif value is not None:
                        slot[name] = value
    message["tool_calls"] = list(message["tool_calls"].values())
    message["reasoning_details"] = list(message["reasoning_details"].values())
    return reply


def stream_facts(api, events):
    if api == "chat":
        return {"events": len(events), "terminal": "usage" if any(e.get("usage") for e in events) else None}
    deltas = "".join(e.get("delta") or "" for e in events if e.get("type") == "response.output_text.delta")
    terminal = events[-1] if events else {}
    final = read("responses", terminal.get("response") or {})["text"]
    return {
        "events": len(events),
        "types": sorted({e.get("type") for e in events}),
        "terminal": terminal.get("type"),
        "terminal_usage": bool((terminal.get("response") or {}).get("usage")),
        "deltas_match_final_text": deltas == final,
    }


def read(api, reply):
    """Usage, text, calls and replayable reasoning, as the adapter reads them."""
    usage = reply.get("usage") or {}
    if api == "chat":
        message = (reply.get("choices") or [{}])[0].get("message") or {}
        details = usage.get("prompt_tokens_details") or {}
        return {
            "prompt": usage.get("prompt_tokens"),
            "read": details.get("cached_tokens"),
            "write": details.get("cache_write_tokens"),
            "output": usage.get("completion_tokens"),
            "reasoning_tokens": (usage.get("completion_tokens_details") or {}).get("reasoning_tokens"),
            "cost": usage.get("cost"),
            "text": message.get("content") or "",
            "calls": [
                (c["id"], c["function"]["name"], c["function"]["arguments"]) for c in message.get("tool_calls") or []
            ],
            "reasoning": message.get("reasoning_details") or None,
        }
    details = usage.get("input_tokens_details") or {}
    output = reply.get("output") or []
    return {
        "prompt": usage.get("input_tokens"),
        "read": details.get("cached_tokens"),
        "write": details.get("cache_write_tokens"),
        "output": usage.get("output_tokens"),
        "reasoning_tokens": (usage.get("output_tokens_details") or {}).get("reasoning_tokens"),
        "cost": usage.get("cost"),
        "text": "".join(
            p.get("text") or "" for i in output if i.get("type") == "message" for p in i.get("content") or []
        ),
        "calls": [(i["call_id"], i["name"], i["arguments"]) for i in output if i.get("type") == "function_call"],
        "reasoning": [i for i in output if i.get("type") == "reasoning"] or None,
        "activity": [i for i in output if (i.get("type") or "").startswith("openrouter:")],
    }


GENERATION_FIELDS = ("provider_name", "total_cost", "native_tokens_prompt", "native_tokens_cached", "native_tokens_completion")


def generation(identifier):
    """OpenRouter's own record of a call: who served it and what it billed."""
    for _ in range(4):
        time.sleep(3)
        request = urllib.request.Request(
            f"{BASE}/generation?id={identifier}",
            headers={"Authorization": "Bearer " + os.environ["OPENROUTER_API_KEY"]},
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                data = json.load(response)["data"]
                return {key: data.get(key) for key in GENERATION_FIELDS}
        except Exception:
            continue
    return None


class Arm:
    def __init__(self, out, group, model, api, variant=""):
        self.out, self.api, self.model = out, api, model
        self.base = {"group": group, "model": model, "api": api, "variant": variant}
        self.nonce = secrets.token_hex(16)
        self.session = f"aidash-session-{secrets.token_hex(16)}"

    def system(self, words, tail=""):
        return f"aidash-cache-scope:v1:{self.nonce}\n" + text(f"{self.nonce}-system", words) + tail

    def send(self, step, body, audit=False, **extra):
        global spent
        with lock:
            if spent >= SPEND_CEILING:
                raise Stopped
        started = time.time()
        reply, stream, error = post(self.api, body)
        if reply is not None and reply.get("error"):
            error = json.dumps(reply["error"])[:700]
        result = read(self.api, reply or {})
        record = {
            **self.base,
            "step": step,
            "seconds": round(time.time() - started, 1),
            "error": error,
            "provider": (reply or {}).get("provider"),
            **{k: result[k] for k in ("prompt", "read", "write", "output", "reasoning_tokens", "cost")},
            "calls": [c[1] for c in result["calls"]],
            "status": (reply or {}).get("status") or ((reply or {}).get("choices") or [{}])[0].get("finish_reason"),
            "raw_usage": (reply or {}).get("usage"),
            "reasoning_shape": [sorted(k for k, v in i.items() if v) for i in result["reasoning"] or []],
            **({"stream": stream} if stream else {}),
        }
        if audit and reply and reply.get("id"):
            record["generation"] = generation(reply["id"])
        with lock:
            spent += result["cost"] or 0
        if os.environ.get("PROBE_TEXT"):  # Local diagnosis only; never committed.
            record["text"] = result["text"]
        for key, value in extra.items():
            record[key] = value(result) if callable(value) else value
        with lock:
            self.out.write(json.dumps(record) + "\n")
            self.out.flush()
        return None if error else result

    def body(self, system, items, volatile, tools, **options):
        lead, role = options.pop("lead", True), options.pop("role", None)
        if self.api == "chat":
            built = chat(self.model, system, items, volatile, tools)
        else:
            built = responses(self.model, system, items, volatile, tools, lead, role)
        return finish(built, self.api, self.session, options.pop("cap", 32), **options)

    def opening(self):
        return [("user", [text(f"{self.nonce}-identity", 60), text(f"{self.nonce}-task", 200)])]

    def volatile(self, step):
        return json.dumps({"source": "step", "trust": "data", "step": step, "state": text(f"{self.nonce}-v{step}", 60)})


def cache(out, model, api, steps=6, words=2600, delay=0):
    arm = Arm(out, "cache", model, api)
    items = arm.opening()
    for step in range(1, steps + 1):
        # Provider lookup needs the generation record on Responses, which does
        # not name its provider in the reply.
        body = arm.body(arm.system(words), items, arm.volatile(step), TOOLS)
        if arm.send(step, body, audit=True) is None:
            return
        items += [
            ("calls", [(f"call_{step}", "read_file", json.dumps({"path": f"f{step}"}))], None),
            ("tool", f"call_{step}", text(f"{arm.nonce}-result-{step}", 120)),
        ]
        time.sleep(delay)


def lead(out, model, api, words=2600):
    """The same conversation with the instructions in either place."""
    for variant in ("top-level", "developer-item"):
        arm = Arm(out, "lead", model, "responses", variant)
        items = arm.opening()
        for step in range(1, 5):
            body = arm.body(arm.system(words), items, arm.volatile(step), TOOLS, lead=variant != "top-level")
            if arm.send(step, body, audit=True) is None:
                break
            items += [
                ("calls", [(f"call_{step}", "read_file", json.dumps({"path": f"f{step}"}))], None),
                ("tool", f"call_{step}", text(f"{arm.nonce}-result-{step}", 120)),
            ]


def salt(out, model, api, words=2600):
    """Two warm calls, then the same bytes under another salt line."""
    arm = Arm(out, "salt", model, "responses")
    system = arm.system(words)
    other = f"aidash-cache-scope:v1:{secrets.token_hex(16)}\n" + system.split("\n", 1)[1]
    for step, (variant, value) in enumerate([("same", system), ("same", system), ("other", other)], 1):
        arm.base["variant"] = variant
        if arm.send(step, arm.body(value, arm.opening(), arm.volatile(1), TOOLS)) is None:
            return


FILES = 4


def loop(out, model, api, words=2600, effort="medium", steps=FILES + 1):
    """A real Run in small: the model calls, the probe answers, reasoning is
    replayed as received, and the last step answers in text."""
    arm = Arm(out, "loop", model, api, f"effort={effort}")
    system = arm.system(
        words,
        "\nRead the files part1, part2, part3 and part4 with read_file, exactly one call per turn, in that order. "
        "Each file names one person. After the last file, answer with the four names in order, separated by spaces.",
    )
    names = random.Random(arm.nonce).sample(PEOPLE, FILES)
    items = arm.opening()
    for step in range(1, steps + 1):
        body = arm.body(system, items, arm.volatile(step), TOOLS, cap=1200, stream=True, effort=effort)
        wanted = f"part{step}" if step <= FILES else None

        def correct(result, wanted=wanted):
            if wanted is None:
                return [w for w in result["text"].replace(",", " ").split() if w in names] == names
            return [(c[1], json.loads(c[2] or "{}").get("path")) for c in result["calls"]] == [("read_file", wanted)]

        def replayed(_):
            return sum(len(i[2] or []) for i in items if i[0] == "calls")

        result = arm.send(step, body, correct=correct, reasoning_items_replayed=replayed)
        if result is None or not result["calls"]:
            return
        items.append(("calls", result["calls"], result["reasoning"]))
        for call in result["calls"]:
            path = json.loads(call[2] or "{}").get("path", "")
            index = int(path[4:]) - 1 if path[:4] == "part" and path[4:].isdigit() else -1
            name = names[index] if 0 <= index < FILES else "nobody"
            items.append(("tool", call[0], f"This file names {name}. " + text(f"{arm.nonce}-{path}", 110)))


SCHEMA = {
    "type": "object",
    "properties": {"city": {"type": "string"}, "population": {"type": "integer"}},
    "required": ["city", "population"],
    "additionalProperties": False,
}


def structured(out, model, api):
    arm = Arm(out, "format", model, api)
    body = arm.body("Extract the facts.", [("user", ["Springfield has 58211 people."])], None, None, cap=600)
    if api == "chat":
        body["response_format"] = {
            "type": "json_schema",
            "json_schema": {"name": "facts", "strict": True, "schema": SCHEMA},
        }
    else:
        body["text"] = {"format": {"type": "json_schema", "name": "facts", "strict": True, "schema": SCHEMA}}

    def correct(result):
        try:
            return json.loads(result["text"]) == {"city": "Springfield", "population": 58211}
        except ValueError:
            return False

    arm.send(1, body, audit=True, correct=correct)


def audio(out, model, api, formats=AUDIO_FORMATS, **options):
    """The clip says one word that the text never names, so audio that was
    dropped on the way shows as a wrong answer."""
    folder = pathlib.Path(sys.argv[1]).parent / "audio"
    for name in formats:
        data = base64.b64encode((folder / f"secret.{name}").read_bytes()).decode()
        arm = Arm(out, "audio", model, api, name)
        items = [("media", {"type": "input_audio", "input_audio": {"data": data, "format": name}})]
        body = arm.body("Answer with the secret word that the recording names, and nothing else.", items, None, None, cap=600, **options)
        arm.send(1, body, correct=lambda result: "pineapple" in result["text"].lower())


def image(out, model, api):
    folder = pathlib.Path(sys.argv[1]).parent / "image"
    for name in ("png", "jpeg", "gif", "webp"):
        url = f"data:image/{name};base64," + base64.b64encode((folder / f"blue.{name}").read_bytes()).decode()
        arm = Arm(out, "image", model, api, name)
        part = {"type": "image_url", "image_url": {"url": url}} if api == "chat" else {"type": "input_image", "image_url": url}
        body = arm.body("Answer with the one basic color that fills the picture, and nothing else.", [("media", part)], None, None, cap=600)
        arm.send(1, body, correct=lambda result: "blue" in result["text"].lower())


def tool_media(out, model, api, formats=("png",)):
    """Media a tool returned travels in the user message right after the tool
    result, on both APIs (ADR 0208)."""
    folder = pathlib.Path(sys.argv[1]).parent
    for name in formats:
        clip = name in AUDIO_FORMATS
        data = base64.b64encode((folder / (f"audio/secret.{name}" if clip else f"image/blue.{name}")).read_bytes()).decode()
        if clip:
            part = {"type": "input_audio", "input_audio": {"data": data, "format": name}}
            ask, answer = "Open secret with read_file, then answer with the secret word that the recording names, and nothing else.", "pineapple"
        else:
            url = f"data:image/{name};base64,{data}"
            part = {"type": "image_url", "image_url": {"url": url}} if api == "chat" else {"type": "input_image", "image_url": url}
            ask, answer = "Open picture with read_file, then answer with the one basic color that fills it, and nothing else.", "blue"
        arm = Arm(out, "tool-media", model, api, name)
        items = [
            ("user", [ask]),
            ("calls", [("call_1", "read_file", json.dumps({"path": "file"}))], None),
            ("tool", "call_1", "The file follows."),
            ("tool-media", "Selected file", part),
        ]
        body = arm.body("Answer the user.", items, None, TOOLS[:1], cap=600)
        body["tool_choice"] = "none"  # some models open the file again
        arm.send(1, body, correct=lambda result, answer=answer: answer in result["text"].lower())


def exposure(out, model, api, words=2600, role=None, head="item"):
    """Head tools and a loaded tool, both as `additional_tools` items. The
    loaded tool is called at step 3 and a head tool at step 4. OpenRouter's
    schema requires `role` on the item; Aidash sends none today. `head="top"`
    keeps the head tools in the ordinary `tools` list, which Aidash does not do."""
    arm = Arm(out, "exposure", model, "responses", f"role={role},head={head}")
    system = arm.system(words)
    items = [("tools", TOOLS)] * (head == "item") + arm.opening()
    turns = [
        [
            ("calls", [("call_1", "read_file", json.dumps({"path": "f1"}))], None),
            ("tool", "call_1", text(f"{arm.nonce}-result-1", 120)),
            ("tools", [LOADED]),
        ],
        [
            ("assistant", "The invoice tool is loaded."),
            ("user", ["Call lookup_invoice for invoice INV-4217 now."]),
        ],
        [
            ("calls", [("call_2", "lookup_invoice", json.dumps({"number": "INV-4217"}))], None),
            ("tool", "call_2", "The total is 118. " + text(f"{arm.nonce}-result-2", 60)),
            ("assistant", "The total is 118."),
            ("user", ["Call read_file for the path notes.md now."]),
        ],
    ]
    wanted = [None, None, ("lookup_invoice", {"number": "INV-4217"}), ("read_file", {"path": "notes.md"})]
    for step in range(1, 5):
        expected = wanted[step - 1]

        def correct(result, expected=expected):
            if expected is None:
                return None
            return [(c[1], json.loads(c[2] or "{}")) for c in result["calls"]] == [expected]

        body = arm.body(system, items, arm.volatile(step), TOOLS if head == "top" else None, cap=600, role=role)
        if arm.send(step, body, audit=True, correct=correct) is None:
            return
        if step < 4:
            items = items + turns[step - 1]


def repeat(out, model, api, times=8):
    """The same request again and again: does every reply carry its usage?"""
    arm = Arm(out, "repeat", model, api)
    for step in range(1, times + 1):
        arm.send(step, arm.body(arm.system(2600), arm.opening(), arm.volatile(1), TOOLS))


HIDDEN = ("reasoning", "reasoning_details", "encrypted_content")
REPLAYED = ("type", "id", "call_id", "name", "status", "arguments", "output", "result", "content", "instance_name", "model", "advice", "prompt", "outcome", "error")


def server_tool(out, model, api):
    """A tool loop with a Provider tool in the request that is never replayed.
    The clock runs at step 1, so its own rounds share the prefix."""
    arm = Arm(out, "server-tool", model, api)
    system = arm.system(2600)
    clock = {"type": "openrouter:datetime", "parameters": {"timezone": "UTC"}}
    items = arm.opening() + [("user", ["Look up the current date once with the date tool, then answer with the year."])]
    for step in range(1, 4):
        body = arm.body(system, items, arm.volatile(step), TOOLS, cap=800)
        body["tools"].append(clock)
        body["max_tool_calls"] = 3
        result = arm.send(step, body, correct=lambda r: "202" in r["text"])
        if result is None:
            return
        items += [("assistant", result["text"] or "Done."), ("user", ["Repeat the year, without looking it up again."])]


def provider_tool(out, model, api, replay=True):
    """A Provider tool runs at OpenRouter, and its item is sent back in the
    next step with the keys Aidash keeps."""
    arm = Arm(out, "provider-tool", model, "responses", "replayed" if replay else "dropped")
    system = arm.system(2600)
    advisor = {
        "type": "openrouter:advisor",
        "parameters": {"model": LUNA, "max_completion_tokens": 400, "forward_transcript": False, "stream": False},
    }
    items = arm.opening() + [("user", ["Ask the advisor once for the product of 17 and 23, then answer with the number."])]
    for step in (1, 2, 3):
        body = arm.body(system, items, arm.volatile(step), TOOLS, cap=1200)
        body["tools"].append(advisor)
        body["max_tool_calls"] = 3
        activity = [i for item in items if item[0] == "activity" for i in item[1]]
        result = arm.send(
            step, body, audit=True,
            correct=lambda r: "391" in r["text"],
            provider_items=lambda r: [i["type"] for i in r["activity"]],
            provider_items_replayed=len(activity),
        )
        if result is None:
            return
        kept = [{k: v for k, v in i.items() if k in REPLAYED and k not in HIDDEN} for i in result["activity"]]
        items += [("activity", kept if replay else []), ("assistant", result["text"] or "Done."), ("user", ["Repeat the number the advisor gave, without asking again."])]


BOTH = ("chat", "responses")
ALL = (LUNA56, LUNA, TERRA, SOL, HAIKU, SONNET, FLASH, HYDROGEN)
GEMINI_DELAY = {FLASH: {"delay": 6, "words": 5200}, HYDROGEN: {"delay": 6, "words": 5200}}

JOBS = (
    [("cache", cache, m, a, GEMINI_DELAY.get(m, {})) for m in ALL for a in BOTH]
    + [("cache", cache, ASTRA, a, {"steps": 4}) for a in BOTH]
    + [("lead", lead, m, "responses", {}) for m in (LUNA56, LUNA, TERRA, SOL, ASTRA, HAIKU, FLASH)]
    + [("salt", salt, m, "responses", {}) for m in (LUNA56, LUNA, TERRA, SOL, HAIKU, SONNET, FLASH)]
    + [("loop", loop, m, a, {}) for m in (*ALL, ASTRA) for a in BOTH]
    + [("format", structured, m, a, {}) for m in (*ALL, ASTRA) for a in BOTH]
    + [("audio", audio, m, a, {}) for m in (FLASH, HYDROGEN, ASTRA) for a in BOTH]
    + [(g, f, m, a, GEMINI_DELAY.get(FLASH) if g == "cache" and m == LITE else {}) for g, f in (("cache", cache), ("loop", loop)) for m in (HAIKU45, LITE) for a in BOTH]
    + [("salt", salt, m, "responses", {}) for m in (HAIKU45, LITE, HYDROGEN, ASTRA)]
    + [("format", structured, m, a, {}) for m in (HAIKU45, LITE) for a in BOTH]
    + [("audio", audio, LITE, a, {}) for a in BOTH]
    + [("image", image, m, a, {}) for m in (*ALL, ASTRA, HAIKU45, LITE) for a in BOTH]
    + [("tool-media", tool_media, m, a, {}) for m in (*ALL, HAIKU45, LITE) for a in BOTH]
    + [("tool-media", tool_media, ASTRA, a, {"formats": ("png", "wav", "mp3", "m4a", "ogg", "webm")}) for a in BOTH]
    + [("repeat", repeat, LUNA56, a, {}) for a in BOTH]
    + [("provider-tool", provider_tool, m, "responses", {}) for m in (LUNA56, LUNA, TERRA, SOL, ASTRA, HAIKU, SONNET, FLASH)]
    + [("provider-tool", provider_tool, m, "responses", {"replay": False}) for m in (LUNA, HAIKU)]
    + [("server-tool", server_tool, m, a, {}) for m in (LUNA, SOL, HAIKU, SONNET, FLASH) for a in BOTH]
    + [("exposure", exposure, m, "responses", {"role": "developer", "head": "top"}) for m in (LUNA, SOL, HAIKU, FLASH)]
    + [("exposure", exposure, m, "responses", {"role": r}) for m in (*ALL, ASTRA) for r in (None, "developer")]
)


def main():
    path, wanted = sys.argv[1], [w.partition(":") for w in sys.argv[2:]]
    jobs = [j for j in JOBS if not wanted or any(j[0] == g and m in j[2] for g, _, m in wanted)]

    def run(job, out):
        try:
            job[1](out, job[2], job[3], **job[4])
        except Stopped:
            print(f"{job[0]} {job[2]} {job[3]}: stopped at the spend ceiling")
        except Exception as error:
            print(f"{job[0]} {job[2]} {job[3]}: {type(error).__name__} {error}")

    with open(path, "a") as out, futures.ThreadPoolExecutor(WORKERS) as pool:
        for job in [pool.submit(run, job, out) for job in jobs]:
            job.result()
    print(f"done, {len(jobs)} arms, spent {spent:.4f}")


if __name__ == "__main__":
    main()
