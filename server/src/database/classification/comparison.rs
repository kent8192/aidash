//! The comparison between a build's classification list and its migrated
//! database (ADR 0281).
//!
//! This file is test source, not part of the library. Each test crate that
//! runs the comparison compiles it with `#[path]`: this library's unit tests
//! with Community's list, and the Enterprise build's tests with the list
//! [`Build::tables`](aidash_server::bootstrap::build::Build::tables) returns.
//! The rules therefore live here once, and Community names nothing of
//! Enterprise.
use aidash_server::database::classification::{Classification, Table};
use aidash_server::database::policy::Policy;
use std::collections::{BTreeMap, BTreeSet};

/// How the rows of a table name one kind of owner.
#[derive(Debug, Clone, Copy)]
pub struct Reference {
	/// A required column holds the owner's id.
	pub required: bool,
	/// Deleting the owner deletes the rows: a foreign key of that column alone
	/// cascades, or the table is the owner's own.
	pub cascades: bool,
}

/// One table as the database sees it.
#[derive(Debug)]
pub struct Observed {
	pub tenant: Reference,
	pub workspace: Reference,
	/// No row can name another Tenant than its Workspace's, which row-level
	/// security does not check: the table has no `tenant_id`, or a required one
	/// that references `workspaces` together with the `workspace_id`. The table
	/// `workspaces` names its Tenant by a reference that cascades.
	pub same_tenant: bool,
	pub row_security: bool,
	pub forced: bool,
	pub policies: i64,
	/// The one policy's name, command, roles, USING and WITH CHECK, when the
	/// table has exactly one permissive policy.
	pub policy: Option<(String, String, Vec<String>, String, String)>,
}

async fn observe(pool: &sqlx::PgPool) -> BTreeMap<String, Observed> {
	// Catalog introspection that Reinhardt Query has no builder for.
	let required = |column: &str| {
		format!(
			"EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid \
			 AND a.attname = '{column}' AND a.attnotnull AND NOT a.attisdropped)"
		)
	};
	let cascades = |owner: &str, column: &str| {
		format!(
			"(c.oid = to_regclass('public.{owner}') OR EXISTS (SELECT 1 FROM pg_constraint r \
			 JOIN pg_attribute a ON a.attrelid = r.conrelid AND a.attname = '{column}' \
			 WHERE r.conrelid = c.oid AND r.contype = 'f' AND r.convalidated \
			 AND r.confrelid = to_regclass('public.{owner}') \
			 AND r.conkey = ARRAY[a.attnum] AND r.confdeltype = 'c'))"
		)
	};
	let (has_tenant, follows_tenant) = (required("tenant_id"), cascades("tenants", "tenant_id"));
	let (has_workspace, follows_workspace) = (
		required("workspace_id"),
		cascades("workspaces", "workspace_id"),
	);
	#[allow(clippy::type_complexity)] // One row of the query below, named right after it.
	let rows: Vec<(String, bool, bool, bool, bool, bool, bool, bool, i64)> =
		sqlx::query_as(&format!(
			"SELECT c.relname::text, {has_tenant}, {follows_tenant}, {has_workspace}, \
			 {follows_workspace}, \
			 CASE WHEN c.oid = to_regclass('public.workspaces') THEN {follows_tenant} \
			 ELSE NOT EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid \
			 AND a.attname = 'tenant_id' AND NOT a.attisdropped) \
			 OR {has_tenant} AND EXISTS (SELECT 1 FROM pg_constraint r \
			 WHERE r.conrelid = c.oid AND r.convalidated AND pg_get_constraintdef(r.oid) ~ \
			 '^FOREIGN KEY [(]tenant_id, workspace_id[)] REFERENCES (public[.])?workspaces[(]tenant_id, id[)]') \
			 END, \
			 c.relrowsecurity, c.relforcerowsecurity, \
			 (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid) \
			 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
			 WHERE c.relkind IN ('r', 'p') AND n.nspname = 'public' \
			 ORDER BY 1"
		))
		.fetch_all(pool)
		.await
		.unwrap();
	let policies: Vec<(String, String, String, Vec<String>, String, String)> = sqlx::query_as(
		"SELECT tablename::text, policyname::text, cmd, roles::text[], \
		 coalesce(qual, ''), coalesce(with_check, '') FROM pg_policies \
		 WHERE schemaname = 'public' AND permissive = 'PERMISSIVE'",
	)
	.fetch_all(pool)
	.await
	.unwrap();
	rows.into_iter()
		.map(
			|(
				name,
				has_tenant,
				follows_tenant,
				has_workspace,
				follows_workspace,
				same_tenant,
				row_security,
				forced,
				count,
			)| {
				let mut own = policies.iter().filter(|policy| policy.0 == name);
				let policy = match (own.next(), own.next()) {
					(Some((_, policy, command, roles, using, check)), None) => Some((
						policy.clone(),
						command.clone(),
						roles.clone(),
						using.clone(),
						check.clone(),
					)),
					_ => None,
				};
				let observed = Observed {
					tenant: Reference {
						required: has_tenant,
						cascades: follows_tenant,
					},
					workspace: Reference {
						required: has_workspace,
						cascades: follows_workspace,
					},
					same_tenant,
					row_security,
					forced,
					policies: count,
					policy,
				};
				(name, observed)
			},
		)
		.collect()
}

