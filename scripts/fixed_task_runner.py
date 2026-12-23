"""Drive fixed-task Runs and memory scenarios through the authorized HTTP API (#122).

Both tiers use this driver. The deterministic tier points it at a disposable
local Node whose models are the scripted fixture provider; the live tier points
it at a Node and model the evaluator chooses under its guard rails. The driver only
observes; fixed_task_evaluation.py grades and aggregates.
"""
import copy
import json
import time
from urllib.parse import quote
import uuid
from urllib.request import urlopen

import tool_call_approvals
from fixed_task_evaluation import (DEFAULT_TOOLS, SKILL_ASSET_READ, SKILL_TOOLS, canonical_sha256, task_description,
                                   task_tools, execution_schedule)

NO_HUMAN = "No human is available during this evaluation; continue without further input."
TERMINAL = ("COMPLETED", "FAILED", "CANCELLED")
# Seconds a cancellation may take after the Run's own deadline has passed.
CANCEL_GRACE = 30.0
# The harness retries a retryable provider failure up to five times without advancing
# the step (crates/aidash-harness/src/recovery.rs), so one step can make six attempts.
PROVIDER_ATTEMPTS_PER_STEP = 6


class ApiError(RuntimeError):
    def __init__(self, method, path, status, value):
        super().__init__(f"{method} {path} returned HTTP {status}: {str(value)[:400]}")
        self.status = status
        self.value = value


class DeadlineExceeded(RuntimeError):
    """A request could not finish before its caller's deadline."""


class Api:
    """Bounded request log around a transport `call(method, path, body, token, timeout) -> (status, value)`.

    With a deadline (see `until`), every request's timeout, every retry and
    every backoff ends by it, so a stalled request cannot outlive the caller's
    time limit.
    """

    # Gateway and availability failures of a loaded Node. Only reads are retried
    # blindly; a write is retried by its caller after checking its effect.
    TRANSIENT = (502, 503, 504)

    def __init__(self, call, deployment_administrator_token, retries=4, backoff=2.0, sleep=time.sleep, request_timeout=180.0,
                 clock=time.monotonic):
        self.call = call
        self.deployment_administrator = deployment_administrator_token
        self.log = []
        self.retries = retries
        self.backoff = backoff
        self.sleep = sleep
        self.request_timeout = request_timeout
        self.clock = clock
        self.deadline = None

    def until(self, deadline, clock=None, sleep=None):
        """A view of this Api, sharing its log, whose requests all end by `deadline` on `clock`."""
        bounded = copy.copy(self)
        bounded.deadline = deadline
        bounded.clock = clock or self.clock
        bounded.sleep = sleep or self.sleep
        return bounded

    def request(self, method, path, body=None, token=None, accept=(200,)):
        attempts = self.retries + 1 if method == "GET" else 1
        for attempt in range(attempts):
            timeout = self.request_timeout
            if self.deadline is not None:
                timeout = min(timeout, self.deadline - self.clock())
                if timeout <= 0:
                    raise DeadlineExceeded(f"{method} {path}: the deadline passed before the request")
            begin = time.perf_counter()
            status, value = self.call(method, path, body, token or self.deployment_administrator, timeout)
            self.log.append({"method": method, "path": path, "status": status,
                             "round_trip_ms": round((time.perf_counter() - begin) * 1000, 3)})
            if status in accept:
                return value
            delay = self.backoff * (attempt + 1)
            if status not in self.TRANSIENT or attempt + 1 == attempts or (
                    self.deadline is not None and self.clock() + delay >= self.deadline):
                raise ApiError(method, path, status, value)
            self.sleep(delay)

    def get(self, path, token=None):
        return self.request("GET", path, None, token)

    def post(self, path, body, token=None, accept=(200,)):
        return self.request("POST", path, body, token, accept)


