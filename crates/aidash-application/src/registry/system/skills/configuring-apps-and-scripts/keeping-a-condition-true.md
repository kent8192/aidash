# Keeping a condition true

A Task meets its Goal once. When a team needs something to **stay** true ("every invoice has arrived", "the newest revision passes"), compose a Duty. There is no special object for this: you build it from the parts below.

## Parts

| Need                             | Use                                                                                                                               |
| -------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| How often to look                | A Watcher (`every_seconds`, or `cron`), or the event of the source itself (webhook, topic)                                        |
| The check                        | A Script tool that compares by rule, without a model                                                                              |
| What to check, and what was seen | A Collection with one Record per item: what is expected, the state, the tries, when it was last seen, and the evidence            |
| Look again later                 | A Delayed Event (`aidash.events.send_later`)                                                                                      |
| One outstanding item, one work   | A `unique` Collection Rule on the item, and the Router's `key`                                                                    |
| Corrective work                  | The Router's `task` action: the Duty's own Agent or Playbook for a known procedure, the Conductor for a case nobody has described |
| What is outstanding, for people  | A Tenant App or the built-in Collection view on that Collection                                                                   |

## The check has three answers

- **mismatch**: the source was read and differs. Emit one event per item, with the item and the `episode` of its Record. When the item was fine before, or something else is expected of it now, first set the Record to `mismatch` with a new `episode` (the last one plus 1).
- **fine**: the source was read and agrees. Set the Record to `fine`.
- **unavailable**: the source could not be read, or what it returned is too old. This is an error, never "fine". Leave the state and the tries as they are, write the reason in the Record's `error`, and exit with an error if nothing could be read. The next check that reads the source empties `error`.

Compare the exact thing that is expected. A result for an older revision, or an invoice with the same number from another supplier, does not clear an item.

Work that ended well proves nothing about the condition. Only the next check clears an item, so an item that breaks again later is found without anyone asking.

An event can wait a long time for its Router. By then the item may be fine, may be wrong in another way, or its source may not answer. So the Router reads the Record again and starts work only when the Record is still in `mismatch`, in the `episode` of the event, without an `error`. It drops every other event: while the item stays wrong, the next check sends a new one.

## Hand the work over once

A Router answers `{"action": "task", "title": "...", "description": "...", "key": "<item>"}`:

- While work started under that `key` is open, an event with the same `key` goes to it and starts nothing.
- If the event says the same as the last one that work received, it is recorded and wakes no model. So put **no observation time, counter or request id** in the event: keep those on the Record.
- Add `"conductor": {"goal": "..."}` to give this work to the Conductor, which chooses the team. Nobody is asked to approve the start, and the cost counts against the Duty's Budget. Set a Budget on the Duty.
- An event under a `key` whose work just ended waits until the Router has read the result, and an event that work ended without reading comes back to the Router. So the Router may be asked about the same event again: give every write it makes an idempotency key or a Record version.
- Write the Goal as fixed text in the Router. Text that came from the event belongs in `description`, which the Conductor reads as data. The `episode` of the Record may stand in the Goal, since it is a number your own check wrote: the result brings the Goal back, and so tells which episode the work was for.

A Duty whose own target is the Conductor (`"conductor": true` with a `goal`, on `POST /api/threads/{thread}/duties` or `PATCH /api/duties/{id}`) sends all its work there. It has no Agent, so its scripts run in Script Runner. It needs a model for the Conductor: the Tenant's choice, or the Duty's `task_model`.

An app or a Script tool cannot call the Conductor. It sends an event, and a Duty hands the work over.

## The result comes back

When work the Conductor did for the Duty ends, the Duty's Router gets an event with trigger kind `conductor_result`:

```json
{
  "task_id": "...",
  "thread_id": "...",
  "key": "INV-42",
  "goal": "...",
  "status": "completed",
  "result": "...",
  "error": null,
  "truncated": false
}
```

`status` is `completed`, `failed` or `cancelled`. You need no trigger for it. Without a Router the event is only recorded. "Run now" sends none.

## Stop after three tries

Work can end well every time and leave the item broken, and then every check would start it again. Aidash cannot see that, so the Router must count:

