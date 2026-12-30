"""Verify the Golden Path diagnostics and HTTP crash acceptance scenarios."""
from contextlib import redirect_stdout
import io
import json
import pathlib
import socket
import sqlite3
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import call, patch

import cluster_acceptance
import cluster_fixture
import e2e_worker_stack as stack
import golden_path


class RunCauseTests(unittest.TestCase):
    def test_diagnose_shows_persisted_and_inspected_run_causes(self):
        causes = {"current_wait": {"kind": "node", "detail": "Home unavailable"},
                  "last_transient_error": "node", "terminal_cause": None}
        # Exercise the diagnostic SELECT against the columns left by execution/0310.
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("CREATE TABLE task_executions (id, agent_id, phase, control, step, causes, "
                   "pending_human_request_id, updated_at)")
        db.execute("INSERT INTO task_executions VALUES ('r', 'a', 'THINKING', 'ACTIVE', 3, ?, NULL, 1)",
                   (json.dumps(causes),))

        def psql(database, query):
            if "task_executions" in query:
                return "|".join(str(value) for value in database.execute(query).fetchone())
            return ""

        replies = [
            {"tasks": [{"id": "task"}]}, {"items": [], "next_cursor": None},
            {"items": [{"id": "r"}], "next_cursor": None},
            {"run": {"id": "r", "causes": causes}}, {},
            [{"default": True, "name": "default", "address": "aidash://default"}], {}, [],
        ]
        output = io.StringIO()
        with patch.object(golden_path, "api_request", side_effect=replies), redirect_stdout(output):
            golden_path.diagnose("node", "token", "tenant", "thread", db, psql)
        lines = dict(line.removeprefix("--- ").split(": ", 1) for line in output.getvalue().splitlines())
        self.assertIn(json.dumps(causes), json.loads(lines["runs"])[0])
        self.assertEqual(json.loads(lines["run r"])["causes"], causes)


class PostgresEntrypointTests(unittest.TestCase):
    def invocation(self, arguments):
        source = pathlib.Path(__file__).resolve().parents[1] / "deploy/postgres/entrypoint.sh"
        with tempfile.TemporaryDirectory() as directory:
            official = pathlib.Path(directory) / "official-entrypoint"
            official.write_text('#!/usr/bin/env bash\nprintf "%s\\0" "$@"\n')
            official.chmod(0o755)
            wrapper = pathlib.Path(directory) / "entrypoint.sh"
            wrapper.write_text(source.read_text().replace("/usr/local/bin/docker-entrypoint.sh", str(official)))
            result = subprocess.run(["bash", str(wrapper), *arguments], check=True, capture_output=True)
        return result.stdout.decode().removesuffix("\0").split("\0")

    @staticmethod
    def settings(arguments):
        return dict(argument.split("=", 1) for index, argument in enumerate(arguments)
                    if index and arguments[index - 1] == "-c")

    def test_server_always_applies_default_worker_capacity(self):
        arguments = self.invocation(["postgres"])
        self.assertEqual(arguments[0], "postgres")
        self.assertEqual(self.settings(arguments), {
            "max_worker_processes": "96",
        })

    def test_explicit_worker_and_network_settings_survive_flags_only_start(self):
        arguments = self.invocation(["-c", "listen_addresses=127.0.0.1", "-c", "max_worker_processes=256"])
        self.assertEqual(arguments[0], "postgres")
        self.assertEqual(self.settings(arguments)["max_worker_processes"], "256")
        self.assertEqual(self.settings(arguments)["listen_addresses"], "127.0.0.1")

    def test_administrative_commands_are_forwarded_unchanged(self):
        arguments = ["psql", "--version"]
        self.assertEqual(self.invocation(arguments), arguments)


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


