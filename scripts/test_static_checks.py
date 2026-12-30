"""Verify that each static check fails on a seeded violation and passes on a clean tree (#1200)."""
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("static_checks", ROOT / "scripts" / "static_checks.py")
static_checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(static_checks)


def migration(app, name, *dependencies, state_only=False, trailing_comma=False):
    comma = "," if trailing_comma else ""
    lines = [f'\tMigration::new(\n\t\t"{name}",\n\t\t"{app}"{comma}\n\t)']
    lines += [f'\t.add_dependency("{dep_app}", "{dep}")' for dep_app, dep in dependencies]
    if state_only:
        lines.append("\t.state_only(true)")
    return "pub(super) fn migration() -> Migration {\n" + "\n".join(lines) + "\n}\n"


MIGRATIONS_TEST_STRUCTURAL = textwrap.dedent(
    """\
    assert_eq!(app_heads("execution").len(), 1);
    assert!(
        migrations
            .iter()
            .filter(|migration| migration.state_only)
            .count()
            >= 1
    );
    let generated = FilesystemSource::new(path)
        .get_migration("execution", &expected_probe)
        .await
        .unwrap();
    """
)

MIGRATIONS_TEST_PINNED = textwrap.dedent(
    """\
    assert_eq!(head("execution"), ["{head}"]);
    assert_eq!(
        migrations
            .iter()
            .filter(|migration| migration.state_only)
            .count(),
        {count}
    );
    let generated = FilesystemSource::new(path)
        .get_migration("execution", "{probe}_policy_probe")
        .await
        .unwrap();
    """
)


class Tree:
    """A temporary repository with just the files a check reads."""

    def __init__(self):
        self._dir = tempfile.TemporaryDirectory()
        self.root = Path(self._dir.name)

    def write(self, relative, text):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return self

    def commit(self):
        for args in (["init", "-q"], ["add", "-A"]):
            subprocess.run(["git", "-C", str(self.root), *args], check=True, capture_output=True)
        return self

    def cleanup(self):
        self._dir.cleanup()


