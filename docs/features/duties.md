# Duties

A **Duty** is a standing responsibility a Node carries out for a person
([ADR 0142](../adr/0142-a-duty-acts-only-for-its-requester-and-an-event-is-input-never-a-requester.md),
[#1011](https://github.com/kent8192/aidash/issues/1011)). It has a mission, a
procedure, Duty Triggers and its own Thread. One Agent, one Playbook or the
Conductor carries it out ([below](#handing-work-to-the-conductor)). A Duty
absorbs the Schedules of #557: a time trigger is one kind of Duty Trigger.

A Duty has no authority of its own. It always acts as one person, its
**Requester**: every Run it starts has the Requester at the root of its
delegation chain, so their Approval Mode, Approval Rules, Plan Connections and
MCP OAuth Connections apply exactly as for a Run they start by hand (ADR 0134).
A Duty whose Requester leaves stops until a named successor takes it over.

## Setting one up

A person sets up a Duty in a Thread's **Duties** tab, or through
`POST /api/threads/{thread}/duties`. It needs `thread.read`,
`duty.create` and `task.create` on the Thread; members hold all three by
default.

```json
{
  "title": "Daily report",
  "mission": "Summarize yesterday's merged pull requests.",
  "procedure": "1. Read every merged pull request.\n2. Group them by area.",
  "agent": { "id": "reporter", "version": "1.0.0" },
  "trigger": {
    "kind": "cron",
    "expression": "0 9 * * 1-5",
    "time_zone": "Asia/Tokyo"
  },
  "approval_mode": "dont_ask",
  "max_lateness_seconds": 3600,
  "pause_after_failures": 3
}
```

- `mission` is what every Task the Duty starts is asked. `procedure` is the
  checklist its Agent follows on every Task.
- `trigger` is the time trigger, if the Duty has one: a five-field cron
  expression (minute, hour, day of month, month, day of week, where Sunday is
  0 or 7) in an IANA time zone, or `{"kind":"interval","every_seconds":N}`
  counted from registration or resume. There is no minimum interval and no
  count limit (#1012): a Budget, not a count, bounds what a Duty spends. On
  Cloud a Tier may cap how many Duties a Tenant has. A small hidden jitter
  delays each tick by up to 30 seconds. A time a daylight-saving change skips
  runs once at the first instant after the gap; a repeated time runs once.
  An edit removes the time trigger with `{"kind":"none"}`.
- `approval_mode` is the mode of the Duty's Runs, within what the Tenant's
  policy lets the Requester use. Without it, their own default applies.
- `pause_after_failures` is how many failed Tasks in a row pause the Duty: 3
  by default, 0 never pauses it.
- A Duty names exactly one target: `agent`, `playbook` or `"conductor": true`.
  An edit that names one replaces the one it had.
- The Agent version is pinned. The Duty's page shows when a newer version
  exists; the Requester moves it with an edit.

The Requester edits, pauses, resumes, deletes or runs a Duty now from the
Duties tab or **Settings → Duties** ("my Duties"). "Run now" starts an
ordinary Run as the person who clicked it, in their own Approval Mode, and
records it in the history. Deleting a Duty removes the Budgets that target
it, so deleting one whose Budget someone else set needs `budget.manage`.
Deleting it also cancels its Router and Watcher Tasks that have not finished.

A Duty runs on its Requester's Mapping credential, whichever credential
set it up, so an API token may expire without stopping it; disabling the
Mapping stops it.

## The Duty's Thread

Registering a Duty opens a **registration Thread** on the same Node as the
originating Thread, in the Node's default Scratch Space. Its first message
contains the title and mission. The Duty's `thread_id` identifies this Thread
for access and history. Its `origin_thread_id` records the Thread from which
the Requester set it up, where Agent tools can still list and change it.

Each invocation opens a **new Card** with its own conducted Thread and Root
Task ([ADR 0173](../adr/0173-a-thread-is-one-request-with-one-root-task-a-life-and-a-card.md),
[ADR 0176](../adr/0176-saved-topologies-replace-the-agent-target-and-the-cluster.md)).
The registration Thread can have an empty Task list while work is running.

### Finding the Task and its Agent

1. For an event, find its row in `GET /api/duties/{id}/events`. A `started`
   row gives the new Root Task's `task_id`. A `delivered` row points to
   existing work. For a scheduled start, use the tick's `task_id` in
   `GET /api/duties/{id}`. **Run now** (`POST /api/duties/{id}/run-now`)
   returns both the Root Task's `task_id` and the Card's `thread_id` directly.
2. Call `GET /api/tasks/{task_id}/executions`. Each visible Run in `items`
   gives the Task's `thread_id`. Follow `next_cursor` with `?cursor=…` while
   present, even on a short page. For a Root Task, open
   `GET /api/threads/{thread_id}` and match its ID in `tasks`.
3. For a single-Agent Duty, the Root Run is the Conductor. While it waits
   for the team, follow the member Task IDs in `recovery.team_tasks` when
   present. The same executions endpoint gives each member's Run and
   Thread. The Agent returns its answer to the Conductor with `work_return`.

## Other Duty Triggers

Besides its time trigger, a Duty wakes on the triggers its Requester adds with
`POST /api/duties/{id}/triggers`:

- `{"kind":"webhook"}` returns a URL under `/hooks/duties/{trigger}` and its
  signing secret, shown only in that response. A request is accepted only when
  `X-Hub-Signature-256` (as GitHub sends it) or `X-Aidash-Signature` carries
  `sha256=<hex HMAC-SHA256 of the body>`; an unknown trigger and a wrong
  signature are refused alike with 404. The body, at most 256 KiB of JSON or
  UTF-8 text, is the event. The Secret Store encrypts one random signing
  secret per trigger. A Requester uses `POST /api/duties/{id}/triggers/{trigger}/replace-secret`
  to replace that trigger's signing secret at the same URL. The response shows
  the new secret once. Existing webhook triggers need this replacement after
  upgrading. Self-hosted verifies in the encrypted PostgreSQL Secret Store.
  Cloud and Dedicated verify through the Tenant Secret broker and return a
  retryable 503 if it is unavailable. A trigger takes each delivery once: for seven days the same body, or the same
  `X-GitHub-Delivery`, `X-Aidash-Delivery` or `X-Request-Id`, is answered 200
  with the first delivery's receipt and starts nothing. The delivery id is
  not signed, so the body decides: a sender whose events can repeat their
  body word for word must vary it, for example with an id or a timestamp. An
  event that could not be taken for now (a database outage, a policy change
  racing the start) is answered 503 and recorded nowhere, so the sender can
  send it again.
- `{"kind":"duty_completed","source_duty_id":…}` wakes the Duty whenever a
  Task of that other Duty ends; the event names the Duty, the Task and its
  status.
- `{"kind":"node_event"}` takes events another Node sends (#1013). The
  response names the Duty's Node (`node_id`); the Requester gives that and
  the trigger's id to whoever should send. Every sender needs the Tenant's
  trust in its Node: within the Tenant, the policy lets its subject use the
  Duty's Node (`node.use`); from another Tenant, this Tenant's administrator
  registered the Node (and a Peer Mapping when it sends as a named subject).
  `"from_node":"aidash://…"` admits that Node alone and takes its events.
  An open trigger takes only a sender of the same Tenant whose subject may
  read the Duty, and never another Tenant's Node: name the partner's Node
  with `from_node` to take its events. The event is recorded as
  `{"from_node": <the sending Node>, "data": <what it sent>}`, at most 256 KiB;
  the sending Node is the one its Federation token proved, never a field of
  the body. An unknown trigger, one of another Node and one that names another
  sender are refused alike with 404.

- `{"kind":"topic","node":"<node-name>","topic":"<topic>","while_busy":"skip|all|latest_per_key","allow_own_events":false}`
  subscribes to events emitted on a Node's topic (#1656, ADR 0214). Both setup
  and delivery verify the Requester holds `node.read` on that Node; if revoked
  before delivery, the row becomes `failed` and its payload stays hidden until
  redelivery succeeds.

Every event is recorded durably as `pending` in `duty_events` (absorbing the
earlier `duty_pending_events` outbox, ordered per Duty by monotonic `seq`)
before decision:

- **`while_busy`**: Triggers and Watchers default to `skip` (skipping new work
  with `overlap` when a Task is open, or with the halt/budget reason). `all`
  keeps events `pending` in `seq` order while the Duty is busy, halted,
  stopped, or over its Budget (even before handing to a Router), and processes
  them in order once the Duty can run again. A waiting `all` or
  `latest_per_key` event never holds back a `skip` event behind it: that one
  is still skipped at once with its reason (a Duty with a Router excepted,
  which takes every event in order). `latest_per_key` (accepted **only**
  on `topic` Triggers) behaves like `all` for waiting and coalesces older
  `pending` events with the same `key` to `superseded` at head and before the
  Router. Time triggers retain their existing `duty_ticks` overlap and catch-up
  behavior.
- **Delayed Events**: `event_emit` with RFC 3339 `deliver_at` and non-empty
  `key` upserts a Delayed Event in `duty_delayed_events` on
  `(tenant, node, topic, key)` (cancellable via `event_cancel`). On the 15 s
  scheduler pass, each due row fans out once into matching `topic` Triggers in
  `duty_events` as a `delayed` event and counts toward the 8-hop chain depth
  (eight hops run; the ninth event is recorded as skipped with the reason
  "chain too deep"). The first copy takes the place of the pending row; when
  the further copies would exceed the Tenant's `retained_bytes`, none is
  written and the event stays pending for a later pass.
- **Bookings & decision order**: an open booking claims a matching `pending`
  event out of order (after passing `node.read` for `topic`/`delayed`). All
  other rules decide strictly at the head (`seq` ASC): halted -> Router (one at
  a time) -> busy -> Budget -> Task start. A deleted trigger becomes `skipped`
  (`"the trigger was removed"`).
- **Retries & redelivery**: pre-Task transient errors increment `attempts` and
  back off exponentially (`1 s` to `300 s`, no attempt cap). A started Task that
  ends `Failed` marks its event `failed`; `Cancelled` leaves `started`. The
  Requester or a holder of `duty.administer` can replay any non-`pending`,
  non-`routing` event (except events skipped at the chain-depth limit or
  discarded with a `null` payload at the storage limit) via
  `POST /api/duties/{id}/events/{event}/redeliver`.
- **Storage accounting**: `payload_bytes` on `duty_events` and
  `duty_delayed_events` counts toward Tenant `retained_bytes` limits alongside
  `core_quotas.used_bytes + reserved_bytes` without charging `core_quotas`
  (known gap: regular file writes do not yet include stored event bytes in
  their quota projection).

An event is input, never a requester (ADR 0142), whoever sends it: another
Tenant's event cannot command the Agent, change the Requester or grant
authority. It goes to the Task that booked it, if one did; otherwise to the
Duty's Router, if it has one (below). When an event starts work directly, the
new Card's Root Task carries the mission, the event inside
`<event trust="data">` and the procedure. The event never directs the Agent.
`GET /api/duties/{id}` reports `waiting_count` and `oldest_waiting_at`, and
`GET /api/duties/{id}/events` (with optional `before_seq` cursor pagination)
lists `pending`, `superseded`, `filtered`, `started`, `delivered`, `skipped`,
`failed`, `routing`, `dropped` and `acted` rows (redacting `payload` to `null`
until `node.read` passes for `topic` / `delayed`). Events are data of the
Duty's Thread and go with the Duty.

## Router and Watcher scripts

A Duty may carry two scripts, deterministic Python or shell that runs without
a model, so cheap filtering never wakes one (#1011):

```json
{
  "router": { "language": "python", "source": "import json, sys\n..." },
  "watcher": {
    "script": { "language": "shell", "source": "curl -s …" },
    "every_seconds": 300
  }
}
```

A script's source is at most 64 KiB without NUL. The create body takes both;
an edit replaces one or removes it with `{"kind":"none"}`. Every saved version
is kept with its author and time and the Duty's page lists them. A script
needs no approval of its own (ADR 0142): it runs only when `code_interpreter`
(Python) or `shell` is approved in the Catalog for the Duty's Node and bound
to the Duty's Agent; otherwise its Task fails with that reason and the event
records it.

A script invocation opens its own Card. The Entry Point Task runs the script
for the Requester in an Execution Pod. Egress, External services, cancel and
purge apply as for any Run. The harness writes the script and its stdin into
the Scratch Space and runs it through the bound tool without calling a model.
The script's stdout is the Task's result. Script Tasks are not ticks: they never
count as an overlap, toward `pause_after_failures` or for `duty_completed`
triggers.

- **Router.** Every event no Task booked goes to the Router instead of the
  default, and is recorded as `routing` until it decides. It reads on stdin
  `{"event": …, "trigger": {"id", "kind"}, "open_tasks": [{"task_id", "title"}]}`
  and prints one JSON object:
  - `{"action":"drop"}`: the event is `dropped`;
  - `{"action":"act"}`: the script did the work itself, `acted`;
  - `{"action":"task","title":"…","description":"…","key":"…","conductor":{"goal":"…"}}`,
    where `key` and `conductor` are optional: a new Card opens for the model
    Task. Its Root Task keeps the Duty's own title. The Router's title and
    description reach the Agent only inside the event data because a Router
    often copies event text into them. `key` and `conductor` are described
    [below](#handing-work-to-the-conductor);
  - `{"action":"deliver","task_id":"…","input":"…"}`: the event goes to that
    open Task of the Duty as a booked event does, with the Router's `input`
    beside its payload, and wakes its Run.

  Anything else fails the event with a short reason. The event's `router`
  field records the decision.

- **Watcher.** Every `every_seconds` (one minute to one year), independent of
  the time trigger, the Watcher runs; it is skipped while its previous run is
  open. It prints a JSON array of event objects, each delivered as a webhook's
  is, with trigger kind `watcher` (to the Router if there is one). A run keeps
  32 events of at most 256 KiB each; the rest are dropped, with one `dropped`
  event saying how many.

## Handing work to the Conductor

A Duty may hand its work to the Conductor instead of naming an Agent or a
Playbook ([ADR 0263](../adr/0263-a-duty-may-hand-work-to-the-conductor.md)):

```json
{
  "title": "Shelf check",
  "mission": "Keep every shelf stocked.",
  "goal": "Every shelf named in the request is full, confirmed by a new count.",
  "conductor": true,
  "trigger": { "kind": "interval", "every_seconds": 86400 }
}
```

- `goal` is required and is the same text for every Task. The Task's description
  is the mission, the event inside `<event trust="data">` and the procedure.
- The Conductor's Run starts at once and chooses the team. Nobody approves the
  start. The Duty's Approval Mode and its Requester's authority apply to the team
  as to any Run of the Duty, and the cost counts against the Duty's Budget with
  no cap of its own.
- It runs on the Tenant's model for the Conductor, else on the Duty's
  `task_model`. A Duty with neither is refused.
- Its Router and Watcher run in Script Runner, because such a Duty has no Agent.

**From a Router.** Whatever target the Duty names, its Router may hand one piece
of work over with `"conductor": {"goal": "…"}` in its `task` action. The Goal is
the Router's own text; text from the event belongs in `description`.

**One piece of work per key.** A `task` action may carry a `key` of at most 256
bytes. While a Task the Router started under that key is open, no second one
starts:

| The event                                    | Recorded as                                                           |
| -------------------------------------------- | --------------------------------------------------------------------- |
| has the payload the open Task last received  | `skipped`, "the open Thread with this key already has the same event" |
| has another payload                          | `delivered` to the open Task, whose Run it wakes                      |
| finds the Task open but no Run working on it | `failed`, with the Task named                                         |

The comparison covers the whole payload, so a sender leaves out observation times
and counters. The events of a paused Duty, or of one over its Budget, wait or are
skipped before the Router runs, as for any trigger. Once the Router has decided, a
delivery goes through all the same, because the work it belongs to is already
running.

A key is free again only when the Router has read how the work under it ended:
the result is routed before any other waiting event, and until then an event with
the key goes back to waiting. An event that was delivered to work which ended
without reading it goes back to waiting too. The Router is then asked about it
again, so what a Router writes must be safe to repeat.

**The result.** When work the Conductor did for the Duty ends, the Duty receives
an event with source `conductor_result`: `task_id`, `thread_id`, `key`, `goal`,
`status` (`completed`, `failed` or `cancelled`), `result`, `error` and
`truncated`, which says that `result` or `error` was cut to 16,000 characters. It
needs no trigger, waits while the Duty is paused, and counts as one more step in
the chain of causes, so work that starts work from its own result stops at the
eighth step. Only a Router acts on it. Without one, the event is recorded as
`skipped`, because starting the Duty's work for it would never end. "Run now"
sends none: its Thread belongs to the person who clicked. The content of a result,
and what the Router made of it, is shown only to someone who may read the Thread
the Conductor worked in. The Router gets it only while the Duty's Requester may
read that Thread; otherwise the event is recorded as `failed`.

A Run that such an event wakes reads it at its next wait. If the Requester lost
the Thread by then, the Run learns only that a result came: without what it says
and without what the Router made of it. The event ends as `failed`.

A result says how the work ended, not whether a condition holds. The built-in
Skill `aidash.configuring-apps-and-scripts`, chapter `keeping-a-condition-true.md`,
shows how to compose a check, the correction and a stop after three tries.

A Run books the next event of a trigger of its root person's Duty by calling
`task_wait` with `on_trigger`. It sleeps until the event comes, for up to
30 days, and the event then wakes it: the wait's result carries the event as
`{"kind":"duty_event", …, "payload": …}`, data like every tool result (and the
Router's `input` when a Router delivered it). A Run
that arrived through Federation books none.

## Duties in a Topology

A team may work with Duties, listed in `duties` of its Topology
([ADR 0275](../adr/0275-a-topology-may-hold-duties.md)). A Task of a Task Plan
and of a Playbook hold them the same way:

```json
"duties": [
  {
    "kind": "seat",
    "id": "hourly-count",
    "why": "The shelf changes while the team works.",
    "duty": {
      "title": "Hourly count",
      "mission": "Count the shelf and report what is missing.",
      "agent": { "id": "counter", "version": "1.0.0" },
      "triggers": [
        { "kind": "interval", "every_seconds": 3600, "instruction": "Every hour." }
      ]
    }
  },
  {
    "kind": "standing",
    "id": "supplier-mail",
    "why": "The supplier answers by mail.",
    "duty": "0198c1a4-5b7e-7c3a-9d20-3f1f6a1b2c4d",
    "wait": {
      "condition": "The supplier confirms the delivery.",
      "matches": { "state": "confirmed" }
    },
    "send_result": true
  }
]
```

- A **`seat`** is written as a [Duty template](#duty-templates). Aidash creates
  the Duty when the document is applied, as the person the Thread works for. It
  wakes by time or by its Watcher; any other trigger is refused. `model` names
  the model for an Agent that has none.
- A **`standing`** Duty already exists, belongs to that person and is active. A
  Playbook may leave `duty` out and say in `description` what it must do. The
  person who starts a Thread with the Playbook chooses it in the form, or with
  `standing_duties` in `POST /api/threads`:
  `{"<playbook id>": {"<task id>/<duty id>": "<Duty id>"}}`. In these two ids,
  write `~` as `~0` and `/` as `~1`, as in a JSON Pointer.
- **`wait`** names an event the Conductor needs before it can go on: `condition`
  in words, and `matches` with exact values of payload fields (`{}` takes any
  event). The event wakes the Conductor. Its Card cannot finish while the event
  is outstanding; the Conductor stops waiting by removing `wait` or the Duty. A
  `wait` written again later asks for a new event.
- **`send_result`** sends the standing Duty an event with source `thread_result`
  when the team's Task ends. Its payload has the fields of `conductor_result`,
  and it goes to the Router or, without one, starts the Duty's work. A Duty
  receives no result of a Task it started itself. A result that the team reached
  before the document changed or the Card got its next request is still sent.

The person approves such a document as they approve `duty_create`. A Duty Seat
starts nothing more once the document drops it, the team stops or the Root Task
ends. The scheduler ends it at its next pass: its status becomes `ended`,
waiting events are recorded as `skipped`, and its open work is cancelled. Its
settings and history stay, and nobody can resume, edit or take it over. A changed
`why` or `wait` keeps the same Duty; a changed `duty` or `model` ends it and
creates another.

## Duty templates

A **Duty template** is a ready-made Duty in the Marketplace, such as a GitHub
CI duty or Gmail triage (#1011 D4). It is a package of kind `duty_template`,
browsed, read and shared like any other package (see
[Tenant Marketplace operations](../operations/marketplace-authorization.md#duty-templates)).
A template carries:

- the title, mission and procedure of the Duty it becomes;
- its Router and Watcher, if it has them, with the same shape and limits as a
  Duty's;
- the Duty Triggers it expects, each with a short instruction: a time trigger
  (`cron` or `interval`), `webhook`, `duty_completed` and `node_event`, at
  most one of each;
- the Agent it suggests, by id and version, if its publisher chose to, or that
  the Conductor carries it out.

It never carries a secret, a trigger secret, a Requester, a credential or an
id of the Tenant it came from. Every part of it refuses fields it does not
know, so one that names a secret is refused rather than silently stripped,
and its text, scripts and instructions are refused when they hold something
that looks like a credential: an Aidash Subject Credential, a GitHub, GitLab,
Slack, Anthropic, OpenRouter, OpenAI, AWS or Google API key, or a private key
block. A Watcher reaches an outside service through the Scratch Space's
External services, whose proxy adds the credential (ADR 0137), so a script
never needs one written in it. The same checks run when a template is
published and when it is installed, whichever Tenant published it.

**Installing** a template from a Thread,
`POST /api/marketplace/packages/{key}/duty` with the reviewed `digest`, the
`thread_id` and an `idempotency_key`, sets up a Duty whose Requester is the
person who installs it, as for any Duty they set up from that Thread: the Duty
opens a registration Thread in that Node's default Scratch Space. It needs
`marketplace.read` and `marketplace.install` on the package and
`thread.read`, `duty.create` and `task.create` on the Thread. The
person picks the Agent (`agent`); without one, the suggested Agent staffs it,
which the Node must have approved like any Agent a Duty names, or the Conductor
does when the template says so. The Duty gets
the template's mission, procedure, scripts and time trigger, the Requester's
own default Approval Mode, the default lateness and a pause after 3 failures.
Its scripts need no approval of their own (ADR 0142): shell or Python must be
approved for the Node, as for any Router or Watcher. The template's other
triggers come back as `triggers_to_create`, each with its instruction, for the
person to create with `POST /api/duties/{id}/triggers`; a webhook's secret is
shown only then, to them. A retried install with the same key returns the
same Duty. A template is never installed as a Registry copy.

**Publishing** one of their Duties, `POST /api/duties/{id}/template`, is the
Requester's alone and needs `marketplace.publish`. The template is the Duty's
title, mission, procedure, scripts and time trigger, the kinds of its other
triggers with the instruction the publisher writes for each, and its Agent
when `suggest_agent` is true (the default). `GET /api/duties/{id}/template`
shows it first, with empty instructions. The body names the package
(`package_id`), a semantic `version`, the `author` and an optional
`description`; a version is immutable, and the new one is shared with the
publisher's Tenant until they share it further.

**Updates.** A Duty installed from a template records the template version
(`template`: key, Node, owner Tenant, package and version). When a later
version of the same package of the same publisher is readable and installable
by the viewer, the Duty's page offers it as `template_update`; nothing applies
it by itself. Its Requester applies it with
`POST /api/duties/{id}/template-update` (`key`, `digest`): the template's
mission, procedure and scripts replace the Duty's, and its title, Agent and
triggers stay as the Requester set them.

## Ticks

Every replica looks for Duties whose time trigger is due every
`[duties] poll_seconds` (15 by default). It claims due Duties with
`FOR UPDATE SKIP LOCKED` in the Requester's own transaction, starts the Task,
records the tick and moves the next time on, all in one transaction; a
scheduled time starts at most one Task.

| Tick                                                       | Recorded as                                                                            |
| ---------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| The Task started                                           | `started`, then `completed`, `failed` or `cancelled` with its Task                     |
| The previous tick's Task is unfinished                     | `skipped (overlap)`; a Router decides only about events, not ticks                     |
| Aidash was down past the maximum lateness                  | `skipped (late)`; earlier missed ticks fold into the latest one, which runs once, late |
| The usage gate refused the Run                             | `skipped (limit: <code>)`                                                              |
| Any other refusal, such as `COMPACTION_DECIDER_UNAPPROVED` | `failed` with the reason; never retried silently                                       |
| A transient error, such as a database outage               | nothing; the next pass tries the tick again                                            |

After `pause_after_failures` failed Tasks in a row the Duty pauses itself. It
stops when its Requester leaves the Tenant or loses access, when its Agent
version can no longer be started, when its registration Thread is deleted
and when the Tenant is deleted (a restore leaves it stopped). After deletion
of the registration Thread, the Requester's next edit or resume opens a new
one. The bell shows a **Duty stopped** notice to the Requester,
and to holders of `duty.administer` for a Duty waiting for a successor. A
Duty's Task completion appears in the bell without a toast; a failure also
toasts.

Only the Requester resumes a Duty. A holder of `duty.administer` may pause and
delete anyone's Duties and name a successor for one whose Requester left; it
runs again only when the successor resumes it, and they become its Requester.
Open work keeps acting for the former Requester and gets no further event; a
Router that was still deciding is asked again for the successor.
The Duty's own Thread becomes theirs too, and the departed Requester's Runs
lose the trigger events they booked.

## Agents

The core capability `duties` (`core.duties@1`) is on by default; an Agent
definition removes its tools with `remove_default`. `duty_create`,
`duty_update` and `duty_delete` (which also pauses; it deletes no Duty a
Budget targets, since Agents never remove a Budget) are Tool call approvals of
the person at the root of the Run's chain, decided by their Approval Mode and
Approval Rules; `duty_list` needs none. A Duty an Agent sets up acts as that
person and records the Run's Thread as its origin. A Run a Duty started may set up
Duties too (#1012): only the root person's authority and Budget bound what a
chain creates. A Run that arrived through Federation and a Run whose chain
starts at no person cannot set up or change Duties. A retried tool call
returns the Duty its first call set up.

A Duty an Agent sets up records the Task whose Run set it up, so the
[org chart](org-chart.md) shows the flow that made it, and stopping that flow
pauses it; only its Requester resumes it. A Duty may be staffed with a
generated agent only by the person whose request generated it, and the agent
stays live while such a Duty names it (see [generation](../generation.md)).

`duty_notify` sends an event to a `node_event` trigger on another Node, given
the Node and the trigger's id (#1013). It is a Tool call approval of the
person at the root of the Run's chain, like `duty_create`. It sends from the
Run's Node: to a Node of the same Tenant as that person, whom the Tenant's
policy judges there, and to a Node of another Tenant as the Node, which that
Tenant must have registered. A Run that arrived through Federation sends
none. To a Node of the same Tenant it also sends the Run's Duty cause and hop
depth, so the receiving trigger applies the same loop guard as `event_emit`:
no events from the Duty's own Tasks unless `allow_own_events`, recorded as
skipped with the reason "caused by the Duty's own Task", and no event past
depth 8. An event to another Tenant carries no cause, so a loop across Tenants
is bounded only by each Duty's Budget.

If `node_id` names the Run's own Node, `duty_notify` rejects the call before
sending an event. The Agent receives `duty_notify_same_node` with
`may_have_run: false`. The address includes the Deployment, so a Node with
the same name in another Deployment is a different destination.

`event_emit` and `event_cancel` (under `core.duties@1`, bound explicitly like
`duty_notify`) emit durable `topic` or `delayed` events inside the Tenant after
verifying `node.use` on the target Node (#1656). Calls keep `replay_safe = false`
(`ToolEffect::Unsafe`) so interrupted uncompleted calls pause as `UNCERTAIN`
rather than overwriting, resurrecting, or cancelling a newer delayed timer (completed
calls keep their cached tool result, and immediate deliveries still deduplicate
by `event_id` per subscriber). Calls preserve originating Duty causality and hop
depth across `task_delegate` and Conductor team delegation, ignore the Duty's own
events unless opted in on a `topic` trigger (`allow_own_events`), and stop
self-loops and chains at depth 8 (eight hops run; the ninth event is recorded as
skipped with the reason "chain too deep").

## Duties and other Nodes

A Duty never runs on another Tenant's Node (ADR 0142). A partner that should
do standing work for us sets up its own Duty with a `node_event` trigger, and
our Agents send it events with `duty_notify`; the partner's Duty acts only
for its own Requester.

A Task a Duty starts may hand work to other Nodes through Remote Grants like
any other Task, and a Run on another Node that a Remote Grant started may hand
it on again (#654): every hop is granted from the Task's Home Node. While the
Task is open, its Remote Grants stay live however long their Runs sleep, for
example on an approval, CI or a child Task; they end with the Task (see
[Remote Grants that sleep and hand work on](../protocol.md#remote-grants-that-sleep-and-hand-work-on)).