class ClusterResearchTests(unittest.TestCase):
    def test_subject_registers_discovers_and_claims_the_default_nodes_root_task(self):
        deployment = "aidash://ops-a"
        node = "able-oak-abcd1234"
        address = f"{deployment}/{node}"
        researcher = {"id": "researcher", "version": "1.0.0"}
        registered = {}
        approvals = []
        calls = []

        def respond(request, timeout):
            path = request.selector
            body = json.loads(request.data) if request.data else None
            self.assertEqual(request.get_header("Authorization"), "Bearer subject-token")
            if path == "/api/tenants/research/nodes":
                result = [{"name": "other", "default": False},
                          {"name": node, "address": address, "default": True}]
            elif path == "/api/registry":
                registered[body["id"]] = body
                result = {}
            elif path == "/api/authorization/research/catalog/approvals":
                self.assertEqual(body["node"], node)
                approvals.extend(body["approvals"])
                result = {}
            elif path == "/api/discover":
                calls.append((path, body))
                self.assertEqual(len(approvals), 4)
                result = {"agents": [{"node_id": address, "entity": researcher}]}
            elif path == "/api/threads":
                calls.append((path, body["target_kind"], body["target"]))
                result = {"id": "thread", "task": {"id": "root", "revision": 7}}
            elif path == "/api/tasks/root/claim":
                calls.append((path, body["revision"], body["agent"]))
                result = {"id": "run"}
            else:
                self.fail(f"Unexpected API path {path}")
            return io.BytesIO(json.dumps(result).encode())

        with patch.object(cluster_acceptance, "tenant_subject", return_value=("research", {"token": "subject-token"})), \
                patch("urllib.request.urlopen", side_effect=respond):
            token, name = cluster_acceptance.configure_research(
                "http://server", deployment, "http://fixture:8000", None, "administrator-token")
            thread = cluster_acceptance.start_research("http://server", token, name)

        self.assertEqual({key: value["kind"] for key, value in registered.items()}, {
            "fixture-model": "model", "research-http": "tool", "coordinator": "agent", "researcher": "agent",
        })
        self.assertCountEqual([item["entry"] for item in approvals if item["enabled"]],
                              [{"id": identifier, "version": "1.0.0"} for identifier in registered])
        self.assertEqual(registered["research-http"]["config"]["transport"]["replay"], "unsafe")
        for name in ("coordinator", "researcher"):
            config = registered[name]["config"]
            self.assertEqual(set(config), {"model", "instructions", "bindings", "remove_default"})
            self.assertEqual(config["bindings"][0]["target"], {
                "registry_deployment": deployment, "id": "research-http", "version": "1.0.0",
            })
        self.assertEqual(calls, [
            ("/api/discover", {"capability": "web.search", "language": "ja"}),
            ("/api/threads", "node", {"id": node, "version": "1"}),
            ("/api/tasks/root/claim", 7, {"id": "coordinator", "version": "1.0.0"}),
        ])
        self.assertEqual(thread, "thread")

    def test_cluster_fixture_delegates_to_the_discovered_researcher_address(self):
        address = "aidash://ops-a/able-oak-abcd1234"
        task = {"id": "axum", "title": "Axum", "status": "OPEN", "parent_id": "root"}
        context = {"identity": {"agent_id": "coordinator"}, "task": {"id": "root"},
                   "thread": {"tasks": [task], "messages": []}}
        researcher = {"id": "researcher", "version": "1.0.0"}
        history = [
            {"call": {"name": "agent_discover"}, "result": {"agents": [
                {"node_id": "aidash://ops-a/other", "entity": {"id": "another", "version": "1.0.0"}},
                {"node_id": address, "entity": researcher},
            ]}},
            {"call": {"name": "task_create"}, "result": task},
        ]
        with patch.object(golden_path, "native_run_context", return_value=(context, history)):
            [call] = cluster_fixture.fixture.infer({"model": "fixture", "system": ""})["content"]
        self.assertEqual(call["name"], "task_delegate")
        self.assertEqual(call["input"], {"task_id": "axum", "node_id": address, "agent": researcher})

    def test_discovery_must_identify_one_researcher_on_the_pinned_version(self):
        researcher = {"id": "researcher", "version": "1.0.0"}
        for agents in (
            [{"node_id": "home", "entity": {"id": "researcher", "version": "2.0.0"}}],
            [{"node_id": node, "entity": researcher} for node in ("home", "peer")],
        ):
            with self.subTest(agents=agents), self.assertRaises(AssertionError):
                golden_path.researcher_address({"agents": agents})

    def test_cluster_interruption_captures_original_run_and_siblings_before_worker_kill(self):
        events = []
        interrupted = False
        effects = {
            "axum-k": {"topic": "Axum", "finding": "axum"},
            "rocket-k": {"topic": "Rocket", "finding": "rocket"},
            "actix-k": {"topic": "Actix", "finding": "actix"},
        }
        requests = {"axum-k": 1, "rocket-k": 1, "actix-k": 1}
        status_polls = [
            {"remote_effect_started": False, "effects": {"axum-k": effects["axum-k"], "rocket-k": effects["rocket-k"]}, "requests": {"axum-k": 1, "rocket-k": 1}},
            {"remote_effect_started": True, "effects": dict(effects), "requests": dict(requests)},
        ]

        def fixture_status():
            if status_polls:
                return status_polls.pop(0)
            return {"remote_effect_started": True, "effects": dict(effects), "requests": dict(requests)}

        def interrupt_worker():
            nonlocal interrupted
            events.append("interrupt_worker")
            interrupted = True

        def fake_api(base, path, body=None, token=None):
            events.append((path, interrupted))
            if path == "/api/threads/thread-1":
                if not interrupted:
                    return {"tasks": [
                        {"id": "root", "title": "Root", "status": "RUNNING"},
                        {"id": "axum", "title": "Axum", "status": "COMPLETED"},
                        {"id": "rocket", "title": "Rocket", "status": "COMPLETED"},
                        {"id": "actix", "title": "Actix", "status": "RUNNING"},
                    ], "messages": []}
                return {
                    "tasks": [
                        {"id": task_id, "title": title, "status": "COMPLETED"}
                        for task_id, title in (("root", "Root"), ("axum", "Axum"), ("rocket", "Rocket"), ("actix", "Actix"))
                    ],
                    "messages": [{"id": f"m-{i}", "completion": {"task_id": t}} for i, t in enumerate(("root", "axum", "rocket", "actix"))],
                }
            if path == "/api/tasks/actix/executions":
                return {"items": [{"id": "orig-actix-run"}], "next_cursor": None}
            if path == "/api/executions/orig-actix-run":
                return {"run": {"id": "orig-actix-run", "phase": "COMPLETED"}}
            if path == "/api/events":
                return {"events": [{"kind": "execution.recovered", "data": {"run_id": "orig-actix-run"}}]}
            self.fail(f"Unexpected path {path}")

        with patch.object(golden_path, "api_request", side_effect=fake_api), \
                patch.object(cluster_acceptance, "api_request", side_effect=fake_api), \
                patch.object(cluster_acceptance, "reconcile_uncertain_http", return_value="actix-k") as reconcile, \
                patch.object(golden_path.time, "sleep"):
            snapshot, recovered = cluster_acceptance.interrupt_and_recover_actix(
                "http://server", "thread-1", "subject-token", fixture_status, interrupt_worker
            )

        self.assertEqual(recovered["id"], "orig-actix-run")
        self.assertEqual(len(snapshot["tasks"]), 4)
        reconcile.assert_called_once()
        self.assertEqual(reconcile.call_args.args[1], "orig-actix-run")
        kill_index = events.index("interrupt_worker")
        self.assertEqual(events[:kill_index], [
            ("/api/threads/thread-1", False),
            ("/api/tasks/actix/executions", False),
        ])

    def test_cluster_interruption_rejects_replacement_run_or_incomplete_siblings(self):
        effects = {
            "axum-k": {"topic": "Axum"},
            "rocket-k": {"topic": "Rocket"},
            "actix-k": {"topic": "Actix"},
        }
        requests = {"axum-k": 1, "rocket-k": 1, "actix-k": 1}

        with self.subTest("incomplete siblings before interruption"):
            with patch.object(golden_path, "api_request", return_value={"tasks": [
                {"id": "axum", "title": "Axum", "status": "COMPLETED"},
                {"id": "rocket", "title": "Rocket", "status": "RUNNING"},
                {"id": "actix", "title": "Actix", "status": "RUNNING"},
            ]}):
                with self.assertRaisesRegex(AssertionError, "Axum and Rocket completed"):
                    golden_path.capture_pre_interruption_actix("http://server", "thread-1", effects, "tok")

        with self.subTest("replacement execution created during interruption"):
            def fake_api(_base, path, body=None, token=None):
                if path == "/api/executions/orig-run":
                    return {"run": {"id": "orig-run", "phase": "COMPLETED"}}
                if path == "/api/tasks/actix/executions":
                    return {"items": [{"id": "replacement-run"}, {"id": "orig-run"}], "next_cursor": None}
                if path == "/api/events":
                    return {"events": [{"kind": "execution.recovered", "data": {"run_id": "orig-run"}}]}
                self.fail(f"Unexpected path {path}")

            with patch.object(golden_path, "api_request", side_effect=fake_api):
                with self.assertRaisesRegex(AssertionError, "replacement Actix execution"):
                    golden_path.verify_actix_recovery(
                        "http://server", "actix", "orig-run", "actix-k", "actix-k", effects, requests, "tok"
                    )

        with self.subTest("replayed external effect"):
            def fake_api(_base, path, body=None, token=None):
                if path == "/api/executions/orig-run":
                    return {"run": {"id": "orig-run", "phase": "COMPLETED"}}
                if path == "/api/tasks/actix/executions":
                    return {"items": [{"id": "orig-run"}], "next_cursor": None}
                if path == "/api/events":
                    return {"events": [{"kind": "execution.recovered", "data": {"run_id": "orig-run"}}]}
                self.fail(f"Unexpected path {path}")

            with patch.object(golden_path, "api_request", side_effect=fake_api):
                with self.assertRaisesRegex(AssertionError, "must not be replayed"):
                    golden_path.verify_actix_recovery(
                        "http://server", "actix", "orig-run", "actix-k", "actix-k",
                        effects, {**requests, "actix-k": 2}, "tok",
                    )