1. On `conductor_result`, add its `task_id` to the Record's `tried`, which names the `episode` its Tasks belong to, unless it is there already, the item is fine, or the Goal names an earlier episode. Count a result whose Goal you do not know, since a person may have edited it. Do not start work from this event; the next check decides.
2. On a mismatch with three or more Tasks tried in this episode, start nothing. Tell a person with `aidash.notify`, and write the `episode` you told them about in the Record's `told`, so that you do not tell them at every check.
3. Tries and a notice of another episode count for nothing. So a new episode starts with three tries and can be told again, also when the item stayed wrong and only what is expected of it changed. Nobody has to reset anything.

Keep the Task IDs, not a number. The same result can come twice: a person may redeliver it, or the Router may stop after it wrote the Record. An idempotency key does not help here, because it holds within one run of the script only.

The result of the third piece of work always reaches the Router before a mismatch that was seen while it ran, so no fourth one starts. A result of an earlier episode may still come late or be redelivered. It says nothing about the tries of this one.

`aidash.notify` takes no idempotency key. The Router below tells the person first and marks the Record after, so a script that is interrupted between the two tells them again. The other order could tell nobody.

If the work goes to an Agent or a Playbook, no result event comes. Let that work add its own Task ID to `tried`, under the `episode` of its request, as its first step.

## A Router that does all of this

Register it as a Script tool with the effects `records:read`, `records:write` and `notify`, `replay: "idempotent"`, and name it in the Duty's `router_tool`. An inline Router can only read Records, so it cannot count.

```python
import json
import sys

import aidash

COLLECTION = "expected-items"
GOAL = "The item named in the request matches what is expected, confirmed by reading its source again."
MAX_TRIES = 3


def goal_of(episode: int) -> str:
    return f"{GOAL} (Episode {episode})"


def find(item: str) -> dict:
    page = aidash.data.records.query(
        COLLECTION,
        filter={"condition": {"field": "item", "value_type": "text", "op": "exact", "value": item}},
        limit=1,
    )
    if not page["records"]:
        raise ValueError(f"no Record for {item}")
    return page["records"][0]


def tasks_tried(data: dict) -> list[str]:
    tried = data.get("tried") or {}
    return tried["tasks"] if tried.get("episode") == data["episode"] else []


def decide(event: dict, kind: str) -> dict:
    if kind == "conductor_result":
        if not event["key"]:
            return {"action": "drop"}
        record = find(event["key"])
        data = record["data"]
        tried = tasks_tried(data)
        earlier = event["goal"] in [goal_of(episode) for episode in range(data["episode"])]
        if data["state"] != "fine" and not earlier and event["task_id"] not in tried:
            aidash.data.records.update(
                COLLECTION,
                record["id"],
                record["version"],
                {"tried": {"episode": data["episode"], "tasks": [*tried, event["task_id"]]}},
            )
        return {"action": "act"}
    record = find(event["item"])
    data = record["data"]
    confirmed = data["state"] == "mismatch" and not data.get("error")
    if not confirmed or event["episode"] != data["episode"]:
        return {"action": "drop"}
    if len(tasks_tried(data)) >= MAX_TRIES:
        if data.get("told") != data["episode"]:
            aidash.notify(f"{event['item']} is still wrong", f"{MAX_TRIES} tries did not correct it.")
            aidash.data.records.update(COLLECTION, record["id"], record["version"], {"told": data["episode"]})
        return {"action": "act"}
    return {
        "action": "task",
        "title": f"Correct {event['item']}",
        "description": json.dumps(event),
        "key": event["item"],
        "conductor": {"goal": goal_of(data["episode"])},
    }


def main() -> None:
    payload = json.load(sys.stdin)
    print(json.dumps(decide(payload["event"], payload["trigger"]["kind"])))


if __name__ == "__main__":
    main()
```

The check writes `state`, `episode` and `error`, and only the Router writes `tried` and `told`. Neither has to undo what the other wrote.

## Before you report it ready

Try each of these and say what you saw: an item that never arrives, the same mismatch twice, a source that cannot be read, a correction, a mismatch that is routed only after the correction, the same item broken again, another expected value while the item is still wrong, and a result of the earlier episode redelivered after that.