class Tier2ProtocolTests(unittest.TestCase):
    def test_storage_and_wire_projections_cannot_reintroduce_string_states(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        for path, field in (
            ("crates/aidash-domain/src/transactions/coordination.rs", "phase"),
            ("server/src/apps/drives/models.rs", "state"),
            ("server/src/apps/execution/models/generation_remote_dispatches.rs", "state"),
            ("server/src/apps/execution/models/generation_remote_usage.rs", "state"),
            ("server/src/apps/execution/generation/models/generation_history.rs", "status"),
        ):
            tree.write(path, f"pub struct Row {{\n pub {field}: Option<String>,\n}}")
            errors = list(static_checks.check_tier2_protocols(tree.root))
            self.assertEqual([error.split(":")[0] for error in errors], [path])
            tree.write(path, f"// pub {field}: String,\n pub {field}: TypedState,")
            self.assertEqual(list(static_checks.check_tier2_protocols(tree.root)), [])


class EventWriterTests(unittest.TestCase):
    def test_only_the_shared_writer_can_insert_or_reserve_public_sequences(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        for i, source in enumerate([
            'Query::insert().into_table(\n reinhardt::query::Alias::new("events"))',
            'Query::insert().into_table(("public", "events"))',
            'INSERT INTO public.events(id)',
            'EventRecord::objects()\n    .create_with_conn(db, record)',
            'let key = 71_003_201_i64;',
            'nextval(\'events_sequence_seq\')',
        ]):
            tree.write(f"server/src/a{i}.rs", source)
        tree.write("server/src/ok.rs", 'Query::select().from("events")')
        tree.write("server/src/tests/fixture.rs", "pg_advisory_xact_lock(71003201)")
        tree.write(static_checks.EVENT_OWNER + ".rs", '.into_table(("pg_temp", publication::BUFFER))')
        tree.write(static_checks.EVENT_OWNER + "/publication.rs", '.into_table("events")')
        errors = static_checks.check_event_writers(tree.commit().root)
        self.assertEqual([e.split(":")[0] for e in errors], [f"server/src/a{i}.rs" for i in range(6)])

    def test_no_early_insert_or_direct_completion_and_cursor_assignment(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        fixtures = {
            static_checks.EVENT_OWNER + ".rs": 'Query::insert().into_table("events")',
            "server/src/model.rs": 'Query::insert().into_table(EventRecord::table_name())',
            "server/src/update.rs": 'Query::update().table("events").value("sequence", n)',
            "server/src/raw.rs": 'UPDATE "public"."events" SET "sequence" = 1',
            "server/src/merge.rs": 'MERGE INTO public.events AS stream USING planned',
            "server/src/identity.rs": "nextval(pg_get_serial_sequence('public.events', 'sequence'))",
            "server/src/cursor.rs": '[(EventRecord::field_sequence(), cursor)]',
            "server/src/quoted.rs": 'SET "completion_sequence" = 2',
            "server/src/literal.rs": 'TaskLayer { completion_sequence: Some(1), ..layer }',
            "server/src/transfer.rs": 'layer.completion_sequence = Some(provisional);',
            "server/src/set.rs": '.value_expr(\nAlias::new("completion_sequence"), guess)',
            "server/src/builder.rs": '.completion_sequence(Some(0))',
            "server/src/orm.rs": '[(Layer::field_completion_sequence(), Some(1))]',
            "server/src/bypass.rs": 'set_config("aidash.event_publication", "publishing")',
            "enterprise/other/src/writer.rs": 'COPY public.events FROM STDIN',
        }
        for path, source in fixtures.items():
            tree.write(path, source)
        tree.write("server/src/transfer_reset.rs", "layer.completion_sequence = None;")
        tree.write("server/src/read.rs", 'layer.completion_sequence == Some(n)')
        tree.write("server/src/order.rs", '.order_by(Event::field_sequence(), Order::Asc)')
        tree.write("server/src/init.rs", '.completion_sequence(None)')
        tree.write("server/src/other.rs", 'Query::update().table("audit").value("sequence", n)')
        errors = static_checks.check_event_writers(tree.commit().root)
        self.assertCountEqual([e.split(":")[0] for e in errors], fixtures)


class OneRootPerTaskTests(unittest.TestCase):
    def check(self, source):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/peer.rs", textwrap.dedent(source)).commit()
        return static_checks.check_one_root_per_task(tree.root)

    def test_a_root_below_the_callers_root_is_refused(self):
        direct = self.check("""
            async fn delegate(outside: &mut OutsideTx, f: &F) -> Result<()> {
                run_owner(run_root(async |outside| write(outside, f).await)).await
            }
        """)
        self.assertEqual(len(direct), 1)
        self.assertIn("peer.rs:2: delegate takes the token and opens another root (run_root)", direct[0])
        helper = self.check("""
            async fn authorize(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
                admit(self).await
            }
            async fn admit(b: &Boundary) -> Result<()> {
                run_owner(run_root(async |outside| accept(outside, b).await)).await
            }
        """)
        self.assertEqual(len(helper), 1)
        self.assertIn("authorize takes the token and opens another root (admit)", helper[0])
        associated = self.check("""
            impl Boundary {
                async fn delegate(&self, outside: &mut OutsideTx) -> Result<()> {
                    Self::admit().await
                }
                async fn admit() -> Result<()> {
                    run_owner(run_root(async |outside| accept(outside).await)).await
                }
            }
        """)
        self.assertEqual(len(associated), 1)
        self.assertIn("delegate takes the token and opens another root (Self::admit)", associated[0])
        turbofish = self.check("""
            impl Boundary {
                async fn delegate(&self, outside: &mut OutsideTx) -> Result<()> {
                    Boundary::admit::<String>().await
                }
                async fn admit<T>() -> Result<()> {
                    run_owner(run_root(async |outside| accept(outside).await)).await
                }
            }
        """)
        self.assertEqual(len(turbofish), 1)
        eager = self.check("""
            async fn delegate(outside: &mut OutsideTx) -> Result<()> {
                tokio::spawn({ run_root(async |_| {}).await; async {} }).await
            }
        """)
        self.assertEqual(len(eager), 1)
        self.assertIn("delegate takes the token and opens another root (run_root)", eager[0])

    def test_a_task_of_its_own_and_a_view_pass(self):
        self.assertEqual([], self.check("""
            async fn view(f: &F) -> Result<()> {
                run_owner(run_root(async |outside| delegate(outside, f).await)).await
            }
            async fn delegate(outside: &mut OutsideTx, f: &F) -> Result<()> {
                let f = f.clone();
                tokio::spawn(async move { run_root(async |outside| write(outside, &f).await).await });
                Other::admit().await;
                other.admit().await;
                Ok(())
            }
            impl Boundary {
                async fn admit() -> Result<()> {
                    run_owner(run_root(async |outside| accept(outside).await)).await
                }
            }
            async fn rooted<T>(work: impl AsyncFnOnce(&mut OutsideTx) -> T) -> T {
                run_owner(run_root(work)).await
            }
        """))


class FixtureOpenersTests(unittest.TestCase):
    def test_production_code_imports_no_opener_of_the_tests(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/cards.rs", textwrap.dedent("""
            use crate::database::fixture::PoolFixture as _;
            #[cfg(test)]
            mod tests {
                use crate::database::fixture::PoolFixture as _;
                fn rival(pool: &Pool) {
                    let _ = pool.begin_elsewhere(&scope);
                    let _ = pool.fixture_driver();
                }
            }
        """))
        tree.write("server/src/apps/cards/tests.rs", "use crate::database::fixture::*;")
        tree.write("server/src/database/fixture.rs", "pub trait PoolFixture {}")
        errors = static_checks.check_fixture_openers(tree.commit().root)
        self.assertTrue(errors)
        self.assertEqual({e.split(":")[0] for e in errors}, {"server/src/apps/cards.rs"})
        self.assertEqual({e.split(":")[1] for e in errors}, {"2"})

    def test_production_code_calls_no_pool_fixture_methods(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/cards.rs", textwrap.dedent("""
            use crate::database::native::Pool;
            async fn bad(pool: &Pool) {
                let _ = pool.begin_elsewhere(&scope).await;
                let _ = pool.fixture_driver();
                let _ = Pool::begin_elsewhere(pool, &scope).await;
                let _ = <Pool>::fixture_driver(pool);
            }
            #[cfg(test)]
            mod tests {
                async fn ok(pool: &Pool) {
                    let _ = pool.begin_elsewhere(&scope).await;
                    let _ = pool.fixture_driver();
                }
            }
        """))
        tree.write("server/src/database/native.rs", textwrap.dedent("""
            pub struct Pool { fixture_driver: usize }
            impl Pool {
                pub async fn begin_elsewhere(&self) {}
                pub fn fixture_driver(&self) {}
            }
        """))
        errors = static_checks.check_fixture_openers(tree.commit().root)
        self.assertEqual([e.split(":")[0] + ":" + e.split(":")[1] for e in errors], [
            "server/src/apps/cards.rs:4",
            "server/src/apps/cards.rs:5",
            "server/src/apps/cards.rs:6",
            "server/src/apps/cards.rs:7",
        ])


class TransactionOwnershipTests(unittest.TestCase):
    def check(self, source, path="execution/repositories/queue.rs"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/" + path, textwrap.dedent(source)).commit()
        return static_checks.check_transaction_ownership(tree.root)

    def test_captured_store_and_direct_borrows_are_both_checked(self):
        errors = self.check("""\
            async fn apply<'a>(tx: &'a mut dyn TransactionExecutor, f: &Federation) {
                f.store.pool
                    .begin_serializable(&scope).await?;
            }
            async fn open(store: Store) {
                store.pool.atomic_write(&scope, async move |tx| {
                    if enabled { lookup(tx).await?; }
                    let alias = store.control_pool.clone();
                    alias.scoped(&other, async |inner| { work(inner).await }).await
                }).await
            }
            async fn consume(access: &mut Access, store: &Store) {
                query(&sql).fetch_all(store.pool.in_scope(&scope)).await?;
            }
        """)
        self.assertEqual(len(errors), 3, errors)
        for number in (3, 9, 13):
            self.assertTrue(any(f"queue.rs:{number}:" in message for message in errors), errors)

    def test_run_reads_must_reuse_the_current_owner(self):
        errors = self.check("""\
            async fn read(f: &Federation) {
                let creator = f.store.run(scope, id).await?;
            }
            async fn assemble(f: &Federation, access: &mut Access) {
                let run = f.store
                    .run(scope, source).await?;
                let next = RunInput::read_run(&mut **access.tx, source).await?;
            }
        """)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("queue.rs:5:", errors[0])

    def test_an_existing_owner_or_journal_cannot_hide_a_new_checkout(self):
        errors = self.check("""\
            async fn dispatch(store: &Store) {
                let mut owner = store.pool.begin(&scope).await?;
                other.begin(&scope).await?;
                owner.commit().await?;
            }
            async fn notice(store: &Store) {
                batch::transaction!(&store.pool, &scope, async |tx| {
                    Access::begin(store, identity).await?;
                    notify(tx).await
                }).await
            }
        """)
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(any("finish owner" in message for message in errors))

    def test_protocols_are_scoped_to_a_named_owner(self):
        path = "identity/services/access/auxiliary.rs"
        source = "async fn commit_batch(&mut self) { self.pool.begin_audit(&scope).await?; }"
        self.assertFalse(self.check(source, path))
        self.assertTrue(self.check(source))
        self.assertTrue(self.check(source.replace("commit_batch", "elsewhere"), path))
        self.assertTrue(self.check(source.replace("begin_audit", "begin_in_cell"), path))
        self.assertTrue(self.check(source.replace("commit_batch", "commit_durable"), "identity/services/access.rs"))

    def test_savepoints_sequential_owners_and_test_contention_are_permitted(self):
        self.assertFalse(self.check("""
            async fn apply(tx: &mut AtomicTransaction) {
                // store.pool.begin(&scope).await?;
                let example = r#"pool.begin( "}" )"#;
                tx.atomic(async |inner| { update(inner).await }).await?;
            }
            async fn read(pool: Pool) {
                let tx = pool.begin(&scope).await?;
                tx.rollback().await?;
                pool.atomic(&scope, async |tx| { update(tx).await }).await
            }
            #[cfg(test)]
            mod tests {
                async fn hold(tx: &mut Transaction) {
                    pool.begin(&scope).await?;
                }
            }
        """))


class RunnerCodeTests(unittest.TestCase):
    def test_a_new_refusal_needs_a_typed_consumer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("crates/aidash-runner-protocol/src/error.rs",
                   '"busy" => Self::Busy,')
        tree.write("runner/crates/aidash-runner/src/api.rs", 'let _ = fail("busy");')
        self.assertEqual(static_checks.check_runner_codes(tree.root), [])
        tree.write("runner/crates/aidash-runner/src/api.rs", 'let _ = fail("changed");')
        self.assertIn("changed", static_checks.check_runner_codes(tree.root)[0])


class RunnerRefusalTests(unittest.TestCase):
    def errors(self, source, name="isolated.rs"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(f"{static_checks.RUNNER_SOURCES}/{name}", source)
        return static_checks.check_runner_refusals(tree.root)

    def test_the_runner_refuses_with_a_code_everywhere(self):
        self.assertEqual(static_checks.check_runner_refusals(static_checks.ROOT), [])

    def test_a_refusal_with_a_code_and_a_success_pass(self):
        self.assertEqual(self.errors("""
            fn a() { refusal(StatusCode::NOT_FOUND, code, "gone") }
            fn b() { crate::refusal(\n\tStatusCode::CONFLICT,\n\tcode, "busy") }
            fn c() { Failure::new(StatusCode::INSUFFICIENT_STORAGE, code, "full") }
            fn d() { (StatusCode::CREATED, Json(body)).into_response() }
            #[cfg(test)]
            mod tests { fn e() { assert_eq!(reply.status(), StatusCode::CONFLICT); } }
        """), [])

    def test_a_status_alone_or_with_a_free_body_fails(self):
        for source in ("StatusCode::NOT_FOUND.into_response()", "Ok(StatusCode::PAYLOAD_TOO_LARGE)",
                       'Err((StatusCode::CONFLICT, "changed"))',
                       '(StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "x"})))'):
            with self.subTest(source=source):
                [error] = self.errors(f"fn a() {{\n\t{source}\n}}\n")
                self.assertIn("isolated.rs:2: answer", error)

    def test_a_status_from_a_number_fails(self):
        for source in ("StatusCode::from_u16(404).unwrap().into_response()", "StatusCode::try_from(409)?.into_response()"):
            with self.subTest(source=source):
                self.assertEqual(len(self.errors(f"fn a() {{ {source} }}")), 1)

    def test_only_the_tus_transfer_keeps_its_own_statuses(self):
        source = "fn {}(parts: &Parts) -> Reply<Response> {{ StatusCode::from_u16(460).unwrap(); StatusCode::CONFLICT.into_response() }}"
        self.assertEqual(self.errors(source.format("transfer"), "base_transfer.rs"), [])
        self.assertEqual(len(self.errors(source.format("chunk"), "base_transfer.rs")), 2)
        self.assertEqual(len(self.errors(source.format("transfer"), "isolated.rs")), 2)


class ObservationKindTests(unittest.TestCase):
    WATCH = "runner/crates/aidash-runner/src/task_pods/observations.rs"

    def errors(self, *sources):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.OBSERVATIONS,
                   'pub const OBSERVATION_KINDS: &[&str] = &[\n\t"pod_started",\n\t"pod_gone",\n];')
        for name, source in sources:
            tree.write(name, source)
        return static_checks.check_observation_kinds(tree.root)

    def test_the_runner_emits_listed_kinds_only(self):
        self.assertEqual(static_checks.check_observation_kinds(static_checks.ROOT), [])

    def test_a_new_kind_needs_a_row_in_the_table(self):
        event = 'fn gone() -> ObservationEvent {\n\tObservationEvent {\n\t\tsequence,\n\t\tkind: "%s".into(),\n\t}\n}\n'
        self.assertEqual(self.errors((self.WATCH, event % "pod_gone")), [])
        [error] = self.errors((self.WATCH, event % "pod_running"))
        self.assertIn(f"{self.WATCH}:2: add the observation kind 'pod_running'", error)

    def test_every_event_is_read_wherever_it_is_built(self):
        good = 'fn a() { push(ObservationEvent { kind: "pod_gone".into(), detail: Some(Detail { code }) }) }\n'
        other = "runner/crates/aidash-runner/src/isolated.rs"
        [error] = self.errors((self.WATCH, good), (other, 'fn b() { ObservationEvent { sequence, kind: String::from("oom") }; }'))
        self.assertIn(f"{other}:1: add the observation kind 'oom'", error)

    def test_a_kind_the_check_cannot_read_fails(self):
        for source in ("fn a(kind: String) { ObservationEvent { kind }; }",
                       "fn a() { ObservationEvent { kind: name(), sequence }; }\nfn b() { Other { kind: \"pod_gone\" }; }"):
            with self.subTest(source=source):
                [error] = self.errors((self.WATCH, source))
                self.assertIn("as a string literal", error)

    def test_tests_and_comments_emit_nothing(self):
        source = """
            // ObservationEvent { kind: "commented" }
            struct ObservationEvent { kind: String }
            impl Clone for ObservationEvent { }
            fn a() { ObservationEvent { kind: "pod_started".into() }; }
            #[cfg(test)]
            mod tests { fn b() { ObservationEvent { kind: "only_a_test".into() }; } }
        """
        self.assertEqual(self.errors((self.WATCH, source)), [])
        self.assertEqual(self.errors((self.WATCH, source), (
            "runner/crates/aidash-runner/tests/control.rs", 'fn c() { ObservationEvent { kind: "fake".into() }; }')), [])

    def test_a_runner_that_emits_nothing_means_the_check_lost_its_source(self):
        for sources in ((), [("runner/watch.py", "_observation('pod_gone', now, uid=uid)")]):
            with self.subTest(sources=sources):
                [error] = self.errors(*sources)
                self.assertIn("no ObservationEvent found", error)


class RunnerTaskPodStateTests(unittest.TestCase):
    SOURCES = "runner/crates/aidash-runner/src"

    def errors(self, name, source):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return static_checks.check_runner_task_pod_state(tree.write(f"{self.SOURCES}/{name}", source).root)

    def test_the_runner_keeps_no_state(self):
        self.assertEqual(static_checks.check_runner_task_pod_state(static_checks.ROOT), [])

    def test_operations_proofs_and_test_fixtures_pass(self):
        source = """
            // The old Runner wrote placement.json here.
            fn write() { journal.write(&dir.join("operations").join("stopped.json"), &receipt); }
            fn storage() { r.route("/v2/storage-capacity"); let key = "storage"; let quote = '"'; }
            #[cfg(test)]
            mod tests { fn fixture() { write("placement.json"); } }
        """
        self.assertEqual(self.errors("task_pods.rs", source), [])

    def test_each_state_file_fails_anywhere_in_the_runner(self):
        for state in sorted(static_checks.TASK_POD_STATE):
            for literal in (state, f"spaces/{state}"):
                with self.subTest(literal=literal):
                    [error] = self.errors("guest.rs", f'fn a() {{\n\tdir.join("{literal}");\n}}')
                    self.assertIn(f"{self.SOURCES}/guest.rs:2: do not keep {state!r}", error)

    def test_a_field_name_in_a_json_macro_fails(self):
        [error] = self.errors("task_pods/live.rs", 'fn a() { json!({"base_deadline": now + DAY}); }')
        self.assertIn("base_deadline", error)

    def test_only_the_execution_controller_keeps_execution_stop_proofs(self):
        source = 'fn a() { root.join("execution-v2-spaces"); }'
        self.assertEqual(self.errors("execution_pod.rs", source), [])
        for name in ("task_pods.rs", "task_pods/layer.rs"):
            with self.subTest(name=name):
                [error] = self.errors(name, source)
                self.assertIn("execution-v2-spaces", error)


class RunnerRouteTests(unittest.TestCase):
    LIB = "runner/crates/aidash-runner/src/lib.rs"
    API = "runner/crates/aidash-runner/src/api.rs"

    def errors(self, lib, api=""):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return static_checks.check_runner_routes(tree.write(self.LIB, lib).write(self.API, api).root)

    def test_the_runner_registers_each_route_once(self):
        self.assertEqual(static_checks.check_runner_routes(static_checks.ROOT), [])

    def test_distinct_methods_and_paths_pass(self):
        api = """
            macro_rules! task_call { ($call:ident) => { post(|State(p): State<Layers>, body: Bytes| async move { p.$call(body) }) }; }
            fn blobs() -> Router {
                let methods = MethodFilter::HEAD.or(MethodFilter::PATCH);
                Router::new()
                    .route("/v3/spaces/{space}/base/blobs/{digest}", on(methods, blob).layer(limit()))
                    .route("/v3/tasks/{task}/pods/stop", task_call!(stop))
            }
        """
        lib = """
            fn routes() -> Router {
                let health = || get(|State(p): State<Plane>| async move { p.handshake().await.map(Json) });
                // .route("/v2/document-jobs", any(dispatch))
                let mut app = Router::new()
                    .route("/v3/health", health())
                    .route("/v2/document-jobs", post(submit).layer(DefaultBodyLimit::max(6 << 20)))
                    .route("/v2/document-jobs/{operation}", get(document).delete(forget));
                for path in ["/v2/mcp/call", "/v2/browser/call"] {
                    app = app.route(path, any(relay).layer(limit()));
                }
                app.fallback(|| async { StatusCode::NOT_FOUND })
            }
            #[cfg(test)]
            mod tests { fn fake() { Router::new().route("/v2/document-jobs", any(dispatch)); } }
        """
        self.assertEqual(self.errors(lib, api), [])

    def test_the_second_document_jobs_registration_fails(self):
        [error] = self.errors("""fn routes() {
            for path in ["/v2/browser/call", "/v2/mcp/call"] {
                app = app.route(path, any(relay).layer(DefaultBodyLimit::max(6 << 20)));
            }
            app.route(
                "/v2/mcp/call",
                post(relay).layer(DefaultBodyLimit::max(23 << 20)),
            )
        }""")
        self.assertIn(f"{self.LIB}:5: post /v2/mcp/call is already registered at {self.LIB}:3", error)

    def test_duplicates_fail_in_any_order_file_and_spelling(self):
        any_first = 'fn a() { r.route("/v2/x/{id}", any(a)); }'
        for first, second in (
            ('any(a)', 'get(b)'), ('get(a)', 'any(b)'), ('any(a)', 'any(b)'), ('get(a)', 'post(a).get(b)'),
            ('post(a)', 'call!(b)'), ('on(MethodFilter::PATCH, a)', 'patch(b)'), ('post(c)', 'verbs()'),
        ):
            with self.subTest(first=first, second=second):
                [error] = self.errors(
                    f'fn a() {{ r.route("/v2/x/{{id}}", {first}); }}',
                    f'macro_rules! call {{ ($c:ident) => {{ post($c) }}; }}\n'
                    f'fn verbs() -> MethodRouter {{ get(a).layer(limit()).post(b) }}\nfn b() {{ r.route("/v2/x/{{operation}}", {second}); }}',
                )
                self.assertIn("is already registered at", error)
        self.assertEqual(self.errors(any_first, 'fn b() { r.route("/v2/x/{id}/y", any(b)); }'), [])

    def test_a_method_repeated_in_one_chain_fails(self):
        [error] = self.errors('fn a() { r.route("/v2/x", get(a).layer(limit()).get(b)); }')
        self.assertIn("get /v2/x is already registered at", error)

    def test_a_fallback_that_reads_the_request_fails(self):
        route = 'fn a() { r.route("/v2/x", get(a))'
        for fallback in ("fallback(relay)", "fallback(|parts: Parts| relay(parts))", "fallback_service(app)"):
            with self.subTest(fallback=fallback):
                [error] = self.errors(f"{route}.{fallback}; }}")
                self.assertIn("a fallback reads no request", error)
        self.assertEqual(self.errors(f"{route}.fallback(|| async {{ missing_route() }}); }}"), [])

    def test_a_catch_all_route_fails(self):
        for path in ("/{*path}", "/v2/{*path}", "/v3/{*rest}", "/v3/tasks/{task}/{*route}", "/v4/{*path}"):
            for file, sources in ((self.LIB, ("{}", "")), (self.API, ("", "{}"))):
                with self.subTest(path=path, file=file):
                    route = f'fn a() {{ r.route("{path}", get(typed)); }}'
                    [error] = self.errors(*(source.format(route) for source in sources))
                    self.assertIn(f"{file}:1: name each path instead of the catch-all {path}", error)
        errors = self.errors('fn a() { for path in ["/v2/{*path}", "/v3/{*path}"] { r.route(path, any(relay)); } }')
        self.assertEqual(len(errors), 2)

    def test_an_untyped_dispatch_fails(self):
        route = 'fn a() { r.route("/v3/health", get(typed)); }'
        for source in (
            'fn a() { r.route("/v2/new", any(dispatch)); }', 'fn a() { r.route("/v2/new", post(dispatch)); }',
            'fn a() { let old = || any(dispatch);\tr.route("/v2/new", old()); }',
            f"{route} fn b() {{ r.fallback(dispatch); }}",
            f"{route} trait ControlPlane {{ async fn dispatch(&self, request: Parts, body: Bytes) -> Reply<Response>; }}",
        ):
            with self.subTest(source=source):
                [error] = self.errors(source)
                self.assertIn(f"{self.LIB}:1: give the route a typed handler instead of an untyped dispatch", error)
        [error] = self.errors(route, 'fn b() { r.route("/v2/new", post(dispatch)); }')
        self.assertIn(f"{self.API}:1: give the route a typed handler", error)

    def test_the_removed_catch_all_fails_in_the_real_router(self):
        lib = (static_checks.ROOT / self.LIB).read_text()
        merge = ".merge(api::task_pods("
        self.assertEqual(lib.count(merge), 1)
        errors = self.errors(lib.replace(merge, f'.route("/v2/{{*path}}", any(dispatch))\n\t\t{merge}'))
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("untyped dispatch", errors[0])
        self.assertIn("catch-all /v2/{*path}", errors[1])

    def test_a_module_without_routes_may_name_a_dispatch(self):
        route = 'fn a() { r.route("/v3/health", get(typed)); }'
        self.assertEqual(self.errors(route, "impl Jobs { async fn dispatch(&self) {} }"), [])

    def test_a_route_the_check_cannot_read_fails(self):
        for source in ('r.route(JOBS, post(a))', 'r.route("/v2/a", router())', 'r.nest("/v2", inner())',
                       'r.route("/v2/a", on(chosen(), a))'):
            with self.subTest(source=source):
                errors = self.errors(f"fn a() {{ {source}; }}")
                self.assertIn("so this check can read it", errors[0])

    def test_no_route_means_the_check_lost_its_source(self):
        [error] = self.errors("fn a() {}")
        self.assertIn("no route found", error)


class LifecycleSeamTests(unittest.TestCase):
    SEAM = "server/src/apps/execution/repositories/task_pods/lifecycle.rs"
    REPOSITORY = "server/src/apps/execution/repositories/task_pods/unsaved.rs"

    def tree(self, repository, elsewhere="fn other() {}"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(self.SEAM, "row.state = slot.state(); row.has_volume = true;")
        tree.write(self.REPOSITORY, repository)
        tree.write("server/src/apps/execution/repositories/store.rs", elsewhere)
        tree.write(
            "server/src/apps/execution/repositories/task_pods/tests/machines.rs",
            "layer.state = \"stowed\".into();",
        )
        return tree.commit()

    def test_only_the_seam_writes_state(self):
        clean = """
            if layer.has_volume => true,
            if layer.state == "unsaved" {}
            self.generation = r.generation;
            #[cfg(test)]
            mod tests { fn f() { layer.discarded = true; } }
        """
        update = """Query::update().table("execution_task_layers")
            .value("completion_sequence", 1).to_string(PostgresQueryBuilder)"""
        self.assertEqual(static_checks.check_lifecycle_seam(self.tree(clean, update).root), [])

    def test_a_write_outside_the_seam_fails(self):
        update = """Query::update().table("execution_task_layers")
            .value("result_parked", true)
            .value("has_volume", false).to_string(PostgresQueryBuilder);
            let sql = "UPDATE execution_task_pods SET ready = true WHERE id = $1";"""
        errors = static_checks.check_lifecycle_seam(self.tree("found.layer.discarded = true;", update).root)
        self.assertEqual(len(errors), 3, errors)
        text = "\n".join(errors)
        self.assertIn("unsaved.rs:1: do not set `discarded`", text)
        self.assertIn("store.rs:3: do not update `execution_task_layers.has_volume`", text)
        self.assertIn("`execution_task_pods.ready` in SQL", text)

    def test_a_checkpoint_tree_write_outside_the_seam_fails(self):
        update = """Query::update().table("execution_layer_checkpoints")
            .value("output_effective_work_version_id", id).to_string(PostgresQueryBuilder);"""
        errors = static_checks.check_lifecycle_seam(
            self.tree("row.materialization_state = \"ready\".into();", update).root
        )
        self.assertEqual(len(errors), 2, errors)
        text = "\n".join(errors)
        self.assertIn("do not set `materialization_state`", text)
        self.assertIn("execution_layer_checkpoints.output_effective_work_version_id", text)

    def test_writes_after_test_modules_and_alias_columns_are_checked(self):
        repository = """
            #[cfg(test)] mod tests;
            fn publish() { layer.discarded = true; }
            #[cfg(test)] mod local { fn fixture() { pod.ready = true; } }
            fn update() { Query::update().table(Alias::new("execution_task_pods"))
                .value(Alias::new("ready"), true); }
        """
        errors = static_checks.check_lifecycle_seam(self.tree(repository).root)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("discarded", errors[0])
        self.assertIn("execution_task_pods.ready", errors[1])

    def test_a_tree_without_the_seam_is_not_checked(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(self.REPOSITORY, "layer.state = x;").commit()
        self.assertEqual(static_checks.check_lifecycle_seam(tree.root), [])


class ProviderIoOutsideTransactionsTests(unittest.TestCase):
    def check(self, source, path="crates/aidash-application/src/memory.rs"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(path, source)
        return static_checks.check_provider_io_outside_transactions(tree.root, frozenset())

    def test_rejects_a_scope_held_across_an_extraction_helper(self):
        errors = self.check(
            """
            impl Engine<'_> {
                async fn extract(&self, text: &str) -> Result<Admitted> {
                    self.models.extract(text).await
                }
                async fn learn_evidence(&self, scope: &mut dyn MemoryScope, text: &str) -> Result<()> {
                    scope.current(bank, evidence).await?;
                    let extracted = self.extract(text).await?;
                    scope.propose(bank, extracted).await
                }
            }
            """
        )
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("learn_evidence", errors[0])

    def test_rejects_an_embedding_between_reads_of_the_scopes_lease(self):
        errors = self.check(
            """
            impl Scope<'_, '_> {
                async fn search(&mut self, text: &str) -> Result<Vec<Uuid>> {
                    let index = SemanticIndexe::locked(&mut **self.lease.tx(), thread, false).await?;
                    let embedded = self.models.embed(model, text, allowance).await?;
                    self.query_points(&index, &embedded).await
                }
            }
            """,
            path="server/src/apps/knowledge/repositories/memory_scope.rs",
        )
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("search", errors[0])

    def test_a_call_after_leaving_the_database_passes(self):
        errors = self.check(
            """
            impl Engine<'_> {
                async fn extract(&self, text: &str) -> Result<Admitted> {
                    self.models.extract(text).await
                }
                async fn learn_evidence(&self, scope: &mut dyn MemoryScope, text: &str) -> Result<()> {
                    scope.current(bank, evidence).await?;
                    scope.leave().await?;
                    let extracted = self.extract(text).await?;
                    scope.reenter().await?;
                    scope.propose(bank, extracted).await
                }
            }
            """
        )
        self.assertEqual(errors, [])

    def test_a_second_call_after_coming_back_is_rejected(self):
        errors = self.check(
            """
            async fn consolidate(scope: &mut dyn MemoryScope) -> Result<()> {
                scope.leave().await?;
                let first = models.consolidate(a).await?;
                scope.reenter().await?;
                let second = models.derive(b).await?;
                Ok(())
            }
            """
        )
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("models.derive(", errors[0])

    def test_a_listed_path_is_skipped(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-application/src/memory.rs",
            """
            async fn recall_in(scope: &mut dyn MemoryScope) -> Result<()> {
                models.rerank(a).await
            }
            """,
        )
        self.assertEqual(
            static_checks.check_provider_io_outside_transactions(
                tree.root,
                frozenset({("crates/aidash-application/src/memory.rs", "recall_in")}),
            ),
            [],
        )


class RunnerOutsideLocksTests(unittest.TestCase):
    def test_clean_split_passes(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn load(locked: &mut Locked<'_>) -> Result<()> {
                let _ = sqlx::query("SELECT 1 FOR UPDATE");
                Ok(())
            }

            async fn fetch(store: &Store) -> Result<()> {
                let runner = crate::bootstrap::operation_runner(store)?;
                runner.quiesce_layer(&binding).await
            }
            """,
        )
        self.assertEqual(static_checks.check_runner_outside_locks(tree.root), [])

    def test_rejects_outside_work_in_a_fork_of_the_lease(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn held(outside: &mut OutsideTx, call: &CallLease) -> Result<()> {
                let mut access = Access::under_lease(call.access()?).await?;
                let written = files::write(outside, &pod).await;
                access.finish(written).await
            }

            async fn phased(outside: &mut OutsideTx, call: &mut CallLease) -> Result<()> {
                let mut access = Access::under_lease(call.access()?).await?;
                scope.outside = placed;
                let admitted = admit(&mut access).await;
                access.finish(admitted).await?;
                call.release().await?;
                files::write(outside, &pod).await
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root)
        self.assertEqual([e.split(": ")[0] for e in errors], ["server/src/app.rs:4"], errors)

    def test_rejects_outside_work_in_eager_closing_arg_and_after_other_close(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn eager(outside: &mut OutsideTx, call: &CallLease) -> Result<()> {
                let access = Access::under_lease(call.access()?).await?;
                access.finish(files::write(outside, &pod).await).await
            }

            async fn wrong_receiver(outside: &mut OutsideTx, call: &CallLease, other: Access) -> Result<()> {
                let access = Access::under_lease(call.access()?).await?;
                other.finish(Ok(())).await?;
                let written = files::write(outside, &pod).await;
                access.finish(written).await
            }

            async fn released(outside: &mut OutsideTx, call: &mut CallLease) -> Result<()> {
                let access = Access::under_lease(call.access()?).await?;
                let result = work(&access).await;
                access.finish(result).await?;
                call.release().await?;
                files::write(outside, &pod).await
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root)
        self.assertEqual(
            [e.split(": ")[0] for e in errors],
            ["server/src/app.rs:4", "server/src/app.rs:10"],
            errors,
        )

    def test_rejects_clients_in_transaction_scopes(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            struct Mixed<'a> { access: &'a mut Access, transport: &'a dyn RunnerTransport }
            struct Pair(Transaction, Box<runner::RunnerHttp>);
            struct Another { db: Locked<'static>, http: Option<RunnerHttp> }
            struct Plan { http: RunnerHttp, id: Uuid }
            struct Scope { tx: Transaction, /* runner: RunnerHttp */ }
            #[cfg(test)]
            struct Fixture { tx: Transaction, runner: RunnerHttp }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root)
        self.assertEqual(len(errors), 3, errors)
        for name, error in zip(["Mixed", "Pair", "Another"], errors):
            self.assertIn(name, error)

    def test_rejects_local_runner_helpers_even_without_direct_request_tokens(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn under_access(access: &mut Access) { stop(client).await }
            async fn under_row_lock() { q.lock(LockType::Update); Self::fetch (http).await }
            async fn under_tx(tx: &Transaction) { obj.read_copy(snapshot).await }
            async fn stop(client: &dyn RunnerTransport) { other::stop_it(client).await }
            async fn fetch(http: &RunnerHttp) { http.health().await }
            async fn read_copy(&self, snapshot: &Snapshot) { snapshot.entries().await }
            async fn clean(tx: &Transaction) { let s = "stop(x)"; /* fetch(x) */ }
            async fn unlocked() { stop(client).await }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root)
        self.assertEqual(len(errors), 3, errors)
        for name, error in zip(["under_access", "under_row_lock", "under_tx"], errors):
            self.assertIn(name, error)

    def test_rejects_runner_call_under_lock_or_transaction(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            #[cfg(test)]
            mod tests;

            async fn with_locked(locked: &mut Locked<'_>) {
                let _ = Snapshot::of_layer(store, locked.tx(), pod).await;
            }

            async fn with_for_update(store: &Store) {
                let _ = "SELECT * FROM execution_task_layers FOR UPDATE";
                let _ = crate::bootstrap::operation_runner(store);
            }

            async fn with_tx(tx: &mut Transaction) {
                let _ = runner.request (req).await;
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
        self.assertEqual(len(errors), 3)
        self.assertIn("with_locked", errors[0])
        self.assertIn("with_for_update", errors[1])
        self.assertIn("with_tx", errors[2])

    def test_rejects_thread_wipe_io_on_an_already_bound_runner(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn probe(tx: &mut Transaction, reader: &Runner) {
                reader.thread_wipe_probe(placement, thread, ticket).await?;
            }

            async fn clear(locked: &mut Locked<'_>, writer: &Runner) {
                writer
                    .wipe_thread_layer(settings, thread, ticket, expected)
                    .await?;
            }

            async fn unlocked(writer: &Runner) {
                writer.wipe_thread_layer(settings, thread, ticket, expected).await?;
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
        self.assertEqual(len(errors), 2)
        self.assertIn("probe must not call Runner", errors[0])
        self.assertIn("clear must not call Runner", errors[1])

    def test_ignores_cfg_test_and_unit_test_functions(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            #[tokio::test]
            async fn test_ok(tx: &mut Transaction) {
                let _ = operation_runner(store);
            }

            #[cfg(test)]
            mod tests {
                async fn helper(locked: &mut Locked<'_>) {
                    let _ = quiesce_layer(x);
                }
            }
            """,
        )
        self.assertEqual(static_checks.check_runner_outside_locks(tree.root), [])

    def test_a_judge_evidence_snapshot_is_data_and_a_layer_snapshot_is_not(self):
        for kind, expected in (("evidence::Snapshot", 0), ("snapshot::Snapshot", 1), ("Snapshot", 1)):
            with self.subTest(kind=kind):
                tree = Tree()
                self.addCleanup(tree.cleanup)
                tree.write(
                    "server/src/apps/identity/services/execution/conductor/work_queues/judge.rs",
                    f"fn payload(snapshot: &{kind}) {{ let _: Option<&RunnerHttp> = None; }}\n"
                    "async fn record(tx: &mut dyn TransactionExecutor) { payload(x); }\n",
                )
                errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
                self.assertEqual(len(errors), expected, errors)

    def test_rejects_runner_methods_on_reconciliation_ports(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-application/src/ports/capabilities/reclamation.rs",
            """
            pub trait ReclamationScope {
                async fn request(&self);
            }
            """,
        )
        tree.write(
            "crates/aidash-application/src/ports/capabilities/reconciliation.rs",
            """
            pub trait OperationReconciliationScope {
                async fn health(&self);
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
        self.assertEqual(len(errors), 2)
        self.assertIn("ReclamationScope", errors[0])
        self.assertIn("OperationReconciliationScope", errors[1])

    def test_detects_lock_calls_and_respects_known_exceptions(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn by_select_for_update(pool: &Pool) {
                let _ = q.select_for_update().snapshot_stream(&b, &p).await;
            }

            async fn by_lock_type(pool: &Pool) {
                let _ = q.lock (LockType::Shared).all(&db).await;
                let _ = bound_runner(store);
            }

            async fn by_advisory(pool: &Pool) {
                let _ = sqlx::query("SELECT pg_advisory_xact_lock(1)");
                let _ = Snapshot::archive(s);
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
        self.assertEqual(len(errors), 3)
        reduced = static_checks.check_runner_outside_locks(
            tree.root,
            known_exceptions=frozenset({("server/src/app.rs", "by_lock_type")}),
        )
        self.assertEqual(len(reduced), 2)

    def test_handles_lifetimes_and_raw_sql_strings(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/app.rs",
            """
            async fn with_raw_sql<'a>(pool: &'a Pool) -> &'a str {
                let sql = r#"SELECT id FROM execution_task_layers WHERE tenant = 'a' FOR UPDATE"#;
                let _ = operation_runner(store);
                sql
            }
            """,
        )
        errors = static_checks.check_runner_outside_locks(tree.root, known_exceptions=frozenset())
        self.assertEqual(len(errors), 1)
        self.assertIn("with_raw_sql", errors[0])


class RunnerIdentityTests(unittest.TestCase):
    CONTRACT = "crates/aidash-runner-protocol/src/canonical.rs"
    PROOF = "crates/aidash-runner-proof/src/lib.rs"
    EXECUTION = "runner/crates/aidash-runner/src/execution_pod.rs"
    GUEST = "runner/crates/aidash-runner/src/guest.rs"
    SUPERVISE = "runner/crates/aidash-pod-helper/src/supervise.rs"

    def setUp(self):
        self.tree = Tree()
        self.addCleanup(self.tree.cleanup)
        self.sources = {
            name: (static_checks.ROOT / name).read_text()
            for name in (self.CONTRACT, self.PROOF, self.EXECUTION, self.GUEST, self.SUPERVISE)
        }
        for name, text in self.sources.items():
            self.tree.write(name, text)

    def errors_after(self, name, old, new):
        text = self.sources[name]
        self.assertIn(old, text)
        self.tree.write(name, text.replace(old, new))
        errors = static_checks.check_runner_identity(self.tree.root)
        self.tree.write(name, text)
        return errors

    def test_the_shared_proof_passes(self):
        self.assertEqual(static_checks.check_runner_identity(self.tree.root), [])

    def test_a_request_with_a_run_credential_is_digested_without_it(self):
        [error] = self.errors_after(self.CONTRACT, '"proxy_credential"', '"other"')
        self.assertIn("proxy_credential", error)

    def test_each_proof_covers_its_canonical_wire(self):
        for old, new, function in (
            ("Sha256::digest(request_wire(request))", "Sha256::digest(request.to_string())", "request_identity"),
            ("Sha256::digest(allocation_wire(receipt))", "Sha256::digest(receipt.to_string())", "allocation_digest"),
            ("receipt_wire(result).as_bytes()", "result.to_string().as_bytes()", "receipt_proof"),
            ("receipt_proof(result, key).finalize()", "other(result, key).finalize()", "sign_receipt"),
            ("receipt_proof(result, key).verify_slice", "other(result, key).verify_slice", "verify_receipt"),
        ):
            with self.subTest(function=function):
                [error] = self.errors_after(self.PROOF, old, new)
                self.assertIn(f"compute {function} over", error)

    def test_the_runner_and_the_helper_use_the_shared_proof(self):
        for name, old, new, function in (
            (self.EXECUTION, "= request_identity(&json!(req))", "= hash(&req)", "accept_command"),
            (self.EXECUTION, "&& verify_receipt(", "&& accept(", "proof"),
            (self.GUEST, "= request_identity(&json!(request))", "= hash(&request)", "python_cell"),
            (self.SUPERVISE, "json!(sign_receipt(", "json!(hash(", "sign"),
            (self.SUPERVISE, "use aidash_runner_proof::", "use crate::receipt::", "sign"),
        ):
            with self.subTest(name=name, old=old):
                [error] = self.errors_after(name, old, new)
                self.assertIn(name, error)
                self.assertIn(f"in {function} ", error)


class RunnerProofBoundaryTests(unittest.TestCase):
    def test_only_the_proof_crate_defines_proofs(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("crates/aidash-runner-proof/src/lib.rs", "pub fn sign_receipt(result: &Value) -> String {}\n")
        tree.write(
            "runner/src/lib.rs",
            "pub use aidash_runner_proof::{sign_receipt, verify_receipt};\n"
            "// fn sign_receipt(result) moved to aidash-runner-proof\n"
            "pub fn verify_receipts(all: &[Value]) {}\nfn keeps_the_request_identity() {}\n",
        )
        tree.commit()
        self.assertEqual(static_checks.check_runner_proof_boundary(tree.root), [])
        names = ("sign_receipt", "verify_receipt", "hmac_sha256", "allocation_digest", "request_identity")
        tree.write("runner/src/canonical.rs", "".join(f"pub(crate) fn {name}(value: &Value) {{}}\n" for name in names))
        tree.commit()
        errors =static_checks.check_runner_proof_boundary(tree.root)
        self.assertEqual(len(errors), len(names))
        for line, error in enumerate(errors, 1):
            self.assertIn(f"runner/src/canonical.rs:{line}:", error)


class SharedManifestTests(unittest.TestCase):
    def test_shared_crates_inherit_nothing(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        protocol, proof = (f"crates/aidash-runner-{name}/Cargo.toml" for name in ("protocol", "proof"))
        for name in (protocol, proof):
            tree.write(name, (static_checks.ROOT / name).read_text())
        self.assertEqual(static_checks.check_shared_manifests(tree.root), [])
        for text, where in (
            ("[package]\nversion.workspace = true\n", "package.version"),
            ("[lints]\nworkspace = true\n", "lints"),
            ("[dependencies]\nserde.workspace = true\n", "dependencies.serde"),
            ("[dev-dependencies]\nserde = { workspace = true }\n", "dev-dependencies.serde"),
            ("[build-dependencies]\ncc.workspace = true\n", "build-dependencies.cc"),
            ("[target.'cfg(unix)'.dependencies]\nlibc.workspace = true\n", "target.cfg(unix).dependencies.libc"),
            ("[workspace]\n", "the top level"),
        ):
            with self.subTest(where=where):
                tree.write(proof, text)
                [error] = static_checks.check_shared_manifests(tree.root)
                self.assertIn(proof, error)
                self.assertIn(f"at {where} ", error)


class CargoLockTests(unittest.TestCase):
    def test_every_lock_file_names_what_a_shared_crate_needs(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("Cargo.toml", "[workspace.dependencies]\nweb = { version = '1', package = 'real-web' }\n")
        tree.write(
            "crates/shared/Cargo.toml",
            "[package]\nname = 'shared'\n[dependencies]\nflate2 = '1'\nweb.workspace = true\n"
            "extra = { version = '1', optional = true }\n[dev-dependencies]\nrstest = '1'\n",
        )
        lock = "[[package]]\nname = 'shared'\nversion = '0.1.0'\ndependencies = ['real-web 1.0.0'{}]\n"
        tree.write("Cargo.lock", lock.format(", 'flate2'"))
        tree.write("enterprise/Cargo.lock", lock.format(", 'flate2'"))
        tree.commit()
        self.assertEqual(static_checks.check_cargo_locks(tree.root), [])
        tree.write("enterprise/Cargo.lock", lock.format(""))
        [error] = static_checks.check_cargo_locks(tree.root)
        self.assertIn("enterprise/Cargo.lock: shared needs flate2", error)


    def test_a_workspace_root_package_uses_its_own_dependency_aliases(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "Cargo.toml",
            "[package]\nname = 'wsroot'\nversion = '0.1.0'\nedition = '2024'\n"
            "[workspace]\nmembers = ['dep']\n"
            "[workspace.dependencies]\nlegacy-alias = { package = 'real-web', path = 'dep' }\n"
            "[dependencies]\nlegacy-alias.workspace = true\n",
        )
        tree.write("dep/Cargo.toml", "[package]\nname = 'real-web'\nversion = '0.1.0'\nedition = '2024'\n")
        # This is the dependency name Cargo records for the alias.
        lock = (
            "version = 4\n"
            "[[package]]\nname = 'real-web'\nversion = '0.1.0'\n"
            "[[package]]\nname = 'wsroot'\nversion = '0.1.0'\ndependencies = [{}]\n"
        )
        tree.write("Cargo.lock", lock.format("'real-web'")).commit()
        self.assertEqual(static_checks.check_cargo_locks(tree.root), [])
        tree.write("Cargo.lock", lock.format(""))
        [error] = static_checks.check_cargo_locks(tree.root)
        self.assertIn("Cargo.lock: wsroot needs real-web", error)

    def test_an_explicit_package_workspace_overrides_a_nearer_workspace(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "Cargo.toml",
            "[workspace]\nmembers = ['nested/member', 'dep']\nresolver = '3'\n"
            "[workspace.dependencies]\nlegacy-alias = { package = 'real-web', path = 'dep' }\n",
        )
        tree.write("dep/Cargo.toml", "[package]\nname = 'real-web'\nversion = '0.1.0'\nedition = '2024'\n")
        tree.write(
            "nested/Cargo.toml",
            "[workspace]\nmembers = ['other']\nresolver = '3'\n"
            "[workspace.dependencies]\nlegacy-alias = { package = 'wrong-web', path = 'other' }\n",
        )
        tree.write(
            "nested/other/Cargo.toml",
            "[package]\nname = 'wrong-web'\nversion = '0.1.0'\nedition = '2024'\n",
        )
        tree.write(
            "nested/member/Cargo.toml",
            "[package]\nname = 'consumer'\nversion = '0.1.0'\nedition = '2024'\nworkspace = '../..'\n"
            "[dependencies]\nlegacy-alias.workspace = true\n",
        )
        lock = (
            "version = 4\n"
            "[[package]]\nname = 'consumer'\nversion = '0.1.0'\ndependencies = [{}]\n"
            "[[package]]\nname = 'real-web'\nversion = '0.1.0'\n"
        )
        tree.write("Cargo.lock", lock.format("'real-web'")).commit()
        self.assertEqual(static_checks.check_cargo_locks(tree.root), [])
        tree.write("Cargo.lock", lock.format("'wrong-web'"))
        [error] = static_checks.check_cargo_locks(tree.root)
        self.assertIn("Cargo.lock: consumer needs real-web", error)


class RunnerDockerManifestTests(unittest.TestCase):
    def setUp(self):
        self.tree = Tree()
        self.addCleanup(self.tree.cleanup)
        for name in static_checks.RUNNER_DOCKERFILES:
            self.tree.write(name, (static_checks.ROOT / name).read_text())

    def errors_after(self, name, old, new, count=-1):
        text = (static_checks.ROOT / name).read_text()
        self.assertIn(old, text)
        self.tree.write(name, text.replace(old, new, count))
        errors = static_checks.check_runner_docker_manifests(self.tree.root)
        self.tree.write(name, text)
        return errors

    def test_the_current_images_pass(self):
        self.assertEqual(static_checks.check_runner_docker_manifests(self.tree.root), [])

    def test_an_image_may_not_take_the_root_manifest(self):
        anchor = "COPY crates/aidash-runner-protocol/"
        for name in static_checks.RUNNER_DOCKERFILES:
            for copy in ("COPY Cargo.toml ./", "COPY Cargo.toml Cargo.lock /build/", "ADD ./Cargo.* ./",
                         'COPY ["Cargo.toml", "./"]', "COPY . ."):
                with self.subTest(name=name, copy=copy):
                    [error] = self.errors_after(name, anchor, f"{copy}\n{anchor}", 1)
                    self.assertIn(f"{name}: stage 1 must not copy the root Cargo.toml", error)

    def test_an_image_may_not_generate_a_manifest(self):
        for run in ("RUN sed -e 's/a/b/' \\\n    runner/Cargo.toml > Cargo.toml", "RUN echo '[workspace]' > Cargo.toml"):
            with self.subTest(run=run):
                [error] = self.errors_after("runner/Dockerfile", "ARG CARGO_BUILD_JOBS=2", run)
                self.assertIn("must not generate a Cargo.toml", error)

    def test_every_runner_builder_copies_both_shared_crates(self):
        for name, stages in (("runner/Dockerfile", (1,)), ("runner/control.Dockerfile", (1, 3))):
            for crate in ("aidash-runner-protocol", "aidash-runner-proof"):
                with self.subTest(name=name, crate=crate):
                    errors = self.errors_after(name, f"COPY crates/{crate}/ crates/{crate}/\n", "")
                    self.assertEqual(
                        errors,
                        [f"{name}: stage {stage} builds runner/Cargo.toml and must copy crates/{crate}/" for stage in stages],
                    )


class ServerImageAppsTests(unittest.TestCase):
    def setUp(self):
        self.tree = Tree()
        self.addCleanup(self.tree.cleanup)
        for name in static_checks.SERVER_DOCKERFILES:
            self.tree.write(name, (static_checks.ROOT / name).read_text())

    def test_the_current_images_pass(self):
        self.assertEqual(static_checks.check_server_image_apps(self.tree.root), [])

    def test_every_image_that_starts_the_server_carries_the_apps(self):
        for name, stages in (("Dockerfile", ("dev-backend", "runtime")), ("enterprise/Dockerfile", ("runtime",))):
            with self.subTest(name=name):
                text = (static_checks.ROOT / name).read_text()
                self.tree.write(name, text.replace("COPY apps /app/apps\n", ""))
                errors = static_checks.check_server_image_apps(self.tree.root)
                self.tree.write(name, text)
                self.assertEqual(len(errors), len(stages))
                for stage, error in zip(stages, errors):
                    self.assertIn(f"{name}: `FROM debian:bookworm-slim AS {stage}` starts the server", error)


class RunnerImageSourceTests(unittest.TestCase):
    CONTROL = "runner/control.Dockerfile"

    def setUp(self):
        self.tree = Tree()
        self.addCleanup(self.tree.cleanup)
        for name in ("runner/Dockerfile", self.CONTROL):
            text = (static_checks.ROOT / name).read_text()
            self.tree.write(name, text)
            for stage in static_checks._docker_stages(text):
                for instruction, arguments in stage:
                    for source in static_checks._context_sources(arguments) if instruction == "COPY" else ():
                        if source != "runner":
                            self.tree.write(source.replace("[ap]*robe", "probe") + ("" if "." in source else "/file"), "")

    def errors_after(self, old, new, name=CONTROL):
        text = (self.tree.root / name).read_text()
        self.assertIn(old, text)
        self.tree.write(name, text.replace(old, new, 1))
        errors = static_checks.check_runner_image_sources(self.tree.root)
        self.tree.write(name, text)
        return errors

    def test_the_current_images_pass(self):
        self.assertEqual(static_checks.check_runner_image_sources(static_checks.ROOT), [])
        self.assertEqual(static_checks.check_runner_image_sources(self.tree.root), [])

    def test_a_source_must_exist_and_belong_to_the_runner(self):
        copy = "COPY runner/browser/state.mjs /opt/aidash/browser/"
        [error] = self.errors_after(copy, f"COPY runner/mcp_session.py /opt/aidash/\n{copy}", "runner/Dockerfile")
        self.assertIn("runner/mcp_session.py does not exist", error)
        self.tree.write("server/a.py", "")
        [error] = self.errors_after(copy, f"COPY server/a.py /opt/aidash/\n{copy}", "runner/Dockerfile")
        self.assertIn("do not copy server/a.py", error)

    def test_the_probe_glob_takes_either_probe_and_nothing_else(self):
        self.tree.write("runner/admission_probe.py", "")
        self.assertEqual(static_checks.check_runner_image_sources(self.tree.root), [])
        self.tree.write("runner/another_probe.py", "")
        [error] = static_checks.check_runner_image_sources(self.tree.root)
        self.assertIn("also matches ['another_probe.py']", error)

    def test_sandbox_installs_the_selected_probe_at_the_runner_path(self):
        dockerfile = (self.tree.root / "runner/Dockerfile").read_text()
        copy = "COPY runner/[ap]*robe.py /opt/aidash/"
        install = dockerfile.split(copy, 1)[1].strip().splitlines()
        command = next(line for line in install if not line.startswith("#"))
        prefix = "RUN cd /opt/aidash && "
        self.assertTrue(command.startswith(prefix))
        runner = (ROOT / "runner/crates/aidash-runner/src/admission.rs").read_text()
        self.assertIn('"/opt/aidash/probe.py"', runner)
        for names in [("probe.py",), ("admission_probe.py",), ("probe.py", "admission_probe.py")]:
            with self.subTest(names=names), tempfile.TemporaryDirectory() as directory:
                for name in names:
                    (Path(directory) / name).write_text(name)
                subprocess.run(["sh", "-ec", command[len(prefix):]], cwd=directory, check=True)
                self.assertEqual((Path(directory) / "probe.py").read_text(), names[-1])

    def test_the_trusted_images_take_only_their_own_files(self):
        self.tree.write("runner/install.py", "")
        enrol = "COPY runner/workload_enrol.py /opt/aidash/"
        [error] = self.errors_after(enrol, f"{enrol}\nCOPY runner/install.py /opt/aidash/")
        self.assertIn("control must copy exactly", error)
        [error] = self.errors_after("FROM scratch AS pod-base", "FROM scratch AS pod-base\nCOPY runner/install.py /")
        self.assertIn("pod-base must hold only", error)
        [error] = self.errors_after('ENTRYPOINT ["/opt/aidash/aidash-runner"]', 'ENTRYPOINT ["python3"]')
        self.assertIn("control needs `ENTRYPOINT", error)

    def test_bases_are_pinned(self):
        text = (self.tree.root / self.CONTROL).read_text()
        base = text.split()[1]
        [error] = self.errors_after(base, base.partition("@")[0])
        self.assertIn("by digest", error)


class RunnerPythonImportTests(unittest.TestCase):
    def errors(self, name, text):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return static_checks.check_runner_python_imports(tree.write(name, text).commit().root)

    def test_active_modules_and_unrelated_words_pass(self):
        self.assertEqual(self.errors("runner/test_a.py", "import json, python_session\nfrom journal_client import read\n"
                                                         "import importlib.machinery\nsession = control = None\n"), [])
        self.assertEqual(self.errors(".github/workflows/ci.yml", "# control and session\nrun: python3 -c 'import json'\n"), [])

    def test_a_removed_module_fails_wherever_it_is_imported(self):
        for name, text in (
            ("runner/crates/aidash-pod-helper/tests/interop.py", "import json\nimport ctl\n"),
            ("runner/fixtures/a.py", "import json\ndef start():\n    from helper_transport import send\n"),
            ("runner/test_b.py", "import json, mcp_session as bridge\n"),
        ):
            with self.subTest(name=name):
                [error] = self.errors(name, text)
                self.assertIn("was removed with the Python Runner", error)

    def test_a_workflow_step_may_not_import_one(self):
        errors = self.errors(".github/workflows/ci.yml",
                             "run: python3 -c \"import sys; import control, task_pods, task_pod_watch\"\n"
                             "run: |\n  python3 - <<'PY'\n  from session import Browser\n  PY\n")
        self.assertEqual([error.split(" was")[0] for error in errors], [
            ".github/workflows/ci.yml:1: control", ".github/workflows/ci.yml:1: task_pods",
            ".github/workflows/ci.yml:1: task_pod_watch", ".github/workflows/ci.yml:4: session",
        ])


class RunnerFixtureTests(unittest.TestCase):
    def errors(self, source="", requests=({"scenario": "a", "path": "/a"},)):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.RUNNER_FIXTURES[0], json.dumps(requests))
        for name in static_checks.RUNNER_FIXTURES[1:]:
            tree.write(name, json.dumps([{"scenario": "a", "path": "/a"}]))
        tree.write(f"{static_checks.RUNNER_TESTS}/control/a.rs", source)
        return static_checks.check_runner_fixtures(tree.commit().root)

    def test_the_current_fixtures_and_tests_pass(self):
        self.assertEqual(static_checks.check_runner_fixtures(static_checks.ROOT), [])

    def test_every_entry_needs_a_unique_scenario(self):
        self.assertIn("needs a scenario ID", self.errors(requests=[{"path": "/a"}])[0])
        self.assertIn("needs a scenario ID", self.errors(requests=[{"scenario": " ", "path": "/a"}])[0])
        self.assertIn("a is not unique", self.errors(requests=[{"scenario": "a"}, {"scenario": "a"}])[0])

    def test_lookup_by_scenario_passes(self):
        self.assertEqual(self.errors("""fn a() {
	let cases = requests();
	for case in &cases {
		case["body"].clone();
	}
}
fn b(cases: &[u8]) {
	cases[0];
}
"""), [])

    def test_a_position_fails_directly_and_through_a_variable(self):
        for line in ("requests()[29][\"body\"].clone();", "super::responses()[0];", "requests().get(3);",
                     "let mut cases = requests();\n\tcases[1][\"body\"] = x;",
                     "let expected: Vec<Value> = responses();\n\tfor case in &expected[1..=2] {}",
                     "let expected = responses();\n\t&expected[if i == 0 { 5 } else { i + 6 }];"):
            with self.subTest(line=line):
                [error] = self.errors(f"fn a() {{\n\t{line}\n}}\n")
                self.assertIn("look the fixture up by scenario ID", error)

    def test_a_consumer_in_another_crate_may_not_match_the_path(self):
        source = """fn a() {
	let cases: Value = serde_json::from_str(include_str!("../../runner/fixtures/runner-responses.json")).unwrap();
	cases.as_array().unwrap().iter().%s;
}
"""
        rejected = ["server/src/a.rs:3: look the fixture up by scenario ID, not by path (#2119)"]
        for lookup, expected in (
            ('find(|v| v["scenario"] == "a")', []),
            ('find(|v| v["path"] == PATH)', rejected),
            ('filter(|v| v["path"] == "/a").nth(1)', rejected),
        ):
            with self.subTest(lookup=lookup):
                tree = Tree()
                self.addCleanup(tree.cleanup)
                for fixture in static_checks.RUNNER_FIXTURES:
                    tree.write(fixture, json.dumps([{"scenario": "a", "path": "/a"}]))
                tree.write("server/src/a.rs", source % lookup)
                self.assertEqual(static_checks.check_runner_fixtures(tree.commit().root), expected)


class MigrationTests(unittest.TestCase):
    def tree(self, test_source=MIGRATIONS_TEST_STRUCTURAL):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/migrations/execution/0001_a.rs", migration("execution", "0001_a"))
        tree.write(
            "server/migrations/execution/0002_b_state.rs",
            migration("execution", "0002_b_state", ("execution", "0001_a"), state_only=True, trailing_comma=True),
        )
        tree.write("server/src/apps/execution/tests/migrations.rs", test_source)
        return tree

    def test_a_consistent_history_passes(self):
        self.assertEqual(static_checks.check_migrations(self.tree().root), [])

    def test_tenant_owned_table_needs_a_direct_physical_reference(self):
        tree = self.tree()
        tree.write(
            "server/src/database/classification.rs",
            'table("execution", "waits", TenantOwned), table("execution", "locks", DeploymentWide),',
        )
        table = 'Operation::CreateTable { name: "waits".into(), constraints: vec![] }'
        key = """Operation::AddConstraintDefinition {
            table: "waits".into(),
            constraint: Constraint::ForeignKey {
                columns: vec!["tenant".into()],
                referenced_table: "tenants".into(),
                referenced_columns: vec!["name".into()],
            },
        }"""
        tree.write("server/migrations/execution/0002_b_state.rs", migration(
            "execution", "0002_b_state", ("execution", "0001_a"), state_only=True
        ) + key)
        source = migration("execution", "0001_a") + table
        path = "server/migrations/execution/0001_a.rs"
        tree.write(path, source + key.replace('"tenants"', '"tasks"'))
        self.assertEqual(static_checks.check_migrations(tree.root), [
            "waits: missing tenant foreign key to tenants(name)"
        ])
        tree.write(path, source + key)
        self.assertEqual(static_checks.check_migrations(tree.root), [])

    def test_tenant_reference_validation_runs_in_deployment_scope(self):
        # PostgreSQL scans existing rows under forced RLS to validate these keys.
        for app, name in (("execution", "0296_tenant_references"), ("workspaces", "0141_tenant_references")):
            with self.subTest(app=app):
                root = ROOT / "server/migrations" / app
                source = (root / f"{name}.rs").read_text()
                before_keys, keys, _ = source.partition("Operation::AddConstraintDefinition")
                self.assertTrue(keys)
                self.assertIn(".atomic(true)", before_keys)
                asset = f"sql/forward/{name}.sql"
                self.assertIn(f'include_str!("{asset}")', before_keys)
                self.assertEqual((root / asset).read_text().strip(), "SET LOCAL aidash.scope = 'deployment';")

    def test_filesystem_source_needs_inline_operations_and_columns(self):
        tree = self.tree()
        path = "server/migrations/execution/0001_a.rs"
        source = migration("execution", "0001_a")
        for expr, helper in [
            ('.add_operation(plain_index("records"))', "plain_index"),
            ('.add_operation(Operation::AddColumn {\n    column: nullable("id"),\n})', "nullable"),
        ]:
            with self.subTest(helper=helper):
                tree.write(path, source.replace("\n}", "\n" + expr + "\n}"))
                errors = static_checks.check_migrations(tree.root)
                self.assertTrue(any(path in e and helper in e for e in errors), errors)
        inline = '.add_operation(Operation::AddColumn {\n    column: ColumnDefinition::new("id", FieldType::Uuid),\n})'
        tree.write(path, source.replace("\n}", "\n" + inline + "\n}"))
        self.assertEqual(static_checks.check_migrations(tree.root), [])

    def test_two_migrations_on_one_parent_are_two_heads(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0002_c.rs", migration("execution", "0002_c", ("execution", "0001_a")))
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any("execution has 2 heads (0002_b_state, 0002_c)" in error for error in errors), errors)

    def test_a_cross_app_dependency_consumes_a_head(self):
        tree = self.tree()
        tree.write("server/migrations/identity/0001_x.rs", migration("identity", "0001_x"))
        tree.write("server/migrations/identity/0002_y.rs", migration("identity", "0002_y"))
        tree.write(
            "server/migrations/identity/0003_z.rs",
            # identity/0001_x has no identity successor, but 0003_z reaches it through execution/0003_d.
            migration("identity", "0003_z", ("identity", "0002_y"), ("execution", "0003_d")),
        )
        tree.write(
            "server/migrations/execution/0003_d.rs",
            migration("execution", "0003_d", ("execution", "0002_b_state"), ("identity", "0001_x")),
        )
        self.assertEqual(static_checks.check_migrations(tree.root), [])

    def test_a_missing_dependency_is_named(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0003_c.rs", migration("execution", "0003_c", ("execution", "0009_gone")))
        errors = static_checks.check_migrations(tree.root)
        self.assertIn("execution/0003_c depends on execution/0009_gone, which does not exist", errors)

    def test_a_file_must_match_its_declared_name(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0003_c.rs", migration("execution", "0003_other", ("execution", "0002_b_state")))
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any("declares execution/0003_other" in error for error in errors), errors)

    def test_a_cycle_is_reported(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0001_a.rs", migration("execution", "0001_a", ("execution", "0002_b_state")))
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any(error.startswith("migration dependency cycle") for error in errors), errors)

    def test_global_literal_pins_in_migrations_test_are_rejected(self):
        pinned = MIGRATIONS_TEST_PINNED.format(head="0002_b_state", count=1, probe="0003") + (
            '\nlet _ = "migrations/marketplace/0014_reversible_probe.rs";\n'
        )
        errors = static_checks.check_migrations(self.tree(test_source=pinned).root)
        self.assertTrue(any('do not pin literal head("execution")' in e for e in errors), errors)
        self.assertTrue(any("do not pin an exact state_only count (1)" in e for e in errors), errors)
        self.assertTrue(any("do not hardcode 0003_policy_probe" in e for e in errors), errors)
        self.assertTrue(any("do not hardcode 0014_reversible_probe" in e for e in errors), errors)

    def test_duplicate_adr_numbers_are_rejected(self):
        tree = self.tree()
        tree.write("docs/adr/0263-a.md", "# A\n")
        tree.write("docs/adr/0264-b.md", "# B\n")
        self.assertEqual(static_checks.check_adr_numbers(tree.root), [])
        tree.write("docs/adr/0263-collision.md", "# Collision\n")
        errors = static_checks.check_adr_numbers(tree.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("duplicate ADR number 0263", errors[0])

    def test_state_only_migrations_enforce_naming(self):
        tree = self.tree()
        tree.write(
            "server/migrations/execution/0003_surprise.rs",
            migration("execution", "0003_surprise", ("execution", "0002_b_state"), state_only=True),
        )
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any("must end with _state, _merge, _relation, _relations" in e for e in errors), errors)

    def test_state_only_migrations_reject_real_run_sql(self):
        tree = self.tree()
        path = "server/migrations/execution/0003_bad_state.rs"
        source = migration("execution", "0003_bad_state", ("execution", "0002_b_state"), state_only=True)
        for operation in ("Operation::RunSQL", "Operation :: RunSQL", "Operation /* comment */ :: RunSQL"):
            with self.subTest(operation=operation):
                run_sql = f'.add_operation({operation} {{ sql: "SELECT 1".into(), reverse_sql: None }})'
                tree.write(path, source.replace("\n}", f"\n{run_sql}\n}}"))
                self.assertEqual(static_checks.check_migrations(tree.root), [
                    f"{path}: .state_only(true) migration must not contain Operation::RunSQL (ADR 0265)"
                ])

    def test_state_only_migrations_ignore_run_sql_in_comments_and_strings(self):
        tree = self.tree()
        path = "server/migrations/execution/0003_safe_state.rs"
        source = migration("execution", "0003_safe_state", ("execution", "0002_b_state"), state_only=True)
        tree.write(path, source.replace(
            "\n}",
            '\n// Operation::RunSQL\n/* nested /* Operation::RunSQL */ comment */\n'
            '.add_operation(Operation::CreateTable { name: "Operation::RunSQL".into(), columns: vec![], '
            'constraints: vec![], without_rowid: None, interleave_in_parent: None, partition: None })\n}',
        ))
        self.assertEqual(static_checks.check_migrations(tree.root), [])

    def test_migration_sql_rejects_double_slash_comments(self):
        tree = self.tree()
        tree.write("server/migrations/execution/sql/forward/0001_a.sql", "-- valid comment\nSELECT 1;\n")
        self.assertEqual(static_checks.check_migrations(tree.root), [])
        tree.write("server/migrations/execution/sql/backward/0001_a.sql", "  // invalid comment\nSELECT 1;\n")
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any("PostgreSQL rejects '//' comments in SQL" in error for error in errors), errors)


def manifest(name, *dependencies, dev=(), renamed=None):
    lines = ["[package]", f'name = "{name}"', "", "[dependencies]"]
    lines += [f'{dependency} = "1"' for dependency in dependencies]
    if renamed:
        alias, package = renamed
        lines.append(f'{alias} = {{ package = "{package}", version = "1" }}')
    lines += ["", "[dev-dependencies]"] + [f'{dependency} = "1"' for dependency in dev]
    return "\n".join(lines) + "\n"


class BoundaryTests(unittest.TestCase):
    def tree(self, **manifests):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        defaults = {
            "aidash-domain": manifest("aidash-domain", "serde"),
            "aidash-application": manifest("aidash-application", "aidash-domain"),
            "aidash-harness": manifest("aidash-harness", "aidash-application", "aidash-domain"),
            "aidash-runtime": manifest("aidash-runtime", "aidash-application"),
        }
        defaults.update(manifests)
        for name, text in defaults.items():
            tree.write(f"crates/{name}/Cargo.toml", text)
        tree.write("server/Cargo.toml", manifest("aidash-server", "aidash-harness", "aidash-runtime", "reinhardt", "axum"))
        return tree

    def test_runner_members_resolve_their_own_workspace_and_privilege_boundaries(self):
        tree = self.tree()
        tree.write("runner/Cargo.toml", '[workspace.dependencies]\nclient = { package = "kube", version = "1" }')
        tree.write("runner/crates/control/Cargo.toml", manifest("aidash-runner", "axum", "kube"))
        tree.write("runner/crates/common/Cargo.toml", manifest("common", "aidash-runner-protocol"))
        tree.write("runner/crates/helper/Cargo.toml", manifest("aidash-pod-helper", "common"))
        tree.write("runner/crates/guard/Cargo.toml", manifest("aidash-node-guard", "common"))
        self.assertEqual(static_checks.check_boundaries(tree.root), [])
        tree.write("runner/crates/common/Cargo.toml", manifest("common", "hyper", "k8s-openapi",
                   dev=["reqwest"], renamed=("web", "axum"))
                   + "[target.'cfg(unix)'.build-dependencies]\nclient.workspace = true\n")
        errors = static_checks.check_boundaries(tree.root)
        self.assertEqual(len(errors), 7)
        for crate, deps in [("aidash-pod-helper", ["axum", "kube", "hyper", "k8s-openapi", "reqwest"]),
                            ("aidash-node-guard", ["axum", "kube"])]:
            for dep in deps:
                self.assertIn(f"{crate} -> common -> {dep}", "\n".join(errors))

    def test_every_runner_member_rejects_server_layers_and_persistence(self):
        tree = self.tree()
        deps = ["reinhardt-web", "sqlx", "sea-orm", "aidash-server", "aidash-domain",
                "aidash-application", "aidash-harness", "aidash-runtime", "aidash-integrations"]
        tree.write("runner/crates/tools/Cargo.toml", manifest("aidash-sandbox-tools", *deps))
        errors = static_checks.check_boundaries(tree.root)
        self.assertEqual(len(errors), len(deps))
        for dep in deps:
            self.assertIn(f"aidash-sandbox-tools must not depend on {dep}", "\n".join(errors))

    def test_the_current_layering_passes(self):
        self.assertEqual(static_checks.check_boundaries(self.tree().root), [])

    def test_protocol_allowlist_includes_target_and_workspace_aliases(self):
        name = "aidash-runner-protocol"
        tree = self.tree(**{name: manifest(name, "serde_json", "sha2", "aidash-domain", dev=["tokio"])
                            + "[target.'cfg(unix)'.build-dependencies]\nserde.workspace = true\n"})
        tree.write("Cargo.toml", '[workspace.dependencies]\nserde = { package = "kube", version = "1" }')
        errors = static_checks.check_boundaries(tree.root)
        # ADR 0236 allows only serde, serde_json, uuid and thiserror; digests live in aidash-runner-proof.
        self.assertEqual(len(errors), 4)
        for dependency in ("aidash-domain", "sha2", "tokio", "kube"):
            self.assertIn(f"{name} must not depend on {dependency}", " ".join(errors))

    def test_the_proof_crate_adds_only_hashing_to_the_protocol(self):
        name = "aidash-runner-proof"
        allowed = ("aidash-runner-protocol", "sha2", "hmac", "serde_json")
        self.assertEqual(static_checks.check_boundaries(self.tree(**{name: manifest(name, *allowed)}).root), [])
        errors = static_checks.check_boundaries(self.tree(**{name: manifest(name, *allowed, "hex", dev=["tokio"])}).root)
        self.assertEqual(errors, [f"{name} must not depend on {dep} (ADR 0236)" for dep in ("hex", "tokio")])

    def test_domain_may_not_use_a_web_framework(self):
        errors = static_checks.check_boundaries(self.tree(**{"aidash-domain": manifest("aidash-domain", "reqwest")}).root)
        self.assertEqual(errors[0].split(":")[0], "aidash-domain must not depend on reqwest (AGENTS.md crate boundaries)")

    def test_a_dev_dependency_counts(self):
        tree = self.tree(**{"aidash-harness": manifest("aidash-harness", "aidash-domain", dev=["sqlx-core"])})
        self.assertIn("aidash-harness -> sqlx-core", " ".join(static_checks.check_boundaries(tree.root)))

    def test_a_renamed_package_counts(self):
        tree = self.tree(**{"aidash-domain": manifest("aidash-domain", renamed=("web", "axum"))})
        self.assertIn("aidash-domain must not depend on axum", " ".join(static_checks.check_boundaries(tree.root)))

    def test_a_path_through_another_workspace_crate_counts(self):
        tree = self.tree(**{"aidash-application": manifest("aidash-application", "aidash-domain", "aidash-runtime")})
        errors = static_checks.check_boundaries(tree.root)
        self.assertIn("aidash-harness -> aidash-application -> aidash-runtime", " ".join(errors))

    def test_application_may_not_use_harness(self):
        tree = self.tree(**{"aidash-application": manifest("aidash-application", "aidash-harness")})
        self.assertIn("aidash-application must not depend on aidash-harness", " ".join(static_checks.check_boundaries(tree.root)))


class FileRuleTests(unittest.TestCase):
    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("clippy.toml", "msrv = '1.96.0'\n").write("enterprise/clippy.toml", "msrv = '1.96.0'\n")
        tree.write("src/lib.rs", "// TODO(#12): wire the retry\nfn main() {}\n")
        tree.write("docs/notes.md", "TODO without a number is fine in prose\n")
        return tree

    def test_a_clean_tree_passes(self):
        tree = self.tree().commit()
        for check in (static_checks.check_mod_rs, static_checks.check_clippy_alignment, static_checks.check_markers):
            self.assertEqual(check(tree.root), [], check.__name__)

    def test_only_persisted_fields_need_orm_attributes(self):
        model = """#[model(
    app_label = "orders",
    table_name = "orders",
)]
pub struct Order {
    #[field(primary_key = true)]
    pub id: Uuid,
    #[rel(
        foreign_key,
        shared_fields = ["tenant"],
    )]
    pub buyer: ForeignKeyField<Customer>,
    #[field]
    #[serde(default)]
    pub(crate) tenant: String,
}
struct Receipt {
    id: Uuid,
}
#[model_config(app_label = "orders")]
struct Item {
    #[serde(default)]
    price: Option<i64>,
}"""
        tree = self.tree().write("enterprise/server/src/models.rs", model).commit()
        [error] = static_checks.check_model_fields(tree.root)
        self.assertIn("annotate price", error)
        tree.write("enterprise/server/src/models.rs", model.replace("    price:", "    #[field]\n    price:"))
        self.assertEqual(static_checks.check_model_fields(tree.root), [])

    def test_model_setters_cannot_shadow_the_builder(self):
        path = "server/src/models.rs"
        models = """#[model(app_label = "orders")]
struct Order {
    #[field]
    pub build: String,
}
#[reinhardt::model(app_label = "orders")]
struct Item {
    #[rel(foreign_key, db_column = "build_id")]
    pub(crate) r#build: ForeignKeyField<Build>,
}
struct Request {
    build: String,
}"""
        tree = self.tree().write(path, models).commit()
        errors = static_checks.check_model_fields(tree.root)
        self.assertEqual(len(errors), 2, errors)
        for error in errors:
            self.assertIn("build()", error)
        tree.write(path, models.replace("pub build:", "pub build_key:").replace("r#build:", "index_build:"))
        self.assertEqual(static_checks.check_model_fields(tree.root), [])

    def test_mod_rs_is_rejected(self):
        tree = self.tree().write("src/store/mod.rs", "\n").commit()
        self.assertEqual(len(static_checks.check_mod_rs(tree.root)), 1)

    def test_diverged_clippy_policies_fail(self):
        tree = self.tree().write("enterprise/clippy.toml", "msrv = '1.95.0'\n")
        self.assertEqual(len(static_checks.check_clippy_alignment(tree.root)), 1)

    def test_a_marker_without_an_issue_number_fails(self):
        tree = self.tree().write("web/app.ts", "// HACK: patch over the race\n// FIXME(#9) tracked\n").commit()
        [error] = static_checks.check_markers(tree.root)
        self.assertTrue(error.startswith("web/app.ts:1:"), error)
        self.assertIn("a HACK marker needs an Issue number", error)

    def test_a_marker_inside_a_word_is_not_a_marker(self):
        tree = self.tree().write("src/todo.rs", "let todos = TODOLIST; // XXXL size\n").commit()
        self.assertEqual(static_checks.check_markers(tree.root), [])


class AuxiliaryAuditTests(unittest.TestCase):
    def test_unrecorded_evaluations_and_cursor_allocation_have_narrow_owners(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        other = "server/src/apps/identity/services/other.rs"
        tree.write(static_checks.DRIVE_AUTHORITY, "lease::evaluate(&scope, node, NODE_USE)")
        tree.write(static_checks.DECISION_WRITER, 'nextval("public.authorization_decisions_sequence_seq")')
        tree.write("server/src/tests.rs", 'query.from("authorization_decisions_sequence_seq") // read before nextval')
        tree.write(other, "lease::decide(scope, resource, action).await").commit()
        self.assertEqual(static_checks.check_auxiliary_audit(tree.root), [])
        for source in (
            "lease::evaluate(scope, resource, action)",
            "use authorization::lease::{decide, evaluate as check};",
            'nextval("public.authorization_decisions_sequence_seq")',
        ):
            with self.subTest(source=source):
                tree.write(other, source)
                [error] = static_checks.check_auxiliary_audit(tree.root)
                self.assertIn(other, error)


class JournalReplayTests(unittest.TestCase):
    def test_only_live_writes_need_rollback(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.JOURNAL, "state.apply(event)?;\nstate\n    .apply(&event)?;")
        errors = static_checks.check_journal_replay(tree.root)
        self.assertEqual(len(errors), 2)
        tree.write(static_checks.JOURNAL, "self.state.apply(&event)?; state = state.appended(event)?;")
        self.assertEqual(static_checks.check_journal_replay(tree.root), [])


class ProvenanceTests(unittest.TestCase):
    def test_provenance_must_not_load_executable_runs(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.PROVENANCE, "models::Run::read_in(\n    tx, id, Some(thread))")
        [error] = static_checks.check_provenance_projection(tree.root)
        self.assertIn("metadata", error)
        tree.write(static_checks.PROVENANCE, "source_run_metadata(access, id, thread).await")
        self.assertEqual(static_checks.check_provenance_projection(tree.root), [])


class FlattenedErrorTests(unittest.TestCase):
    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_an_external_string_variant_fails(self):
        tree = self.tree().write("src/error.rs", "pub enum Error {\n\t#[error(\"{0}\")]\n\tExternal(String),\n}\n").commit()
        [error] = static_checks.check_flattened_errors(tree.root)
        self.assertTrue(error.startswith("src/error.rs:3:"), error)
        self.assertIn("ADR 0196", error)

    def test_other_external_names_pass(self):
        tree = self.tree().write(
            "src/lib.rs", "enum Kind { External(Service), ExternalService(String) }\nlet e = External(String::new());\n"
        ).commit()
        self.assertEqual(static_checks.check_flattened_errors(tree.root), [])


class InsertValuesTests(unittest.TestCase):
    def errors(self, source):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("src/store.rs", source).commit()
        return static_checks.check_insert_values(tree.root)

    def test_an_expression_cannot_be_an_insert_value(self):
        [error] = self.errors(
            "query.values_panic([\n\tExpr::value(id),\n\tExpr::current_timestamp(),\n]);\n"
        )
        self.assertTrue(error.startswith("src/store.rs:3:"), error)
        self.assertIn("from_subquery", error)

    def test_plain_values_and_selected_expressions_pass(self):
        self.assertEqual(
            self.errors(
                "query.values_panic([Expr::value(id), Expr::val(1)]);\n"
                "query.from_subquery(Query::select().expr(Expr::current_timestamp()).to_owned());\n"
            ),
            [],
        )


class TransientRetryTests(unittest.TestCase):
    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_a_new_in_place_wait_must_use_the_retry_helper(self):
        tree = self.tree().write(
            "server/src/apps/new.rs", "if error.is_transient_database() { sleep(one_second).await; }\n"
        ).commit()
        [error] = static_checks.check_transient_retries(tree.root)
        self.assertTrue(error.startswith("server/src/apps/new.rs:"), error)
        self.assertIn("crate::database::retry", error)

    def test_tests_and_reviewed_callers_pass(self):
        tree = self.tree()
        tree.write("server/src/apps/new/tests.rs", "assert!(error.is_transient_database());\n")
        tree.write("server/src/error.rs", "is_transient_database is_transient_database is_transient_database\n")
        tree.commit()
        self.assertEqual(static_checks.check_transient_retries(tree.root), [])


class RouteGuardTests(unittest.TestCase):
    def tree(self, routes):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.ROUTE_FILE, routes)
        return tree

    def test_every_route_guarded_passes(self):
        tree = self.tree(
            "server\n"
            "\t.endpoint(first)\n"
            "\t.with_route_middleware(boundary)\n"
            "\t.endpoint(second)\n"
            "\t.with_route_middleware(boundary)\n"
        )
        self.assertEqual(static_checks.check_route_middleware(tree.root), [])

    def test_a_guard_after_two_endpoints_leaves_the_first_unguarded(self):
        tree = self.tree(
            "server\n"
            "\t.endpoint(first)\n"
            "\t.endpoint(second)\n"
            "\t.with_route_middleware(boundary)\n"
        )
        [error] = static_checks.check_route_middleware(tree.root)
        self.assertIn("first has no .with_route_middleware before second", error)

    def test_the_last_route_needs_a_guard_too(self):
        tree = self.tree("server\n\t.endpoint(first)\n")
        [error] = static_checks.check_route_middleware(tree.root)
        self.assertIn("first has no .with_route_middleware", error)


class LockWaitTests(unittest.TestCase):
    def test_nonblocking_queries_and_intentional_foreground_locks(self):
        clean = """
        pod.select_for_update()
            .nowait().all_with_executor(tx);
        queue.select_for_update().skip_locked();
        run.lock(reinhardt::query::LockType::Update)
            .lock_tables(["task_executions"])
            .lock_behavior(reinhardt::query::LockBehavior::SkipLocked);
        card.lock(LockType::NoKeyUpdate).lock_behavior(LockBehavior::Nowait);
        "SELECT * FROM layers FOR UPDATE OF layer SKIP LOCKED";
        r#"SELECT * FROM pods FOR KEY SHARE NOWAIT"#;
        "pg_try_advisory_xact_lock(1)";
        // lock-wait: an operator holds the ledger through commit.
        lock_space(tx, tenant, space).await?;
        // code.select_for_update()
        /* blocking.lock(LockType::Share) */
        tracing::info!("x.select_for_update()");
        let guard = mutex.lock().await;
        """
        self.assertEqual(static_checks.lock_wait_errors("pool.rs", clean), [])

    def test_a_neighbour_comment_or_other_builder_cannot_hide_a_wait(self):
        for violation in (
            "pod.select_for_update() /* .nowait() */.all_with_executor(tx)",
            "run.for_update()", "row.lock_exclusive()", "row.lock_shared()",
            "q.lock(\nLockType::KeyShare,\n)",
            "root.lock(reinhardt::query::LockType::NoKeyUpdate)",
            'r#"select * from x for no key update of x"#',
            '"SELECT id FROM queue FOR SHARE"',
            'Expr::cust("pg_advisory_xact_lock(?)")', "lock_space(tx, tenant, id)",
        ):
            with self.subTest(violation=violation):
                code = ("// lock-wait: manual edit holds this row until commit.\n"
                        "another.for_update();\n// lock-wait: \n"
                        f"run({violation}, other.lock_behavior(LockBehavior::Nowait));\n"
                        "free.select_for_update().skip_locked();")
                [error] = static_checks.lock_wait_errors("cleanup.rs", code, 15)
                self.assertIn("cleanup.rs:18:", error)

    def test_layer_sweeps_cover_the_state_machines_and_command_delivery(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        for path in static_checks.SWEEP_FILES:
            tree.write(path, "")
        for path, functions in static_checks.SWEEP_FUNCTIONS.items():
            tree.write(path, "".join(f"async fn {name}() {{\n}}\n" for name in functions))
        for name in ("locked", "lifecycle", "events", "observations", "outbox", "pool",
                     "wait_release", "storage/reconcile", "wait_release/placement", "locks", "wipe"):
            path = f"{static_checks.PODS}/{name}.rs"
            with self.subTest(module=name):
                tree.write(path, "fn take() { row.select_for_update(); }")
                [error] = static_checks.check_lock_waits(tree.root)
                self.assertIn(f"{path}:1:", error)
                tree.write(path, "")

    def test_inventory_includes_new_queue_modules_and_shared_helpers(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        for path in static_checks.SWEEP_FILES:
            tree.write(path, "")
        for path, functions in static_checks.SWEEP_FUNCTIONS.items():
            tree.write(path, "".join(f"async fn {name}() {{\n}}\n" for name in functions))
        check = static_checks.CHECKS["lock-waits"]
        self.assertEqual(check(tree.root), [])
        queue = f"{static_checks.CONDUCTOR}/work_queues/judge/next.rs"
        shared = f"{static_checks.PODS}/inspection.rs"
        layers = f"{static_checks.PODS}/locks.rs"
        tasks = f"{static_checks.APPS}/execution/repositories/store/finalization.rs"
        tree.write(layers, "q.lock(LockType::Update);")
        tree.write(tasks, "q.lock(LockType::KeyShare);")
        tree.write(queue, "query.select_for_update();")
        tree.write(shared, "fn edit() {\n row.for_update();\n}\n"
                   "async fn task_info() {\n row.for_update();\n}\n")
        errors = check(tree.root)
        self.assertEqual(len(errors), 4, errors)
        self.assertTrue(any(f"{layers}:1:" in error for error in errors))
        self.assertTrue(any(f"{tasks}:1:" in error for error in errors))
        self.assertTrue(any(f"{shared}:5:" in error for error in errors))
        self.assertTrue(any(f"{queue}:1:" in error for error in errors))
        tree.write(shared, "")
        self.assertIn("missing task_info", "\n".join(check(tree.root)))


class HostReceiptContinuationTests(unittest.TestCase):
    """ADR 0240 §4: conductor receipts announce continuations only via typed outcomes."""

    BASE = static_checks.CONDUCTOR_DIR

    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_rejects_raw_team_wait_receipt_keys(self):
        for relative, snippet in (
            (
                f"{self.BASE}/work_queues.rs",
                'fn r(more: bool) -> Value { json!({"status": "returned", "team_wait": !more, "wait_seconds": 3600}) }\n',
            ),
            (
                f"{self.BASE}/work_queues/readings.rs",
                'fn r(out: &mut Value) { out["team_wait"] = json!(true); }\n',
            ),
            (
                f"{self.BASE}/teams.rs",
                'fn r(out: &mut Value) { out.as_object_mut().unwrap().remove("team_wait"); }\n',
            ),
            (
                f"{self.BASE}.rs",
                'fn r(out: &mut Value) { out["team_wait"] = json!(false); }\n',
            ),
            # The name of the variable that holds a receipt excuses nothing.
            (
                f"{self.BASE}/nodes.rs",
                'fn r() -> Value { let input = json!({"team_wait": true}); input }\n',
            ),
        ):
            with self.subTest(relative=relative):
                tree = self.tree()
                tree.write(relative, snippet)
                errors = static_checks.check_host_receipt_continuations(tree.root)
                self.assertTrue(errors, relative)
                self.assertTrue(all(relative in error and "ADR 0240" in error for error in errors), errors)

    def test_allows_typed_receipts_comments_tests_and_tool_call_arguments(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/work_queues.rs",
            textwrap.dedent(
                """\
                fn returned(more: bool) -> Value {
                    // A comment may name "team_wait" and "wait_seconds".
                    let mut out = ToolOutcome::WorkReturn(WorkReturnOutcome::returned(more)).receipt();
                    out["status"] = json!("returned");
                    out
                }
                fn read(out: &Value) -> bool {
                    out.get("team_wait") == Some(&json!(true)) && out["wait_seconds"] == 0
                }
                async fn poll(id: Uuid) -> Result<Value> {
                    call(json!({"operation_id": id, "wait_seconds": 0})).await
                }
                async fn poll_in_steps(id: Uuid) -> Result<Value> {
                    let mut request = json!({"operation_id": id});
                    request["wait_seconds"] = json!(0);
                    call(request).await
                }
                #[cfg(test)]
                mod tests {
                    fn shape(out: &Value) { assert!(out.get("wait_seconds").is_none()); }
                }
                """
            ),
        )
        tree.write(
            f"{self.BASE}.rs",
            'fn failed(out: &mut Value) { ToolOutcome::Handoff(HandoffOutcome::DispatchFailed).write_receipt(out); }\n',
        )
        self.assertEqual(static_checks.check_host_receipt_continuations(tree.root), [])


class WorkQueueRequestIntakeTests(unittest.TestCase):
    """ADR 0240 §1: Work Queue item requests go through the Journal and the Card Writer."""

    BASE = static_checks.CONDUCTOR_DIR

    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_rejects_direct_conductor_notices(self):
        for relative, snippet in (
            (
                f"{self.BASE}/work_queues.rs",
                textwrap.dedent(
                    """\
                    async fn item(op: &str) -> Result<Value> {
                        if op == "topology_request" {
                            notify_run_caused(&f.store, tx, conductor, &msg, key, cause).await?;
                            return Ok(json!({}));
                        }
                        Ok(json!({}))
                    }
                    """
                ),
            ),
            (
                f"{self.BASE}/work_queues/expert.rs",
                textwrap.dedent(
                    """\
                    async fn item(op: &str) -> Result<Value> {
                        if matches!(op, "topology_request" | "conductor_ask") {
                            deliver_notice_in(store, tx, conductor, &msg, key, None, None).await?;
                            return super::requests::intake::participant_request(access, f, state, call).await;
                        }
                        Ok(json!({}))
                    }
                    """
                ),
            ),
            (
                # The older contract's relay belongs to the intake as well.
                f"{self.BASE}/work_queues.rs",
                textwrap.dedent(
                    """\
                    async fn item(op: &str) -> Result<Value> {
                        if matches!(op, "topology_request" | "conductor_ask") {
                            if contract(store, tx, card).await?.is_none() {
                                relay_run_text(store, tx, conductor, &msg, key, run.id, cause).await?;
                                return Ok(json!({}));
                            }
                            return super::requests::intake::participant_request(access, f, state, call).await;
                        }
                        Ok(json!({}))
                    }
                    """
                ),
            ),
            (
                f"{self.BASE}/work_queues.rs",
                'fn item(op: &str) -> bool { if op == "conductor_ask" { return true; } false }\n',
            ),
        ):
            with self.subTest(relative=relative, snippet=snippet):
                tree = self.tree()
                tree.write(relative, snippet)
                errors = static_checks.check_work_queue_request_intake(tree.root)
                self.assertTrue(errors, snippet)
                self.assertTrue(all(relative in error and "ADR 0240" in error for error in errors), errors)

    def test_allows_the_shared_intake_comments_tests_and_other_files(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/work_queues.rs",
            textwrap.dedent(
                """\
                async fn item(op: &str) -> Result<Value> {
                    // A comment may name "topology_request" and notify_run_caused(..).
                    if matches!(op, "topology_request" | "conductor_ask") {
                        let card = super::requests::card_of_team(tx, root).await?;
                        return super::requests::intake::participant_request(access, f, state, call).await;
                    }
                    Ok(json!({}))
                }
                #[cfg(test)]
                mod tests {
                    fn shape() { if op == "topology_request" { notify_run_caused(x); } }
                }
                """
            ),
        )
        # The intake decides which contract the Card runs, so its own relay for
        # the older one is no bypass.
        tree.write(
            f"{self.BASE}/requests/intake.rs",
            textwrap.dedent(
                """\
                async fn participant_request(op: &str) -> Result<Value> {
                    if op == "topology_request" && contract(store, tx, card).await?.is_none() {
                        return relay_run_text(store, tx, conductor, &msg, key, run.id, cause).await;
                    }
                    Ok(json!({}))
                }
                """
            ),
        )
        # Team members keep their own Journal path in teams.rs.
        tree.write(
            f"{self.BASE}/teams.rs",
            'fn member(op: &str) { if op == "topology_request" { deliver_local(x); } }\n',
        )
        self.assertEqual(static_checks.check_work_queue_request_intake(tree.root), [])


class ConductorJournalTests(unittest.TestCase):
    BASE = static_checks.CONDUCTOR_DIR

    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_queue_writes_rejects_direct_mutations_and_allows_reads_and_tests(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/work_queues.rs",
            textwrap.dedent(
                """\
                pub fn read_only(saved: &Saved) -> bool {
                    // Comments like q.executions.get_mut("x") are ignored.
                    let reading = saved.runtime.queues.get("q")
                        .and_then(|q| q.executions.get("p1"))
                        .is_some_and(|e| e.phase == ItemPhase::Running);
                    reading
                }
                #[cfg(test)]
                mod tests {
                    fn fixture(q: &mut Queue) {
                        q.executions.insert("p1".into(), exec);
                        q.state.items.get_mut("p1").unwrap().status = QueueItemStatus::Cancelled;
                    }
                }
                """
            ),
        )
        tree.write(f"{self.BASE}/work_queues/judge/tests/recovery.rs", "fn lose() { exec.judge_generation += 1; }\n")
        self.assertEqual(static_checks.check_conductor_queue_writes(tree.root), [])

        for snippet in (
            'q.executions.get_mut("p1");',
            'q.state.items.get_mut("p1");',
            'q.executions\n    .insert("p1".into(), exec);',
            'for (_, e) in &mut q.executions {}',
            'q.state.close("stopped");',
            'exec.phase = ItemPhase::Cancelled;',
            'exec.judge_generation += 1;',
            'copy.judge_until = None;',
            'exec.judge_not_yet_attempts = n;',
            'rec.status = QueueItemStatus::Cancelled;',
            'part.status = ItemParticipantStatus::Cancelled;',
        ):
            with self.subTest(snippet=snippet):
                tree.write(f"{self.BASE}/work_queues/sample.rs", f"fn mutate() {{\n    {snippet}\n}}\n")
                errors = static_checks.check_conductor_queue_writes(tree.root)
                self.assertEqual(len(errors), 1, errors)
                self.assertIn("work_queues/sample.rs", errors[0])

    def test_judge_dispatch_requires_a_fresh_owner(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/work_queues/judge.rs",
            "async fn wake() { super::continue_pending(f, scope, card, creator).await }\n",
        )
        tree.write(
            f"{self.BASE}/work_queues.rs",
            "async fn admit() { dispatch_queue_batch(access, f, state).await }\n",
        )
        self.assertEqual(static_checks.check_conductor_queue_writes(tree.root), [])
        for name in ("dispatch_queue_batch", "dispatch_queue_batch_at"):
            with self.subTest(name=name):
                tree.write(
                    f"{self.BASE}/work_queues/judge/apply.rs",
                    f"async fn apply() {{ super::{name}\n    (access, f, state).await }}\n",
                )
                [error] = static_checks.check_conductor_queue_writes(tree.root)
                self.assertIn("judge/apply.rs:1:", error)
                self.assertIn("continue_pending", error)

    def test_queue_writes_still_checks_production_code_after_a_cfg_test_helper(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/work_queues.rs",
            textwrap.dedent(
                """\
                #[cfg(test)]
                fn helper_for_tests() {
                    let _ = 1;
                }
                pub fn production(q: &mut Queue) {
                    q.state.items.get_mut("p1");
                }
                """
            ),
        )
        [error] = static_checks.check_conductor_queue_writes(tree.root)
        self.assertIn("work_queues.rs:6:", error)

    def test_task_sql_rejects_raw_or_builder_status_updates_only(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/settlement.rs",
            textwrap.dedent(
                """\
                fn record_reason(id: Uuid) -> String {
                    Query::update()
                        .table("tasks")
                        .value("outcome_reason", "stopped")
                        .and_where(Expr::col("id").eq(Expr::value(id)))
                        .to_string(PostgresQueryBuilder)
                }
                fn read_status(id: Uuid) -> String {
                    Query::select()
                        .column("status")
                        .from("tasks")
                        .and_where(Expr::col("id").eq(Expr::value(id)))
                        .to_string(PostgresQueryBuilder)
                }
                """
            ),
        )
        self.assertEqual(static_checks.check_conductor_task_sql(tree.root), [])

        for bad in (
            'let sql = Query::update().table(Alias::new("tasks")).value(Alias::new("status"), "CANCELLED");',
            'let mut q = Query::update(); q.table("tasks").value("status", "CANCELLED");',
            'let sql = "UPDATE tasks SET status = \'CANCELLED\' WHERE id = $1";',
        ):
            with self.subTest(bad=bad):
                tree.write(f"{self.BASE}/work_queues.rs", f"fn cancel() {{\n    {bad}\n}}\n")
                errors = static_checks.check_conductor_task_sql(tree.root)
                self.assertEqual(len(errors), 1, errors)
                self.assertIn("tasks.status", errors[0])

    def test_effectful_journal_commands_require_a_store(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/teams.rs",
            "state.change_in(store, tx, JournalChange::Settled { .. }, key).await?;\n"
            "state.change(tx, JournalChange::ParticipantLeft { .. }, key).await?;\n"
            "state.change(&mut **management.access.tx,\n"
            "    JournalChange::MemberTaskEnded { participant, task }, key).await?;\n"
            "state.append(tx, topology::journal::Change::Stopped { .. }, key, None, at).await?;\n"
            "state.change(&mut **tx, JournalChange::Settled { .. }, key).await?;\n",
        )
        errors = static_checks.check_conductor_effect_applier(tree.root)
        self.assertEqual(len(errors), 3, errors)
        for line in [3, 5, 6]:
            self.assertTrue(any(f"teams.rs:{line}:" in e and "Store" in e for e in errors), errors)

    def test_effect_applier_isolates_task_transitions_and_journal_run_control(self):
        tree = self.tree()
        tree.write(
            f"{self.BASE}/{static_checks.EFFECT_APPLIER}",
            textwrap.dedent(
                """\
                pub(crate) async fn apply_effects(store: &Store, tx: &mut Transaction) {
                    store.transition_item_task_in(tx, task, rev, owner, TaskStatus::Cancelled).await;
                    store.control_in(tx, run, RunControlAction::Cancel).await;
                }
                """
            ),
        )
        tree.write(
            f"{self.BASE}/teams.rs",
            "async fn replace_member(store: &Store, tx: &mut Transaction, run: Uuid) {\n"
            "    store.control_in(tx, run, RunControlAction::Cancel).await;\n"
            "}\n",
        )
        self.assertEqual(static_checks.check_conductor_effect_applier(tree.root), [])

        tree.write(
            f"{self.BASE}/stops.rs",
            "async fn stop(store: &Store, tx: &mut Transaction, run: Uuid) {\n"
            "    store.control_in(tx, run, RunControlAction::Cancel).await;\n"
            "}\n",
        )
        tree.write(
            f"{self.BASE}/work_queues.rs",
            "async fn cancel(store: &Store, tx: &mut Transaction, task: Uuid) {\n"
            "    store.transition_item_task_in(tx, task, 1, \"sys\", TaskStatus::Cancelled).await;\n"
            "}\n",
        )
        errors = static_checks.check_conductor_effect_applier(tree.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(any("stops.rs:2:" in e and "control_in" in e for e in errors), errors)
        self.assertTrue(any("work_queues.rs:2:" in e and "transition_item_task_in" in e for e in errors), errors)

    def test_entry_points_are_classified_before_a_member_lookup(self):
        tree = self.tree()
        # The first fix for #2116 read queued IDs from the member map this way.
        tree.write(
            f"{self.BASE}/teams.rs",
            textwrap.dedent(
                """\
                async fn require_entry_inputs(access: &mut Access, state: &Saved) -> Result<()> {
                    for id in &state.document.entry_points {
                        let member = state.runtime.members.get(id).ok_or(Error::Forbidden)?;
                    }
                    Ok(())
                }
                fn split_lookup(state: &Saved) -> Option<Uuid> {
                    let first = state
                        .document
                        .entry_points
                        .first()?;
                    Some(state.runtime
                        .members
                        .get(first)?
                        .task)
                }
                """
            ),
        )
        errors = static_checks.check_conductor_entry_points(tree.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("teams.rs:1: require_entry_inputs", errors[0])
        self.assertIn("teams.rs:7: split_lookup", errors[1])
        self.assertIn("classified_entry_points", errors[0])

        tree.write(
            f"{self.BASE}/teams.rs",
            textwrap.dedent(
                """\
                // state.document.entry_points must not index runtime.members.
                async fn require_entry_inputs(access: &mut Access, state: &Saved) -> Result<()> {
                    for entry in state.document.classified_entry_points() {
                        match entry {
                            EntryPoint::Persistent { id } => {
                                state.runtime.members.get(id).ok_or(Error::Forbidden)?;
                            }
                            EntryPoint::Queued { .. } | EntryPoint::Node { .. } => {}
                        }
                    }
                    Ok(())
                }
                fn position(doc: &Topology, id: &str) -> bool {
                    doc.entry_points.iter().any(|entry| entry == id)
                }
                #[cfg(test)]
                mod tests {
                    fn fixture(state: &Saved) {
                        state.runtime.members.get(&state.document.entry_points[0]);
                    }
                }
                """
            ),
        )
        self.assertEqual(static_checks.check_conductor_entry_points(tree.root), [])

    def test_run_input_admission_stays_on_its_transaction(self):
        tree = self.tree()
        teams = f"{self.BASE}/teams.rs"
        for body, name in (
            (
                "async fn admit_notice(access: &mut Access, f: &Federation) -> Result<()> {\n"
                '    let limit = crate::database::native::beside("admit_notice_limit", async {\n'
                "        f.run_message_limit(&receiver).await\n"
                "    })\n    .await?;\n"
                "    RunInput::team_message(&mut **access.tx, run, message, key, limit).await\n}\n",
                "admit_notice",
            ),
            (
                "async fn forward(access: &mut Access) -> Result<()> {\n"
                '    let limit = beside("limit", read()).await?;\n'
                "    admit_notice(access, f, run, message, key).await\n}\n",
                "forward",
            ),
            (
                "async fn wake(tx: &mut Tx) -> Result<()> {\n"
                '    beside("limit", read()).await?;\n'
                "    RunInput::admit_media(tx, run).await\n}\n",
                "wake",
            ),
        ):
            with self.subTest(name=name):
                tree.write(teams, body)
                [error] = static_checks.check_run_input_admission(tree.root)
                self.assertIn(f"{teams}:1: {name}", error)

        # ADR 0220 still allows a bounded read beside work that admits nothing.
        tree.write(
            teams,
            'async fn poll() { native::beside("pod", read()).await }\n'
            "async fn admit_notice(tx: &mut Tx) { RunInput::team_message(tx, run).await }\n",
        )
        self.assertEqual(static_checks.check_run_input_admission(tree.root), [])


class MessagePublishTests(unittest.TestCase):
    def test_raw_message_append_variants_fail_outside_messages_and_tests(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/workspaces/services/duties.rs",
            "Message::append(tx);\n"
            "Message::append_in(tx);\n"
            "Message::append_keyed(tx);\n"
            "Message::append_caused(tx);\n"
            "Message::append_completion(tx);\n",
        )
        errors = static_checks.check_message_publish(tree.root)
        self.assertEqual(len(errors), 5, errors)
        for line, (error, variant) in enumerate(
            zip(errors, ("append", "append_in", "append_keyed", "append_caused", "append_completion")),
            1,
        ):
            self.assertTrue(error.startswith(f"server/src/apps/workspaces/services/duties.rs:{line}:"), error)
            self.assertIn(f"Message::{variant}", error)
            self.assertIn("ADR 0221", error)

    def test_message_inserts_require_the_message_writer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        inserts = (
            'Query::insert().into_table(Alias::new("messages"));\n'
            'Query::insert().into_table(Alias::new(Message::table_name()));\n'
            'impl Message { fn write() { q.into_table(Self::table_name()); } }\n'
            'sqlx::query(r#"INSERT INTO "public"."messages" (id) VALUES ($1)"#);\n'
            'sqlx::query("insert into messages (id) values ($1)");\n'
            'Message::objects().create(&message).await?;\n'
            'MessageRecord::append_caused(tx);\n'
        )
        tree.write(static_checks.MESSAGES_WRITER, inserts)
        tree.write("server/src/apps/workspaces/tests/messages.rs", inserts)
        tree.write(
            "server/src/apps/execution/repositories/store.rs",
            inserts + 'Query::select().from(Alias::new("messages"));\n'
            '// INSERT INTO messages\n#[cfg(test)] fn legacy() { q.into_table("messages"); }\n',
        )
        errors = static_checks.check_message_publish(tree.root)
        self.assertEqual(
            sorted(int(error.split(":")[1]) for error in errors), list(range(1, 8)), errors
        )

    def test_message_model_aliases_cannot_bypass_the_writer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/workspaces/services/duties.rs",
            "use crate::apps::workspaces::models::{Message as Raw, Task};\n"
            "type Row = crate::apps::workspaces::models::MessageRecord;\n"
            "Raw::objects().create(&message).await?;\n"
            "Query::insert().into_table(Alias::new(Row::table_name()));\n"
            "use crate::apps::workspaces::serializers::entities::Message as MessageContract;\n"
            "MessageContract::table_name();\n",
        )
        errors = static_checks.check_message_publish(tree.root)
        self.assertEqual([int(error.split(":")[1]) for error in errors], [3, 4], errors)
        for error in errors:
            self.assertIn("ADR 0221", error)

    def test_messages_model_and_test_files_and_comments_pass(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/workspaces/models/messages.rs", "Message::append_in(tx);\n")
        tree.write("server/src/apps/knowledge/repositories/memory_reads/tests.rs", "Message::append_completion(tx);\n")
        tree.write("server/src/apps/workspaces/tests/messages.rs", "Message::append_caused(tx);\n")
        tree.write("server/src/apps/identity/services/access/read_recheck_tests.rs", "Message::append_keyed(tx);\n")
        tree.write(
            "server/src/apps/workspaces/services/duties.rs",
            "// Replaced Message::append_in(tx)\nMessage::publish_message(tx);\n",
        )
        self.assertEqual(static_checks.check_message_publish(tree.root), [])


    def test_cfg_test_items_pass_and_code_after_them_still_fails(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs",
            "fn live() {}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn legacy() { if true { Message::append_caused(tx); } }\n"
            "}\n"
            "fn after() { Message::append_caused(tx); }\n",
        )
        errors = static_checks.check_message_publish(tree.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("outbox.rs:6:", errors[0])


class MigrationSourceTests(unittest.TestCase):
    def test_a_helper_function_in_a_parsed_migration_fails(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/migrations/identity/0999_x.rs",
            "// reinhardt-migration-source: 1\nfn domain() -> FieldDomain { todo!() }\npub(super) fn migration() -> Migration { todo!() }\n",
        )
        tree.write("server/migrations/identity/0998_y.rs", "// reinhardt-migration-source: 1\npub(super) fn migration() {}\n")
        errors = static_checks.check_migration_sources_are_literal(tree.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("0999_x.rs:2:", errors[0])

class RunInputWritesTests(unittest.TestCase):
    def test_inserts_into_protected_tables_fail_outside_writer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/execution/repositories/store.rs",
            'Query::insert().into_table(Alias::new("authorization_run_inputs"));\n'
            "Query::insert().into_table(Alias::new(AuthorizationPublication::table_name()));\n"
            'sqlx::query("INSERT INTO authorization_run_outputs (run_id) VALUES ($1)");\n'
            'sqlx::query("insert into public.\\"authorization_run_reads\\" (run_id) values ($1)");\n',
        )
        errors = static_checks.check_run_input_writes(tree.root)
        self.assertEqual(len(errors), 4, errors)
        for error in errors:
            self.assertTrue(error.startswith("server/src/apps/execution/repositories/store.rs:"), error)
            self.assertIn("ADR 0221", error)

    def test_read_dependencies_allows_reads_only_and_rejects_outputs(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            static_checks.READ_DEPENDENCIES,
            "impl AuthorizationRunRead {\n"
            "    fn ok() { Query::insert().into_table(Alias::new(Self::table_name())); }\n"
            "}\n"
            "impl AuthorizationRunOutput {\n"
            "    fn bad() { Query::insert().into_table(Alias::new(Self::table_name())); }\n"
            "}\n",
        )
        [error] = static_checks.check_run_input_writes(tree.root)
        self.assertTrue(error.startswith(f"{static_checks.READ_DEPENDENCIES}:5:"), error)
        self.assertIn("authorization_run_outputs", error)
        self.assertIn("ADR 0221", error)

    def test_drive_reads_have_one_writer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        insert = 'Query::insert().into_table(Alias::new("drive_run_reads"));\n'
        tree.write(static_checks.DRIVE_READS_WRITER, insert)
        tree.write("server/src/apps/collections/aidash_data.rs", insert)
        [error] = static_checks.check_run_input_writes(tree.root)
        self.assertTrue(error.startswith("server/src/apps/collections/aidash_data.rs:1:"), error)
        self.assertIn(static_checks.DRIVE_READS_WRITER, error)

    def test_writer_and_tests_and_selects_pass(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            static_checks.RUN_INPUTS_WRITER,
            'Query::insert().into_table(Alias::new("authorization_run_inputs"));\n'
            'Query::insert().into_table(Alias::new("authorization_publications"));\n'
            'Query::insert().into_table(Alias::new("authorization_run_outputs"));\n',
        )
        tree.write(
            "server/src/apps/identity/services/access/read_recheck_tests.rs",
            'sqlx::query("INSERT INTO authorization_run_outputs (run_id) VALUES ($1)");\n',
        )
        tree.write(
            "server/src/apps/identity/tests/run_control.rs",
            'sqlx::query("INSERT INTO authorization_run_reads (run_id) VALUES ($1)");\n',
        )
        tree.write(
            "server/src/apps/knowledge/repositories/purge/dependencies.rs",
            'Query::select().from(Alias::new("authorization_run_reads"));\n'
            '// Query::insert().into_table(Alias::new("authorization_run_outputs"));\n',
        )
        self.assertEqual(static_checks.check_run_input_writes(tree.root), [])


class OldVisibilityCallsTests(unittest.TestCase):
    def test_deleted_visibility_calls_fail_in_crates_and_server(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-application/src/authorization/visibility/resources.rs",
            "let ok = scope.message_delivery_visible(message).await?;\n",
        )
        tree.write(
            "server/src/apps/identity/services/resources.rs",
            "self.walk_exchange_delivered(run, msg);\n"
            "RunInput::exchange_visible(tx, run, msg);\n"
            "RunInput::undelivered_exchanges(run);\n"
            "self.producers_to_check(thread, producers);\n",
        )
        errors = static_checks.check_old_visibility_calls(tree.root)
        self.assertEqual(len(errors), 5, errors)
        for error in errors:
            self.assertIn("ADR 0221", error)

    def test_comments_and_person_visible_pass(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/identity/services/resources.rs",
            "// Deleted message_delivery_visible() and producers_to_check()\n"
            "person_visible_message(message);\n",
        )
        self.assertEqual(static_checks.check_old_visibility_calls(tree.root), [])


class WorkQueueAudiencesTests(unittest.TestCase):
    def test_audience_thread_in_work_queues_fails(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            f"{static_checks.WORK_QUEUES_PREFIX}.rs",
            "let a = Audience::Thread(thread_id);\n",
        )
        tree.write(
            f"{static_checks.WORK_QUEUES_PREFIX}/outbox.rs",
            "let b = provenance::Audience::Thread(thread_id);\n",
        )
        errors = static_checks.check_work_queue_audiences(tree.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(errors[0].startswith(f"{static_checks.WORK_QUEUES_PREFIX}.rs:1:"), errors[0])
        self.assertTrue(errors[1].startswith(f"{static_checks.WORK_QUEUES_PREFIX}/outbox.rs:1:"), errors[1])
        for error in errors:
            self.assertIn("ADR 0221", error)

    def test_item_and_run_audiences_and_outside_work_queues_pass(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            f"{static_checks.WORK_QUEUES_PREFIX}.rs",
            "// Never use Audience::Thread(thread_id) here\n"
            "let a = Audience::Item(item_id);\n"
            "let b = Audience::Run(run_id);\n",
        )
        tree.write(
            "server/src/apps/identity/services/execution/conductor/teams.rs",
            "let c = Audience::Thread(thread_id);\n",
        )
        self.assertEqual(static_checks.check_work_queue_audiences(tree.root), [])

    def test_item_audience_fallback_anywhere_fails(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/identity/services/execution/conductor/teams.rs",
            "let a = item.map(Audience::Item)\n\t.unwrap_or(Audience::Thread(link));\n"
            "let b = item.map(Audience::Item).ok_or_else(|| conflict())?;\n",
        )
        errors = static_checks.check_work_queue_audiences(tree.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("teams.rs:1:", errors[0])


class SideEffectStateTests(unittest.TestCase):
    def test_raw_state_predicates_only_at_targeted_seams(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/execution/repositories/operations.rs", """
            if op.state == "prepared" {}
            matches!(operation.state.as_str(), "running" | "submitted");
            Expr::col(("core_operations", "state")).eq("cancelled");
            query.from("core_operations").and_where(Expr::col("state")
                .is_in(["submitted", "cancelling"]));
        """).write("crates/application/src/approvals.rs", """
            if record.state != "pending" {}
            query.from("core_records").and_where(Expr::col("state").eq(Expr::value("approved")));
            if approval.state == "approved" {}
            Expr::col(("approvals", "state")).ne("revoked");
        """).commit()
        self.assertEqual(len(static_checks.check_side_effect_states(tree.root)), 8)
        tree.write("server/src/apps/execution/repositories/operations.rs", """
            if op.state == OperationState::Prepared {}
            Expr::col(("core_operations", "state")).eq(OperationState::Running.as_str());
            if pod.state == "running" {}
            // if op.state == "running" {}
        """).write("crates/application/src/approvals.rs", """
            if record.approval_state()? == ApprovalState::Pending {}
            if task.state == "pending" {}
        """)
        self.assertEqual(static_checks.check_side_effect_states(tree.root), [])


class LockOrderTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.file = self.root / "server/src/repository.rs"
        self.file.parent.mkdir(parents=True)

    def test_every_lock_family_requires_registration(self):
        for expression in [
            "query.lock(LockType::Share)",
            "query.select_for_update()",
            '"SELECT id FROM t FOR UPDATE"',
            '"SELECT id FROM t for no key\\n update"',
            '"SELECT id FROM t FOR SHARE"',
            '"SELECT id FROM t FOR KEY SHARE NOWAIT"',
            '"public.aidash_lock_bank($1)"',
            '"pg_advisory_xact_lock_shared"',
            '"pg_try_advisory_xact_lock"',
            '"UPDATE public.memory_banks SET revision = 1"',
            '"DELETE FROM subnodes"',
            '"INSERT INTO card_heads VALUES (...) ON CONFLICT DO UPDATE SET ..."',
            'Query::update().table(Alias::new("tasks"))',
            'Query::delete().from_table(Alias::new("threads"))',
            'Query::update().table(reinhardt::query::Alias::new("tasks"))',
            'Query::insert().into_table(\n reinhardt::query::Alias::new("threads"),\n)',
            'Query::insert().into_table(Alias::new("run_inbox_heads"))',
            'MemoryUnit::objects().filter(predicate).update(values)',
            'RunRecord::objects().update_fields_with_conn(tx, fields)',
            'Thread::objects().delete_with_conn(tx, id)',
            '#[model(table_name = "tasks")] impl Task { fn save() { Self::objects().update_with_conn(tx, row); } }',
            'CardHead::lock(tx, id)',
            'RunInbox::lock(tx, id)',
            'bump_bank(tx, id)',
        ]:
            with self.subTest(expression=expression):
                self.file.write_text(expression.replace("\\n", "\n"))
                self.assertTrue(static_checks.check_lock_order(self.root))

    def test_strict_mode_ignores_baseline_file_and_checks_allowlist(self):
        site = 'query.lock(LockType::Update);'
        self.file.write_text(f'fn old() {{ {site} }}')
        entry = next(static_checks.lock_sites(self.root))[0]
        # A legacy baseline file must no longer exempt any site in strict mode.
        baseline = self.root / 'scripts/lock_order_baseline.txt'
        baseline.parent.mkdir()
        baseline.write_text(entry + "\n")
        self.assertEqual(len(static_checks.check_lock_order(self.root, allowlist={})), 1)
        # An explicit exact allowlist entry allows only the counted occurrences.
        self.assertFalse(static_checks.check_lock_order(self.root, allowlist={entry: 1}))
        self.file.write_text(f'fn old() {{ {site} {site} }} fn new() {{ {site} }}')
        self.assertEqual(len(static_checks.check_lock_order(self.root, allowlist={entry: 1})), 2)
        # Removing an allowlisted acquisition flags the stale entry.
        self.file.write_text("fn old() {}")
        self.assertIn("stale", static_checks.check_lock_order(self.root, allowlist={entry: 1})[0])

    def test_every_purgeable_table_needs_a_lock_resource(self):
        database = self.root / "server/src/database"
        (database / "lock_order").mkdir(parents=True, exist_ok=True)
        (database / "classification.rs").write_text(
            'table("workspaces", "ranked", TenantOwned),\n'
            'table(\n\t"workspaces",\n\t"forgotten",\n\tTenantOwned,\n),\n'
            'table("core", "deployment", DeploymentWide),\n'
        )
        (database / "lock_order/resources.rs").write_text('Ranked = 1 => "ranked",\n')
        errors = static_checks.check_lock_order(self.root, allowlist={})
        self.assertEqual(len(errors), 1)
        self.assertIn("forgotten has no LockResource", errors[0])

    def test_ranked_and_unranked_named_tables_are_checked_for_tenant_purge(self):
        database = self.root / "server/src/database"
        (database / "lock_order").mkdir(parents=True, exist_ok=True)
        (database / "classification.rs").write_text(
            'named("identity", "ranked_named"),\n'
            'named(\n\t"identity",\n\t"unranked_named",\n),\n'
            'table("identity", "deployment", DeploymentWide),\n'
            'audit("identity", "retained_audit"),\n'
            'tombstone("identity", "retained_tombstone"),\n'
        )
        extension = self.root / "enterprise/server/src"
        extension.mkdir(parents=True)
        (extension / "classification.rs").write_text(
            'table("extension", "ranked_extension", TenantOwned),\n'
            'table("extension", "unranked_extension", TenantOwned),\n'
            'table("extension", "retained_deployment", DeploymentWide),\n'
        )
        (database / "lock_order/resources.rs").write_text(
            'RankedNamed = 1 => "ranked_named",\n'
            'RankedExtension = 2 => "ranked_extension",\n'
        )
        errors = static_checks.check_lock_order(self.root, allowlist={})
        self.assertEqual(len(errors), 2)
        self.assertTrue(any("unranked_named has no LockResource" in error for error in errors))
        self.assertTrue(any("unranked_extension has no LockResource" in error for error in errors))

    def test_rust_impl_for_update_or_share_is_not_treated_as_sql_lock(self):
        self.file.write_text(
            "impl<'de> Deserialize<'de> for Update {}\n"
            "impl Display for Share {}\n"
        )
        self.assertFalse(static_checks.check_lock_order(self.root, allowlist={}))
        self.file.write_text('let _ = "SELECT id FROM t FOR UPDATE";\n')
        self.assertEqual(len(static_checks.check_lock_order(self.root, allowlist={})), 1)

    def test_a_table_named_at_run_time_requires_review(self):
        for expression in [
            "Query::delete().from_table(Alias::new(table))",
            "Query::update().table(reinhardt::query::Alias::new(*table))",
            "Query::insert().into_table(target.table())",
            "Query::delete().from_table(TABLE)",
            "Query::update().table(Alias::new(TABLE))",
            "Query::insert().into_table(reinhardt::query::Alias::new(super::TABLE))",
        ]:
            with self.subTest(expression=expression):
                self.file.write_text(f"fn purge(table: &str) {{ {expression}; }}")
                path = self.file.relative_to(self.root).as_posix()
                self.assertEqual(len(static_checks.runtime_table_errors(self.root, {})), 1)
                self.assertFalse(static_checks.runtime_table_errors(self.root, {path: 1}))
        self.file.write_text('fn plain() { Query::delete().from_table(Alias::new("budgets")); }')
        self.assertFalse(static_checks.runtime_table_errors(self.root, {}))
        self.assertIn("stale", static_checks.runtime_table_errors(self.root, {"server/src/gone.rs": 1})[0])

    def test_a_constant_of_the_same_file_names_its_table(self):
        # Arrange, act and assert: only a table outside the core ones needs no review.
        for table, errors in [("core_blob_uploads", 0), ("tasks", 1)]:
            with self.subTest(table=table):
                self.file.write_text(
                    f'const TABLE: &str = "{table}";\nfn write() {{ Query::update().table(Alias::new(TABLE)); }}'
                )
                self.assertEqual(len(static_checks.runtime_table_errors(self.root, {})), errors)

    def test_repository_has_no_baseline_file(self):
        self.assertFalse((ROOT / "scripts/lock_order_baseline.txt").exists())

    def test_read_only_and_guard_module_are_allowed(self):
        self.file.write_text('// FOR UPDATE\nQuery::select().from(Alias::new("tasks"));')
        module = self.file.parent / "database/lock_order.rs"
        module.parent.mkdir()
        module.write_text("LockType::Share")
        self.assertFalse(static_checks.check_lock_order(self.root, allowlist={}))


class PurgeSettlementExclusionTests(unittest.TestCase):
    def test_comments_are_allowed_and_references_are_rejected(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/identity/services/node_purge.rs",
            "// Intentionally excluded from leased_settlement (ADR 0233 §4).\npub fn run() {}\n",
        )
        tree.write(
            "server/src/apps/identity/services/tenant_purge.rs",
            "//! Do not migrate onto leased_settlement.\npub fn run() {}\n",
        )
        tree.commit()
        self.assertEqual(static_checks.check_purge_settlement_exclusion(tree.root), [])

        tree.write(
            "server/src/apps/identity/services/node_purge/rows.rs",
            "use crate::database::leased_settlement::DEFAULT_POLICY;\n",
        )
        tree.write(
            "server/src/apps/identity/services/tenant_purge.rs",
            "let _ = leased_settlement::DEFAULT_POLICY;\n",
        )
        tree.commit()
        errors = static_checks.check_purge_settlement_exclusion(tree.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(any("node_purge/rows.rs:1:" in err for err in errors), errors)
        self.assertTrue(any("tenant_purge.rs:1:" in err for err in errors), errors)


class OutsideTxRootsTests(unittest.TestCase):
    def base_tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            static_checks.OUTSIDE_TX_ROOT_DEF,
            "pub struct OutsideTx;\n"
            "impl OutsideTx {\n"
            "    pub async fn with_root<T>(check: fn(&'static str), f: T) {}\n"
            "}\n"
            '#[cfg(any(test, feature = "test-support"))]\n'
            "impl OutsideTx {\n"
            "    pub async fn test_root<T>(f: T) { OutsideTx::with_root(|_| {}, f).await }\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    async fn unit() { OutsideTx::with_root(|_| {}, async |_| {}).await; }\n"
            "}\n",
        )
        tree.write("crates/aidash-application/src/lib.rs", "pub mod outside_tx;\npub use outside_tx::OutsideTx;\n")
        tree.write(
            "crates/aidash-application/src/task_group.rs",
            "use crate::OutsideTx;\n"
            "fn lend_root<T>(check: fn(&'static str), work: T) {\n"
            "    OutsideTx::with_root(check, work).await\n"
            "}\n",
        )
        tree.write(
            static_checks.OUTSIDE_TX_RUN_ROOT_DEF,
            "use aidash_application::OutsideTx;\n"
            "pub async fn run_root<T>(work: T) {\n"
            "    OutsideTx::with_root(require_closed, work).await\n"
            "}\n",
        )
        tree.write(
            "enterprise/crates/aidash-broker/src/lib.rs",
            "pub(crate) async fn broker_root<T>(work: T) {\n"
            "    aidash_application::OutsideTx::with_root(no_database, work).await\n"
            "}\n",
        )
        tree.write("server/src/database.rs", "pub use provider_io::{dispatch as dispatch_provider, run_root};\n")
        return tree

    def test_approved_roots_and_type_imports_pass(self):
        tree = self.base_tree()
        tree.write(
            "server/src/apps/worker.rs",
            "use aidash_application::OutsideTx;\n"
            "async fn step(outside: &mut OutsideTx) {\n"
            "    outside.exclusive(async || {}).await;\n"
            "}\n",
        )
        tree.write(
            "server/src/database/native/tests/outside_tx.rs",
            "use crate::database::run_root;\n"
            "async fn check() { run_root(async |_| {}).await; }\n",
        )
        self.assertEqual(
            static_checks.check_outside_tx_roots(tree.root, run_root_sites={}),
            [],
        )

    def test_second_loan_inside_transaction_closure_is_rejected(self):
        tree = self.base_tree()
        tree.write(
            "server/src/apps/tx_nested.rs",
            "use aidash_application::OutsideTx;\n"
            "async fn handle(pool: &Pool, outside: &mut OutsideTx) {\n"
            "    pool.scoped_with(outside, &scope, async |tx| {\n"
            "        // allow-same-task-mux: cannot authorize a root\n"
            "        OutsideTx::with_root(|_| {}, async |_second| {}).await;\n"
            "        Ok(())\n"
            "    }).await\n"
            "}\n",
        )
        tree.write(
            "server/src/apps/tx_run_root.rs",
            "use crate::database::run_root as open_root;\n"
            "async fn handle(pool: &Pool, outside: &mut OutsideTx) {\n"
            "    pool.scoped_with(outside, &scope, async |_tx| {\n"
            "        open_root(async |_second| {}).await;\n"
            "        Ok(())\n"
            "    }).await\n"
            "}\n",
        )
        errors = static_checks.check_outside_tx_roots(tree.root)
        self.assertTrue(any("tx_nested.rs:5:" in e for e in errors), errors)
        self.assertTrue(any("tx_run_root.rs:1:" in e for e in errors), errors)

    def test_aliases_ufcs_methods_function_items_and_reexports_are_rejected(self):
        tree = self.base_tree()
        fixtures = {
            "server/src/apps/alias.rs": (
                "use aidash_application::OutsideTx as Loan;\n"
                "async fn f() { Loan::with_root(|_| {}, async |_| {}).await; }\n"
            ),
            "server/src/apps/ufcs.rs": (
                "async fn f() { <aidash_application::OutsideTx>::with_root(|_| {}, async |_| {}).await; }\n"
            ),
            "server/src/apps/method.rs": (
                "async fn f(x: &Wrapper) { x.with_root(|_| {}, async |_| {}).await; }\n"
            ),
            "server/src/apps/fn_item.rs": (
                "use aidash_application::OutsideTx;\n"
                "fn f() { let _ = OutsideTx::with_root::<()>; }\n"
            ),
            "server/src/apps/reexport_type.rs": (
                "pub use aidash_application::outside_tx::OutsideTx as Token;\n"
            ),
            "server/src/apps/reexport_mod.rs": (
                "pub(crate) use aidash_application::outside_tx;\n"
            ),
            "server/src/apps/reexport_glob.rs": (
                "pub use aidash_application::*;\n"
            ),
            "server/src/apps/reexport_run_root.rs": (
                "pub use crate::database::provider_io::run_root;\n"
            ),
            "enterprise/billing/src/leak.rs": (
                "use aidash_application::OutsideTx;\n"
                "async fn f() { OutsideTx::with_root(|_| {}, async |_| {}).await; }\n"
            ),
        }
        for path, source in fixtures.items():
            tree.write(path, source)
        errors = static_checks.check_outside_tx_roots(tree.root)
        for path in fixtures:
            self.assertTrue(any(e.startswith(f"{path}:") for e in errors), (path, errors))

    def test_a_test_root_on_a_task_that_holds_a_token_is_refused(self):
        tree = self.base_tree()
        tree.write(
            "server/src/apps/worker/tests.rs",
            "impl Store for Fake {\n"
            "    async fn create(&self, _outside: &mut aidash_application::OutsideTx) {\n"
            "        crate::database::test_root(async |outside| self.put(outside).await).await\n"
            "    }\n"
            "    async fn elsewhere(&self, _outside: &mut OutsideTx) {\n"
            "        tokio::spawn(test_root(async |outside| put(outside).await)).await\n"
            "    }\n"
            "}\n"
            "async fn helper(work: impl AsyncFnOnce(&mut OutsideTx)) { test_root(work).await }\n"
            "async fn nested() {\n"
            "    test_root(async |_| {\n"
            "        test_root(async |_| {}).await\n"
            "    }).await;\n"
            "    test_root(async |_| {}).await;\n"
            "}\n",
        )
        tree.write(
            "server/src/apps/worker/eager_tests.rs",
            "async fn eager(outside: &mut OutsideTx) {\n"
            "    tokio::spawn({ test_root(async |_| {}).await; async {} }).await;\n"
            "    tokio::spawn(test_root(async |_| {})).await;\n"
            "}\n",
        )
        errors = static_checks.check_outside_tx_roots(tree.root, run_root_sites={})
        self.assertEqual(
            [e.split(": ")[0] for e in errors],
            [
                "server/src/apps/worker/eager_tests.rs:2",
                "server/src/apps/worker/tests.rs:3",
                "server/src/apps/worker/tests.rs:12",
            ],
            errors,
        )

    def test_a_test_root_beside_the_open_transaction_of_its_task_is_refused(self):
        root = "test_root(async |outside| read(outside).await).await;"
        opened = "let mut tx = pool.begin(&scope).await.unwrap();"
        refused = (
            f"{opened} {root} tx.commit().await.unwrap();",
            f"{opened} {{ {root} }} tx.commit().await.unwrap();",
            f"let mut tx = db.begin_in(&scope).await; {root}",
            f"let access = Access::begin(&store, &reader).await?; {root} access.finish(Ok(())).await?;",
            f"let held = hold(&pool).await; {root} drop(held);",
            f"let result = pool.begin(&scope).await; {root} result.unwrap().commit().await.unwrap();",
            f"{opened} tokio::spawn({{ {root} async move {{}} }}); tx.commit().await.unwrap();",
        )
        allowed = (
            f"{opened} tx.commit().await.unwrap(); {root}",
            f"{{ {opened} }} {root}",
            f"{opened} let rival = Rival {{ tx: tx }}; drop(rival); {root}",
            f"{opened} let owner = tx.into_owner().unwrap(); owner.finish().await.unwrap(); {root}",
            f"let tx = pool.begin_elsewhere(&scope).await.unwrap(); {root} tx.commit().await.unwrap();",
            f"let tx = driver.begin().await.unwrap(); {root} tx.commit().await.unwrap();",
            f"{opened} tokio::spawn(async move {{ {root} }}); tx.commit().await.unwrap();",
            f"{opened} tokio::spawn({{ let id = id; async move {{ {root} }} }}); tx.commit().await.unwrap();",
            f"let stale = Access::begin_change(&store, &reader).await; {root} assert!(matches!(stale, Err(_)));",
            f"let error = pool.begin(&scope).await.unwrap_err(); {root}",
        )
        for body in refused + allowed:
            with self.subTest(body=body):
                tree = self.base_tree()
                tree.write(
                    "server/src/apps/worker/tests.rs",
                    "async fn hold(pool: &Pool) -> Transaction { pool.begin(&SCOPE).await.unwrap() }\n"
                    f"async fn case() {{ {body} }}\n",
                )
                errors = static_checks.check_outside_tx_roots(tree.root, run_root_sites={})
                self.assertEqual(len(errors), int(body in refused), errors)
                if errors:
                    self.assertIn("tests.rs:2: this task still holds the transaction of line 2", errors[0])

    def test_a_helper_that_enters_a_root_is_refused_like_the_root_itself(self):
        opened = "let mut tx = pool.begin(&scope).await.unwrap();"
        refused = {
            "lent(async |outside| tenant_roots::local_run(&store).await).await;": "local_run",
            "test_root(async |outside| { crate::tenant_roots::approve_agent(&f).await }).await;": "approve_agent",
            "test_root(async |outside| other::seed(&store).await).await;": "seed",
            f"{opened} queue.status().await; tx.commit().await.unwrap();": "status",
            f"{opened} approve_agent(&f).await; tx.commit().await.unwrap();": "approve_agent",
        }
        allowed = (
            "tenant_roots::local_run(&store).await; queue.status().await;",
            f"{opened} tx.commit().await.unwrap(); queue.status().await;",
            "test_root(async |outside| tenant_roots::on_its_own_task(&store).await).await;",
            "test_root(async |outside| tenant_roots::read_with(outside, &store).await).await;",
            "test_root(async |outside| { tokio::spawn(async move { local_run(&store).await }).await }).await;",
            # Two functions share the name, and the call does not tell which one it means.
            "test_root(async |outside| seed(&store).await).await;",
            # The helper is a method, and this is a function of another crate.
            f"{opened} status().await; tx.commit().await.unwrap();",
        )
        for body in (*refused, *allowed):
            with self.subTest(body=body):
                tree = self.base_tree()
                tree.write(
                    "crates/aidash-server-test-support/src/tenant_roots.rs",
                    "pub async fn local_run(store: &Store) { test_root(async |o| store.run(o).await).await }\n"
                    "pub async fn approve_agent(f: &Federation) { local_run(&f.store).await }\n"
                    "pub async fn on_its_own_task(store: &Store) { tokio::spawn(test_root(read)).await }\n"
                    "pub async fn read_with(outside: &mut OutsideTx, store: &Store) { test_root(read).await }\n"
                    "pub async fn seed(store: &Store) {}\n",
                )
                tree.write(
                    "crates/aidash-server-test-support/src/other.rs",
                    "pub async fn seed(store: &Store) { test_root(async |o| store.seed(o).await).await }\n",
                )
                tree.write(
                    "server/src/apps/worker/tests.rs",
                    "impl Queue {\n"
                    "    async fn status(&self) { test_root(async |o| self.read(o).await).await }\n"
                    "}\n"
                    "async fn lent(work: impl AsyncFnOnce(&mut OutsideTx)) { test_root(work).await }\n"
                    f"async fn case() {{ {body} }}\n",
                )
                errors = [
                    error
                    for error in static_checks.check_outside_tx_roots(tree.root, run_root_sites={})
                    if error.startswith("server/src/apps/worker/tests.rs:5: ")
                ]
                self.assertEqual(len(errors), int(body in refused), errors)
                if errors:
                    self.assertIn(f"the root that `{refused[body]}` enters panics", errors[0])

    def test_a_spawned_task_that_enters_a_root_needs_an_owner(self):
        tree = self.base_tree()
        tree.write(
            "server/src/apps/wakes.rs",
            "fn refused() {\n"
            "    tokio::spawn(async move {\n"
            "        run_root(async |outside| deliver(outside).await).await;\n"
            "    });\n"
            "    set.spawn(run_root(async |_| {}));\n"
            "    tokio::spawn(traced(async { OutsideTx::with_root(|_| {}, async |_| {}).await }));\n"
            "}\n"
            "async fn owned(outside: &mut OutsideTx) {\n"
            "    run_owner(async { tokio::spawn(async { run_root(async |_| {}).await }) }).await;\n"
            "    tokio::spawn(async move { run_owner(run_root(async |_| {})).await });\n"
            "    tokio::spawn(run_owner(async move { run_root(async |_| {}).await }));\n"
            "    group.spawn(outside, async move { run_root(async |_| {}).await });\n"
            "    tokio::spawn(async move { group.try_spawn_root(async { run_root(async |_| {}).await }) });\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    async fn panics() { tokio::spawn(run_root(async |_| {})).await.unwrap_err(); }\n"
            "}\n",
        )
        refused = [
            error.split(":")[1]
            for error in static_checks.check_outside_tx_roots(
                tree.root,
                run_root_sites={
                    ("server/src/apps/wakes.rs", "refused"): 2,
                    ("server/src/apps/wakes.rs", "owned"): 5,
                },
                with_root_sites={("server/src/apps/wakes.rs", "refused"): 1},
                check_stale=False,
            )
            if "has no owner" in error
        ]
        # An owner around the `spawn` itself does not reach the new task.
        self.assertEqual(refused, ["3", "5", "6", "9"])

    def test_a_test_root_is_refused_outside_tests_and_fixtures(self):
        tree = self.base_tree()
        call = "async fn f() { crate::database::test_root(async |_| {}).await; }\n"
        tree.write("server/src/apps/worker.rs", call)
        tree.write(
            "server/src/apps/imported.rs",
            "use crate::database::test_root as open;\nasync fn f() { open(async |_| {}).await; }\n",
        )
        tree.write("server/src/apps/worker/testing.rs", call)
        tree.write("server/src/apps/worker/tests.rs", call)
        tree.write("server/src/apps/other.rs", f"#[cfg(test)]\nmod tests {{\n    {call}}}\n")
        errors = static_checks.check_outside_tx_roots(tree.root, run_root_sites={})
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(errors[0].startswith("server/src/apps/imported.rs:1: test_root is for tests"), errors)
        self.assertTrue(errors[1].startswith("server/src/apps/worker.rs:1: test_root is for tests"), errors)

    def test_stale_allowlist_entry_fails(self):
        tree = self.base_tree()
        errors = static_checks.check_outside_tx_roots(
            tree.root,
            run_root_sites={
                ("server/src/apps/gone.rs", "run"): 1,
            },
            check_stale=True,
        )
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("stale OUTSIDE_TX_RUN_ROOT_SITES", errors[0])

    def test_duplicate_call_inside_approved_root_and_comment_bypass_fail(self):
        tree = self.base_tree()
        tree.write(
            static_checks.OUTSIDE_TX_RUN_ROOT_DEF,
            "use aidash_application::OutsideTx;\n"
            "pub async fn run_root<T>(work: T) {\n"
            "    OutsideTx::with_root(require_closed, work).await;\n"
            "    // allow-same-task-mux: extra root\n"
            "    OutsideTx::with_root(require_closed, work).await;\n"
            "}\n",
        )
        errors = static_checks.check_outside_tx_roots(tree.root)
        self.assertTrue(any("stale OUTSIDE_TX_WITH_ROOT_SITES" in e for e in errors), errors)


class HeldBlobIoTests(unittest.TestCase):
    SITE = "server/src/apps/files.rs"

    def errors(self, source, **options):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(self.SITE, source)
        return static_checks.check_held_blob_io(tree.root, **{"sites": {}, **options})

    def test_untyped_and_held_calls_fail(self):
        for call in (
            "draft.blobs().get(tenant, digest, None)",
            "store.capabilities.blob_store().await?.get(tenant, digest, None)",
            "blob_store()\n        .await?\n        .exists(tenant, digest)",
            "store.capabilities.read_chunk(access, &file, 0)",
            "blob_io_beside_siblings(move |outside| work(outside))",
            "blob_io_beside_siblings::<Vec<u8>>(work)",
            "runtime.put_held(transfer, input)",
            "aidash_application::scratch::space_base::read_manifest(blobs, tenant, digest, 1)",
        ):
            with self.subTest(call=call):
                errors = self.errors(f"async fn f() {{\n    {call}.await;\n}}\n")
                self.assertEqual(len(errors), 1, errors)
                self.assertTrue(errors[0].startswith(f"{self.SITE}:2:"), errors)

    def test_untyped_calls_on_any_name_bound_to_the_store_fail(self):
        for bound in (
            "fn f(store: &dyn BlobStore) {\n",
            "fn f(store: Arc<dyn aidash_application::ports::blob_store::BlobStore>) {\n",
            "struct Copy<'a> { store: &'a dyn BlobStore }\nfn f() {\n",
            "fn f() {\n    let store = runtime\n        .capabilities\n        .blob_store()\n        .await?;\n",
        ):
            for call in ("get(t, d, None)", "delete_tenant(t)", "put_if_absent(t, d, 1, input)"):
                with self.subTest(bound=bound, call=call):
                    errors = self.errors(f"async {bound}    store\n        .{call}.await;\n}}\n")
                    self.assertEqual(len(errors), 1, errors)
        self.assertEqual(self.errors("fn f(store: &Store) { store.get(1); }\n"), [])

    def test_typed_reads_other_receivers_comments_and_tests_pass(self):
        self.assertEqual(
            self.errors(
                "async fn f(blobs: &dyn BlobStore) {\n"
                "    // blobs.get(tenant, digest, None)\n"
                '    let text = "blobs.get(1)";\n'
                "    StoredBlob::new(tenant, digest, size).read(store, outside, 0..1).await;\n"
                "    blobs.read_generation(outside, tenant, digest, generation, None, &mut out).await;\n"
                "    map.get(key);\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    async fn g() { blobs.get(tenant, digest, None).await; }\n"
                "}\n"
            ),
            [],
        )

    def test_a_listed_site_covers_its_count_only(self):
        sites = {"step lease": {(self.SITE, "f", "get"): 1}}
        one = "    draft.blobs().get(tenant, digest, None).await;\n"
        self.assertEqual(self.errors(f"async fn f() {{\n{one}}}\n", sites=sites), [])
        errors = self.errors(f"async fn f() {{\n{one}{one}}}\n", sites=sites)
        self.assertEqual(len(errors), 1, errors)
        self.assertTrue(errors[0].startswith(f"{self.SITE}:3:"), errors)
        errors = self.errors(f"async fn g() {{\n{one}}}\n", sites=sites, check_stale=True)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("stale HELD_BLOB_IO_SITES['step lease']", errors[1])


class TaskIsolationTests(unittest.TestCase):
    def test_rejects_mux_spawn_root_and_tx_owner_violations(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/bad_mux.rs",
            "async fn run() {\n"
            "  tokio::select! { _ = a() => {} }\n"
            "  tokio::join!(a(), b());\n"
            "  tokio::try_join!(a(), b());\n"
            "  select! { _ = a() => {} }\n"
            "  futures_util::future::join_all(vec![]);\n"
            "  futures_util::future::try_join_all(vec![]);\n"
            "  futures_util::future::select_all(vec![]);\n"
            "  future::join(a(), b());\n"
            "  future::try_join(a(), b());\n"
            "  future::select(a(), b());\n"
            "  let _u = FuturesUnordered::new();\n"
            "  let _o = FuturesOrdered::new();\n"
            "  s.buffered(2).for_each_concurrent(2, f);\n"
            "  s.buffer_unordered(2).try_for_each_concurrent(2, f);\n"
            "  let _ = runs.collect::<futures_util::stream::FuturesUnordered<_>>();\n"
            "  let _ = runs.collect::<futures_util::stream::FuturesOrdered<_>>();\n"
            "}\n",
        )
        tree.write(
            "crates/aidash-runtime/src/bad_spawn.rs",
            "fn run() {\n"
            "  tokio::spawn(async {});\n"
            "  tokio::task::spawn(async {});\n"
            "  tokio::runtime::Handle::current().spawn(async {});\n"
            "  if let Ok(h) = tokio::runtime::Handle::try_current() { h.spawn(async {}); }\n"
            "  let mut jobs = tokio::task::JoinSet::new();\n"
            "  jobs.spawn(async {});\n"
            "}\n",
        )
        tree.write(
            "enterprise/server/src/bad_root_and_tx.rs",
            "fn try_spawn_independent_root() {}\n"
            "async fn run(pool: Pool) {\n"
            "  OutsideTx::with_root(|_| {}, async |_| {}).await;\n"
            "  try_spawn_independent_root(|_| {}, CleanupOwner::None, None, async {});\n"
            "  let _ = pool.begin(&scope).await;\n"
            "  let _ = pool.begin_serializable(&scope).await;\n"
            "  let _ = pool.connection().begin().await;\n"
            "  let _ = Access::begin().await;\n"
            "  task_group::try_spawn_detached_root(check, &supervisor, work);\n"
            "  try_spawn_independent(CleanupOwner::None, None, work);\n"
            "  try_spawn_detached(&supervisor, work);\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist={})
        joined = "\n".join(errors)
        for expected in (
            "forbidden mux (tokio::select!)",
            "forbidden mux (tokio::join!)",
            "forbidden mux (tokio::try_join!)",
            "forbidden mux (select!)",
            "forbidden mux (futures_util::future::join_all)",
            "forbidden mux (futures_util::future::try_join_all)",
            "forbidden mux (futures_util::future::select_all)",
            "forbidden mux (future::join)",
            "forbidden mux (future::try_join)",
            "forbidden mux (future::select)",
            "forbidden mux (FuturesUnordered)",
            "forbidden mux (FuturesOrdered)",
            "bad_mux.rs:16: forbidden mux (FuturesUnordered)",
            "bad_mux.rs:17: forbidden mux (FuturesOrdered)",
            "forbidden mux (.buffered()",
            "forbidden mux (.for_each_concurrent()",
            "forbidden mux (.buffer_unordered()",
            "forbidden mux (.try_for_each_concurrent()",
            "forbidden raw-spawn (tokio::spawn()",
            "forbidden raw-spawn (tokio::task::spawn()",
            "forbidden raw-spawn (h.spawn()",
            "forbidden raw-spawn (jobs.spawn()",
            "enterprise/server/src/bad_root_and_tx.rs:3: forbidden outside-tx-root",
            "enterprise/server/src/bad_root_and_tx.rs:4: forbidden independent-root",
            "enterprise/server/src/bad_root_and_tx.rs:9: forbidden independent-root",
            "enterprise/server/src/bad_root_and_tx.rs:10: forbidden independent-root",
            "enterprise/server/src/bad_root_and_tx.rs:11: forbidden independent-root",
            "forbidden tx-owner (pool.begin()",
            "forbidden tx-owner (pool.begin_serializable()",
            "forbidden tx-owner (.connection().begin()",
            "forbidden tx-owner (Access::begin()",
        ):
            self.assertIn(expected, joined)

    def test_rejects_imported_aliased_borrowed_and_generic_forms(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-runtime/src/imported.rs",
            "use tokio::{select as race, spawn, task};\n"
            "use futures_util::{future::join_all as all, stream::FuturesUnordered as Unordered};\n"
            "use aidash_application::task_group::try_spawn_independent_root as fresh;\n"
            "pub use aidash_application::task_group::try_spawn_independent_root;\n"
            "async fn run(jobs: &mut JoinSet<()>, handle: &tokio::runtime::Handle) {\n"
            "  race! { _ = a() => {} }\n"
            "  all(vec![]).await;\n"
            "  spawn(async {});\n"
            "  task::spawn(async {});\n"
            "  jobs.spawn(async {});\n"
            "  handle.spawn(async {});\n"
            "  try_spawn_independent_root::<()>(|_| {}, CleanupOwner::None, None, |_| Box::pin(async {}));\n"
            "  let _ = task::spawn_blocking(|| ()).await;\n"
            "}\n",
        )
        tree.write(
            "server/src/pools.rs",
            "async fn run(store: &Store, source: &Pool) {\n"
            "  store.control_pool.begin(&scope).await;\n"
            "  store.recovery_pool.begin_serializable(&scope).await;\n"
            "  let home = store.control_pool.clone();\n"
            "  home.begin(&scope).await;\n"
            "  source.begin(&scope).await;\n"
            "}\n",
        )
        joined = "\n".join(static_checks.check_task_isolation(tree.root, allowlist={}))
        for line, kind in (
            (2, "mux"),
            (3, "independent-root"),
            (4, "independent-root"),
            (6, "mux"),
            (7, "mux"),
            (8, "raw-spawn"),
            (9, "raw-spawn"),
            (10, "raw-spawn"),
            (11, "raw-spawn"),
            (12, "independent-root"),
        ):
            self.assertIn(f"imported.rs:{line}: forbidden {kind}", joined)
        self.assertNotIn("imported.rs:13:", joined)
        for line in (2, 3, 5, 6):
            self.assertIn(f"pools.rs:{line}: forbidden tx-owner", joined)

    def test_ignores_tests_comments_and_strings(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/clean.rs",
            '// tokio::select! {} OutsideTx::with_root pool.begin()\n'
            'const NOTE: &str = "tokio::spawn(async {})";\n'
            "#[cfg(test)]\n"
            "mod tests {\n"
            "  // allow-same-task-mux:\n"
            "  async fn ok() { tokio::select! { _ = a() => {} } tokio::spawn(async {}); }\n"
            "}\n",
        )
        tree.write(
            "server/src/tests/fixture.rs",
            "async fn ok() { tokio::spawn(async {}); OutsideTx::with_root(); }\n",
        )
        self.assertEqual(static_checks.check_task_isolation(tree.root, allowlist={}), [])

    def test_rejects_empty_stale_mismatched_and_unallowlisted_markers(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/markers.rs",
            "async fn f(pool: Pool) {\n"
            "  // allow-same-task-mux:\n"
            "  tokio::select! { _ = a() => {} }\n"
            "  // allow-same-task-mux\n"
            "  tokio::select! { _ = b() => {} }\n"
            "  // allow-same-task-mux: stale comment\n"
            "  let x = 1;\n"
            "  // allow-same-task-mux: wrong kind\n"
            "  OutsideTx::with_root(|_| {}, async |_| {}).await;\n"
            "  // allow-same-task-mux: comment alone cannot approve unallowlisted mux\n"
            "  tokio::join!(a(), b());\n"
            "  // allow-same-task-mux: wrong kind for tx\n"
            "  let _ = pool.begin(&scope).await;\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist={})
        joined = "\n".join(errors)
        self.assertIn("markers.rs:2: allow-same-task-mux requires a non-empty justification", joined)
        self.assertIn("markers.rs:4: allow-same-task-mux requires a non-empty justification", joined)
        self.assertIn("markers.rs:6: stale allow-same-task-mux marker", joined)
        self.assertIn("markers.rs:8: allow-same-task-mux kind mismatch; marker cannot approve outside-tx-root", joined)
        self.assertIn("markers.rs:10: allow-same-task-mux comment alone cannot approve unallowlisted mux site", joined)
        self.assertIn("markers.rs:12: allow-same-task-mux kind mismatch; marker cannot approve tx-owner", joined)

    def test_valid_marker_passes_only_when_allowlisted_and_count_matches(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/allowed.rs",
            "async fn f() {\n"
            "  // allow-same-task-mux: shutdown signal wait with no DB transaction\n"
            "  tokio::select! { _ = stop.changed() => {} }\n"
            "}\n",
        )
        allowlist = {
            ("server/src/allowed.rs", "f", "mux"): {
                "path": "server/src/allowed.rs",
                "site": "f",
                "kind": "mux",
                "count": 1,
                "stage": "permanent",
                "reason": "Shutdown wait.",
            }
        }
        self.assertEqual(static_checks.check_task_isolation(tree.root, allowlist=allowlist), [])

        # Adding a second mux in the same function fails.
        tree.write(
            "server/src/allowed.rs",
            "async fn f() {\n"
            "  // allow-same-task-mux: shutdown signal wait\n"
            "  tokio::select! { _ = stop.changed() => {} }\n"
            "  tokio::join!(a(), b());\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist=allowlist)
        self.assertTrue(any("new mux violation at f (allowed 1, found 2)" in e for e in errors), errors)

        # Reducing hits below allowed count fails as stale.
        allowlist[("server/src/allowed.rs", "f", "mux")]["count"] = 3
        errors = static_checks.check_task_isolation(tree.root, allowlist=allowlist)
        self.assertTrue(any("stale allowlist entry for mux at f (allowed 3, found 2)" in e for e in errors), errors)

        # Missing file or zero hits fails as stale.
        allowlist[("server/src/ghost.rs", "retired", "raw-spawn")] = {
            "path": "server/src/ghost.rs",
            "site": "retired",
            "kind": "raw-spawn",
            "count": 1,
            "stage": "PR 7",
            "reason": "Retired file.",
        }
        errors = static_checks.check_task_isolation(tree.root, allowlist=allowlist)
        self.assertTrue(any("server/src/ghost.rs: stale allowlist entry for raw-spawn at retired" in e for e in errors), errors)

    def test_same_file_equal_count_site_replacement_is_rejected(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/moved.rs",
            "struct S;\n"
            "impl S {\n"
            "  async fn approved_fn(&self) {\n"
            "    let _ = 1;\n"
            "  }\n"
            "  async fn other_fn(&self) {\n"
            "    // allow-same-task-mux: tries to reuse approved_fn budget\n"
            "    tokio::select! { _ = a() => {} }\n"
            "  }\n"
            "}\n",
        )
        allowlist = {
            ("server/src/moved.rs", "impl S::approved_fn", "mux"): {
                "path": "server/src/moved.rs",
                "site": "impl S::approved_fn",
                "kind": "mux",
                "count": 1,
                "stage": "PR 7",
                "reason": "Approved only in approved_fn.",
            }
        }
        errors = static_checks.check_task_isolation(tree.root, allowlist=allowlist)
        joined = "\n".join(errors)
        self.assertIn("stale allowlist entry for mux at impl S::approved_fn (allowed 1, found 0)", joined)
        self.assertIn("forbidden mux (tokio::select!) at impl S::other_fn outside approved sites", joined)
        self.assertIn("allow-same-task-mux comment alone cannot approve unallowlisted mux site at impl S::other_fn", joined)

    def test_rejects_every_pool_opening_name_and_pools_from_functions(self):
        # The shape of node_purge/copy.rs, plus each name of `Pool` that opens.
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/copy.rs",
            "async fn check() -> Result<()> {\n"
            "  let open = async |url: &str| -> Result<Pool> { connect(url).await };\n"
            "  let source = open(&source).await?;\n"
            "  let target = open(&target).await?;\n"
            "  let mut left = source.begin_serializable(&scope).await?;\n"
            "  let mut right = target.serializable_in_cell(&scope).await?;\n"
            "  let mut activate = target.begin(&scope).await?;\n"
            "  let cell = self.control(&owner).await?;\n"
            "  let mut third = cell.begin(&scope).await?;\n"
            "  let made = native::Pool::from(driver);\n"
            "  let mut fourth = made.begin(&scope).await?;\n"
            "  let lent = store.work_pool();\n"
            "  let mut fifth = lent.begin(&scope).await?;\n"
            "  anything().begin_audit(&scope).await?;\n"
            "  anything.begin_under_lease(&scope).await?;\n"
            "  self.stores\n"
            "    .home\n"
            "    .begin_in_cell(&scope).await?;\n"
            "  database.begin_with_isolation(level).await?;\n"
            "  open(&source).await?.begin(&scope).await?;\n"
            "  self.control(&owner).await.map_err(Error::from)?.begin(&scope).await?;\n"
            "  Pool::begin(&source, &scope).await?;\n"
            "  connected::<Postgres>().await?.begin(&scope).await?;\n"
            "  let typed = connected::<Wire<[[u8; 2]; 2]>>().await?;\n"
            "  typed.begin(&scope).await?;\n"
            "  open(&url(&host(&name(&id())))).await?.begin(&scope).await?;\n"
            "  let label = connected::<Postgres>().await?.label();\n"
            f"  connected::<Postgres> /* {'long ' * 100}*/ ().await?.begin(&scope).await?;\n"
            "}\n"
            "async fn connected<T>() -> Result<Pool> { todo!() }\n"
            "impl Routes {\n"
            "  pub async fn control(&self, owner: &Placement) -> Result<Pool> { todo!() }\n"
            "}\n",
        )
        tree.write(
            "server/src/ports.rs",
            "pub async fn begin_in_cell(repository: &dyn Repository) {\n"
            "  let mut unit = repository.begin().await;\n"
            "  progress.begin(3);\n"
            "}\n",
        )
        joined = "\n".join(static_checks.check_task_isolation(tree.root, allowlist={}))
        for line in (5, 6, 7, 9, 11, 13, 14, 15, 17, 19, 20, 21, 22, 23, 25, 26, 28):
            self.assertIn(f"copy.rs:{line}: forbidden tx-owner", joined)
        self.assertEqual(joined.count("forbidden tx-owner"), 17)
        self.assertNotIn("ports.rs", joined)

    def test_rejects_spawns_through_type_aliases_and_type_arguments(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-runtime/src/aliased.rs",
            "use tokio::task::JoinSet as Jobs;\n"
            "use tokio::runtime::Handle as Runtime;\n"
            "use tokio::task::{self, spawn_local as here};\n"
            "type Children = tokio::task::JoinSet<()>;\n"
            "async fn run(jobs: &mut Jobs<()>, runtime: &Runtime, children: &mut Children) {\n"
            "  jobs.spawn(async {});\n"
            "  runtime.spawn(async {});\n"
            "  children.spawn(async {});\n"
            "  tokio::spawn::<_>(async {});\n"
            "  tokio::task::spawn::<Boxed<()>>(async {});\n"
            "  jobs.spawn::<Boxed<()>>(async {});\n"
            "  Runtime::current().spawn::<_>(async {});\n"
            "  task::spawn_local(async {});\n"
            "  here(async {});\n"
            "  jobs.spawn_on(async {}, runtime);\n"
            "  let mut own = task::JoinSet::<()>::new();\n"
            "  own.spawn(async {});\n"
            "  tokio::task::spawn_blocking::<_, ()>(|| ()).await;\n"
            "  tokio::spawn::<std::future::Ready<[u8; 32]>>(std::future::ready([0u8; 32]));\n"
            "  tokio::task::JoinSet::<[[u8; 4]; 2]>::spawn(&mut own, async {});\n"
            "  Jobs::<[[[u8; 2]; 2]; 2]>::spawn(&mut own, async {});\n"
            "  Jobs::<Box<[Box<[Box<[u8]>]>]>>::spawn(&mut own, async {});\n"
            "  Jobs::<fn([u8; 1 << 2]) -> Vec<[u8; { 2 >> 1 }]>>::spawn(&mut own, async {});\n"
            "  Jobs::<\n"
            "    Result<Vec<[(); N]>, Error>,\n"
            "  >::spawn(&mut own, async {});\n"
            "  Jobs::<[[[u8; 2]; 2]; 2]>::len(&own);\n"
            "  futures.for_each(tokio::spawn::<Boxed<()>>);\n"
            f"  Jobs::<u8> /* {'long ' * 100}*/ ::spawn(&mut own, async {{ 1u8 }});\n"
            "}\n",
        )
        joined = "\n".join(static_checks.check_task_isolation(tree.root, allowlist={}))
        for line in (6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 19, 20, 21, 22, 23, 24, 28, 29):
            self.assertIn(f"aliased.rs:{line}: forbidden raw-spawn", joined)
        self.assertEqual(joined.count("forbidden raw-spawn"), 19)

    def test_rejects_locked_and_borrowed_joinset_field_spawns(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-runtime/src/locked_joinset.rs",
            "struct Runner {\n"
            "  tasks: Mutex<JoinSet<()>>,\n"
            "  rw: RwLock<tokio::task::JoinSet<()>>,\n"
            "  cell: RefCell<JoinSet<()>>,\n"
            "}\n"
            "impl Runner {\n"
            "  async fn start(&self) -> Result<(), Box<dyn std::error::Error>> {\n"
            "    self.tasks.lock().unwrap().spawn(async {});\n"
            "    self.tasks.lock().await.spawn(async {});\n"
            "    self.tasks.lock().expect(\"poisoned\").spawn(async {});\n"
            "    self.rw.write().unwrap().spawn(async {});\n"
            "    self.cell.borrow_mut().spawn(async {});\n"
            "    let local = Mutex::new(JoinSet::new());\n"
            "    local.lock().unwrap().spawn(async {});\n"
            "    Ok(())\n"
            "  }\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist={})
        joined = "\n".join(errors)
        for line in (8, 9, 10, 11, 12, 14):
            self.assertIn(f"locked_joinset.rs:{line}: forbidden raw-spawn", joined)

    def test_invalid_allowlist_entries_are_rejected(self):
        import json
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            static_checks.TASK_ISOLATION_ALLOWLIST_FILE,
            json.dumps({
                "schema_version": 2,
                "entries": [
                    {"path": "server/src/a.rs", "site": "f", "kind": "unknown-kind", "count": 1, "stage": "PR 7", "reason": "bad"},
                    {"path": "server/src/b.rs", "site": "f", "kind": "mux", "count": 0, "stage": "PR 7", "reason": "zero"},
                    {"path": "server/src/c.rs", "site": "f", "kind": "mux", "count": 1, "stage": "PR 7", "reason": "  "},
                    {"path": "server/src/d.rs", "site": "f", "kind": "mux", "count": 1, "stage": "PR 7", "reason": "one"},
                    {"path": "server/src/d.rs", "site": "f", "kind": "mux", "count": 1, "stage": "PR 7", "reason": "dup"},
                    {"path": "server/src/e.rs", "kind": "mux", "count": 1, "stage": "PR 7", "reason": "missing site"},
                ],
            }),
        )
        errors = static_checks.check_task_isolation(tree.root)
        joined = "\n".join(errors)
        self.assertIn("invalid kind 'unknown-kind'", joined)
        self.assertIn("count must be >= 1", joined)
        self.assertIn("missing reason", joined)
        self.assertIn("duplicate entry for server/src/d.rs (f, mux)", joined)
        self.assertIn("server/src/e.rs: missing site", joined)


class DriveIndexSingleSendTests(unittest.TestCase):
    def test_accepts_sole_approved_callers_and_ignores_comments(self):
        tree = Tree()
        tree.write(
            "server/src/database/provider_io.rs",
            "pub async fn with_drive_personal_index_send() { drive_index::with_single_send(work).await }\n",
        )
        tree.write(
            "server/src/apps/drives/index.rs",
            "// with_single_send should not count in comments\n"
            "pub async fn send() { with_drive_personal_index_send(&access, work).await }\n",
        )
        self.assertEqual(static_checks.check_drive_index_single_send_sole_callers(tree.root), [])

    def test_rejects_extra_or_foreign_callers(self):
        tree = Tree()
        tree.write(
            "server/src/database/provider_io.rs",
            "pub async fn a() { with_single_send(w).await }\n"
            "pub async fn b() { with_single_send(w).await }\n",
        )
        tree.write(
            "server/src/apps/drives/index.rs",
            "pub async fn send() { with_drive_personal_index_send(&a, w).await }\n",
        )
        tree.write(
            "server/src/apps/other.rs",
            "pub async fn leak() { with_single_send(w).await; with_drive_personal_index_send(&a, w).await }\n",
        )
        errors = static_checks.check_drive_index_single_send_sole_callers(tree.root)
        joined = "\n".join(errors)
        self.assertIn("server/src/apps/other.rs: with_single_send is restricted", joined)
        self.assertIn("server/src/apps/other.rs: with_drive_personal_index_send is restricted", joined)
        self.assertIn("expected 1 non-test with_single_send call(s), found 2", joined)


class OutsideDeadlineTests(unittest.TestCase):
    def test_rejects_an_outer_timeout_around_the_callers_transaction_token(self):
        tree = Tree()
        tree.write(
            "server/src/apps/knowledge/services/models.rs",
            "async fn a() { timeout(limit, provider.embed(outside, text)).await; }\n"
            "async fn b() { tokio::time::timeout(limit, call(&mut child_outside)).await; }\n"
            "async fn c() { outside.deadline(limit).run(provider.embed(outside, text)).await; }\n"
            "async fn d() { timeout(limit, run_owner(run_root(async |outside| work(outside).await))).await; }\n"
            "async fn e() { timeout(limit, client.send()).await; let outside = 1; }\n"
            "#[cfg(test)]\nmod tests { async fn f() { timeout(limit, work(outside)).await; } }\n",
        )
        errors = static_checks.check_outside_deadlines(tree.root)
        self.assertEqual([error.split(": ")[0] for error in errors], [
            "server/src/apps/knowledge/services/models.rs:1",
            "server/src/apps/knowledge/services/models.rs:2",
        ])


class ServiceLoopTests(unittest.TestCase):
    def test_a_loop_ends_with_its_token_and_a_service_starts_it_over(self):
        tree = Tree()
        tree.write(
            "server/src/apps/drives/maintenance.rs",
            "async fn a(outside: &mut OutsideTx, stopping: watch::Receiver<bool>) { while !*stopping.borrow() { sweep(outside).await; } }\n"
            "async fn b(outside: &mut OutsideTx, stopping: watch::Receiver<bool>) {\n"
            "    while !*stopping.borrow() { sweep(outside).await; outside.require_disposed(p)?; } }\n"
            "async fn c(outside: &mut OutsideTx) { let p = Passes::new(n, d); loop { p.run(sweep(outside)).await; } }\n"
            "async fn d(outside: &mut OutsideTx, stopping: watch::Receiver<bool>) { loop { if read(outside).await? { return; } } }\n"
            "async fn e() { run_owner(run_root(async |outside| a(outside, stopping).await)).await }\n"
            "async fn f() { run_owner(run_root(async |outside| sweep(outside).await)).await }\n"
            "async fn g() { run_root(async |outside| run_loop_under_drain_slot(outside, slot, w(stopping))).await }\n"
            "async fn h() { run_service(n, move |outside| a(outside, stopping)).await }\n"
            "#[cfg(test)]\nmod tests { async fn i() { run_root(async |outside| a(outside, stopping)).await } }\n",
        )
        errors = static_checks.check_service_loops(tree.root)
        self.assertEqual([error.split(": ")[0] for error in errors], [
            "server/src/apps/drives/maintenance.rs:1",
            "server/src/apps/drives/maintenance.rs:4",
            "server/src/apps/drives/maintenance.rs:6",
        ])

    def test_rejects_fallible_assert_current_task_without_require_disposed(self):
        tree = Tree()
        tree.write(
            "server/src/apps/identity/repositories/provider_credentials.rs",
            "async fn bad(outside: &mut OutsideTx) -> Result<()> { outside.assert_current_task(\"op\"); Ok(()) }\n"
            "async fn ok(outside: &mut OutsideTx) -> Result<()> { outside.require_disposed(\"op\")?; outside.assert_current_task(\"op\"); Ok(()) }\n"
            "fn drain(outside: &mut OutsideTx) -> std::result::Result<(), DrainError> { outside.assert_current_task(\"spawn\"); Ok(()) }\n"
            "fn void(outside: &mut OutsideTx) { outside.assert_current_task(\"spawn\"); }\n",
        )
        errors = static_checks.check_service_loops(tree.root)
        self.assertEqual([error.split(": ")[0] for error in errors], [
            "server/src/apps/identity/repositories/provider_credentials.rs:1",
        ])

    def test_rejects_ignored_preloop_and_disjoint_disposal_checks(self):
        tree = Tree()
        path = "server/src/apps/drives/maintenance.rs"
        fixtures = {
            "ignored": ("while !*stopping.borrow() { sweep(outside).await; let _ = outside.require_disposed(p); }", True),
            "preloop": ("outside.require_disposed(p)?; while !*stopping.borrow() { sweep(outside).await; }", True),
            "nonterminating": ("while !*stopping.borrow() { sweep(outside).await; if !outside.is_usable() { log_error(); } }", True),
            "two_passes": ("while !*stopping.borrow() { sweep(outside).await; outside.require_disposed(p)?; } while !*stopping.borrow() { sweep(outside).await; }", True),
            "propagated": ("while !*stopping.borrow() { sweep(outside).await; outside.require_disposed(p)?; }", False),
            "error_exit": ("while !*stopping.borrow() { if let Err(e) = sweep(outside).await { outside.continue_after(e)?; } }", False),
            "return_on_refusal": ("while !*stopping.borrow() { let result = sweep(outside).await; if !outside.is_usable() { return result; } }", False),
        }
        for name, (body, rejected) in fixtures.items():
            with self.subTest(name=name):
                tree.write(path, f"async fn {name}(outside: &mut OutsideTx, stopping: watch::Receiver<bool>) {{ {body} }}")
                self.assertEqual(bool(static_checks.check_service_loops(tree.root)), rejected)


class NoAccessSuspendTests(unittest.TestCase):
    def test_allows_non_access_suspend_comments_and_tests(self):
        tree = Tree()
        tree.write(
            "server/src/apps/identity/services/access.rs",
            "pub struct AccessTransaction { transaction: Transaction }\n"
            "// fn suspend(&mut self) is removed\n"
            "#[cfg(test)]\nmod tests { fn suspend() {} }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/execution.rs",
            "pub trait ExecutionAuthority { async fn release(&self); }\n"
            "pub trait ExecutionVisibility { async fn suspend(&mut self); }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/authorization/tools.rs",
            "pub trait AgentToolScope { async fn replace_remote_authority(&mut self); }\n",
        )
        tree.write(
            "crates/aidash-harness/src/agent.rs",
            "async fn run() { visibility.suspend().await; run.suspend(x); accounts.suspend(a).await; }\n",
        )
        self.assertEqual(static_checks.check_no_access_suspend(tree.root), [])

    def test_rejects_reintroduced_access_suspend_and_optional_tx(self):
        tree = Tree()
        tree.write(
            "server/src/apps/identity/services/access.rs",
            "pub struct AccessTransaction { transaction: Option<Transaction> }\n"
            "impl Access { pub async fn suspend(&mut self) {} }\n"
            "fn err() { let _ = \"authorization transaction is suspended\"; }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/authorization/tools.rs",
            "pub trait AgentToolScope { async fn suspend(&mut self); }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/semantic/run_context.rs",
            "pub trait RunSemanticRepository { async fn suspend(&self); }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/execution/admission.rs",
            "pub trait InferenceAdmissionRepository { async fn suspend(&self); }\n",
        )
        tree.write(
            "crates/aidash-application/src/ports/execution.rs",
            "pub trait ExecutionAuthority { async fn suspend(&self); }\n"
            "pub trait ExecutionVisibility { async fn suspend(&mut self); }\n",
        )
        tree.write(
            "server/src/apps/identity/services/other.rs",
            "async fn f() { Access::suspend(x); NativeAccess::suspend(x); guard.suspend().await; outer.suspend().await; let _ = \"authorization transaction is suspended\"; }\n",
        )
        errors = static_checks.check_no_access_suspend(tree.root)
        joined = "\n".join(errors)
        self.assertIn("fn suspend must not return to access.rs", joined)
        self.assertIn("AccessTransaction.transaction must be non-optional", joined)
        self.assertIn("access.rs:3: suspended Access error must not return", joined)
        self.assertIn("tools.rs:1: port trait must not declare fn suspend", joined)
        self.assertIn("run_context.rs:1: port trait must not declare fn suspend", joined)
        self.assertIn("admission.rs:1: port trait must not declare fn suspend", joined)
        self.assertIn("execution.rs:1: ExecutionAuthority must use release, not suspend", joined)
        self.assertNotIn("execution.rs:2:", joined)
        self.assertIn("Access::suspend", joined)
        self.assertIn("NativeAccess::suspend", joined)
        self.assertIn("guard.suspend(", joined)
        self.assertIn("outer.suspend(", joined)
        self.assertIn("other.rs:1: suspended Access error must not return", joined)

    def test_rejects_qualified_option_and_generic_suspend(self):
        for option in ("std::option::Option", "::core::option::Option"):
            tree = Tree()
            tree.write(
                "server/src/apps/identity/services/access.rs",
                f"pub struct AccessTransaction {{ transaction: {option}<Transaction> }}\n"
                "impl Access { fn suspend<'a>(&'a mut self) {} }\n",
            )
            joined = "\n".join(static_checks.check_no_access_suspend(tree.root))
            self.assertIn("AccessTransaction.transaction must be non-optional", joined)
            self.assertIn("access.rs:2: fn suspend must not return to access.rs", joined)


class TxOwnerTests(unittest.TestCase):
    def test_tx_owner_regex_catches_prefixed_pools_self_connection_and_multiline(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/owners.rs",
            "async fn run(proxied_pool: Pool, child_pool: Pool, pool: Pool, connection: Conn) {\n"
            "  let _ = proxied_pool.begin(&scope).await;\n"
            "  let _ = child_pool.begin_serializable(&scope).await;\n"
            "  let _ = self.begin(&scope).await;\n"
            "  let _ = connection.begin().await;\n"
            "  let _ = pool\n"
            "    .begin(&scope)\n"
            "    .await;\n"
            "  let _ = self.begin(f, &headers, destination, pool).await;\n"
            "  let _ = pool.open_unlent(&scope, false, site).await;\n"
            "  let _ = Access::open(&Opening::lent(), store, &identity).await;\n"
            "  let _ = access.detach();\n"
            "  let _ = lease.into_unheld();\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist={})
        joined = "\n".join(errors)
        self.assertIn("owners.rs:2: forbidden tx-owner (proxied_pool.begin()", joined)
        self.assertIn("owners.rs:3: forbidden tx-owner (child_pool.begin_serializable()", joined)
        self.assertIn("owners.rs:4: forbidden tx-owner (self.begin(&scope))", joined)
        self.assertIn("owners.rs:5: forbidden tx-owner (connection.begin()", joined)
        self.assertIn("owners.rs:6: forbidden tx-owner (pool .begin()", joined)
        self.assertNotIn("owners.rs:9:", joined)
        self.assertIn("owners.rs:10: forbidden tx-owner (pool.open_unlent()", joined)
        self.assertIn("owners.rs:11: forbidden tx-owner (Opening::lent()", joined)
        self.assertIn("owners.rs:12: forbidden tx-owner (.detach())", joined)
        self.assertIn("owners.rs:13: forbidden tx-owner (.into_unheld())", joined)

    def test_exceptional_opener_helpers_and_fixture_methods_are_restricted_at_call_sites(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/helpers.rs",
            "use crate::database::native::opening_in_other_cell as other_cell;\n"
            "async fn bad(pool: &Pool) {\n"
            "  let _ = pool.begin_elsewhere(&scope).await;\n"
            "  let _ = pool.fixture_driver();\n"
            "  let _ = Pool::fixture_driver(pool);\n"
            "  let _ = opening_in_other_cell(async |o| o).await;\n"
            "  let _ = opening_under_lease(async |o| o).await;\n"
            "  let _ = pool.scoped_beside(\"s\", &scope, async |tx| Ok(())).await;\n"
            "  let _ = pool.atomic_beside(\"s\", &scope, async |tx| Ok(())).await;\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "  async fn ok(pool: &Pool) {\n"
            "    let _ = pool.begin_elsewhere(&scope).await;\n"
            "    let _ = pool.fixture_driver();\n"
            "  }\n"
            "}\n",
        )
        errors = static_checks.check_task_isolation(tree.root, allowlist={})
        joined = "\n".join(errors)
        for line in (1, 3, 4, 5, 6, 7, 8, 9):
            self.assertIn(f"helpers.rs:{line}: forbidden tx-owner", joined)
        self.assertNotIn("helpers.rs:14:", joined)
        self.assertNotIn("helpers.rs:15:", joined)

        allowlist = {
            ("server/src/helpers.rs", "bad", "tx-owner"): {
                "path": "server/src/helpers.rs",
                "site": "bad",
                "kind": "tx-owner",
                "count": 7,
                "stage": "permanent",
                "reason": "approved control",
            }
        }
        tree.write(
            "server/src/helpers.rs",
            "async fn bad(pool: &Pool) {\n"
            "  let _ = pool.begin_elsewhere(&scope).await;\n"
            "  let _ = pool.fixture_driver();\n"
            "  let _ = Pool::fixture_driver(pool);\n"
            "  let _ = opening_in_other_cell(async |o| o).await;\n"
            "  let _ = opening_under_lease(async |o| o).await;\n"
            "  let _ = pool.scoped_beside(\"s\", &scope, async |tx| Ok(())).await;\n"
            "  let _ = pool.atomic_beside(\"s\", &scope, async |tx| Ok(())).await;\n"
            "}\n",
        )
        self.assertEqual(static_checks.check_task_isolation(tree.root, allowlist=allowlist), [])


class DeploymentAdministratorRevocationTests(unittest.TestCase):
    def test_a_steps_store_opens_nothing_on_the_steps_token(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        path = "server/src/store.rs"
        sites = ((path, "impl Port for RunStore", frozenset({"beside"})),)
        source = (
            "impl Port for RunStore {\n"
            "  async fn read(&self, outside: &mut OutsideTx) {\n"
            "    self.beside(outside, move |store, outside| {\n"
            "      Box::pin(async move { store.pool.scoped_with(outside, work).await })\n"
            "    }).await\n"
            "  }\n"
            "}\n"
        )
        tree.write(path, source)
        self.assertEqual(static_checks.check_step_lease(tree.root, sites=sites), [])
        tree.write(
            path,
            source.replace("  }\n}\n", "    self.pool.scoped_with(outside, work).await\n  }\n}\n"),
        )
        errors = static_checks.check_step_lease(tree.root, sites=sites)
        self.assertEqual(len(errors), 1)
        self.assertTrue(errors[0].startswith(f"{path}:6:"))
        tree.write(path, "struct Other;\n")
        self.assertIn("stale", static_checks.check_step_lease(tree.root, sites=sites)[0])

    def test_only_the_worker_authority_lends_its_lease(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        lend = "fn share() { LentLease::new(lease, provider_io::lend_lease()) }\n"
        tree.write("server/src/apps/identity/services/execution/lease.rs", lend)
        self.assertEqual(static_checks.check_lent_lease(tree.root), [])
        tree.write("server/src/apps/demo/service.rs", lend)
        errors = static_checks.check_lent_lease(tree.root)
        self.assertEqual(len(errors), 2)
        self.assertTrue(errors[0].startswith("server/src/apps/demo/service.rs:1:"))

    def test_da_revocation_check_flags_missing_and_unchecked_mutating_routes(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/demo/urls.rs",
            "pub fn url_patterns() -> UnifiedRouter {\n"
            "  UnifiedRouter::new().server(|server| {\n"
            "    server\n"
            "      .endpoint(super::views::demo::read)\n"
            "      .with_route_middleware(AccessBoundary::deployment_administrator())\n"
            "      .endpoint(super::views::demo::write)\n"
            "      .with_route_middleware(AccessBoundary::deployment_administrator())\n"
            "      .endpoint(super::views::demo::missing)\n"
            "      .with_route_middleware(AccessBoundary::administered())\n"
            "  })\n"
            "}\n",
        )
        tree.write(
            "server/src/apps/demo/views/demo.rs",
            '#[get("/api/demo")]\npub async fn read() {}\n'
            '#[put("/api/demo")]\npub async fn write() {}\n'
            '#[post("/api/demo")]\npub async fn missing() {}\n',
        )
        tree.write(
            "server/src/apps/demo/service.rs",
            "pub async fn checked(origin: &Origin, tx: &mut Tx) {\n"
            "  origin.prove_deployment_administrator(tx, true).await?;\n"
            "}\n"
            "pub async fn unchecked() {}\n",
        )
        route_checks = {
            ("server/src/apps/demo/urls.rs", "super::views::demo::write"): (
                "checks-da",
                "server/src/apps/demo/service.rs",
                "checked",
            ),
        }
        errors = static_checks.check_da_revocation(
            tree.root, route_checks=route_checks, public_checks={}
        )
        joined = "\n".join(errors)
        self.assertIn("mutating administered route POST super::views::demo::missing", joined)
        self.assertNotIn("demo::read", joined)
        self.assertNotIn("demo::write", joined)

        broken_checks = {
            ("server/src/apps/demo/urls.rs", "super::views::demo::write"): (
                "checks-da",
                "server/src/apps/demo/service.rs",
                "unchecked",
            ),
            ("server/src/apps/demo/urls.rs", "super::views::demo::missing"): (
                "rejects-da",
                "server/src/apps/demo/service.rs",
                "unchecked",
            ),
        }
        errors = static_checks.check_da_revocation(
            tree.root, route_checks=broken_checks, public_checks={}
        )
        joined = "\n".join(errors)
        self.assertIn("no longer calls require_deployment_administrator/prove_deployment_administrator", joined)
        self.assertIn("no longer rejects DeploymentAdministrator with Forbidden", joined)


SNAPSHOT_DIR = "server/src/apps/execution/repositories/task_pods/snapshot"
SNAPSHOT_PARENT = "server/src/apps/execution/repositories/task_pods/snapshot.rs"


def blocking_engine(tree, offload_body=None, parent=None, archive=None):
    """Seed a minimal private blocking archive engine that passes the check."""
    tree.write(
        SNAPSHOT_PARENT,
        parent
        or (
            "mod archive;\nmod offload;\nmod spool;\n"
            "pub(super) async fn members(s: &offload::Spool) -> Result<()> { s.members().await }\n"
        ),
    )
    tree.write(
        f"{SNAPSHOT_DIR}/archive.rs",
        archive or "pub(super) fn read_members(file: &std::fs::File) -> Result<()> { Ok(()) }\n",
    )
    tree.write(
        f"{SNAPSHOT_DIR}/spool.rs",
        "pub(super) fn create() -> Result<std::fs::File> { Ok(tempfile::tempfile()?) }\n",
    )
    tree.write(
        f"{SNAPSHOT_DIR}/offload.rs",
        "use super::{archive, spool};\n"
        "pub(super) async fn offload<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {\n"
        "  tokio::task::spawn_blocking(work).await.unwrap()\n"
        "}\n"
        + (
            offload_body
            or (
                "impl Spool {\n"
                "  pub(super) async fn members(&self) -> Result<()> {\n"
                "    let file = offload(spool::create).await?;\n"
                "    offload(move || archive::read_members(&file)).await\n"
                "  }\n"
                "}\n"
            )
        ),
    )
    return tree


class BlockingIoTests(unittest.TestCase):
    def check(self, tree, allowlist=None):
        return "\n".join(static_checks.check_blocking_io(tree.root, allowlist=allowlist))

    def test_rejects_synchronous_file_io_in_async_code(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/bad.rs",
            "use std::fs;\n"
            "use std::fs::{File, OpenOptions as Options};\n"
            "use tempfile::{NamedTempFile, tempdir};\n"
            "async fn run(path: &Path) -> Result<()> {\n"
            "  std::fs::read(path)?;\n"
            "  fs::create_dir_all(path)?;\n"
            "  File::open(path)?;\n"
            "  Options::new().open(path)?;\n"
            "  tempfile::tempfile()?;\n"
            "  NamedTempFile::new_in(path)?;\n"
            "  tempdir()?;\n"
            "  let later = async move { std::fs::remove_file(path) };\n"
            "  let closure = async |p: &Path| { std::fs::File::create(p) };\n"
            "  Ok(())\n"
            "}\n",
        )
        # The caller evaluates every argument of a wrapper but the deferred one.
        tree.write(
            "enterprise/auth/src/eager.rs",
            "async fn run(path: PathBuf) {\n"
            "  tokio::task::spawn_blocking(consume(std::fs::read(&path))).await;\n"
            "  tokio::task::spawn_blocking(move || std::fs::read(path)).await;\n"
            "}\n",
        )
        errors = self.check(tree, allowlist={})
        for line in (5, 6, 7, 8, 9, 10, 11, 12, 13):
            self.assertIn(f"server/src/bad.rs:{line}: synchronous file I/O", errors)
        self.assertIn("enterprise/auth/src/eager.rs:2: synchronous file I/O", errors)
        self.assertNotIn("enterprise/auth/src/eager.rs:3:", errors)
        self.assertIn("inside async code at run", errors)

    def test_allows_spawn_blocking_sync_fns_async_fs_and_types(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-harness/src/good.rs",
            "fn sync_helper(path: &Path) -> std::io::Result<Vec<u8>> { std::fs::read(path) }\n"
            "async fn run(path: PathBuf, file: std::fs::File) -> Result<()> {\n"
            "  let owned = path.clone();\n"
            "  tokio::task::spawn_blocking(move || std::fs::read(owned)).await??;\n"
            "  tokio::task::spawn_blocking(move || {\n"
            "    let f = tempfile::tempfile()?;\n"
            "    std::fs::remove_file(&path)\n"
            "  }).await??;\n"
            "  tokio::fs::read(\"x\").await?;\n"
            "  let _held: Option<std::fs::File> = Some(file);\n"
            "  // std::fs::read(path) in a comment\n"
            "  let _text = \"std::fs::read(path)\";\n"
            "  Ok(())\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "  #[tokio::test]\n"
            "  async fn t() { std::fs::write(\"x\", b\"\").unwrap(); }\n"
            "}\n",
        )
        tree.write(
            "server/src/apps/x/tests.rs",
            "async fn t() { std::fs::read(\"x\").unwrap(); }\n",
        )
        self.assertEqual(self.check(tree, allowlist={}), "")

    def test_allowlist_needs_category_and_exact_counts_and_rejects_stale(self):
        import json
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/boot.rs",
            "async fn start() { std::fs::canonicalize(\"a\").unwrap(); std::fs::read(\"b\").unwrap(); }\n",
        )
        tree.write(
            static_checks.BLOCKING_IO_ALLOWLIST_FILE,
            json.dumps({
                "schema_version": 1,
                "entries": [
                    {"path": "server/src/boot.rs", "site": "start", "count": 1, "category": "startup", "reason": "boot"},
                    {"path": "server/src/gone.rs", "site": "f", "count": 1, "category": "legacy-followup", "reason": "moved"},
                    {"path": "server/src/x.rs", "site": "f", "count": 1, "category": "whenever", "reason": "bad"},
                    {"path": "server/src/y.rs", "site": "f", "count": 0, "category": "startup", "reason": "zero"},
                    {"path": "server/src/z.rs", "site": "f", "count": 1, "category": "startup", "reason": " "},
                    {"path": "server/src/apps/execution/repositories/task_pods/fold.rs", "site": "f", "count": 1, "category": "legacy-followup", "reason": "never"},
                    {"path": "crates/aidash-harness/src/execution.rs", "site": "keepalive", "count": 1, "category": "startup", "reason": "never"},
                ],
            }),
        )
        errors = self.check(tree)
        self.assertIn("new blocking-io allowlist count at start (allowed 1, found 2)", errors)
        self.assertIn("server/src/gone.rs: stale blocking-io allowlist entry at f", errors)
        self.assertIn("category must be one of legacy-followup, startup", errors)
        self.assertIn("count must be >= 1", errors)
        self.assertIn("missing reason", errors)
        self.assertIn("task_pods/fold.rs cannot be allowlisted", errors)
        self.assertIn("aidash-harness/src/execution.rs cannot be allowlisted", errors)

        tree.write(
            "server/src/boot.rs",
            "async fn start() { std::fs::canonicalize(\"a\").unwrap(); }\n",
        )
        tree.write(
            static_checks.BLOCKING_IO_ALLOWLIST_FILE,
            json.dumps({"entries": [
                {"path": "server/src/boot.rs", "site": "start", "count": 1, "category": "startup", "reason": "boot"},
            ]}),
        )
        self.assertEqual(self.check(tree), "")
        tree.write(
            "server/src/boot.rs",
            "async fn started() { std::fs::canonicalize(\"a\").unwrap(); }\n",
        )
        moved = self.check(tree)
        self.assertIn("stale blocking-io allowlist entry at start", moved)
        self.assertIn("server/src/boot.rs:1: synchronous file I/O", moved)

    def test_private_engine_reachable_only_through_spawn_blocking(self):
        tree = blocking_engine(Tree())
        self.addCleanup(tree.cleanup)
        self.assertEqual(self.check(tree, allowlist={}), "")

    def test_rejects_engine_calls_outside_spawn_blocking(self):
        tree = blocking_engine(
            Tree(),
            offload_body=(
                "impl Spool {\n"
                "  pub(super) async fn members(&self) -> Result<()> {\n"
                "    let file = spool::create()?;\n"
                "    archive::read_members(&file)\n"
                "  }\n"
                "}\n"
            ),
        )
        self.addCleanup(tree.cleanup)
        errors = self.check(tree, allowlist={})
        self.assertIn("offload.rs:7: spool::create runs outside spawn_blocking", errors)
        self.assertIn("offload.rs:8: archive::read_members runs outside spawn_blocking", errors)

    def test_rejects_public_modules_imports_async_and_outside_callers(self):
        tree = blocking_engine(
            Tree(),
            parent=(
                "pub(crate) mod archive;\nmod offload;\nmod spool;\n"
                "use archive::read_members;\n"
                "fn direct(file: &std::fs::File) { archive::read_members(file); }\n"
            ),
            archive=(
                "pub(crate) fn read_members(file: &std::fs::File) -> Result<()> { Ok(()) }\n"
                "pub(super) async fn sneaky() {}\n"
                "struct Parser;\n"
                "impl Parser { pub(super) fn parse(&self) {} }\n"
            ),
        )
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/execution/repositories/task_pods/fold.rs",
            "fn f() { super::snapshot::archive::read_members(file); }\n",
        )
        errors = self.check(tree, allowlist={})
        self.assertIn("snapshot.rs:1: blocking module archive must stay private", errors)
        self.assertIn("snapshot.rs:4: import from a blocking archive module", errors)
        self.assertIn("snapshot.rs:5: archive::read_members is reachable only from", errors)
        self.assertIn("archive.rs:1: blocking archive item must be private or pub(super)", errors)
        self.assertIn("archive.rs:2: blocking archive module must stay synchronous", errors)
        self.assertIn("archive.rs:4: blocking archive operations must be free functions", errors)
        self.assertIn("fold.rs:1: snapshot::archive is the private blocking archive engine", errors)

    def test_offload_helper_must_use_spawn_blocking(self):
        tree = blocking_engine(Tree())
        self.addCleanup(tree.cleanup)
        tree.write(
            f"{SNAPSHOT_DIR}/offload.rs",
            "use super::{archive, spool};\n"
            "pub(super) async fn offload<T>(work: impl FnOnce() -> Result<T>) -> Result<T> { work() }\n"
            "async fn members() -> Result<()> { offload(move || archive::read_members(&f)).await }\n",
        )
        errors = self.check(tree, allowlist={})
        self.assertIn("approved offload helper offload must run its work in spawn_blocking", errors)


class ExternalAgentTokenTests(unittest.TestCase):
    def test_reintroduced_tokens_and_placeholder_profiles_fail(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/bad_tokens.rs",
            'const SIGN_IN_TOKEN: &str = "x";\n'
            'const ALLOWANCE_TOKEN: &str = "y";\n'
            'const DISCONNECT_TOKEN: &str = "z";\n'
            'let a = "EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED";\n'
            'let b = "EXTERNAL_AGENT_UNKNOWN_DISCONNECT";\n',
        )
        tree.write(
            "crates/aidash-domain/src/bad_profile.rs",
            'let p = AcpProfileKey {\n\trequester: "requester".into(),\n\tharness: "external_agent".into(),\n};\n',
        )
        tree.write(
            "server/src/clean.rs",
            "// SIGN_IN_TOKEN and EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED removed (ADR 0252)\n"
            'let kind = "EXTERNAL_AGENT_SIGN_IN";\n'
            'let signal = ExternalAgentSignal::SignInRequired { profile, credential_generation: 1 };\n',
        )
        errors = static_checks.check_external_agent_tokens(tree.root)
        self.assertEqual(len(errors), 6, errors)
        for error in errors:
            self.assertIn("ADR 0252", error)

    def test_sign_in_read_from_a_failure_text_and_tuple_placeholders_fail(self):
        for line in (
            'if text.contains("EXTERNAL_AGENT_SIGN_IN") {}',
            "if failure.starts_with(external_agent::SIGN_IN_REQUEST_KIND) {}",
            'if job.error.as_deref()\n\t== "EXTERNAL_AGENT_SIGN_IN" {}',
            'if error.code() != "EXTERNAL_AGENT_SIGN_IN" {}',
            'if "EXTERNAL_AGENT_SIGN_IN" == failure {}',
            'return Err(Error::External("EXTERNAL_AGENT_SIGN_IN: sign in again".into()));',
            'let (requester, harness) = ("requester", "external_agent");',
            'AcpProfileKey::new(tenant, "requester".to_owned(), "external_agent".to_owned())',
        ):
            with self.subTest(line=line):
                tree = Tree()
                self.addCleanup(tree.cleanup)
                tree.write("server/src/bad.rs", line + "\n")
                errors = static_checks.check_external_agent_tokens(tree.root)
                self.assertEqual(len(errors), 1, errors)
                self.assertTrue(errors[0].startswith("server/src/bad.rs:1:"), errors[0])

    def test_the_sign_in_request_kind_passes(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-domain/src/external_agent.rs",
            'pub const SIGN_IN_REQUEST_KIND: &str = "EXTERNAL_AGENT_SIGN_IN";\n'
            "if request.kind == SIGN_IN_REQUEST_KIND {}\n"
            'matches!(kind, "QUESTION" | "EXTERNAL_AGENT_SIGN_IN")\n'
            'Error::Conflict("EXTERNAL_AGENT_SIGN_IN_EXPIRED".into())\n'
            'Error::Invalid("EXTERNAL_AGENT_SIGN_IN prompt is invalid".into())\n',
        )
        self.assertEqual(static_checks.check_external_agent_tokens(tree.root), [])


class InterventionTests(unittest.TestCase):
    def test_only_run_transitions_and_card_delivery_can_write_their_own_state(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        base = "server/src/apps/execution/repositories/"
        sql = "server/migrations/execution/sql/forward/0317_run_interventions.sql"
        for path in (sql, "server/src/database/classification.rs", "server/src/database/classification/node.rs",
                     "server/src/apps/execution/models/run_interventions.rs", base + "interventions.rs",
                     base + "settle/interventions.rs"):
            tree.write(path, (ROOT / path).read_text())
        tree.commit()
        self.assertEqual(static_checks.check_interventions(tree.root), [])
        for name, statement, fragment in [
            ("worker.rs", 'Query::update().table("run_interventions");', "unauthorized write"),
            ("worker.rs", 'CardInterventionRequest::objects().delete_with_conn(tx);', "unauthorized write"),
            ("worker.rs", 'Query::insert().into_table("card_intervention_requests").on_conflict(card_id);', "never upsert"),
            ("settle/interventions.rs", 'Query::update().table("run_interventions");', "unauthorized write"),
            ("settle/interventions.rs", 'Query::select().from("task_executions").lock(LockType::Update);', "source Runs"),
            ("kanban.rs", 'Query::select().from("run_interventions").lock(LockType::Update);', "MVCC"),
            ("conductor/plan.rs", 'async fn member_details(){ RunInput::locked_run(tx, id); }', "MVCC"),
        ]:
            with self.subTest(statement=statement):
                path = base + name
                original = (tree.root / path).read_text() if (tree.root / path).exists() else ""
                tree.write(path, statement).commit()
                self.assertIn(fragment, str(static_checks.check_interventions(tree.root)))
                tree.write(path, original)
        for original, violation in [("FORCE ROW LEVEL SECURITY", "NO FORCE ROW LEVEL SECURITY"),
                                    ("REFERENCES public.task_executions", "REFERENCES public.card_heads"),
                                    ("UNIQUE (tenant, intervention_id, generation, change_kind)", "UNIQUE (card_id)")]:
            with self.subTest(violation=violation):
                tree.write(sql, (ROOT / sql).read_text().replace(original, violation))
                self.assertTrue(static_checks.check_interventions(tree.root))


class RunFsmGuardTests(unittest.TestCase):
    def test_event_string_switches_and_raw_settle_cause_gates_fail(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-domain/src/run_state/machine.rs",
            "fn wait() { let _ = WaitKind::Settle; }\n",
        )
        tree.write(
            "server/src/apps/execution/repositories/settle.rs",
            'fn ok() { let sql = "phase = \'WAITING\' AND pending->\'data\'->>\'reason\' = \'settle\'"; }\n',
        )
        self.assertEqual(static_checks.check_run_fsm_guards(tree.root), [])
        for path, bad, expected in [
            (
                "crates/aidash-domain/src/run_state/persistence.rs",
                'pub fn retains_lease(event: &str) -> bool { matches!(event, "execution.repeat_paused") }\n',
                "event-name strings",
            ),
            (
                "server/src/apps/execution/repositories/store.rs",
                'fn f(kind: &str) { if kind == "model.completed" {} }\n',
                "event-name strings",
            ),
            (
                "crates/aidash-harness/src/agent.rs",
                'async fn f() { store.save_run(run, token, "execution.waiting").await; }\n',
                "event-name strings",
            ),
            (
                "server/src/apps/execution/activation/repositories/scheduling.rs",
                """let q = "causes->'current_wait'->>'kind' IS DISTINCT FROM 'settle'";\n""",
                "causes->'current_wait'->>'kind'",
            ),
            (
                "server/src/apps/execution/services/input_ledger.rs",
                "fn closing(w: WaitKind) -> bool { w == WaitKind::Settle }\n",
                "WaitKind::Settle",
            ),
        ]:
            with self.subTest(path=path):
                bad_tree = Tree()
                self.addCleanup(bad_tree.cleanup)
                bad_tree.write(path, bad)
                errors = static_checks.check_run_fsm_guards(bad_tree.root)
                self.assertTrue(any(expected in err for err in errors), errors)

    def test_journal_outer_edges_guards(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/identity/services/execution/conductor/work_queues.rs",
            "fn classify_outcome() {}\n",
        )
        tree.write(
            "server/src/apps/identity/services/execution/conductor/work_queues/expert.rs",
            "pub(crate) fn seat_lifecycle_ended() -> bool { false }\n",
        )
        tree.write(
            "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs",
            "fn classify_recipient_admission() {}\n",
        )
        tree.write(
            "server/src/apps/identity/services/execution/conductor/migration.rs",
            "fn check_local_handoff_readiness() {}\n",
        )
        tree.write(
            "crates/aidash-domain/src/topology/work_queue.rs",
            "pub fn park_for_intervention(&mut self) { self.intervention_hold.on_intervention(); }\n",
        )
        self.assertEqual(static_checks.check_journal_outer_edges(tree.root), [])

        for path, bad, expected in [
            (
                "server/src/apps/identity/services/execution/conductor/work_queues.rs",
                'const ALLOWANCE_TOKEN: &str = "EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED";\n',
                "EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED",
            ),
            (
                "server/src/apps/identity/services/execution/conductor/work_queues/expert.rs",
                "pub(crate) fn run_is_terminal(phase: &str, control: &str) -> bool { false }\n",
                "run_is_terminal",
            ),
            (
                "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs",
                "fn f(run: &Run) { if run.phase().is_terminal() {} }\n",
                "input_admission",
            ),
            (
                "server/src/apps/identity/services/execution/conductor/work_queues/outbox.rs",
                "fn f(c: RunControl) { if c == RunControl::Paused { return BLOCKER_ENDED; } }\n",
                "PAUSED as BLOCKER_ENDED",
            ),
            (
                "server/src/apps/identity/services/execution/conductor/migration.rs",
                "fn f(source: &Run) { if source.control != RunControl::Active {} }\n",
                "derive_handoff_readiness",
            ),
            (
                "server/src/apps/identity/services/execution/conductor/migration.rs",
                "fn holder_idle(source: &Run) -> bool { source.control == RunControl::Active"
                " && source.lease_owner.is_none() }\n",
                "derive_handoff_readiness",
            ),
            (
                "crates/aidash-domain/src/topology/work_queue.rs",
                "pub fn park_for_intervention(&mut self) { self.circuit_breaker.on_logical_failure(); }\n",
                "circuit_breaker",
            ),
        ]:
            with self.subTest(path=path, expected=expected):
                bad_tree = Tree()
                self.addCleanup(bad_tree.cleanup)
                bad_tree.write(path, bad)
                errors = static_checks.check_journal_outer_edges(bad_tree.root)
                self.assertTrue(any(expected in err for err in errors), errors)


class RunLifecycleWritesTests(unittest.TestCase):
    def test_forbids_direct_gateway_lifecycle_writes_and_implicit_trigger_transitions(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/execution/repositories/store/run_state.rs",
            'Query::update().table(Alias::new("task_executions")).value("control", "PAUSED").to_string(b);\n',
        )
        tree.write(
            "server/migrations/execution/sql/forward/0076_run_control_trigger.sql",
            "NEW.control_source := 'system';\n",
        )
        tree.write(
            "server/migrations/execution/sql/forward/0344_explicit_run_control_provenance.sql",
            "IF NEW.control_revision < OLD.control_revision THEN RAISE EXCEPTION 'bad'; END IF;\n",
        )
        tree.commit()
        self.assertEqual(static_checks.check_run_lifecycle_writes(tree.root), [])

        for path, bad, expected in [
            (
                "server/src/apps/execution/repositories/scope_egress/accounting.rs",
                'Query::update().table(Alias::new("task_executions")).value_expr(Alias::new("causes"), "jsonb_set(causes, \'{current_wait}\', x)").to_string(b);\n',
                "authorized transition entry points",
            ),
            (
                "server/src/apps/execution/repositories/live_previews.rs",
                'Query::update().table(Alias::new("task_executions")).value(Alias::new("control"), "PAUSED").to_string(b);\n',
                "authorized transition entry points",
            ),
            (
                "server/src/apps/identity/repositories/tenant_deletions.rs",
                'sqlx::query("UPDATE task_executions SET control = \'PAUSED\' WHERE id = $1");\n',
                "authorized transition entry points",
            ),
            (
                "server/migrations/execution/sql/forward/0337_bad_trigger.sql",
                "NEW.control_source := 'system';\n",
                "implicitly mutate NEW.control_source",
            ),
        ]:
            with self.subTest(path=path):
                bad_tree = Tree()
                self.addCleanup(bad_tree.cleanup)
                bad_tree.write(path, bad)
                bad_tree.commit()
                errors = static_checks.check_run_lifecycle_writes(bad_tree.root)
                self.assertTrue(any(expected in err for err in errors), errors)


class TaskWaitEntryTests(unittest.TestCase):
    """#2098: the harness enters a Task Wait only through `RunEvent::EnterTaskWait`."""

    AGENT = "crates/aidash-harness/src/agent.rs"

    def tree(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        return tree

    def test_rejects_direct_constructions(self):
        for snippet in (
            # The shorthand of the former wake path.
            "fn f() {\n    run.state = RunState::Waiting(Box::new(WaitingState::TaskWait { wake_at, cursor, resume }));\n}\n",
            # Nested braces and calls inside the fields.
            textwrap.dedent(
                """\
                fn f() {
                    run.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
                        wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
                        cursor: run.recovery.thread_event_cursor.unwrap_or(0),
                        resume: ResumeState::ToolCall(Box::new(State { x: "}" }.clone())),
                    }));
                }
                """
            ),
            # A returned value, and functional update syntax.
            "fn f() -> RunState {\n    RunState::Waiting(Box::new(WaitingState::TaskWait { cursor: 2, ..previous }))\n}\n",
        ):
            with self.subTest(snippet=snippet):
                tree = self.tree()
                tree.write(self.AGENT, snippet)
                errors = static_checks.check_task_wait_entry(tree.root)
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(f"{self.AGENT}:2:", errors[0])
                self.assertIn("RunEvent::EnterTaskWait", errors[0])

    def test_rejects_names_that_hide_a_construction(self):
        for snippet in (
            "use aidash_domain::run_state::WaitingState::TaskWait;\n",
            "use aidash_domain::{Run, WaitingState::{Human, TaskWait}};\n",
            "use aidash_domain::WaitingState::*;\n",
            "use aidash_domain::{Run, WaitingState as Parked};\n",
            "type Parked = aidash_domain::WaitingState;\n",
        ):
            with self.subTest(snippet=snippet):
                tree = self.tree()
                tree.write(
                    self.AGENT,
                    snippet + "fn f() { Box::new(TaskWait { wake_at, cursor, resume }); }\n",
                )
                errors = static_checks.check_task_wait_entry(tree.root)
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(f"{self.AGENT}:1:", errors[0])
        tree = self.tree()
        tree.write(
            self.AGENT,
            "use aidash_domain::{Run, WaitingState};\nuse aidash_domain::run_state::WaitingState::Human;\n",
        )
        self.assertEqual(static_checks.check_task_wait_entry(tree.root), [])

    def test_allows_patterns_comments_tests_and_the_state_machine(self):
        tree = self.tree()
        tree.write(
            self.AGENT,
            textwrap.dedent(
                """\
                fn wake(waiting: WaitingState, state: &RunState) {
                    // WaitingState::TaskWait { wake_at, cursor, resume } is entered via next().
                    match waiting {
                        WaitingState::TaskWait { wake_at, cursor, mut resume } => {}
                        WaitingState::TaskWait { resume, .. } if resume.is_tool() => {}
                        WaitingState::TaskWait { wake_at, cursor, resume }
                        | WaitingState::Timer { wake_at, cursor, resume } => {}
                        _ => {}
                    }
                    let waiting = matches!(state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::TaskWait { .. }));
                    let WaitingState::TaskWait { wake_at, .. } = waiting else { return };
                    if let WaitingState::TaskWait { wake_at, cursor, resume } = waiting {}
                    let entry = TaskWaitEntry { wake_at, cursor, resume, cause: TaskWaitCause::NextPage };
                }
                #[cfg(test)]
                mod tests {
                    fn fixture() { let _ = WaitingState::TaskWait { wake_at, cursor, resume }; }
                }
                """
            ),
        )
        for test_file in (
            "crates/aidash-harness/src/agent/tests.rs",
            "crates/aidash-harness/src/agent/tests/unassigned.rs",
            "crates/aidash-harness/src/agent/page_image_tests.rs",
            # The domain's state machine is where a Task Wait is built.
            "crates/aidash-domain/src/run_state/machine.rs",
        ):
            tree.write(test_file, "fn f() { let _ = WaitingState::TaskWait { wake_at, cursor, resume }; }\n")
        self.assertEqual(static_checks.check_task_wait_entry(tree.root), [])


class WaitResolverTests(unittest.TestCase):
    def test_direct_pause_revision_is_checked_per_statement(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        pause = 'Query::update().table("task_executions").value("control", "PAUSED")'
        tree.write(
            "server/src/apps/identity/models/dashboard_execution_origins.rs",
            pause + '.value("control_revision", 1);\n'
            + pause + '.value_expr("control_revision", Expr::cust("control_revision + 1"));\n',
        )
        tree.write(
            "server/src/apps/execution/repositories/store.rs",
            """Query::update().table("task_executions").value_expr("control",
                Expr::cust("CASE WHEN active THEN 'PAUSED' ELSE control END"));""",
        )
        tree.write("server/src/apps/identity/repositories/tenant_deletions.rs", pause + ";")
        tree.commit()
        errors = static_checks.check_wait_resolvers(tree.root)
        self.assertEqual(len(errors), 2, errors)
        for path in ("store.rs", "dashboard_execution_origins.rs"):
            self.assertTrue(any(path in e and "control_revision" in e for e in errors), errors)


    def test_forbids_diagnostic_detail_gates_and_unauthorized_paused_writes(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "server/src/apps/execution/repositories/scope_egress/accounting.rs",
            'let q = "causes->\'current_wait\'->>\'detail\' = ?";\n',
        )
        tree.write(
            "server/src/apps/execution/repositories/rogue.rs",
            'Query::update().table("task_executions").value("control", "PAUSED");\n',
        )
        tree.write(
            "server/src/apps/execution/repositories/store.rs",
            'Query::update().table("task_executions").value("control", "PAUSED");\n',
        )
        tree.write(
            "server/src/apps/execution/repositories/reader.rs",
            'Query::select().from("task_executions").and_where(Expr::col("control").eq(Expr::value("PAUSED")));\n',
        )
        tree.write(
            "server/src/apps/execution/repositories/locked.rs",
            "lock_order::execute_update_for_mode(tx, LockResource::TaskExecutions, keys, mode, false, "
            '|update| { update.value("control", "PAUSED"); });\n',
        )
        tree.commit()
        errors = static_checks.check_wait_resolvers(tree.root)
        self.assertEqual(len(errors), 4, errors)
        self.assertTrue(any("unauthorized direct PAUSED write" in e and "locked.rs" in e for e in errors), errors)
        self.assertTrue(any("current_wait.detail" in e and "accounting.rs" in e for e in errors), errors)
        self.assertTrue(any("unauthorized direct PAUSED write" in e and "rogue.rs" in e for e in errors), errors)


class AgentResultTests(unittest.TestCase):
    def errors(self, source, path="server/src/apps/new.rs"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(path, textwrap.dedent(source)).commit()
        return static_checks.check_agent_results(tree.root)

    def test_an_explanation_names_every_case(self):
        for arm in ("_", "other"):
            with self.subTest(arm):
                source = (
                    "impl<'a> Explain for Lost<'a> {\n\tfn explain(&self) -> Explanation {\n"
                    f"\t\tmatch self {{\n\t\t\tSelf::Gone => gone(),\n\t\t\t{arm} => other(),\n"
                    "\t\t}\n\t}\n}\n"
                )
                self.assertEqual([error.split(":")[1] for error in self.errors(source)], ["5"])

    def test_other_impls_and_named_cases_may_match_freely(self):
        self.assertEqual(
            self.errors(
                """\
                impl fmt::Display for Lost {
                    fn fmt(&self) { match self { Self::Gone => a(), _ => b() } }
                }
                impl Explain for Lost {
                    fn explain(&self) { match (self, flag) { (Self::Gone, true) => a(), (_, false) => b() } }
                }
                """
            ),
            [],
        )


class TerminalWriteTests(unittest.TestCase):
    PORT = "server/src/apps/execution/repositories/settlement/terminal.rs"

    def errors(self, source, path="server/src/apps/new.rs"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(path, textwrap.dedent(source)).commit()
        return static_checks.check_terminal_writes(tree.root)

    def lines(self, source, **options):
        return [int(error.split(":")[1]) for error in self.errors(source, **options)]

    def test_each_way_to_end_a_row_outside_the_port_fails(self):
        for name, source in {
            "chain": 'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), "FAILED");',
            "expression": 'Query::update().table("tasks").value_expr("status", Expr::value(TaskStatus::Cancelled.as_str()));',
            "computed": 'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), status.as_str());',
            "run": 'Query::update().table(Alias::new("task_executions")).value(Alias::new("phase"), RunPhase::Completed.as_str());',
            "custom": """Query::update().table(Alias::new("tasks")).value_expr(Alias::new("status"), Expr::cust("'ABANDONED'"));""",
            "either": 'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), if a { "RUNNING" } else { "FAILED" });',
            "column before table": 'Query::update().value(Alias::new("status"), "FAILED").table(Alias::new("tasks"));',
            "calls between": 'Query::update().table(Alias::new("tasks")).and_where(Expr::col("id").eq(id)).value(Alias::new("status"), "FAILED");',
            "builder": 'let mut u = Query::update(); u.table(Alias::new("tasks")).and_where(id); if a { u.value(Alias::new("status"), "FAILED"); }',
            "bound chain": 'let mut u = Query::update().table(Alias::new("tasks")).to_owned(); u.value(Alias::new("status"), "FAILED");',
            "builder from outside": 'fn g(u: &mut UpdateStatement) { u.value(Alias::new("status"), "FAILED"); }',
            "qualified": 'reinhardt::query::Query::update().table(reinhardt::query::Alias::new("tasks")).value(reinhardt::query::Alias::new("status"), "FAILED");',
            "sql": """sqlx::query("UPDATE tasks SET revision = revision + 1, status = 'FAILED' WHERE id = $1");""",
            "bound sql": 'sqlx::query(r#"update "task_executions" set phase=$1 where id=$2"#);',
            "locked": 'lock_order::execute_update_for_mode(tx, LockResource::Tasks, keys, mode, false, |update| { update.value(Alias::new("status"), "FAILED"); });',
            "locked expression": 'lock_order::execute_row_update::<RunRecord>(tx, LockResource::TaskExecutions, id, |update| { update.value_expr("phase", Expr::value(RunPhase::Failed.as_str())); });',
            "whole row": "TaskRecord::objects().update_with_conn(tx, &task);",
        }.items():
            with self.subTest(name):
                self.assertEqual(self.lines(f"fn f() {{\n{source}\n}} // tasks\n"), [2])

    def test_live_states_other_tables_and_reads_pass(self):
        for source in (
            'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), "RUNNING");',
            'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), TaskStatus::Blocked.as_str());',
            """Query::update().table(Alias::new("task_executions")).value_expr(Alias::new("phase"), Expr::cust("'TOOL_CALL'"));""",
            'Query::update().table(Alias::new("tasks")).value(Alias::new("goal"), goal).and_where(Expr::col("status").eq("FAILED"));',
            'Query::update().table(Alias::new("invocations")).value(Alias::new("status"), "COMPLETED"); read("tasks");',
            'Query::insert().into_table(Alias::new("tasks")).value(Alias::new("status"), "COMPLETED");',
            """sqlx::query("UPDATE tasks SET status = 'RUNNING' WHERE status = 'FAILED'");""",
            'lock_order::execute_update_for_mode(tx, LockResource::Tasks, keys, mode, false, |update| { update.value(Alias::new("status"), "RUNNING"); });',
            'lock_order::execute_update_for_mode(tx, LockResource::CardEffects, keys, mode, false, |update| { update.value(Alias::new("status"), "FAILED"); }); read("tasks");',
            """// UPDATE tasks SET status = 'FAILED'""",
        ):
            with self.subTest(source):
                self.assertEqual(self.errors(f"fn f() {{\n{source}\n}}\n"), [])

    def test_the_port_and_tests_may_end_a_row(self):
        write = 'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), "FAILED");'
        for path in (self.PORT, "server/src/apps/new/tests/a.rs"):
            self.assertEqual(self.errors(f"fn f() {{ {write} }}\n", path=path), [])
        self.assertEqual(
            self.lines(f"#[cfg(test)]\nmod tests {{ fn f() {{ {write} }} }}\nfn f() {{ {write} }}\n"), [3]
        )

    def test_a_reviewed_computed_write_covers_its_function_only(self):
        write = 'Query::update().table(Alias::new("tasks")).value(Alias::new("status"), next.as_str());'
        source = f"fn go() {{ {write} }}\nfn stop() {{ {write} }}\n"
        path = "server/src/apps/new.rs"
        with mock.patch.object(static_checks, "COMPUTED_LIFECYCLE_WRITES", {(path, "go")}):
            self.assertEqual(self.lines(source), [2])
            [unused] = self.errors("fn go() {}\n")
        self.assertIn("go no longer writes a computed state", unused)


class SettlementSourceTests(unittest.TestCase):
    def test_resume_never_reads_the_completion_message(self):
        for path in ("goals.rs", "goals/resume.rs"):
            tree = Tree()
            self.addCleanup(tree.cleanup)
            tree.write(
                f"server/src/apps/workspaces/repositories/{path}",
                "// last_completion_message is gone\nfn f() { run.last_completion_message(); }\n",
            )
            [error] = static_checks.check_no_completion_message_retry(tree.root)
            self.assertIn(":2: resume must use", error)

    def test_a_boundary_mapper_has_no_arm_for_the_rest(self):
        for arm, expected in {
            "_ => c()": 1,
            "_ if early => c()": 1,
            "other => c(other)": 1,
            "Code::Other(_) => c()": 0,
            "Code::A | Code::B => c()": 0,
        }.items():
            with self.subTest(arm):
                tree = Tree()
                self.addCleanup(tree.cleanup)
                tree.write(
                    "crates/aidash-application/src/settlement_mappers.rs",
                    f"fn f() {{ match e {{ Code::X => {{ a() }} {arm}, }} }} // _ => b()\n",
                )
                self.assertEqual(len(static_checks.check_boundary_mapper_wildcards(tree.root)), expected)

    def test_a_boundary_mapper_keeps_the_typed_cause(self):
        for arm, expected in {
            "Error::Runner(_) => c()": 1,
            "Error::Forbidden | Error::ForbiddenBecause(_) => c()": 1,
            "Error::TerminalResponse(_, text) => c(text)": 1,
            "Error::Upstream(..) => c()": 1,
            "Failure::Boundary { .. } => c()": 1,
            "Failure::Boundary { failure: _, message } => c(message)": 1,
            "Error::Runner(refusal) => c(&refusal.code)": 0,
            "Error::TerminalResponse(failure, _) => c(failure)": 0,
            "Failure::Boundary { failure, .. } => failure.clone()": 0,
            "Failure::Inference { transport: false, .. } => c()": 0,
            # Text and counts say nothing the variant does not.
            "Error::Internal(_) => c()": 0,
        }.items():
            with self.subTest(arm):
                tree = Tree()
                self.addCleanup(tree.cleanup)
                tree.write(
                    "crates/aidash-application/src/settlement_mappers.rs",
                    f"fn f() {{ match e {{ Error::Json(e) => {{ g(Runner(_)) }} {arm}, }} }} // Runner(_) => b()\n",
                )
                self.assertEqual(len(static_checks.check_boundary_mapper_causes(tree.root)), expected)


class RegistryPolicyTests(unittest.TestCase):
    TOOLS = '"thread_observe",\n  "skill_asset_read",\n'
    FILES = {
        "docs/features/parallel-read-batches.md": """\
Set `AIDASH_TOOL_PARALLELISM=4` in the worker environment.
```json
{"model": {"id": "model", "version": "1.0.0"}, "instructions": "Read."}
```
```json
{"schema_version": 1, "source": {"adapter": "private_references"}}
```
""",
        "crates/aidash-domain/src/projection.rs": """\
#[derive(Debug, Clone)]
pub enum QueryPolicy {
\t#[serde(rename = "accepted-inputs-first@1")]
\tAcceptedInputsFirstV1,
}
#[derive(Debug)]
pub enum ProjectionFamily {
\tNative,
}
#[derive(Debug)]
pub enum ExposurePolicy {
\tLegacy,
}
#[derive(Debug, Copy)]
pub enum PromptCache {
\tOff,
}
/// Not a versioned policy.
#[derive(Default)]
pub enum Offering {
\t#[default]
\tSelfHosted,
}
""",
        static_checks.AGENT_BINDINGS_RUST: f"pub const DEFAULT_TOOLS: &[&str] = &[\n  {TOOLS}];\n",
        static_checks.AGENT_BINDINGS_UI: f"export const defaults = [\n  {TOOLS}];\n",
        "web/src/openrouter-model-picker.tsx": """\
<NativeSelect name="wire_api" defaultValue="">
  <option value="">{t("modelWireApiDefault")}</option>
  <option value="chat">{t("modelWireApiChat")}</option>
</NativeSelect>
""",
        "web/src/fields.tsx": """\
<NativeSelect name="source_query" defaultValue="">
  <option value="">
    {t("contextQueryPolicyLatest")}
  </option>
  <option value="accepted-inputs-first@1">accepted-inputs-first@1</option>
</NativeSelect>;
const first = query === "accepted-inputs-first@1";
""",
    }

    def check(self, path=None, old="", new=""):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        for name, text in self.FILES.items():
            if name == path:
                self.assertIn(old, text)
                text = text.replace(old, new)
            tree.write(name, text)
        return static_checks.check_registry_policies(tree.commit().root)

    def test_passes_when_every_choice_is_left_to_registration(self):
        self.assertEqual(self.check(), [])

    def test_agent_examples_cannot_set_retired_fields(self):
        path = "docs/features/parallel-read-batches.md"
        for field in ("tool_parallelism", "schema_version", "max_steps"):
            with self.subTest(form="direct", field=field):
                errors = self.check(path, '"instructions":', f'"{field}": 1, "instructions":')
                self.assertEqual(len(errors), 1)
                self.assertIn(path, errors[0])
                self.assertIn(field, errors[0])
            with self.subTest(form="wrapped", field=field):
                errors = self.check(
                    path,
                    '{"model": {"id": "model", "version": "1.0.0"}, "instructions": "Read."}',
                    f'{{"kind": "agent", "config": {{"instructions": "Read.", "{field}": 1}}}}',
                )
                self.assertEqual(len(errors), 1)
                self.assertIn(path, errors[0])
                self.assertIn(field, errors[0])
            with self.subTest(form="omitted_model", field=field):
                errors = self.check(
                    path,
                    '{"model": {"id": "model", "version": "1.0.0"}, "instructions": "Read."}',
                    f'{{"instructions": "Read.", "{field}": 1}}',
                )
                self.assertEqual(len(errors), 1)
                self.assertIn(path, errors[0])
                self.assertIn(field, errors[0])
            with self.subTest(form="bindings_only", field=field):
                errors = self.check(
                    path,
                    '{"model": {"id": "model", "version": "1.0.0"}, "instructions": "Read."}',
                    f'{{"bindings": [], "{field}": 1}}',
                )
                self.assertEqual(len(errors), 1)
                self.assertIn(path, errors[0])
                self.assertIn(field, errors[0])

    def test_docs_cannot_advertise_retired_workspace_read(self):
        path = "docs/features/parallel-read-batches.md"
        errors = self.check(
            path,
            "Set `AIDASH_TOOL_PARALLELISM=4` in the worker environment.",
            "Every Agent retains `workspace_read` and `human_request`.",
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("workspace_read", errors[0])

    def test_refuses_each_hardcoded_policy(self):
        rust, fields = "crates/aidash-domain/src/projection.rs", "web/src/fields.tsx"
        ui, picker = static_checks.AGENT_BINDINGS_UI, "web/src/openrouter-model-picker.tsx"
        for path, old, new, message in (
            (rust, "\tNative,", "\t#[default]\n\tNative,", "ProjectionFamily implements Default"),
            (rust, "#[derive(Debug, Clone)]", "#[derive(Debug, Default)]", "QueryPolicy implements Default"),
            (rust, "/// Not", "impl Default for ExposurePolicy {}\n/// Not", "ExposurePolicy implements Default"),
            (rust, "pub enum ExposurePolicy", "pub enum Exposure", "names ExposurePolicy, which no longer exists"),
            (fields, 'defaultValue=""', 'defaultValue="task-inputs@1"', 'source_query defaults to "task-inputs@1"'),
            (fields, "const first", 'const refresh = "revision-bound@1";\nconst first', 'hardcoded "revision-bound@1"'),
            (ui, '"skill_asset_read"', '"skill_load"', "default tool skill_load"),
            (ui, '"thread_observe"',  '"workspace_observe"', "default tool workspace_observe"),
            (ui, '"thread_observe",', "", "differs in ['thread_observe']"),
            (picker, 'defaultValue=""', 'defaultValue="chat"', 'wire_api defaults to "chat"'),
            (picker, '  <option value="">{t("modelWireApiDefault")}</option>\n', "", "wire_api has no empty option"),
            (fields, '<option value="">', '<option value="" disabled>', "source_query has no empty option"),
            (rust, "#[derive(Debug, Copy)]", "#[derive(Default)]", "PromptCache implements Default"),
        ):
            with self.subTest(message):
                errors = self.check(path, old, new)
                self.assertTrue(any(message in error for error in errors), errors)


class ScriptDescriptorTests(unittest.TestCase):
    FORWARD = "server/migrations/registry/sql/forward/"
    BASE = "0140_script_tools_descriptor.sql"
    WRAPPER = "0146_app_kind_and_tools.sql"

    def check(self, transform_base=lambda sql: sql, transform_wrapper=lambda sql: sql,
              extra=None, field="data_flows"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(static_checks.SCRIPT_TRANSPORT, f"""\
pub enum ToolConfig {{
\tScript {{
\t\tsource: String,
\t\t/// What it may send.
\t\t{field}: Vec<Flow>,
\t}},
}}
""")
        for name, transform in [(self.BASE, transform_base), (self.WRAPPER, transform_wrapper)]:
            path = self.FORWARD + name
            sql = transform((ROOT / path).read_text(encoding="utf-8"))
            if sql is not None:
                tree.write(path, sql)
        if extra is not None:
            tree.write(self.FORWARD + "0146_unknown.sql", extra)
        return static_checks.check_script_descriptor(tree.commit().root)

    def test_accepts_actual_guard_and_strip_delegate(self):
        self.assertEqual(self.check(), [])

    def test_refuses_unrelated_sql_and_comments(self):
        errors = self.check(extra="SELECT 'integration.script@1', 'unapproved';",
                            field="unapproved")
        self.assertTrue(any("`unapproved`" in error for error in errors), errors)
        errors = self.check(transform_wrapper=lambda sql: None,
                            extra="-- integration.script@1 data_flows\n"
                                  "SELECT 'integration.script@1', '{transport,data_flows}';")
        self.assertTrue(any("`data_flows`" in error for error in errors), errors)

    def test_refuses_forged_guard_and_strip(self):
        self.assertTrue(self.check(transform_base=lambda sql: sql.replace(
            "OR (transport - ARRAY", "-- OR (transport - ARRAY")))
        self.assertTrue(self.check(transform_wrapper=lambda sql: sql.replace(
            "RETURN public.aidash_descriptor_before_apps_0140(value #-",
            "-- RETURN public.aidash_descriptor_before_apps_0140(value #-")))

    def test_refuses_overridden_validator(self):
        self.assertTrue(self.check(extra="""\
CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb)
RETURNS boolean LANGUAGE sql AS $$ SELECT false $$;
"""))
        self.assertEqual(self.check(extra="-- CREATE OR REPLACE FUNCTION aidash_descriptor_is_valid()"), [])

    def test_accepts_a_new_key_in_actual_allowlist_only(self):
        self.assertEqual(self.check(transform_base=lambda sql: sql.replace(
            "'bundled_app','image']", "'bundled_app','image','another_key']"),
            field="another_key"), [])


class OrmQueryTests(unittest.TestCase):
    MODEL = textwrap.dedent(
        """\
        #[model(app_label = "identity", table_name = "authorization_catalog")]
        pub struct AuthorizationCatalog {
            #[field(primary_key = true, field_type = "text")]
            pub tenant: String,
            #[field(primary_key = true, field_type = "text", db_column = "entry_id")]
            pub entry_key: String,
            #[field(primary_key = true, field_type = "text")]
            pub entry_version: String,
        }
        """
    )

    def make_tree(self, files):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/src/apps/identity/models/authorization_catalog.rs", self.MODEL)
        for path, content in files.items():
            tree.write(path, textwrap.dedent(content))
        return tree.commit()

    def test_rejects_simple_single_table_query_on_modeled_table(self):
        tree = self.make_tree({
            "server/src/apps/identity/repositories/simple.rs": """\
                async fn ops() {
                    let s = Query::select().column("entry_id").from("authorization_catalog").to_string(PostgresQueryBuilder);
                    let i = Query::insert().into_table("authorization_catalog").columns(["tenant"]).values_panic(["t".into()]).to_string(PostgresQueryBuilder);
                    let u = Query::update().table("authorization_catalog").value("entry_version", "2").to_string(PostgresQueryBuilder);
                    let d = Query::delete().from_table("authorization_catalog").to_string(PostgresQueryBuilder);
                }
            """
        })
        errors = static_checks.check_orm_queries(tree.root)
        self.assertEqual(len(errors), 4, errors)
        for err in errors:
            self.assertIn("Model::objects()", err)
            self.assertIn("orm-query-exception", err)

    def test_allows_orm_objects_complex_queries_exceptions_and_tests(self):
        tree = self.make_tree({
            "server/src/apps/identity/repositories/good.rs": """\
                async fn good() {
                    let _ = AuthorizationCatalog::objects()
                        .filter(AuthorizationCatalog::field_entry_key().eq("a".to_owned()))
                        .all_with_executor(tx)
                        .await;
                    let sub = Query::select()
                        .columns(["entry_id", "entry_version"])
                        .from("authorization_catalog")
                        .and_where(Expr::col("entry_id").in_subquery(
                            Query::select().column("id").from("authorization_catalog").to_owned()
                        ))
                        .to_string(PostgresQueryBuilder);
                    let locked = Query::select()
                        .column("entry_id")
                        .from("authorization_catalog")
                        .lock(LockType::Update)
                        .to_string(PostgresQueryBuilder);
                    let upsert = Query::insert()
                        .into_table("authorization_catalog")
                        .on_conflict(OnConflict::new().do_nothing().to_owned())
                        .to_string(PostgresQueryBuilder);
                    // orm-query-exception: projection avoids deserializing wide blob columns
                    let documented = Query::select()
                        .column("entry_id")
                        .from("authorization_catalog")
                        .to_string(PostgresQueryBuilder);
                    let unmodeled = Query::select()
                        .column("id")
                        .from("ephemeral_scratch_table")
                        .to_string(PostgresQueryBuilder);
                }

                #[cfg(test)]
                mod tests {
                    fn fixture() {
                        let _ = Query::select().column("entry_id").from("authorization_catalog").to_string(PostgresQueryBuilder);
                    }
                }
            """
        })
        self.assertEqual(static_checks.check_orm_queries(tree.root), [])

    def test_rejects_empty_exception_comment(self):
        tree = self.make_tree({
            "server/src/apps/identity/repositories/empty_reason.rs": """\
                fn bad() {
                    // orm-query-exception:
                    let _ = Query::select().column("entry_id").from("authorization_catalog").to_string(PostgresQueryBuilder);
                }
            """
        })
        errors = static_checks.check_orm_queries(tree.root)
        self.assertEqual(len(errors), 1, errors)

    def test_rejects_renamed_db_column_in_query_and_try_get_even_when_complex(self):
        tree = self.make_tree({
            "server/src/apps/knowledge/services/dreaming.rs": """\
                async fn initial_bug() {
                    let rows = native::query(
                        &Query::select()
                            .columns(["entry_key", "entry_version"])
                            .from("authorization_catalog")
                            .and_where(Expr::col("entry_key").in_subquery(
                                Query::select().column("id").from("registry").to_owned()
                            ))
                            .to_string(PostgresQueryBuilder),
                    )
                    .fetch_all(tx)
                    .await?;
                }
                async fn try_get_bug() {
                    let rows = native::query(
                        &Query::select()
                            .columns(["entry_id", "entry_version"])
                            .from("authorization_catalog")
                            .lock(LockType::Share)
                            .to_string(PostgresQueryBuilder),
                    )
                    .fetch_all(tx)
                    .await?;
                    for row in rows {
                        let _id: String = row.try_get("entry_key")?;
                    }
                }
            """
        })
        errors = static_checks.check_orm_queries(tree.root)
        self.assertEqual(len(errors), 3, errors)
        for error in errors:
            self.assertIn('the column of "authorization_catalog" is "entry_id"', error)

    def queries(self, body):
        """The errors for `body` in a repository file."""
        tree = self.make_tree({"server/src/apps/identity/repositories/query.rs": body})
        return static_checks.check_orm_queries(tree.root)

    def test_reads_a_column_only_where_a_column_stands(self):
        good = {
            "a value": """\
                fn f() { Query::insert().into_table("authorization_catalog").columns(["entry_id"])
                    .values_panic(["entry_key".into()]).on_conflict(OnConflict::column("entry_id").to_owned()); }
            """,
            "an operand": """\
                fn f() { Query::update().table("authorization_catalog").value("entry_id", "entry_key")
                    .and_where(Expr::col("entry_id").eq("entry_key")).returning_col("entry_id"); }
            """,
            "an alias": """\
                async fn f() {
                    let row = tx.fetch(&Query::select().expr_as(Expr::col("entry_id"), Alias::new("entry_key"))
                        .from("authorization_catalog").order_by("entry_key", Order::Asc).to_string(B)).await?;
                    row.try_get("entry_key")
                }
            """,
            "another table": """\
                fn f() { Query::select().column(("o", "entry_key")).from_as("authorization_catalog", "c")
                    .join_as(JoinType::InnerJoin, "other", "o", Expr::col(("c", "entry_id")).equals(("o", "entry_key"))); }
            """,
        }
        for case, body in good.items():
            with self.subTest(case):
                self.assertEqual(
                    [error for error in self.queries(body) if "entry_key" in error], []
                )
        bad = {
            "column": 'Query::select().column(Alias::new("entry_key")).from(Alias::new("authorization_catalog"))',
            "columns": 'Query::select().columns(["tenant", "entry_key"].map(Alias::new)).from("authorization_catalog")',
            "qualified": 'Query::select().column(("c", "entry_key")).from_as("authorization_catalog", "c")',
            "model name": 'Query::select().column("entry_key").from(Alias::new(AuthorizationCatalog::table_name()))',
            "condition": 'Query::delete().from_table("authorization_catalog").and_where(Expr::col("entry_key").eq("a"))',
            "assignment": 'Query::update().table("authorization_catalog").value("entry_key", "a").returning_all()',
            "order": 'Query::select().expr(x).from("authorization_catalog").order_by("entry_key", Order::Asc)',
            "conflict": 'Query::insert().into_table("authorization_catalog").on_conflict(OnConflict::column("entry_key"))',
        }
        for case, query in bad.items():
            with self.subTest(case):
                errors = [error for error in self.queries(f"fn f() {{ let _ = {query}; }}\n") if "entry_key" in error]
                self.assertEqual(len(errors), 1, errors)
                self.assertIn('the column of "authorization_catalog" is "entry_id"', errors[0])

    def test_reads_only_the_rows_a_query_returned(self):
        valid = 'Query::select().column("entry_id").from("authorization_catalog").lock(LockType::Share)'
        other = 'Query::select().expr_as(Expr::col("id"), "entry_key").from("other")'
        good = {
            "a later function": f"""\
                fn sql() -> String {{ {valid}.to_string(B) }}
                fn decode(row: Row) -> Result<String> {{ row.try_get("entry_key") }}
            """,
            "a row of another query": f"""\
                async fn f() {{
                    let rows = tx.fetch_all(&{valid}.to_string(B)).await?;
                    let row = other(tx).await?;
                    row.try_get("entry_key")
                }}
            """,
            "a row found by a value of this one": f"""\
                async fn f() {{
                    let row = tx.fetch_one(&{valid}.to_string(B)).await?;
                    let id: String = row.try_get("entry_id")?;
                    let other = tx.fetch_one(&{other}.and_where(Expr::col("id").eq(id.clone())).to_string(B)).await?;
                    other.try_get("entry_key")
                }}
            """,
            "a closure over other rows": f"""\
                async fn f() {{
                    let a = tx.fetch_all(&{valid}.to_string(B)).await?;
                    let ids = a.iter().map(|row| row.try_get("entry_id")).collect();
                    let b = tx.fetch_all(&{other}.to_string(B)).await?;
                    b.iter().map(|row| row.try_get("entry_key")).collect()
                }}
            """,
            "a sibling match arm": f"""\
                async fn f() {{
                    let row = tx.fetch_one(&{valid}.to_string(B)).await?;
                    match load(tx).await? {{ Some(row) => row.try_get("entry_key"), None => row.try_get("entry_id") }}
                }}
            """,
            "a let chain": f"""\
                async fn f() {{
                    for row in tx.fetch_all(&{valid}.to_string(B)).await? {{ row.try_get("entry_id")?; }}
                    if let Some(row) = load(tx).await? && row.try_get::<bool>("enabled")? {{ row.try_get("entry_key")?; }}
                }}
            """,
            "a row after the loop": f"""\
                async fn f(row: Row) {{
                    for row in tx.fetch_all(&{valid}.to_string(B)).await? {{ row.try_get("entry_id")?; }}
                    row.try_get("entry_key")
                }}
            """,
            "an outer statement": f"""\
                async fn f() {{
                    let row = tx.fetch_one(&Query::select().expr_as(Expr::col("id"), "entry_key").from("other")
                        .and_where(Expr::col("id").in_subquery({valid}.to_owned())).to_string(B)).await?;
                    row.try_get("entry_key")
                }}
            """,
            "a written alias": """\
                async fn f() {
                    let row = tx.fetch_one(&Query::select().expr(Expr::cust("entry_id AS entry_key"))
                        .from("authorization_catalog").lock(LockType::Share).to_string(B)).await?;
                    row.try_get("entry_key")
                }
            """,
        }
        for case, body in good.items():
            with self.subTest(case):
                self.assertEqual(self.queries(body), [])
        bad = {
            "a loop": f"""\
                async fn f() {{
                    let (sql, values) = {valid}.build(B);
                    let rows = tx.fetch_all(&sql, values).await?;
                    for row in rows {{ use_it(row.try_get::<String>("entry_key")?); }}
                }}
            """,
            "a closure": f"""\
                async fn f() {{
                    tx.fetch_all(&{valid}.to_string(B)).await?.into_iter().map(|row| row.try_get("entry_key")).collect()
                }}
            """,
            "an optional row": f"""\
                async fn f() {{
                    let found = tx.fetch_optional(&{valid}.to_string(B)).await?;
                    if let Some(row) = found {{ return row.try_get("entry_key"); }}
                }}
            """,
            "a loop over the result": f"""\
                async fn f() {{
                    for row in tx.fetch_all(&{valid}.to_string(B)).await? {{ row.try_get("entry_key")?; }}
                }}
            """,
            "a closure over a name": f"""\
                async fn f() {{
                    let query = {valid};
                    let rows = native::query(&query.to_string(B)).fetch_all(tx).await?;
                    rows.iter().filter(|r| ok(r)).map(|row| {{ let id = row.try_get("entry_key")?; Ok(id) }}).collect()
                }}
            """,
            "the outer name in a condition": f"""\
                async fn f() {{
                    let row = tx.fetch_one(&{valid}.to_string(B)).await?;
                    if row.try_get::<bool>("enabled")? {{ let other = load(tx).await?; return row.try_get("entry_key"); }}
                }}
            """,
        }
        for case, body in bad.items():
            with self.subTest(case):
                self.assertEqual(len(self.queries(body)), 1)

    def test_an_owned_builder_or_value_is_a_simple_query(self):
        for query in [
            'Query::select().column("entry_id").from("authorization_catalog").to_owned()',
            'Query::select().column("entry_id").from("authorization_catalog").and_where(Expr::col("tenant").eq(tenant.to_owned()))',
        ]:
            with self.subTest(query):
                self.assertEqual(len(self.queries(f"fn f() {{ let _ = {query}; }}\n")), 1)
        errors = self.queries("""\
            fn f() {
                let simple = Query::select().column("entry_id").from("authorization_catalog").to_owned();
                let locked = Query::select().column("entry_id").from("authorization_catalog").lock(LockType::Update).to_owned();
            }
        """)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("query.rs:2:", errors[0])

    def test_reads_an_attribute_written_over_several_lines(self):
        tree = self.make_tree({
            "server/src/apps/identity/models/other.rs": """\
                #[model(
                    app_label = "identity",
                    table_name = "other_catalog"
                )]
                pub struct Other {
                    #[field(
                        primary_key = true,
                        db_column = "entry_id"
                    )]
                    pub entry_key: BTreeMap<String, Vec<u8>>,
                    pub tenant: String,
                }
            """,
            "server/src/apps/identity/repositories/other.rs":
                'fn f() { Query::select().column("entry_key").from("other_catalog"); }\n',
        })
        errors = static_checks.check_orm_queries(tree.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn('the column of "other_catalog" is "entry_id"', errors[0])

    def test_follows_a_builder_configured_in_later_statements(self):
        errors = self.queries("""\
            fn f(all: bool) {
                let mut query = Query::select();
                query.column("entry_key").from("authorization_catalog");
                if !all { query.and_where(Expr::col("tenant").eq("a")); }
            }
        """)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn('"entry_key" is the Rust field', errors[0])
        self.assertIn("instead of Query::select()", errors[1])
        self.assertEqual(self.queries("""\
            fn f() {
                let mut query = Query::select();
                query.column("entry_id").from("authorization_catalog");
                query.lock(LockType::Update);
            }
        """), [])

    def test_the_baseline_pins_queries_and_not_their_number(self):
        legacy = "server/src/apps/identity/repositories/legacy.rs"
        select = 'Query::select().column("entry_id").from("authorization_catalog").to_string(B)'
        tree = self.make_tree({legacy: f"fn one() {{ let _ = {select}; }}\n"})
        self.assertTrue(static_checks.write_orm_query_baseline(tree.root))

        def errors(body, name=legacy):
            tree.write(name, body)
            tree.commit()
            return static_checks.check_orm_queries(tree.root)

        self.assertEqual(errors(f"fn one() {{ let _ = {select}; }}\n"), [])
        self.assertEqual(errors("""fn one() {
            let _ = Query::select()
                .column(
                    "entry_id",
                )
                .from("authorization_catalog") // as before
                .to_string(B);
        }\n"""), [], "formatting is no change")
        for case, body in {
            "replaced": 'fn one() { let _ = Query::delete().from_table("authorization_catalog").to_string(B); }\n',
            "repeated": f"fn one() {{ let _ = {select}; let _ = {select}; }}\n",
        }.items():
            with self.subTest(case):
                self.assertEqual(len(errors(body)), 1)
                self.assertFalse(static_checks.write_orm_query_baseline(tree.root))
        errors("fn one() {}\n")
        self.assertEqual(len(errors(f"fn one() {{ let _ = {select}; }}\n", legacy.replace("legacy", "moved"))), 1)
        self.assertTrue(static_checks.write_orm_query_baseline(tree.root))
        self.assertEqual(static_checks.check_orm_queries(tree.root), [])


class GatewayGrantsTests(unittest.TestCase):
    def test_tenant_projection_requires_classification_and_excludes_placement(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        model = "server/src/apps/identity/models/tenants.rs"
        grants = "deploy/postgres/gateway-grants.sql"
        tree.write(model, """
            #[model(app_label = "identity", table_name = "tenants")]
            pub struct Tenant {
                #[field(db_column = "default_time_zone")]
                pub zone: String,
            }
        """)
        def check(columns):
            tree.write(grants, f"(VALUES {columns}) AS tenant_columns(name, writable)")
            return static_checks.check_gateway_grants(tree.root)

        self.assertEqual(check("('default_time_zone', true)"), [])
        self.assertTrue(any("default_time_zone" in e for e in check("('label', true)")))
        self.assertTrue(any("server-only" in e for e in check("('home_cell', false)")))

        # The Preview gateway runs the read check of a Run under its own role.
        tree.write("server/src/apps/identity/models/reads.rs", """
            #[model(app_label = "identity", table_name = "run_facts")]
            pub struct RunFact { pub id: Uuid }
            #[model(app_label = "identity", table_name = "run_marks")]
            pub struct RunMark { pub id: Uuid }
        """)
        tree.write("server/src/apps/identity/services/access.rs", """
            // "run_marks" in a comment is no query
            fn facts() { Query::select().from(Alias::new("run_facts")); }
        """)
        columns = "('default_time_zone', true)"
        self.assertTrue(any("`run_facts`" in e for e in check(columns)))
        tree.write("server/src/apps/identity/repositories/visibility/marks.rs", """
            fn marks() { RunMark::objects(); }
        """)
        grant = "), ('aidash_preview', 'SELECT', ARRAY['run_facts']), ("
        errors = check(columns + ") AS tenant_columns(name, writable" + grant + "1")
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("`run_marks`", errors[0])


class EgressScopeForwardingTests(unittest.TestCase):
    def test_missing_defaulted_trait_method_on_durable_scopes_is_caught(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "crates/aidash-application/src/egress.rs",
            """
            pub trait Meter: Send + Sync {
                async fn charge(&self) -> Result<()>;
                async fn check_active(&self) -> Result<()> { Ok(()) }
            }
            pub trait EgressScopes: Send + Sync {
                async fn resolve(&self) -> Result<()>;
                async fn admit_app_api(&self) -> Result<()> { Err(denied) }
            }
            """,
        )
        tree.write(
            "server/src/apps/execution/repositories/scope_egress.rs",
            """
            impl EgressScopes for CallerTask {
                async fn resolve(&self) -> Result<()> { Ok(()) }
                async fn admit_app_api(&self) -> Result<()> { Ok(()) }
            }
            impl Meter for ScopedMeter {
                async fn charge(&self) -> Result<()> { Ok(()) }
                async fn check_active(&self) -> Result<()> { Ok(()) }
            }
            """,
        )
        tree.write(
            "server/src/apps/execution/repositories/scope_egress/own_task.rs",
            """
            impl EgressScopes for DurableScopes {
                async fn resolve(&self) -> Result<()> { Ok(()) }
            }
            """,
        )
        errors = static_checks.check_egress_scope_forwarding(tree.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("DurableScopes", errors[0])
        self.assertIn("admit_app_api", errors[0])

        tree.write(
            "server/src/apps/execution/repositories/scope_egress/own_task.rs",
            """
            impl EgressScopes for DurableScopes {
                async fn resolve(&self) -> Result<()> { Ok(()) }
                async fn admit_app_api(&self) -> Result<()> { Ok(()) }
            }
            """,
        )
        self.assertEqual(static_checks.check_egress_scope_forwarding(tree.root), [])


class GraphqlSerialResolversTests(unittest.TestCase):
    def test_parallel_query_root_and_unlocked_complex_resolver_are_caught(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        gql = "server/src/apps/collections/graphql.rs"
        tree.write(
            gql,
            """
            #[Object]
            impl QueryRoot {
                async fn records(&self) -> Result<()> { Ok(()) }
            }
            #[ComplexObject]
            impl CollectionObject {
                async fn rules(&self) -> Result<()> { Ok(()) }
            }
            """,
        )
        errors = static_checks.check_graphql_serial_resolvers(tree.root)
        self.assertEqual(len(errors), 2)
        self.assertTrue(any("Object(serial)" in e for e in errors))
        self.assertTrue(any("CollectionObject::rules" in e for e in errors))

        tree.write(
            gql,
            """
            #[Object(serial)]
            impl QueryRoot {
                async fn records(&self) -> Result<()> { Ok(()) }
            }
            #[ComplexObject]
            impl CollectionObject {
                async fn rules(&self) -> Result<()> {
                    let _g = gql.db_serial.lock().await;
                    Ok(())
                }
            }
            """,
        )
        self.assertEqual(static_checks.check_graphql_serial_resolvers(tree.root), [])

    def test_request_turn_must_hold_the_mutex_across_the_resolver(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        gql = "server/src/apps/collections/graphql.rs"
        source = """
            #[Object(serial)]
            impl QueryRoot {}
            impl GraphqlContext {
                async fn turn<T>(&self, work: impl AsyncFnOnce() -> T) -> T {
                    let _turn = self.turn.lock().await;
                    work().await
                }
            }
            #[ComplexObject]
            impl CollectionObject {
                async fn rules(&self, ctx: &Context<'_>) -> Result<()> {
                    ctx.data::<GraphqlContext>()?.turn(async |outside| {
                        load(outside).await
                    }).await
                }
            }
        """
        tree.write(gql, source)
        self.assertEqual(static_checks.check_graphql_serial_resolvers(tree.root), [])
        for change in ("", "self.turn.lock().await;", "let _turn = self.turn.lock();"):
            with self.subTest(change=change):
                tree.write(gql, source.replace("let _turn = self.turn.lock().await;", change))
                errors = static_checks.check_graphql_serial_resolvers(tree.root)
                self.assertTrue(any("CollectionObject::rules" in e for e in errors))


class BrowserEvidenceMappingTests(unittest.TestCase):
    def test_matching_browser_journey_titles_pass(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "docs/operations/core-capabilities-evidence.json",
            json.dumps({
                "browser_tests": [
                    {
                        "name": "denied approval shows actionable state",
                        "source": "web/tests/core-capabilities.spec.ts",
                        "acceptance": ["AT10"],
                    },
                    {
                        "name": "single quoted journey",
                        "source": "web/tests/core-capabilities.spec.ts",
                        "acceptance": ["AT11"],
                    },
                ],
            }),
        )
        tree.write(
            "web/tests/core-capabilities.spec.ts",
            """
            test(
              "denied approval shows actionable state",
              async ({ page }) => {},
            );
            test('single quoted journey', async ({ page }) => {});
            """,
        )
        self.assertEqual(static_checks.check_browser_evidence_mapping(tree.root), [])

    def test_renamed_playwright_title_fails_check(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "docs/operations/core-capabilities-evidence.json",
            json.dumps({
                "browser_tests": [
                    {
                        "name": "progressive Skills and denied approval show actionable state",
                        "source": "web/tests/core-capabilities.spec.ts",
                        "acceptance": ["AT10", "AT13"],
                    },
                ],
            }),
        )
        tree.write(
            "web/tests/core-capabilities.spec.ts",
            'test("denied approval shows actionable state", async ({ page }) => {});\n',
        )
        errors = static_checks.check_browser_evidence_mapping(tree.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("progressive Skills and denied approval show actionable state", errors[0])
        self.assertIn("web/tests/core-capabilities.spec.ts", errors[0])

    def test_missing_source_file_fails_check(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write(
            "docs/operations/core-capabilities-evidence.json",
            json.dumps({
                "browser_tests": [
                    {
                        "name": "denied approval shows actionable state",
                        "source": "web/tests/missing.spec.ts",
                        "acceptance": ["AT10"],
                    },
                ],
            }),
        )
        errors = static_checks.check_browser_evidence_mapping(tree.root)
        self.assertEqual(len(errors), 1)
        self.assertIn("web/tests/missing.spec.ts", errors[0])


class CommandTests(unittest.TestCase):
    def test_parallel_command_keeps_the_failure_status_and_diagnostics(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("src/first/mod.rs", "").write("src/second/mod.rs", "").commit()
        command = [sys.executable, str(ROOT / "scripts/static_checks.py"), "mod-rs", "--root", str(tree.root)]
        serial = subprocess.run(command, capture_output=True, text=True)
        parallel = subprocess.run([*command, "--jobs", "2"], capture_output=True, text=True)
        self.assertEqual(serial.returncode, 1, serial.stderr)
        self.assertIn("src/first/mod.rs", serial.stdout)
        self.assertIn("src/second/mod.rs", serial.stdout)
        self.assertEqual(parallel.returncode, serial.returncode, parallel.stderr)
        self.assertEqual(parallel.stdout, serial.stdout)


if __name__ == "__main__":
    unittest.main()
