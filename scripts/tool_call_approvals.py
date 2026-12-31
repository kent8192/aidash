"""Tool call approvals as the evaluation and acceptance scripts find and answer them (ADR 0075).

A Run on this Node that calls a Tenant's HTTP or MCP tool without direct permission raises a
capability approval of kind `tool_call` and waits. Its card names the registry `tool` and `version`,
the `operation` and the exact `call` (`{name, arguments}`). The Run's subject is the designated
approver unless the Tenant names another person, so a script holding that subject's token lists
the card and decides it. A Run executing for another Node still asks its Home Node through a
human request, which these helpers never see.
"""
import uuid

PENDING = "/api/capabilities/approvals?state=pending&role=approver"
# The `error.code` of the refusals that stop a call before its tool runs (ADR 0258).
# test_fixed_task_evaluation.py checks them against the Rust definitions.
UNOFFERED = ("tool_not_bound", "tool_not_for_this_run", "core_capability_off", "plugin_tool_not_pinned",
             "capability_not_loaded")
UNAPPROVED = ("outside_connection_scope", "connection_revoked", "consent_pending", "consent_denied",
              "consent_for_another_call", "consent_decider_left", "advance_consent_ended")
ERRORED = ("rejected", "failed", "uncertain")


def outcome(result):
    """`(data, error message, refusal code)` of a stored Tool result.

    The refusal code is set only for `rejected`, the one status that proves nothing ran.
    """
    if not isinstance(result, dict):
        return None, None, None
    status, error = result.get("status"), result.get("error")
    if status in ("done", "waiting"):
        return result.get("data"), None, None
    if status not in ERRORED or not isinstance(error, dict):
        return None, None, None
    code = error.get("code")
    return None, error.get("message") or code, code if status == "rejected" else None


def pending(get, run_id=None):
    """The pending Tool call approval cards addressed to the caller, of one Run when `run_id` is given.

    `get(path)` returns the decoded JSON of a GET. The list is paged by `next_cursor`.
    """
    cards, path = [], PENDING
    while True:
        page = get(path)
        cards += [card for card in page["items"]
                  if card["kind"] == "tool_call" and (run_id is None or card["run_id"] == run_id)]
        if page.get("next_cursor") is None:
            return cards
        path = f"{PENDING}&cursor={page['next_cursor']}"


def call_name(card):
    """The name of the tool call a card asks about (the Agent's alias for the tool), else None."""
    call = card.get("call")
    return call.get("name") if isinstance(call, dict) else None


def decide(post, card, approved):
    """Allow the card's exact call once, or deny it. `post(path, body)` sends a POST."""
    post(f"/api/capabilities/approvals/{card['id']}/decide", {
        "idempotency_key": str(uuid.uuid4()), "expected_revision": card["revision"],
        "choice": "allow_once" if approved else "deny"})
