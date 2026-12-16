"""Verify that each static check fails on a seeded violation and passes on a clean tree (#1200)."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest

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


MIGRATIONS_TEST = textwrap.dedent(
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
    assert_eq!(
        generated.dependencies,
        vec![(
            "execution".to_owned(),
            "{parent}".to_owned()
        )]
    );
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


class RunnerCodeTests(unittest.TestCase):
    def test_a_new_refusal_needs_a_typed_consumer(self):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("crates/aidash-application/src/ports/capabilities/execution_pod.rs",
                   '"busy" => Self::Busy,')
        tree.write("runner/api.py", 'raise ExecutionPodError("busy", "wait")')
        self.assertEqual(static_checks.check_runner_codes(tree.root), [])
        tree.write("runner/api.py", 'raise ExecutionPodError("changed", "wait")')
        self.assertIn("changed", static_checks.check_runner_codes(tree.root)[0])


class MigrationTests(unittest.TestCase):
    def tree(self, head="0002_b", count=1, probe="0003", parent="0002_b"):
        tree = Tree()
        self.addCleanup(tree.cleanup)
        tree.write("server/migrations/execution/0001_a.rs", migration("execution", "0001_a"))
        tree.write(
            "server/migrations/execution/0002_b.rs",
            migration("execution", "0002_b", ("execution", "0001_a"), state_only=True, trailing_comma=True),
        )
        tree.write(
            "server/src/apps/execution/tests/migrations.rs",
            MIGRATIONS_TEST.format(head=head, count=count, probe=probe, parent=parent),
        )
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
        tree.write("server/migrations/execution/0002_b.rs", migration(
            "execution", "0002_b", ("execution", "0001_a"), state_only=True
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
        self.assertTrue(any("execution has 2 heads (0002_b, 0002_c)" in error for error in errors), errors)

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
            migration("execution", "0003_d", ("execution", "0002_b"), ("identity", "0001_x")),
        )
        tree.write(
            "server/src/apps/execution/tests/migrations.rs",
            MIGRATIONS_TEST.format(head="0003_d", count=1, probe="0004", parent="0003_d"),
        )
        self.assertEqual(static_checks.check_migrations(tree.root), [])

    def test_a_missing_dependency_is_named(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0003_c.rs", migration("execution", "0003_c", ("execution", "0009_gone")))
        errors = static_checks.check_migrations(tree.root)
        self.assertIn("execution/0003_c depends on execution/0009_gone, which does not exist", errors)

    def test_a_file_must_match_its_declared_name(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0003_c.rs", migration("execution", "0003_other", ("execution", "0002_b")))
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any("declares execution/0003_other" in error for error in errors), errors)

    def test_a_cycle_is_reported(self):
        tree = self.tree()
        tree.write("server/migrations/execution/0001_a.rs", migration("execution", "0001_a", ("execution", "0002_b")))
        errors = static_checks.check_migrations(tree.root)
        self.assertTrue(any(error.startswith("migration dependency cycle") for error in errors), errors)

    def test_a_stale_state_only_count_fails(self):
        errors = static_checks.check_migrations(self.tree(count=2).root)
        self.assertTrue(any("pins 2 state-only migrations, but 1 files" in error for error in errors), errors)

    def test_a_stale_pinned_head_fails(self):
        errors = static_checks.check_migrations(self.tree(head="0001_a").root)
        self.assertTrue(any('head("execution") pins 0001_a' in error for error in errors), errors)

    def test_the_policy_probe_follows_the_execution_head(self):
        errors = static_checks.check_migrations(self.tree(probe="0002", parent="0001_a").root)
        self.assertTrue(any("it must be 0003_policy_probe" in error for error in errors), errors)
        self.assertTrue(any("it must depend on the execution head 0002_b" in error for error in errors), errors)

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

    def test_the_current_layering_passes(self):
        self.assertEqual(static_checks.check_boundaries(self.tree().root), [])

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
            self.assertIn("ADR 0218", error)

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
            self.assertIn("ADR 0218", error)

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
        self.assertIn("ADR 0218", error)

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
            self.assertIn("ADR 0218", error)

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
            self.assertIn("ADR 0218", error)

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


class CommandTests(unittest.TestCase):
    def test_the_repository_passes_every_check(self):
        self.assertEqual(static_checks.main(["all", "--root", str(ROOT)]), 0)


if __name__ == "__main__":
    unittest.main()