/// Compare `tables`, every table of the build under test, with the database
/// `pool` reaches. `list_file` is where the list that failed lives, named in
/// the failure.
pub async fn check(pool: &sqlx::PgPool, tables: &[Table], list_file: &str) {
	compare(&observe(pool).await, tables, list_file);
}

/// Panic unless `tables` and `observed` name the same tables, once each, and
/// every table's owner columns and row-level security match its classification.
pub fn compare(observed: &BTreeMap<String, Observed>, tables: &[Table], list_file: &str) {
	// The list and the database name the same tables, once each.
	let listed = tables.iter().map(|table| table.name).collect::<Vec<_>>();
	let unique = listed.iter().copied().collect::<BTreeSet<_>>();
	assert_eq!(unique.len(), listed.len(), "a table is listed twice");
	let names = observed.keys().map(String::as_str).collect::<BTreeSet<_>>();
	let unlisted = names.difference(&unique).collect::<Vec<_>>();
	let missing = unique.difference(&names).collect::<Vec<_>>();
	assert!(
		unlisted.is_empty() && missing.is_empty(),
		"classify every table in {list_file}.\n\
		 unlisted: {unlisted:?}\nmissing from the database: {missing:?}\n{}",
		observed
			.iter()
			.map(|(name, table)| format!(
				"{name} tenant_id={} workspace_id={}",
				table.tenant.required, table.workspace.required
			))
			.collect::<Vec<_>>()
			.join("\n")
	);
	// Every table of a tier carries the same single policy, rendered from one
	// template (server/src/database/policy.rs).
	let mut templates = BTreeMap::new();
	for table in tables {
		let (name, actual) = (table.name, &observed[table.name]);
		let (owner, reference, scope) = match table.classification {
			Classification::TenantOwned => {
				assert!(
					!actual.workspace.required,
					"{name} is Tenant-owned but its rows name a Workspace: {actual:?}"
				);
				("Tenant", actual.tenant, "aidash_scope_tenant()")
			}
			Classification::WorkspaceOwned => {
				assert!(
					actual.same_tenant,
					"{name} can name another Tenant than its Workspace's: {actual:?}"
				);
				("Workspace", actual.workspace, "aidash_scope_workspace()")
			}
			Classification::GlobalIdentityOrSystem => {
				assert!(
					!actual.row_security && actual.policies == 0,
					"{name} is global but has row-level security: {actual:?}"
				);
				assert!(
					!actual.tenant.required && !actual.workspace.required,
					"{name} is global but its rows name an owner: {actual:?}"
				);
				continue;
			}
		};
		assert!(
			reference.required,
			"{name} does not name its {owner}: {actual:?}"
		);
		assert!(
			reference.cascades,
			"{name} does not follow its {owner}'s deletion: {actual:?}"
		);
		assert!(
			actual.row_security && actual.forced && actual.policies == 1,
			"{name} does not force exactly one policy: {actual:?}"
		);
		let (policy, command, roles, using, check) = actual
			.policy
			.clone()
			.unwrap_or_else(|| panic!("{name} has no permissive policy: {actual:?}"));
		let expected = Policy::of(table.classification).unwrap().name;
		assert_eq!(policy, expected, "{name} has the policy of another tier");
		assert_eq!(command, "ALL", "{name}");
		assert_eq!(roles, ["public"], "{name}");
		assert_eq!(using, check, "{name}");
		assert!(
			using.contains("aidash_system_scope()") && using.contains(scope),
			"{name}: {using}"
		);
		let template = templates.entry(expected).or_insert_with(|| using.clone());
		assert_eq!(&using, template, "{name} departs from the template");
	}
}