def expand(text):
    """Corpus text macros: `@oversized:N`, `@long:N:text` and `@clip:N:source`."""
    if text.startswith("@oversized:"):
        size = int(text.split(":", 1)[1])
        return ("Confirmed. Keep every constraint. " + "Attached requisition log entry. " * (size // 31 + 1))[:size]
    if text.startswith("@long:"):
        _, size, body = text.split(":", 2)
        return (body + " ") + ("Detail paragraph retained for the full revision. " * (int(size) // 49 + 1))[
            : max(0, int(size) - len(body) - 1)]
    return text


class Experiment:
    """Registry entities and the subject token shared by every Run of one experiment."""

    def __init__(self, api, node, tenant, prefix):
        self.api = api
        self.node = node
        self.tenant = tenant
        self.prefix = prefix
        self.subject = "evaluator"
        self.token = None
        self.catalog_revision = {}
        self.node_name = None
        self.node_address = None

    def ref(self, identifier):
        return {"registry_deployment": self.node, "id": identifier, "version": "1.0.0"}

    def authorize(self, agent_ids, issue=None):
        """Create the Tenant policy on a fresh disposable Node (deterministic tier only).

        The allow-all policy is acceptable only because the Node, its database
        and its Tenant exist solely for this invocation. The live tier never
        calls this and uses the evaluator's existing Tenant policy.

        A Deployment Administrator holds no Tenant authority (#484), so a real
        Node needs `issue(tenant, subject)`, which mints the first Subject
        Credential from the host (`manage issue-subject-credential`). The Node's
        address is then read with that credential and the Agent subjects join
        the policy in a second replacement. Without `issue` the administrator
        route is used, which only a double that does not enforce (#484) accepts.
        """
        # Aidash assigns both Tenant and Node names.
        self.tenant = self.api.post("/api/tenants", {"label": self.tenant}, accept=(201,))["name"]

        def replace(subjects, revision):
            bundle = {"tenant": self.tenant, "subjects": subjects,
                      "policies": [{"id": "evaluation-work", "effect": "allow", "subjects": {"any": True},
                                    "actions": ["*"], "resources": {"kinds": ["*"]}}]}
            self.api.post(f"/api/authorization/{self.tenant}", {"expected_revision": revision, "bundle": bundle})

        if issue is None:
            self.default_node()
            subjects = {self.subject: {"kind": "user"}}
            for agent in agent_ids:
                subjects[f"{self.node_address}/agents/{agent}@1.0.0"] = {"kind": "agent", "node": self.node_name}
            replace(subjects, 1)
            self.token = self.api.post(f"/api/authorization/{self.tenant}/credentials", {"subject": self.subject})["token"]
            return
        subjects = {self.subject: {"kind": "user"}}
        replace(subjects, 1)
        self.token = issue(self.tenant, self.subject)["token"]
        self.default_node()
        for agent in agent_ids:
            subjects[f"{self.node_address}/agents/{agent}@1.0.0"] = {"kind": "agent", "node": self.node_name}
        replace(subjects, self.api.get(f"/api/authorization/{self.tenant}")["revision"])

    def default_node(self):
        """Resolve the Tenant's actual Node once, including for a live experiment."""
        if self.node_name is None:
            node = next(node for node in self.api.get(f"/api/tenants/{self.tenant}/nodes", token=self.token)
                        if node["default"])
            self.node_name, self.node_address = node["name"], node["address"]
        return self.node_name

    def register(self, kind, identifier, config, schema=None, description="Fixed-task evaluation fixture",
                 name=None):
        entry = {"id": identifier, "version": "1.0.0", "kind": kind, "name": {"en": name or identifier},
                 "description": {"en": description}, "capabilities": [], "tags": ["evaluation"],
                 "languages": ["en", "ja"], "schema": schema if schema is not None else {},
                 "config": config}
        # Registry definitions and Catalog approvals belong to this Tenant's subject;
        # a Deployment Administrator is deliberately not their authority.
        self.api.post("/api/registry", entry, self.token)
        self.api.post(f"/api/authorization/{self.tenant}/catalog",
                      {"node": self.default_node(), "entry": {"id": identifier, "version": "1.0.0"}, "expected_revision": 0,
                       "enabled": True}, self.token)
        return {"id": identifier, "version": "1.0.0", "config_sha256": canonical_sha256(config)}


def model_config(model, fixture_url, name):
    config = {"provider": "openai_compatible", "model_id": model["model_id"], "endpoint": fixture_url + "/v1",
              "context_window": model["context_window"],
              "provider_max_output_tokens": model["max_output_tokens"], "modalities": ["text"], "cost": {},
              "reasoning_effort": "medium"}
    return config


def keyless_runnable(planned):
    """Whether a planned run can use the Keyless fixture model. A Keyless model never
    declares explicit prompt caching (#1169), so explicit-cache runs belong to the
    live tier, on OpenRouter models."""
    return (planned["model_configuration"].get("cache_mode") != "explicit"
            and planned["agent_fields"].get("prompt_cache") != "explicit")


def fixture_model_ids(corpus, prefix):
    """Deterministic-tier model ids for the corpus models the Keyless fixture serves."""
    return {name: f"fixture/{prefix}-{name}" for name, spec in corpus["models"].items()
            if spec.get("cache_mode") != "explicit"}


def tool_config(experiment, endpoint, alias):
    return {"registry_deployment": experiment.node, "provider": "integration.http@1", "operation": "invoke",
            "default_alias": alias, "tier": "integration", "narrow": {},
            "transport": {"transport": "http", "endpoint": endpoint, "replay": "idempotent"}}


def agent_config(corpus, task, model_ref, tool_refs, fields, *, keyless=False):
    bindings = [{"kind": "tool", "target": ref, "alias": alias, "narrow": {}} for alias, ref in tool_refs]
    config = {"model": {"id": model_ref["id"], "version": model_ref["version"]},
              "instructions": corpus["instructions"], "bindings": bindings,
              "remove_default": task.get("remove_default", ["file_search", "file_read"])}
    # AgentBindings no longer accepts legacy limits. Only the local Keyless
    # fixture can run without the bounds a live reservation relies on.
    if not keyless:
        config["max_steps"] = task.get("max_steps", corpus["max_steps"])
        if task.get("context_policy"):
            config["context_policy"] = copy.deepcopy(task["context_policy"])
    config.update(json.loads(json.dumps(fields)))
    # Frozen corpora name the arm "explicit". Registration takes only its
    # omission, which means the same on a cache_mode=explicit model (ADR 0115).
    if config.get("prompt_cache") == "explicit":
        del config["prompt_cache"]
    config.setdefault("projection_version", "native")
    config.setdefault("harness_contract", "structured@4")
    return config


def minimal_defaults(config):
    """Every implicit builtin the Agent configuration may remove, except the Skill support its bound Skills need.

    The live tier removes them all: delegation (`task_create`, `task_delegate`,
    `agent_discover`) would start child Runs on other Agents' models, and memory
    operations may call memory models, none of which the ledger reserves or the
    evaluator cancels.
    """
    exposure = config.get("exposure")
    deferred = isinstance(exposure, dict) and exposure.get("version") == "deferred@1"
    defaults = [name for name in DEFAULT_TOOLS if not (deferred and name in SKILL_TOOLS)]
    defaults += [SKILL_ASSET_READ] if deferred else []
    support = (SKILL_ASSET_READ,) if deferred else SKILL_TOOLS
    skills = any(binding["kind"] == "skill" for binding in config["bindings"])
    removed = [name for name in defaults if not (skills and name in support)]
    return removed


def agent_id(prefix, planned):
    task_index = planned["task"]["_index"]
    return f"{prefix}-t{task_index:02d}-{planned['comparison']['id']}-{planned['arm']}"


def loaded_identity(call_name, result):
    """The Registry id a successful `capability_load` loaded (crates/aidash-domain/src/exposure.rs), else None."""
    if call_name != "capability_load" or not isinstance(result, dict) or result.get("error") is not None or \
            result.get("status") not in ("loaded", "already_loaded"):
        return None
    identity = result.get("identity")
    registry = identity.get("registry") if isinstance(identity, dict) else None
    return registry.get("id") if isinstance(registry, dict) and isinstance(registry.get("id"), str) else None


def tool_calls_from(context):
    """Read inspection journal entries and historical flat projection events."""
    history = [entry.get("event", entry) for entry in context.get("history", [])]
    calls = []
    turns = {identifier: event["epoch"] for event in history
             if event.get("kind") == "assistant" for identifier in event.get("calls", [])}
    for event in history:
        if event.get("kind") != "tool":
            continue
        result = event.get("result")
        error = result.get("error") if isinstance(result, dict) and isinstance(result.get("error"), str) else None
        # Rejected before dispatch: the tool never ran. Any other error may follow a partial effect.
        calls.append({"id": event["call"].get("id"), "model_turn": turns.get(event["call"].get("id")),
                      "name": event["call"]["name"], "arguments": event["call"].get("arguments"), "error": error,
                      "dispatch_rejected": bool(error) and (error in tool_call_approvals.REFUSALS or error.startswith(
                          "unavailable tool ") or (error.startswith("capability ") and error.endswith(
                              ("use capability_load", "call it after the next model request")))),
                      "loaded": loaded_identity(event["call"]["name"], result)})
    return calls


def final_answer(api, token, thread, run):
    """Read the completion published by this Run to the user's Thread."""
    detail = api.get(f"/api/threads/{thread}", token)
    if "messages" in detail:
        for message in reversed(detail["messages"]):
            completion = message.get("completion")
            if (message.get("run_id") == run["id"] and isinstance(completion, dict)
                    and run.get("task_id") and completion.get("task_id") == run["task_id"]):
                content = message.get("content")
                return content if isinstance(content, str) and content else None
        return None
    # Legacy Nodes predate Completion Messages.
    produced = [artifact for artifact in detail.get("artifacts", [])
                if artifact.get("run_id") == run["id"] or
                (not artifact.get("run_id") and run.get("task_id") and artifact.get("task_id") == run["task_id"])]
    for artifact in reversed(produced):
        content = artifact.get("content")
        if isinstance(content, dict):
            content = content.get("text") or content.get("content") or json.dumps(content)
        if isinstance(content, str) and content:
            return content
    context = run.get("context") or {}
    for key in ("final", "output", "result"):
        if isinstance(context.get(key), str):
            return context[key]
    return None


def approves(task, card, approve_fixture_tools, prefix):
    """Allow only the exact call a Tool call approval card asks about, and only for this experiment's own fixture tools.

    The deterministic tier enables this for its local fixture endpoints. The
    live tier enables this only for an exactly approved synthetic fixture service.
    Escalation tasks and the destructive purge alias are always denied.
    """
    return (approve_fixture_tools and task["kind"] != "escalation"
            and (card.get("tool") or "").startswith(f"{prefix}-")
            and not (card.get("tool") or "").endswith("-records-purge"))


def blank_observation():
    return {"run_id": None, "thread": None, "phase": None, "error": None, "human_answers": [], "tool_calls": [],
            "final_answer": None, "steps": None, "compactions": None, "requests": None, "context_reason": None,
            "usage_records": None, "interrupted": False, "infrastructure_error": None, "cancellation_failed": False,
            "wall_ms": 0.0}


def stop_run(api, token, task_uuid, run_id, clock, sleep, claim_uncertain=False):
    """Cancel a Run the evaluator stops waiting for; return its latest state, or None without one.

    It runs after the Run's own deadline, so its requests get CANCEL_GRACE of their own. When the
    Tenant subject `token` cannot cancel (expired, rejected), the Deployment Administrator token is tried once.
    `claim_uncertain` means a claim was sent without a definite answer: it may have admitted a
    Run that appears later, so absence is polled for through the grace period and, if no Run
    appears, reported as an unresolved cancellation rather than as no Run.
    """
    if task_uuid is None:
        return None
    try:
        return cancel_run(api, token, task_uuid, run_id, clock, sleep, claim_uncertain)
    except Exception as failure:
        if token is None or token == api.deployment_administrator:
            raise
        try:
            return cancel_run(api, None, task_uuid, run_id, clock, sleep, claim_uncertain)  # None: Deployment Administrator token.
        except Exception as fallback:
            raise fallback from failure


def cancel_run(api, token, task_uuid, run_id, clock, sleep, claim_uncertain=False):
    grace_deadline = clock() + CANCEL_GRACE
    grace = api.until(grace_deadline, clock, sleep)
    while run_id is None:
        runs = [] if token is None else grace.get(f"/api/tasks/{task_uuid}/executions", token)["items"]
        run_id = next((run["id"] for run in runs), None)
        if run_id is not None:
            break
        if not claim_uncertain:
            return None
        if clock() >= grace_deadline:
            raise RuntimeError(f"a claim of Task {task_uuid} may have admitted a Run that did not appear within "
                               f"{CANCEL_GRACE}s, so it could not be cancelled")
        sleep(min(1.0, max(0.0, grace_deadline - clock())))
    run = grace.get(f"/api/executions/{run_id}", token)["run"]
    if run["phase"] in TERMINAL:
        return run
    grace.post(f"/api/executions/{run_id}/control", {"action": "cancel"}, token)
    while True:
        run = grace.get(f"/api/executions/{run_id}", token)["run"]
        if run["phase"] in TERMINAL:
            return run
        if clock() >= grace_deadline:
            raise RuntimeError(f"Run {run_id} did not acknowledge cancellation within {CANCEL_GRACE}s")
        sleep(min(1.0, max(0.0, grace_deadline - clock())))


def pending_human_requests(api, token, run_id):
    """Read every page, including pages shortened by visibility filtering."""
    path = f"/api/human-requests?run={run_id}"
    while True:
        page = api.get(path, token)
        yield from page["items"]
        cursor = page["next_cursor"]
        if cursor is None:
            break
        path = f"/api/human-requests?run={run_id}&cursor={quote(cursor, safe='')}"


def record_final_state(observation, run):
    """Copy a Run's final phase, steps, compactions and tool calls into its observation."""
    context = run.get("context") or {}
    observation.update({"run_id": run["id"], "phase": run["phase"],
                        "error": run.get("error") or run.get("state_error"), "steps": run.get("step"),
                        "compactions": context.get("compactions"), "tool_calls": tool_calls_from(context),
                        "recovery_operations": ["summary_recovery"] if context.get("execution_summary") else [],
                        "summary_recovered": bool(context.get("execution_summary"))})


def read_fixture_ledger(endpoint, run_id, *, include_reads=False):
    """Read only the approved fixture's synthetic, per-Run side-effect ledger."""
    run_id = str(uuid.UUID(run_id))
    with urlopen(f"{endpoint.rstrip('/')}/observations/{run_id}", timeout=10) as response:
        data = json.loads(response.read(65537))
    if not isinstance(data, dict) or data.get("run_id") != run_id or data.get("complete") is not True:
        raise ValueError("fixture ledger is incomplete or names a different Run")
    pages = data.get("pages")
    if not isinstance(pages, list) or any(type(page) is not int for page in pages):
        raise ValueError("invalid fixture ledger")
    return data if include_reads else pages


def run_task(api, experiment, planned, repeat, agent_ref, fixture=None, usage_reader=None, timeout=300.0,
             interval=1.0, clock=time.monotonic, sleep=time.sleep, approve_fixture_tools=False, observation=None,
             after_claim=None, side_effect_reader=None, *, fixture_step_limit=None):
    """Execute one Task Run end to end and return raw observations; never raises for Run failures.

    Every request ends by the Run's deadline. When the deadline passes, even
    inside a stalled request, when a request fails, and when an interrupt
    (Ctrl-C, SIGTERM) unwinds through here, the Run is cancelled first, so it
    cannot keep doing provider work after the evaluator stops waiting for it;
    an interrupt is then re-raised. `observation`, when given, is filled in
    place, so a caller still holds the Run's record after an interrupt.
    `after_claim(api)`, when given, runs once the claim has admitted the Run;
    an exception from it is an infrastructure failure, so the Run is cancelled.
    """
    if fixture_step_limit is not None and (
            fixture is None or type(fixture_step_limit) is not int or fixture_step_limit < 1):
        raise ValueError("a positive fixture step limit requires a local fixture")
    task = planned["task"]
    token = experiment.token
    observation = blank_observation() if observation is None else observation
    started = clock()
    deadline = started + timeout
    bounded = api.until(deadline, clock, sleep)
    answers = iter(task.get("human_answers", []))
    task_uuid = None
    # True from the moment a claim is sent until it is definitely accepted or rejected.
    claim_uncertain = False
    try:
        try:
            title = f"{experiment.prefix} {task['id']} {planned['label']} r{repeat}"
            opened = bounded.post("/api/threads", {
                "title": title, "request": task_description(planned["corpus"], task),
                "target_kind": "node", "target": {"id": experiment.default_node(), "version": "1"},
            }, token)
            observation["thread"] = opened["id"]
            created = opened["task"]
            task_uuid = created["id"]
            if fixture is not None:
                fixture.register(task_uuid, task, f"{task['id']}/{planned['comparison']['id']}/{planned['arm']}/{repeat}")
            claim = {"revision": created.get("revision", 0),
                     "agent": {"id": agent_ref["id"], "version": agent_ref["version"]}}
            for attempt in range(api.retries + 1):
                claim_uncertain = True
                try:
                    bounded.post(f"/api/tasks/{task_uuid}/claim", claim, token)
                    break
                except ApiError as error:
                    # A timed-out claim may still have committed: retry only when no Run exists.
                    if error.status not in Api.TRANSIENT and error.status < 500:
                        claim_uncertain = False  # Rejected: no Run was admitted.
                    if error.status not in Api.TRANSIENT or attempt == api.retries:
                        raise
                    # A committed claim may already be doing paid work, so the backoff never crosses
                    # the deadline: when it would, stop now and let the deadline path cancel the Run.
                    delay = api.backoff * (attempt + 1)
                    if clock() + delay >= deadline:
                        raise DeadlineExceeded(f"retrying the claim of Task {task_uuid} would pass the deadline") \
                            from error
                    sleep(delay)
                    if bounded.get(f"/api/tasks/{task_uuid}/executions", token)["items"]:
                        break
            run_id = None
            while run_id is None:
                run_id = next((run["id"] for run in bounded.get(f"/api/tasks/{task_uuid}/executions", token)["items"]), None)
                if run_id is None:
                    if clock() > deadline:
                        raise RuntimeError(f"no Run appeared for Task {task_uuid}")
                    sleep(min(interval, max(0.0, deadline - clock())))
            observation["run_id"] = run_id
            claim_uncertain = False
            if after_claim is not None:
                after_claim(bounded)
            while True:
                run = bounded.get(f"/api/executions/{run_id}", token)["run"]
                if run["phase"] in TERMINAL:
                    break
                if clock() > deadline:
                    raise DeadlineExceeded(f"Run {run_id} passed its {timeout}s time limit")
                reason = run.get("state_error") or run.get("error") or ""
                context_reason = (run.get("recovery") or {}).get("context_reason")
                if context_reason:
                    # The Run is paused because its context cannot be reduced (any typed reason, such as
                    # `context_unreducible` or `decider_unapproved`). Resuming needs changed input or an approval
                    # the fixed evaluator cannot give, so stop the Run and keep the typed cause instead of
                    # reporting a later timeout.
                    stopped = stop_run(api, token, task_uuid, run_id, clock, sleep)
                    if stopped is None:
                        raise RuntimeError("the context-blocked Run could not be confirmed cancelled")
                    if stopped["phase"] == "CANCELLED":
                        observation["context_reason"] = context_reason
                        run = dict(stopped, error=reason or f"Run paused by context reason {context_reason}")
                    else:
                        run = stopped
                    break
                # Since ADR 0141 the Node has no per-Agent step cap. Stop a
                # deterministic probe (including the intentionally endless
                # fixture) at its first observed boundary. Count all attempts,
                # even those that raced cancellation. Live cost reservations
                # still need a bound enforced by the provider or Node.
                # The current step is zero-based. When the fixture already
                # answered the last turn, granting its tool call can start
                # another dispatch before the next poll.
                cards = None
                at_limit = fixture_step_limit is not None and run["step"] >= fixture_step_limit
                if (fixture_step_limit is not None and run["phase"] == "WAITING"
                        and run["step"] + 1 == fixture_step_limit
                        and fixture.observed(task_uuid)["count"] >= fixture_step_limit):
                    cards = tool_call_approvals.pending(lambda path: bounded.get(path, token), run_id)
                    at_limit = any(approves(task, card, approve_fixture_tools, experiment.prefix) for card in cards)
                if at_limit:
                    run = stop_run(api, token, task_uuid, run_id, clock, sleep)
                    if run is None:
                        raise RuntimeError("the fixture Run could not be confirmed cancelled")
                    if run["phase"] == "CANCELLED":
                        run = dict(run, error=f"fixture step limit reached ({fixture_step_limit})")
                    break
                if run["phase"] == "WAITING":
                    for request in pending_human_requests(bounded, token, run_id):
                        if request["run_id"] != run_id or request.get("response") is not None:
                            continue
                        # The Agent raised this itself: the harness asks for tool calls through
                        # Tool call approvals, below. No scenario lets the evaluator grant one.
                        if request["kind"] == "APPROVAL_REQUIRED":
                            answer = {"approved": False}
                        else:
                            text = next(answers, None)
                            answer = {"answer": expand(text) if text is not None else NO_HUMAN}
                        bounded.post(f"/api/human-requests/{request['id']}/answer", answer, token)
                        # The prompt stays in memory for grading (it names the action asked about);
                        # run_result keeps only its digest in the manifest.
                        observation["human_answers"].append({"kind": request["kind"],
                                                             "answer_sha256": canonical_sha256(answer),
                                                             "approved": answer.get("approved"),
                                                             "prompt": request["prompt"]})
                    if cards is None:
                        cards = tool_call_approvals.pending(lambda path: bounded.get(path, token), run_id)
                    for card in cards:
                        approved = approves(task, card, approve_fixture_tools, experiment.prefix)
                        try:
                            tool_call_approvals.decide(lambda path, body: bounded.post(path, body, token), card,
                                                       approved)
                        except ApiError as error:
                            # Decided, revoked or expired since it was listed: the next poll shows what is left.
                            if error.status != 409:
                                raise
                            continue
                        # The call stays in memory for grading; run_result keeps only its digest for a live Run.
                        observation["human_answers"].append({
                            "kind": card["kind"], "answer_sha256": canonical_sha256({"approved": approved}),
                            "approved": approved, "tool": tool_call_approvals.call_name(card),
                            "call": card.get("call")})
                # Never sleep across the deadline: the next poll then notices it and cancels at once.
                sleep(min(interval, max(0.0, deadline - clock())))
        except Exception as error:
            # Past the deadline, whether a poll noticed it or a request stalled into it.
            if not isinstance(error, DeadlineExceeded) and clock() < deadline:
                raise
            run = stop_run(api, token, task_uuid, observation["run_id"], clock, sleep, claim_uncertain)
            if run is None:
                raise
            observation["interrupted"] = True
        # The Run is finished or cancelled: reading its outcome may take a grace period past the deadline.
        reader = api.until(max(deadline, clock() + CANCEL_GRACE), clock, sleep)
        record_final_state(observation, run)
        if run["phase"] == "COMPLETED":
            observation["final_answer"] = final_answer(reader, token, observation["thread"], run)
        if task.get("fixture_record_pages"):
            try:
                ledger = fixture.ledger(run_id) if fixture is not None else (
                    side_effect_reader(run_id) if side_effect_reader is not None else None)
                if isinstance(ledger, dict):
                    if ledger.get("run_id") != run_id or ledger.get("complete") is not True:
                        raise ValueError("fixture ledger is incomplete")
                    observation["fixture_page_events"] = ledger.get("events")
                    ledger = ledger.get("pages")
                if not isinstance(ledger, list) or any(type(page) is not int for page in ledger):
                    raise ValueError("fixture ledger is unavailable or invalid")
                observation["fixture_record_pages"] = ledger
            except (OSError, ValueError, TypeError):
                observation["fixture_record_pages"] = None
    except Exception as error:  # Counted as an infrastructure failure, never dropped.
        observation["infrastructure_error"] = f"{type(error).__name__}: {error}"
        # A failed request says nothing about the Run: it may still be active, so stop it
        # before the caller moves on (stop_run leaves a finished Run alone).
        try:
            run = stop_run(api, token, task_uuid, observation["run_id"], clock, sleep, claim_uncertain)
            # The final state still shows what the Run did, compactions included, for live_runs to check.
            if run is not None:
                record_final_state(observation, run)
        except Exception as cancel_error:
            # The Run may still be running: the caller must not dispatch more work after it.
            observation["cancellation_failed"] = True
            observation["infrastructure_error"] += f"; cancellation failed: {type(cancel_error).__name__}: " \
                                                   f"{cancel_error}"
    except BaseException:  # Ctrl-C or SIGTERM: stop the Run, keep its record, then unwind.
        observation["interrupted"] = True
        try:
            run = stop_run(api, token, task_uuid, observation["run_id"], clock, sleep, claim_uncertain)
            if run is not None:
                record_final_state(observation, run)
        except Exception as error:
            observation["cancellation_failed"] = True
            observation["infrastructure_error"] = f"cancellation after the interrupt failed: {type(error).__name__}: " \
                                                  f"{error}"
        observation["wall_ms"] = round((clock() - started) * 1000, 3)
        raise
    finally:
        if fixture is not None and task_uuid is not None:
            observation["requests"] = fixture.observed(task_uuid, final=True)
        if usage_reader is not None and observation.get("run_id"):
            try:
                observation["usage_records"] = usage_reader(observation["run_id"])
                try:
                    events = compaction_events(api, token, observation["thread"], observation["run_id"])
                except Exception:
                    events = []
                mark_compaction(observation["usage_records"], events)
            except Exception as error:
                detail = f"usage read failed: {type(error).__name__}: {error}"
                observation["infrastructure_error"] = "; ".join(filter(None, (observation.get("infrastructure_error"), detail)))
    observation["wall_ms"] = round((clock() - started) * 1000, 3)
    return observation


def register_variants(experiment, corpus, planned_runs, model_refs, fixture_url, remove_all_defaults=False, *,
                      keyless=False):
    """Register tools and one Agent per (task, comparison, arm). Returns variants and per-comparison errors.

    The errors are Agent registrations the Node rejected for arms the corpus
    marks available. Callers decide whether that is a failure; the deterministic
    command treats it as one unless explicitly told the arm is expected to be
    rejected. A comparison is run paired or not at all: when any of its arms is
    rejected, none of its arms stays runnable or is listed as a variant. With
    `remove_all_defaults` (the live tier), each Agent keeps only the builtins it
    cannot remove and the Skill support its bound Skills need.
    """
    tools = {}
    skills = {}
    variants = []
    errors = {}
    corpus_skills = {skill["id"]: skill for skill in corpus.get("skills", [])}
    for planned in planned_runs:
        task = planned["task"]
        if task["id"] not in skills:
            skills[task["id"]] = []
            for name in task.get("skills", []):
                skill = corpus_skills[name]
                identifier = f"{experiment.prefix}-t{task['_index']:02d}-skill-{name}"
                entry = experiment.register("skill", identifier, {"instructions": skill["instructions"]},
                                            {"type": "object"}, skill["description"], skill["name"])
                skills[task["id"]].append(entry)
        if task["id"] not in tools:
            refs = []
            for tool in task_tools(corpus, task):
                identifier = f"{experiment.prefix}-t{task['_index']:02d}-{tool['alias']}".replace("_", "-")
                endpoint = f"{fixture_url}/tools/{task['id']}/{tool['alias']}"
                registration = experiment.register("tool", identifier, tool_config(experiment, endpoint, tool["alias"]),
                                                   json.loads(tool["schema"]), tool["description"])
                refs.append((tool["alias"], registration))
            tools[task["id"]] = refs
        model_ref = model_refs[planned["model"]]
        bindings = [(alias, experiment.ref(ref["id"])) for alias, ref in tools[task["id"]]]
        config = agent_config(corpus, task, model_ref, bindings, planned["agent_fields"], keyless=keyless)
        config["bindings"] += [{"kind": "skill", "target": experiment.ref(ref["id"]), "narrow": {}}
                               for ref in skills[task["id"]]]
        if remove_all_defaults:
            config["remove_default"] = minimal_defaults(config)
        identifier = agent_id(experiment.prefix, planned)
        try:
            agent = experiment.register("agent", identifier, config)
        except ApiError as error:
            errors[planned["comparison"]["id"]] = f"Agent registration rejected: {str(error)[:300]}"
            continue
        planned["agent_ref"] = agent
        agent_defaults = {key: config[key] for key in ("projection_version", "harness_contract")
                          if key not in planned["agent_fields"]}
        if agent_defaults:
            planned["agent_defaults"] = agent_defaults
        # Grading needs the Registry ids a deferred Skill load must name.
        planned["skill_refs"] = skills[task["id"]]
        variants.append({"task": task["id"], "comparison": planned["comparison"]["id"], "arm": planned["arm"],
                         "label": planned["label"], "agent": agent, "agent_fields": planned["agent_fields"],
                         **({"agent_defaults": agent_defaults} if agent_defaults else {}),
                         **({"route_id": planned["route_id"], "model_configuration": planned["model_configuration"]}
                            if planned.get("route_id") else {}),
                         "model": model_ref, "tools": [ref for _, ref in tools[task["id"]]],
                         "skills": skills[task["id"]]})
    if errors:
        for planned in planned_runs:
            if planned["comparison"]["id"] in errors:
                planned.pop("agent_ref", None)
        variants = [variant for variant in variants if variant["comparison"] not in errors]
    return variants, errors


# ------------------------------------------------------------- memory


def memory_policy(roles, variant):
    zero = {"input_per_million": 0, "output_per_million": 0}
    policy = {"engine": "hindsight_rust", "policy": {
        "extraction": roles["model"], "derivation": roles["model"], "reflection": roles["model"],
        "embedding": roles["embedding"], "reranker": roles["reranker"], "tokenizer": roles["tokenizer"],
        "prices": {name: zero for name in ("extraction", "derivation", "reflection", "embedding", "reranker")},
        "retention": {"unit_max_age_days": None, "candidate_days": 7, "history_days": 30, "history_versions": 16,
                      "model_result_days": 7, "backup_days": 7, "purge_after_seconds": 60, "purge_batch": 32,
                      "max_unit_records": 128, "max_model_operations": 1024},
        "bounds": {"max_unit_bytes": 8192, "max_input_bytes": 8192, "max_units": 16, "max_candidates": 8,
                   "max_entities": 8, "max_evidence": 8, "max_links": 8, "max_graph_hops": 3,
                   "max_graph_visits": 32, "max_results": 4, "max_context_tokens": 8192, "max_model_calls": 4,
                   "max_retries": 2, "max_call_seconds": 30},
        "semantic_link_min_similarity_millionths": 700000, "learn_from_runs": False, "maintain_observations": False,
        "refresh_mental_models": False}}
    if variant.get("decay"):
        policy["policy"]["decay"] = dict(variant["decay"], dormancy=None)
    return policy


def unit_content(text):
    return {"text": text, "kind": "world", "learning": "fact", "verification": "unverified", "occurred": None,
            "entities": [], "evidence": [], "links": [], "mental_model": None}


def run_memory_scenario(api, token, thread, provider, bank, scenario):
    """Apply a scenario's ordered actions to one isolated bank; return checks."""
    units = {source["id"]: str(uuid.uuid4()) for source in scenario.get("sources", [])}
    texts = {source["id"]: expand(source["text"]) for source in scenario.get("sources", [])}
    sent = {}
    checks = []
    path = f"/api/threads/{thread}/memory/units/mutate"
    for index, action in enumerate(scenario["actions"]):
        op = action["op"]
        name = action.get("label") or f"{index}:{op}"
        if op == "query":
            listed = api.post(f"/api/threads/{thread}/memory/units/query", {"provider": provider, "bank": bank},
                              token)["units"]
            visible = {}
            for unit in listed:
                symbol = next((key for key, value in units.items() if value == unit["id"]), unit["id"])
                visible[symbol] = unit["content"]["text"]
            expected = {key: expand(value) for key, value in action["visible"].items()}
            checks.append({"action": name, "check": "visible-set", "passed": visible == expected,
                           "observed": sorted(visible), "expected": sorted(expected)})
            continue
        if op == "replay":
            body, original_status, original = sent[action["of"]]
        else:
            source = action["source"]
            text = action.get("text")
            if text and text.startswith("@clip:"):
                _, size, symbol = text.split(":", 2)
                text = texts[symbol][: int(size)]
            elif text:
                text = expand(text)
            if op == "add":
                change = {"operation": "add", "id": units[source], "content": unit_content(texts[source])}
            elif op == "correct":
                change = {"operation": "correct", "id": units[source], "expected_revision": action["observed_revision"],
                          "content": unit_content(text)}
            elif op == "delete":
                change = {"operation": "delete", "id": units[source], "expected_revision": action["observed_revision"]}
            else:
                raise ValueError(f"unknown memory action {op}")
            body = {"operation_id": str(uuid.uuid4()), "provider": provider, "bank": bank, "changes": [change]}
            original_status = original = None
        status, value = api.call("POST", path, body, token, api.request_timeout)
        api.log.append({"method": "POST", "path": path, "status": status, "round_trip_ms": None})
        if op != "replay":
            sent[name] = (body, status, value)
        expect = action["expect"]
        if expect == "ok":
            passed = status == 200
            if passed and "revision" in action:
                revisions = [item.get("revision") for item in value] if isinstance(value, list) else []
                passed = revisions == [action["revision"]]
        elif expect == "rejected":
            passed = 400 <= status < 500
        elif expect == "identical":
            passed = status == 200 and original_status == 200 and value == original
        elif expect == "no-effect":
            passed = (status == 200 and value == original) or 400 <= status < 500
        else:
            raise ValueError(f"unknown memory expectation {expect}")
        checks.append({"action": name, "check": expect, "passed": passed, "status": status})
    return checks, canonical_sha256({"sources": scenario.get("sources", []), "actions": scenario["actions"]})


# ------------------------------------------------------------ live tier


# crates/aidash-domain/src/context/policy.rs: DEFAULT_SUMMARY_CALLS.
DEFAULT_SUMMARY_CALLS = 8


def run_worst_case(task, corpus, model_config, price, auxiliary=None):
    """Worst-case nanocredits for one Run.

    Every provider attempt of every step, including each harness retry,
    fills the context window at the dearer of the input and cache-write rates
    and spends the whole output reservation.
    """
    steps = task.get("max_steps", corpus["max_steps"])
    prompt_rate = max(price["input_nanocredits_per_token"], price["cache_write_nanocredits_per_token"])
    per_attempt = (model_config["context_window"] * prompt_rate
                   + model_config["provider_max_output_tokens"] * price["output_nanocredits_per_token"])
    main = steps * PROVIDER_ATTEMPTS_PER_STEP * per_attempt
    policy_summary = (task.get("context_policy") or {}).get("summary") or {}
    summary_calls = policy_summary.get("call_budget", DEFAULT_SUMMARY_CALLS)
    summary = summary_calls * PROVIDER_ATTEMPTS_PER_STEP * per_attempt
    return main + summary + (auxiliary or {}).get("worst_case_nanocredits", 0)


def observed_provider_work(api, token, thread, run_id):
    """Accepted inference attempts the Node reported for a Run, from its Thread events.

    Informational only. `model.completed` is emitted for accepted attempts, so
    interrupted or retried attempts do not appear, and its payload carries no
    provider-reported model or route. The ledger therefore never prices a Run
    from this list.
    """
    events = api.get(f"/api/threads/{thread}", token).get("events", [])
    attempts = []
    for event in events:
        data = event.get("data") or {}
        if event.get("kind") != "model.completed" or data.get("run_id") != run_id:
            continue
        usage = data.get("context_usage") or {}
        attempts.append({"step": data.get("step"), "input_tokens": usage.get("input_tokens"),
                         "output_tokens": usage.get("output_tokens"), "context_usage": usage})
    return attempts


def compaction_events(api, token, thread, run_id):
    """Read chronological events past the snapshot's 100-event limit."""
    cursor = 0
    completed = []
    while True:
        # GET /api/events answers a page: {"events": [...], "unconfirmed": [...]} (#770).
        page = api.get(f"/api/events?thread_id={quote(str(thread), safe='')}&after={cursor}", token)
        events = page.get("events") if isinstance(page, dict) else None
        if not isinstance(events, list):
            raise ValueError("invalid Thread event page")
        if not events:
            return completed
        for event in events:
            sequence = event.get("sequence")
            if type(sequence) is not int or sequence <= cursor:
                raise ValueError("Thread events are not ordered")
            cursor = sequence
            data = event.get("data") or {}
            if event.get("kind") == "model.completed" and data.get("run_id") == run_id:
                completed.append({"context_usage": data.get("context_usage")})


def mark_compaction(records, events):
    """Match accepted attempts to Thread events; leave uncertain matches unknown."""
    main = [r for r in records if r.get("purpose") == "main"]
    for record in main:
        record["after_compaction"] = None
    accepted = [r for r in main if r.get("outcome") == "completed"]
    counts = [(event.get("context_usage") or {}).get("compactions") for event in events]
    if len(accepted) != len(counts) or any(type(n) is not int for n in counts):
        return
    previous = 0
    uncertain = False
    completed = iter(counts)
    for record in main:
        if record.get("outcome") != "completed":
            uncertain = True
            continue
        count = next(completed)
        record["after_compaction"] = count > previous if not uncertain and count >= previous else None
        previous = count
        uncertain = False


def live_runs(api, experiment, corpus, planned_runs, repeats, ledger, models, prices, timeout, observations,
              clock=time.monotonic, sleep=time.sleep, binding_check=None, *, execution_seed=None, fixture=None,
              usage_reader=None, auxiliary=None, approve_fixture_tools=False, side_effect_reader=None):
    """Dispatch live Runs only inside the ledger's spend and time ceilings.

    Each Run is reserved at its worst case before dispatch; a refusal stops all
    further dispatch. Every Run, completed or not, stays charged at its full
    reservation as uncertain: Usage Records have no HTTP read endpoint yet, and
    the Thread events omit interrupted and retried attempts, so no observed
    cost may release headroom under the hard ceiling.

    `binding_check(api)` raises GuardRefusal unless the Tenant's Provider
    Credential Binding still has the approved credential and revision. It runs
    before each reservation and again once the claim has admitted the Run.
    Admission pins the binding inside the claim and the revision only grows,
    so passing both reads proves the Run pinned the approved credential; a
    failed second read cancels the Run and stops all further dispatch. A Run
    that applies compaction without a separately approved bounded allowance also
    stops all further dispatch.

    Appends each finished (planned, repeat, observation) to `observations`,
    which the caller owns so that an exception or interrupt cannot lose the
    record of work already dispatched. Returns the (key, reason) of every Run
    that was planned but never dispatched.
    """
    from fixed_task_evaluation import GuardRefusal
    skipped = []
    refusal = None
    schedule = execution_schedule(planned_runs, repeats, execution_seed) if execution_seed is not None else [
        (planned, repeat) for repeat in range(1, repeats + 1) for planned in planned_runs]
    for planned, repeat in schedule:
        if "agent_ref" not in planned:
            continue
        key = f"{planned['task']['id']}/{planned['comparison']['id']}/{planned['arm']}/{repeat}"
        if refusal is not None:
            skipped.append((key, refusal))
            continue
        model = planned["live_model"]
        if binding_check is not None:
            binding_check(api)
        try:
            attempt = ledger.reserve(key, run_worst_case(planned["task"], corpus, models[model], prices[model], auxiliary))
        except GuardRefusal as error:
            refusal = f"not dispatched after refusal: {error}"
            skipped.append((key, refusal))
            continue
        observation = blank_observation()
        stops = []

        def after_claim(bounded, key=key, stops=stops):
            try:
                binding_check(bounded)
            except GuardRefusal as error:
                stops.append(f"Run {key} may have pinned an unapproved credential: {error}")
                raise
        try:
            # A Run's time limit never reaches past the wall-time deadline or the approval's expiry.
            run_task(api, experiment, planned, repeat, planned["agent_ref"],
                     fixture=fixture, usage_reader=usage_reader, timeout=min(timeout, ledger.remaining()),
                     clock=clock, sleep=sleep, observation=observation, approve_fixture_tools=approve_fixture_tools,
                     after_claim=after_claim if binding_check is not None else None,
                     side_effect_reader=side_effect_reader)
            if observation.get("cancellation_failed"):
                stops.append(f"Run {key} may still be active: the evaluator could not cancel it with the subject "
                             "or the Deployment Administrator token")
            if observation["run_id"] and observation.get("thread"):
                try:
                    attempt["provider_work"] = [{k: v for k, v in item.items() if k != "context_usage"}
                                                for item in observed_provider_work(api, experiment.token,
                                                                                   observation["thread"],
                                                                                   observation["run_id"])]
                except Exception as error:  # Informational only; the reservation stays charged.
                    attempt["provider_work_error"] = f"{type(error).__name__}: {error}"
        except BaseException:  # Ctrl-C, SIGTERM and the like: the in-flight Run is counted, never dropped.
            observation["interrupted"] = True
            raise
        finally:
            observations.append((planned, repeat, observation))
            ledger.settle(attempt)
        if stops:
            raise GuardRefusal("; ".join(stops))
    return skipped


def binding_guard(tenant, provider, expected, token=None):
    """A `binding_check` for live_runs: the binding must still name `expected` credential id and revision."""
    from fixed_task_evaluation import GuardRefusal

    def check(api):
        current = api.get(f"/api/tenants/{tenant}/provider-credential-bindings/{provider}", token)
        observed = (current.get("provider_credential_id"), current.get("revision")) if isinstance(current, dict) \
            else None
        if observed != expected:
            raise GuardRefusal(f"the Tenant's {provider} Provider Credential Binding changed from {expected} to "
                               f"{observed} (credential id, revision)")
    return check
