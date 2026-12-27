"""Project a Run inspection onto the existing evaluation reports' error field."""


def run_explanation(run):
    """Keep the current wait or the end, never a retry that may have succeeded."""
    causes = run.get("causes") or {}
    cause = causes.get("current_wait") or causes.get("terminal_cause") or {}
    # A completion can carry the explanation in a separately authorized message.
    return cause.get("detail") or cause.get("kind")
