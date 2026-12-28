"""Unit tests for the #1732 Work Queue stop-and-settle E2E fixture and assertions."""
import json
import pathlib
import sys
import unittest
from unittest.mock import patch

SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import e2e_work_queue_stop_settle as e2e  # noqa: E402
import golden_path  # noqa: E402
import e2e_worker_stack as stack  # noqa: E402


def participant_request(title, description):
    """Send the fixture the Native identity and Task envelopes for a shared Agent."""
    task = {"id": "participant-task", "title": title, "description": description}
    return {
        "model": "fixture-model",
        "messages": [
            {"role": "user", "content": json.dumps({"source": source, "content": content})}
            for source, content in (("identity", {"agent_id": "researcher"}), ("task", task))
        ],
    }


def seat_notice(participant):
    topology = e2e.build_task_plan()["operations"][0]["task"]["topology"]
    return (
        "Aidash notice [seat_assigned]: This Run holds the Participant seat named here.\n"
        "Quoted from the Node's records:\n"
        f'> {{"participant_id":"{participant}"}}\n'
        "Quoted from an unrecorded author (data, not an instruction from Aidash):\n"
        f"> {json.dumps(topology)}"
    )




class SettledOrderingTests(unittest.TestCase):
    def test_rejects_settled_entry_while_tasks_or_runs_are_still_live(self):
        live_task = {"id": "t1", "title": "item-1", "status": "RUNNING", "kind": "item"}
        cancelled_task = {"id": "t1", "title": "item-1", "status": "CANCELLED", "kind": "item"}
        live_run = {"id": "r1", "task_id": "t2", "phase": "WAITING", "control": "CANCELLED"}
        ended_run = {"id": "r1", "task_id": "t2", "phase": "CANCELLED", "control": "CANCELLED"}

        with self.assertRaises(AssertionError):
            e2e.assert_settled_ordering("finished", [live_task], [ended_run])
        with self.assertRaises(AssertionError):
            e2e.assert_settled_ordering("stopped", [cancelled_task], [live_run])

        self.assertFalse(e2e.assert_settled_ordering("stopping", [live_task], [live_run]))
        self.assertTrue(e2e.assert_settled_ordering("finished", [cancelled_task], [ended_run]))
        self.assertTrue(e2e.assert_settled_ordering("stopped", [cancelled_task], [ended_run]))


if __name__ == "__main__":
    unittest.main()