class DeferredToolTests(unittest.TestCase):
    """A scripted model loads a deferred tool before it calls it (ADR 0250)."""

    calls = [{"id": "call-0", "name": "task_create", "arguments": {}},
             {"id": "call-1", "name": "task_create", "arguments": {}},
             {"id": "call-2", "name": "task_wait", "arguments": {}}]

    @staticmethod
    def offering(*names, native=False):
        return {"tools": [{"name": name} if native else {"type": "function", "function": {"name": name}} for name in names]}

    def test_loads_each_tool_the_request_does_not_offer_once(self):
        for native in (False, True):
            with self.subTest(native=native):
                body = self.offering("capability_load", "task_wait", native=native)
                self.assertEqual(golden_path.load_first(body, [], self.calls),
                                 [{"id": "load-task_create", "name": "capability_load", "arguments": {"alias": "task_create"}}])

    def test_calls_the_tools_once_they_are_offered(self):
        loaded = [{"call": {"name": "capability_load", "arguments": {"alias": "task_create"}}, "result": {}}]
        body = self.offering("capability_load", "task_create", "task_wait")
        self.assertIs(golden_path.load_first(body, loaded, self.calls), self.calls)

    def test_a_load_that_offers_nothing_fails_instead_of_repeating(self):
        loaded = [{"call": {"name": "capability_load", "arguments": {"alias": "task_create"}}, "result": {}}]
        with self.assertRaisesRegex(AssertionError, "still not offered"):
            golden_path.load_first(self.offering("capability_load"), loaded, self.calls)

    def test_the_coordinator_loads_discovery_before_it_discovers(self):
        context = {"identity": {"agent_id": "coordinator"}, "task": {"id": "root", "title": "Research"},
                   "thread": {"tasks": [], "messages": []}}
        with patch.object(golden_path, "native_run_context", return_value=(context, [])):
            [call] = golden_path.Fixture().infer(
                {"model": "fixture", "system": "", **self.offering("capability_load", native=True)})["content"]
        self.assertEqual((call["name"], call["input"]), ("capability_load", {"alias": "agent_discover"}))


