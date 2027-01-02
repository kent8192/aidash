//! What the schema refuses by itself, so that no path through the server can get it
//! wrong (ADR 0283, ADR 0285, ADR 0291).
use super::test_database::{self as seed, DatabaseFixture, database};
use crate::database::{native::query_scalar, scope::begin_fixture};
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // The rules hold for any SQL.
async fn the_schema_keeps_tenants_and_workspaces_apart_and_calls_accounted_for(
	#[future] database: DatabaseFixture,
) {
	// Arrange: a Shared Tenant whose Task may run the most Agents there can be, and a
	// Personal Tenant whose Workspace has the same slug.
	let db = database.await;
	let scope = db.workspace("acme").await;
	let (shared, workspace) = (scope.tenant().unwrap(), scope.workspace().unwrap());
	let mut tx = db.begin_fixture().await;
	let owner: Uuid = query_scalar("SELECT owner_identity_id FROM tenants")
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	let person = seed::identity(&mut tx, "ada").await;
	let personal = seed::tenant(&mut tx, "ada", "personal", person).await;
	seed::workspace(&mut tx, personal, "acme", "restricted", person).await;
	let task = seed::task(&mut tx, &scope, 1024).await.unwrap();
	tx.commit().await.unwrap();
	let admin = sqlx::PgPool::connect(&db.admin_url).await.unwrap();
	let id = Uuid::new_v4();
	let digest = "0".repeat(64);
	let plan = |tenant: Uuid, kind: &str, owner: Uuid| {
		format!(
			"INSERT INTO plan_connections (id, tenant_id, tenant_kind, owner_identity_id, state, claim_state) \
			 VALUES ('{id}', '{tenant}', '{kind}', '{owner}', 'pending', '{{}}')"
		)
	};
	let profile = |tenant: Uuid, kind: &str, owner: Uuid, harness: &str| {
		format!(
			"INSERT INTO external_agent_profiles (id, tenant_id, tenant_kind, owner_identity_id, harness, state) \
			 VALUES ('{id}', '{tenant}', '{kind}', '{owner}', '{harness}', 'pending')"
		)
	};
	let join = |identity: Uuid, accepted: bool| {
		format!(
			"INSERT INTO workspace_members \
			 (workspace_id, tenant_id, identity_id, added_by, history_disclosure_accepted) \
			 VALUES ('{workspace}', '{shared}', '{identity}', '{owner}', {accepted})"
		)
	};
	// Its purpose, payment, outcome, `settled_at` and amount.
	let call = |tenant: Uuid, told: &str| {
		format!(
			"INSERT INTO inference_attempts \
			 (id, workspace_id, tenant_id, task_id, run_id, execution_generation, model, \
			 request_digest, purpose, payment, outcome, settled_at, settled_nanocredits) \
			 VALUES ('{id}', '{workspace}', '{tenant}', '{task}', '{task}', 1, 'm', '{digest}', {told})"
		)
	};
	let activity = |kind: &str, sequence: i64| {
		format!(
			"INSERT INTO run_activities \
			 (id, workspace_id, task_id, run_id, sequence, harness_kind, activity_kind, label) \
			 VALUES (gen_random_uuid(), '{workspace}', '{task}', '{task}', {sequence}, 'codex', '{kind}', 'x')"
		)
	};
	let activity_text = |run: Uuid, output: &str| {
		format!(
			"INSERT INTO run_activity_contents \
			 (activity_id, workspace_id, task_id, run_id, output_text) \
			 VALUES ('{id}', '{workspace}', '{task}', '{run}', {output})"
		)
	};

	for (rule, statement) in [
		// A Personal Tenant is one person for good, and a person has one.
		(
			"tenant_members_personal_is_one_person",
			format!(
				"INSERT INTO tenant_members (tenant_id, identity_id, role) \
				 VALUES ('{personal}', '{owner}', 'member')"
			),
		),
		(
			"tenants_stay_what_they_are",
			format!("UPDATE tenants SET kind = 'shared' WHERE id = '{personal}'"),
		),
		(
			"tenants_personal_owner_key",
			format!(
				"INSERT INTO tenants (id, tenant_id, slug, label, kind, owner_identity_id) \
				 VALUES ('{id}', '{id}', 'second', 'Second', 'personal', '{person}')"
			),
		),
		(
			"tenant_invitations_kind_fkey",
			format!(
				"INSERT INTO tenant_invitations \
				 (id, tenant_id, token_hash, role, invited_by, history_disclosure_accepted, expires_at) \
				 VALUES ('{id}', '{personal}', decode('{digest}', 'hex'), 'member', '{person}', true, \
				 now() + interval '1 day')"
			),
		),
		// A person's own subscription pays for their Personal Tenant and no other.
		(
			"plan_connections_owner_fkey",
			plan(shared, "personal", owner),
		),
		(
			"plan_connections_personal_check",
			plan(shared, "shared", owner),
		),
		(
			"plan_connections_owner_fkey",
			plan(personal, "personal", owner),
		),
		(
			"external_agent_profiles_owner_fkey",
			profile(shared, "personal", owner, "claude_code"),
		),
		(
			"external_agent_profiles_personal_check",
			profile(shared, "shared", owner, "claude_code"),
		),
		(
			"external_agent_profiles_harness_check",
			profile(personal, "personal", person, "codex"),
		),
		(
			"external_agent_profiles_harness_check",
			profile(personal, "personal", person, "unknown_harness"),
		),
		// A Tenant is never without an Owner.
		(
			"tenants_owner_member_fkey",
			format!("DELETE FROM tenant_members WHERE tenant_id = '{shared}'"),
		),
		(
			"tenants_owner_member_fkey",
			format!("UPDATE tenant_members SET role = 'admin' WHERE tenant_id = '{shared}'"),
		),
		// A Workspace stays where it is, and only members of its Tenant get into it.
		(
			"workspaces_keep_their_tenant",
			format!("UPDATE workspaces SET tenant_id = '{personal}' WHERE id = '{workspace}'"),
		),
		("workspace_members_tenant_member_fkey", join(person, true)),
		("workspace_members_disclosure_check", join(owner, false)),
		// One Tenant can't be charged for another's work or lend it a Connection.
		(
			"inference_attempts_workspace_tenant_fkey",
			call(personal, "'work', 'metered', 'dispatched', NULL, NULL"),
		),
		// What a call was for and who pays for it are always known, and so is that one which
		// was never sent costs nothing. Only a receipt brings an amount.
		(
			"inference_attempts_purpose_check",
			call(shared, "'judge', 'metered', 'dispatched', NULL, NULL"),
		),
		(
			"inference_attempts_payment_check",
			call(shared, "'work', 'free', 'dispatched', NULL, NULL"),
		),
		(
			"inference_attempts_outcome_check",
			call(shared, "'work', 'metered', 'unknown', NULL, 1"),
		),
		(
			"inference_attempts_outcome_check",
			call(shared, "'work', 'metered', 'completed', NULL, NULL"),
		),
		(
			"inference_attempts_outcome_check",
			call(shared, "'work', 'metered', 'rejected', now(), NULL"),
		),
		(
			"inference_attempts_outcome_check",
			call(shared, "'work', 'metered', 'rejected', now(), 1"),
		),
		(
			"tenant_models_connection_fkey",
			format!(
				"WITH theirs AS (INSERT INTO tenant_connections \
				 (id, tenant_id, name, provider, destinations, operations) \
				 VALUES ('{id}', '{personal}', 'c', 'custom', '[\"api.example.test\"]', '[]')) \
				 INSERT INTO tenant_models (id, tenant_id, name, connection_id, definition) \
				 VALUES ('{id}', '{shared}', 'm', '{id}', '{{}}')"
			),
		),
		// A Plugin from an Artifact runs from the Tenant's own copy of the package.
		(
			"tenant_plugins_enabled_check",
			format!(
				"INSERT INTO tenant_plugins \
				 (id, tenant_id, name, version, source, digest, manifest, enabled, saved_by) \
				 VALUES ('{id}', '{shared}', 'p', '1', '{{\"kind\": \"artifact\"}}', '{digest}', '{{}}', \
				 true, '{owner}')"
			),
		),
		("run_activities_activity_kind_check", activity("guess", 0)),
		(
			"run_activities_sequence_key",
			[activity("tool_call", 0), activity("tool_update", 0)].join(";"),
		),
		// The texts of a step are never longer than people can read, and go with its Run.
		(
			"run_activity_contents_size_check",
			activity_text(task, "repeat('あ', 21846)"),
		),
		(
			"run_activity_contents_run_fkey",
			activity_text(id, "repeat('a', 65536)"),
		),
		(
			"run_phase_transitions_run_fkey",
			format!(
				"INSERT INTO run_phase_transitions (id, workspace_id, task_id, run_id, phase) \
				 VALUES ('{id}', '{workspace}', '{task}', '{id}', 'ready')"
			),
		),
	] {
		// Act: a rule that waits for the commit speaks up at once here.
		let mut tx = begin_fixture(&admin).await.unwrap();
		sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE")
			.execute(&mut *tx)
			.await
			.unwrap();
		let refusal = sqlx::raw_sql(&statement).execute(&mut *tx).await;
		// Assert
		let refusal = refusal.expect_err(&statement);
		assert_eq!(
			refusal.as_database_error().unwrap().constraint(),
			Some(rule),
			"{statement}: {refusal}"
		);
		tx.rollback().await.unwrap();
	}
	let mut tx = db.begin_fixture().await;
	let refusal = seed::task(&mut tx, &scope, 1025).await.unwrap_err();
	assert!(
		refusal.to_string().contains("tasks_participation_check"),
		"{refusal}"
	);
	tx.rollback().await.unwrap();
	for statement in [
		plan(personal, "personal", person),
		profile(personal, "personal", person, "claude_code"),
		join(owner, true),
	] {
		sqlx::raw_sql(&statement).execute(&admin).await.unwrap();
	}
	admin.close().await;
}
