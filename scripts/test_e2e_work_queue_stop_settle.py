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


class ReleaseWorkerStackTests(unittest.TestCase):
    def test_default_clears_inherited_ci_setting_and_override_is_distinct(self):
        env = {"RUST_MIN_STACK": "8388608"}
        stack.StackFixture(None).environment(env)
        self.assertNotIn("RUST_MIN_STACK", env)
        self.assertEqual(env["TOKIO_WORKER_THREADS"], "2")
        stack.StackFixture(stack.OVERRIDE).environment(env)
        self.assertEqual(env["RUST_MIN_STACK"], "33554432")

    def test_linux_override_requires_two_large_anonymous_allocations(self):
        rows = (
            "01000000-01800000 rw-p 00000000 00:00 0\n"
            "03000000-05000000 rw-p 00000000 00:01 123 /fixture\n"
            "06000000-08000000 rw-p 00000000 00:00 0\n"
        )
        self.assertEqual(stack.stack_allocations(rows, stack.OVERRIDE), 1)
        rows += "09000000-0b001000 rw-p 00000000 00:00 0\n"
        self.assertEqual(stack.stack_allocations(rows, stack.OVERRIDE), 2)

    def test_linux_merged_guard_vma_measures_individual_thread_stacks(self):
        # Ubuntu 26.04 (Linux 6.13+ / glibc 2.42+) uses MADV_GUARD_INSTALL, merging
        # two 8 MiB worker stacks and a 2 MiB thread into one ~18.188 MiB rw-p VMA.
        merged_8m = "ffff88533000-ffff89763000 rw-p 00000000 00:00 0\n"
        sps_8m = [0xFFFF887408A0, 0xFFFF88F508A0, 0xFFFF89760870]
        self.assertEqual(stack.stack_allocations(merged_8m, 8 * 1024 * 1024), 0)
        self.assertEqual(stack.stack_allocations(merged_8m, 8 * 1024 * 1024, sps_8m), 2)
        # 8 MiB stacks must never pass the 32 MiB override check.
        self.assertEqual(stack.stack_allocations(merged_8m, stack.OVERRIDE, sps_8m), 0)
        # If the 2 MiB thread below exited and left its cached stack in the VMA,
        # the two 8 MiB workers still verify while 32 MiB still fails.
        sps_8m_after_exit = [0xFFFF88F508A0, 0xFFFF89760870]
        self.assertEqual(stack.stack_allocations(merged_8m, 8 * 1024 * 1024, sps_8m_after_exit), 2)
        self.assertEqual(stack.stack_allocations(merged_8m, stack.OVERRIDE, sps_8m_after_exit), 0)
        # Two merged 32 MiB override stacks pass the 32 MiB check and fail 8 MiB.
        merged_32m = "ffff77fe0000-ffff7c000000 rw-p 00000000 00:00 0\n"
        sps_32m = [0xFFFF79FED8A0, 0xFFFF7BFFD8A0]
        self.assertEqual(stack.stack_allocations(merged_32m, stack.OVERRIDE, sps_32m), 2)
        self.assertEqual(stack.stack_allocations(merged_32m, 8 * 1024 * 1024, sps_32m), 0)

    def test_delegation_uses_created_child_and_waits_for_its_completion(self):
        fixture = stack.StackFixture(None)
        fixture.node_a = "aidash://fixture"
        context = {"identity": {"agent_id": "coordinator"}, "thread": {"tasks": []}}
        history = [{"call": {"name": "task_create"}, "result": {"id": "child"}}]
        with patch.object(golden_path, "native_run_context", return_value=(context, history)):
            def reply():
                return fixture.infer({})["choices"][0]["message"]

            delegate = reply()["tool_calls"][0]["function"]
            self.assertEqual(delegate["name"], "task_delegate")
            self.assertEqual(json.loads(delegate["arguments"])["task_id"], "child")
            history.append({"call": {"name": "task_delegate"}, "result": {}})
            self.assertEqual(reply()["tool_calls"][0]["function"]["name"], "task_wait")
            context["thread"]["tasks"].append({"id": "child", "status": "COMPLETED"})
            self.assertNotIn("tool_calls", reply())

    def test_coordinator_loads_the_task_tool_before_it_creates_the_child(self):
        fixture = stack.StackFixture(None)
        context = {"identity": {"agent_id": "coordinator"}, "thread": {"tasks": []}}
        body = {"tools": [{"type": "function", "function": {"name": "capability_load"}}]}
        with patch.object(golden_path, "native_run_context", return_value=(context, [])):
            [call] = fixture.infer(body)["choices"][0]["message"]["tool_calls"]
        self.assertEqual(call["function"]["name"], "capability_load")
        self.assertEqual(json.loads(call["function"]["arguments"]), {"alias": "task_create"})