class ResearchCrashFixtureTests(unittest.TestCase):
    def test_delegates_actix_only_after_both_sibling_tasks_complete(self):
        fixture = golden_path.Fixture()
        tasks = [
            {"id": topic.lower(), "title": topic, "status": "OPEN", "parent_id": "root"}
            for topic in ("Axum", "Actix", "Rocket")
        ]
        context = {
            "identity": {"agent_id": "coordinator"},
            "task": {"id": "root", "title": "Research"},
            "thread": {"tasks": tasks, "messages": []},
        }
        discovered = {"agents": [{"node_id": "local", "entity": {"id": "researcher", "version": "1.0.0"}}]}
        history = [{"call": {"name": "agent_discover"}, "result": discovered}]
        history.extend({"call": {"name": "task_create"}, "result": task} for task in tasks)

        def calls():
            with patch.object(golden_path, "native_run_context", return_value=(context, history)):
                return [
                    (item["name"], item["input"])
                    for item in fixture.infer({"model": "fixture", "system": ""})["content"]
                    if item["type"] == "tool_use"
                ]

        initial = calls()
        self.assertEqual([(name, args["task_id"]) for name, args in initial],
                         [("task_delegate", "axum"), ("task_delegate", "rocket")])
        history.extend({"call": {"name": name, "arguments": args}, "result": {}} for name, args in initial)
        tasks[0]["status"] = "COMPLETED"
        self.assertEqual(calls(), [("task_wait", {"seconds": 2})])
        tasks[2]["status"] = "COMPLETED"
        [(name, args)] = calls()
        self.assertEqual((name, args["task_id"], args["node_id"]), ("task_delegate", "actix", "local"))


class ReconciliationTests(unittest.TestCase):
    def test_waits_for_the_exact_run_and_answers_with_its_external_receipt(self):
        base = "http://receiver.invalid"
        run_id = "remote-run"
        key = "remote-run:4:0"
        result = {"topic": "Actix", "finding": "Recorded external result"}
        responses = [
            {"run": {"phase": "TOOL_CALL", "state": {"data": {}}}},
            {"run": {"phase": "WAITING", "state": {"data": {"reason": "timer"}}}},
            {"run": {"phase": "WAITING", "state": {"data": {
                "reason": "reconciliation", "key": key, "request_id": "confirmation"
            }}}},
            {"answered": True},
        ]
        with patch.object(golden_path, "api_request", side_effect=responses) as request:
            reconciled = golden_path.reconcile_uncertain_http(base, run_id, lambda: {key: result}, "subject-token")

        self.assertEqual(reconciled, key)
        self.assertEqual(request.call_args_list, [
            call(base, "/api/executions/remote-run", token="subject-token"),
            call(base, "/api/executions/remote-run", token="subject-token"),
            call(base, "/api/executions/remote-run", token="subject-token"),
            call(base, "/api/human-requests/confirmation/answer", {"result": result}, token="subject-token"),
        ])

    def test_another_invocations_receipt_cannot_answer_the_confirmation(self):
        response = {"run": {"phase": "WAITING", "state": {"data": {
            "reason": "reconciliation", "key": "remote-run:4:0", "request_id": "confirmation"
        }}}}
        with patch.object(golden_path, "api_request", return_value=response) as request:
            with self.assertRaisesRegex(AssertionError, "exact external invocation receipt"):
                golden_path.reconcile_uncertain_http(
                    "http://receiver.invalid", "remote-run", lambda: {"other-run:4:0": {"ok": True}}, "subject-token"
                )
        request.assert_called_once_with("http://receiver.invalid", "/api/executions/remote-run", token="subject-token")


class FixtureApprovalTests(unittest.TestCase):
    def test_completion_uses_the_selected_run(self):
        run = {"id": "run-1", "phase": "RUNNING"}
        with patch.object(golden_path, "api_request", side_effect=[
            {"run": run},
            {"run": {"id": "run-1", "phase": "COMPLETED"}},
        ]) as request:
            self.assertIsNone(golden_path.completed_run(self.base, "run-1", "subject-token"))
            self.assertEqual(golden_path.completed_run(self.base, "run-1", "subject-token")["phase"], "COMPLETED")
        self.assertEqual(request.call_args_list, [
            call(self.base, "/api/executions/run-1", token="subject-token"),
            call(self.base, "/api/executions/run-1", token="subject-token"),
        ])

    def test_task_runs_follow_a_short_page(self):
        run = {"id": "run-2"}
        responses = [{"items": [], "next_cursor": "hidden"}, {"items": [run], "next_cursor": None}]
        with patch.object(golden_path, "api_request", side_effect=responses) as request:
            self.assertEqual(golden_path.task_runs(self.base, "task-1", "subject-token"), [run])
        self.assertEqual(request.call_args_list, [
            call(self.base, "/api/tasks/task-1/executions", token="subject-token"),
            call(self.base, "/api/tasks/task-1/executions?cursor=hidden", token="subject-token"),
        ])

    base = "http://node.invalid"

    def card(self, identifier, tool, **overrides):
        return {"id": identifier, "kind": "tool_call", "run_id": "run", "revision": 1, "tool": tool, **overrides}

    def test_a_run_on_this_node_is_allowed_once_for_owned_fixture_tools_only(self):
        page = {"items": [self.card("own", "research-http"), self.card("foreign", "production-payments"),
                          self.card("outbound", "research-http", kind="outbound")], "next_cursor": None}
        sent = []

        def request(base, path, body=None, token=None):
            if body is None:
                return page
            sent.append((path, body["choice"], token))
            return {"state": "approved"}
        with patch.object(golden_path, "api_request", side_effect=request):
            golden_path.approve_fixture_tool_calls(self.base, "subject-token")
        self.assertEqual(sent, [("/api/capabilities/approvals/own/decide", "allow_once", "subject-token")])


class KeylessFixtureProxyTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.upstream_file = pathlib.Path(directory.name) / "0"
        held = socket.socket()
        held.bind(("127.0.0.1", 0))
        self.reserved_port = held.getsockname()[1]
        self.proxy = golden_path.KeylessFixtureProxy(held, self.upstream_file)
        self.addCleanup(self.proxy.close)

    def test_keeps_the_reserved_port_and_forwards_to_the_published_upstream(self):
        with socket.socket() as other, self.assertRaises(OSError):
            other.bind(("127.0.0.1", self.reserved_port))
        upstream = socket.create_server(("127.0.0.1", 0))
        self.addCleanup(upstream.close)

        def echo():
            connection, _ = upstream.accept()
            with connection:
                connection.sendall(connection.recv(1024).upper())

        threading.Thread(target=echo, daemon=True).start()
        self.upstream_file.write_text(str(upstream.getsockname()[1]))
        self.proxy.start()
        with socket.create_connection(("127.0.0.1", self.reserved_port), timeout=5) as client:
            client.sendall(b"keyless")
            self.assertEqual(client.recv(1024), b"KEYLESS")

    def test_closes_connections_until_the_spec_publishes_its_port(self):
        self.proxy.start()
        with socket.create_connection(("127.0.0.1", self.reserved_port), timeout=5) as client:
            self.assertEqual(client.recv(1024), b"")


class NodeLifecycleWorkerPollTests(unittest.TestCase):
    def test_retries_transient_poll_timeouts_until_node_is_purged(self):
        class RunningChild:
            def poll(self):
                return None

        responses = iter([
            TimeoutError("timed out"),
            [{"name": "target", "state": "deleting", "retained_storage_bytes": 42}],
            [{"name": "target", "state": "purged", "retained_storage_bytes": 0, "deletion": {"purged_at": "2026-12-29T23:00:00Z"}}],
        ])
        seen_timeouts = []

        def poll_nodes(request_timeout):
            seen_timeouts.append(request_timeout)
            result = next(responses)
            if isinstance(result, BaseException):
                raise result
            return result

        row = golden_path.wait_for_node_purge(
            poll_nodes, "target", RunningChild(), threading.Event(), timeout=5.0, poll_timeout=15.0
        )
        self.assertEqual(row["state"], "purged")
        self.assertEqual(len(seen_timeouts), 3)
        self.assertTrue(all(1.0 <= value <= 5.0 for value in seen_timeouts))

    def test_raises_when_worker_exits_before_purge(self):
        class ExitedChild:
            def poll(self):
                return 1

        with self.assertRaisesRegex(RuntimeError, "exited before purge"):
            golden_path.wait_for_node_purge(
                lambda _: [], "target", ExitedChild(), threading.Event(), timeout=5.0
            )

    def test_raises_timeout_error_after_deadline_with_repeated_poll_timeouts(self):
        class RunningChild:
            def poll(self):
                return None

        def always_times_out(_):
            raise TimeoutError("timed out")

        with self.assertRaisesRegex(TimeoutError, "did not complete purge"):
            golden_path.wait_for_node_purge(
                always_times_out, "target", RunningChild(), threading.Event(), timeout=0.05
            )


if __name__ == "__main__":
    unittest.main()