class WorkQueueStopFixtureTests(unittest.TestCase):
    def test_conductor_script_proposes_goal_and_applies_queued_plan(self):
        fixture = e2e.WorkQueueStopFixture()
        context = {
            "identity": {"agent_id": "aidash.conductor"},
            "task": {"id": "root", "title": "Root", "description": ""},
            "thread": {"tasks": [], "messages": []},
        }
        history = []

        def step():
            with patch.object(golden_path, "native_run_context", return_value=(context, history)):
                resp = fixture.infer({"model": "fixture-model"})
            return resp["choices"][0]["message"]

        msg1 = step()
        call1 = msg1["tool_calls"][0]["function"]
        self.assertEqual(call1["name"], "goal_propose")
        history.append({"call": {"name": "goal_propose", "arguments": json.loads(call1["arguments"])}, "result": {}})

        msg2 = step()
        call2 = msg2["tool_calls"][0]["function"]
        self.assertEqual(call2["name"], "task_plan_apply")
        plan = json.loads(json.loads(call2["arguments"])["document"])
        self.assertEqual(plan["operations"][0]["task"]["id"], "batch")
        self.assertEqual(plan["operations"][0]["task"]["topology"]["load_balancing"][0]["queue"], "items")
        history.append({"call": {"name": "task_plan_apply", "arguments": json.loads(call2["arguments"])}, "result": {}})

        msg3 = step()
        self.assertIsNone(msg3.get("tool_calls"))
        self.assertIn("waiting", msg3["content"])

        fixture.stop_plan_requested.set()
        msg4 = step()
        call4 = msg4["tool_calls"][0]["function"]
        self.assertEqual(call4["name"], "task_plan_apply")
        stop_doc = json.loads(json.loads(call4["arguments"])["document"])
        self.assertEqual(stop_doc["operations"][0]["operation"], "stop")

    def test_feeder_waits_for_limit_gate_then_enqueues_three_items(self):
        fixture = e2e.WorkQueueStopFixture()
        body = participant_request("feeder", seat_notice("feeder"))
        msg1 = fixture.infer(body)["choices"][0]["message"]
        [request] = msg1["tool_calls"]
        call1 = request["function"]
        self.assertEqual(call1["name"], "human_request")
        self.assertEqual(json.loads(call1["arguments"])["prompt"], e2e.FEEDER_READY_PROMPT)

        receipt = {
            "source": "tool",
            "provenance": {"invocation": request["id"], "tool": "human_request"},
            "content": {"status": "waiting", "data": {"human_request_id": "ready"}},
        }
        answer = {
            "in_reply_to": {"source": "human_request", "content": e2e.FEEDER_READY_PROMPT},
            "response": {"answer": "enqueue"},
        }
        body["messages"].extend([
            msg1,
            {"role": "tool", "tool_call_id": request["id"], "content": json.dumps(receipt)},
            {"role": "user", "content": json.dumps(answer)},
        ])
        msg2 = fixture.infer(body)["choices"][0]["message"]
        call2 = msg2["tool_calls"][0]["function"]
        self.assertEqual(call2["name"], "queue_enqueue")
        args2 = json.loads(call2["arguments"])
        self.assertEqual(args2["queue"], "items")
        self.assertTrue(args2["final"])
        self.assertEqual([item["item_id"] for item in args2["items"]], ["item-1", "item-2", "item-3"])

    def test_worker_parks_on_human_request(self):
        fixture = e2e.WorkQueueStopFixture()
        for item in ("item-1", "item-2", "item-3"):
            with self.subTest(item=item):
                description = f"Work Queue: items\nItem ID: {item}\nParticipant ID: worker"
                body = participant_request(f"items/{item}/worker", description)
                msg = fixture.infer(body)["choices"][0]["message"]
                [request] = msg["tool_calls"]
                self.assertEqual(request["function"]["name"], "human_request")
                self.assertEqual(json.loads(request["function"]["arguments"])["prompt"], e2e.WORKER_HOLD_PROMPT)

    def test_collector_ignores_quoted_team_and_worker_instructions(self):
        fixture = e2e.WorkQueueStopFixture()
        body = participant_request("collector", seat_notice("collector") + "\n> Participant ID: worker")
        msg = fixture.infer(body)["choices"][0]["message"]
        self.assertIsNone(msg.get("tool_calls"))
        self.assertEqual(msg["content"], "Participant completed.")

    def test_only_the_expected_item_tasks_route_to_the_worker(self):
        fixture = e2e.WorkQueueStopFixture()
        for title in ("items/item-1", "items/item-1/collector", "other/item-1/worker", "items/item-4/worker"):
            with self.subTest(title=title):
                msg = fixture.infer(participant_request(title, "Participant ID: worker"))["choices"][0]["message"]
                self.assertIsNone(msg.get("tool_calls"))

        msg = fixture.infer(participant_request("items/item-1/worker", ""))["choices"][0]["message"]
        self.assertEqual(json.loads(msg["tool_calls"][0]["function"]["arguments"])["prompt"], e2e.WORKER_HOLD_PROMPT)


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

    def test_parses_psql_rows(self):
        outputs = [
            "t1|item-1|CANCELLED|true\nt2|items/item-1/worker|CANCELLED|false\n",
            "r1|t2|CANCELLED|CANCELLED\n",
        ]
        tasks, runs = e2e.query_subnode_work_queue_rows(lambda _db, _q: outputs.pop(0), "db", "sub")
        self.assertEqual(len(tasks), 2)
        self.assertEqual(tasks[0]["kind"], "item")
        self.assertEqual(tasks[1]["kind"], "participant")
        self.assertEqual(runs, [{"id": "r1", "task_id": "t2", "phase": "CANCELLED", "control": "CANCELLED"}])


if __name__ == "__main__":
    unittest.main()
