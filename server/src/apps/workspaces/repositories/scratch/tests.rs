use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_domain::{
	nodes::NodeName,
	scratch::{ScratchSettings, ScratchState},
};
use chrono::Utc;
use reinhardt::query::IntoValue as _;
use rstest::rstest;

use crate::apps::execution::test_database::{DatabaseFixture, database};

/// The time as Postgres keeps it. It rounds the nanoseconds that a Linux clock
/// adds, so a value read back could be a microsecond later.
fn clock() -> chrono::DateTime<Utc> {
	chrono::SubsecRound::trunc_subsecs(Utc::now(), 6)
}

#[rstest]
#[tokio::test]
async fn space_and_settings_are_tenant_scoped_and_transactional(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let tenant_a = database.tenant("scratch-a").await;
	let tenant_b = database.tenant("scratch-b").await;
	let now = clock();
	let mut space = ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: NodeName::derived("scratch-a"),
		name: "Project".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 4,
		wipe_generation: 3,
		wipe_completed_generation: 3,
		settings: ScratchSettings::default(),
		members: BTreeSet::from(["bob".into()]),
		created_at: now,
		last_used_at: now,
	};
	let mut tx = database.begin_in(&tenant_a).await;
	insert(&mut *tx, "scratch-a", &space).await.unwrap();
	tx.commit().await.unwrap();
	// An unrelated transaction may inspect the space while a writer owns it.
	let mut writer = database.begin_in(&tenant_a).await;
	load(&mut *writer, "scratch-a", space.id).await.unwrap();
	let mut reader = database.begin_in(&tenant_a).await;
	let inspected = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		read(&mut *reader, "scratch-a", space.id),
	)
	.await
	.expect("listing must not wait for a row lock")
	.unwrap();
	assert!(inspected.is_some());
	reader.rollback().await.unwrap();
	writer.rollback().await.unwrap();
	// A foreign-key check holds KEY SHARE. A stale touch must not wait for it,
	// and repeated fresh touches must leave the first timestamp intact.
	let mut key_holder = database.begin_in(&tenant_a).await;
	crate::database::lock_order::query_optional(
		key_holder.as_mut(),
		crate::database::lock_order::LockResource::ScratchSpaces,
		vec![crate::database::lock_order::LockKey::Uuid(space.id)],
		crate::database::lock_order::LockMode::KeyShare,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("id").eq(Expr::value(space.id)))
			.to_owned(),
		None,
	)
	.await
	.unwrap();
	let mut runner = database.begin_in(&tenant_a).await;
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		load(&mut *runner, "scratch-a", space.id),
	)
	.await
	.expect("a space mutation must not block a foreign-key check")
	.unwrap()
	.unwrap();
	let later = now + chrono::Duration::minutes(2);
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		touch(&mut *runner, "scratch-a", space.id, later),
	)
	.await
	.expect("a touch must not block a foreign-key check")
	.unwrap();
	let (result, statements) = crate::egress_tests::statements::recorded(touch(
		&mut *runner,
		"scratch-a",
		space.id,
		later + chrono::Duration::seconds(30),
	))
	.await;
	result.unwrap();
	assert!(
		(1..=2).contains(&statements.len()) && statements.iter().all(|sql| !sql.contains("INSERT")),
		"a fresh heartbeat should need at most two reads: {statements:?}"
	);
	let touched = read(&mut *runner, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		touched.last_used_at.timestamp_micros(),
		later.timestamp_micros()
	);
	runner.rollback().await.unwrap();
	key_holder.rollback().await.unwrap();
	let mut neighbour = space.clone();
	neighbour.id = Uuid::new_v4();
	neighbour.node = NodeName::derived("scratch-b");
	let mut other = database.begin_in(&tenant_b).await;
	insert(&mut *other, "scratch-b", &neighbour).await.unwrap();
	other.commit().await.unwrap();
	let mut other = database.begin_in(&tenant_b).await;
	assert!(
		load(&mut *other, "scratch-a", space.id)
			.await
			.unwrap()
			.is_none()
	);
	other.commit().await.unwrap();
	let mut tx = database.begin_in(&tenant_a).await;
	let loaded = load(&mut *tx, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(loaded.members, BTreeSet::from(["bob".into()]));
	assert_eq!(loaded.revision, 4);
	assert_eq!(loaded.wipe_generation, 3);
	space.members.insert("carol".into());
	space.settings.cpu_millis = 2000;
	space.tombstone();
	save(&mut *tx, "scratch-a", &space).await.unwrap();
	tx.rollback().await.unwrap();
	let mut tx = database.begin_in(&tenant_a).await;
	let loaded = load(&mut *tx, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(loaded.members, BTreeSet::from(["bob".into()]));
	assert_eq!(loaded.settings.cpu_millis, 4000);
	assert_eq!(loaded.state, ScratchState::Active);
	// Purge orders physical foreign keys, including the fixed conversation
	// binding, before deleting a Tenant's Scratch Spaces and Nodes.
	let references = crate::database::purge::references(&mut *tx).await.unwrap();
	let order = crate::database::purge::deletion_order(
		crate::database::classification::purged(),
		&references,
		crate::database::classification::UNLINKED,
	)
	.unwrap();
	let position = |name: &str| order.iter().position(|table| *table == name).unwrap();
	for table in [
		"scratch_spaces",
		"scratch_space_settings",
		"scratch_space_members",
	] {
		assert!(
			order.contains(&table),
			"{table} must be classified for Tenant purge"
		);
	}
	assert!(position("conversations") < position("scratch_spaces"));
	assert!(position("conversations") < position("nodes"));
	// The Node's shared default space sits beside the named one (ADR 0162).
	let default = default_space_id(&mut *tx, "scratch-a", space.node.as_str())
		.await
		.unwrap();
	let mut ids = ids_on_node(&mut *tx, "scratch-a", space.node.as_str())
		.await
		.unwrap();
	ids.sort();
	let mut expected = vec![default, space.id];
	expected.sort();
	assert_eq!(ids, expected);
	// `load` holds `NoKeyUpdate`; `delete` takes `Update` in its own transaction (ADR 0256).
	tx.commit().await.unwrap();
	let mut tx = database.begin_in(&tenant_a).await;
	delete(&mut *tx, "scratch-a", space.id).await.unwrap();
	tx.commit().await.unwrap();
	let mut tx = database.begin_in(&tenant_a).await;
	assert!(
		load(&mut *tx, "scratch-a", space.id)
			.await
			.unwrap()
			.is_none()
	);
	// Exercise the same classified table deletion used by Tenant purge.
	space.id = Uuid::new_v4();
	space.state = ScratchState::Active;
	insert(&mut *tx, "scratch-a", &space).await.unwrap();
	for table in order
		.iter()
		.filter(|table| table.starts_with("scratch_space"))
	{
		crate::database::purge::delete_tenant_rows(&mut *tx, table, "scratch-a")
			.await
			.unwrap();
	}
	assert!(
		load(&mut *tx, "scratch-a", space.id)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut other = database.begin_in(&tenant_b).await;
	assert!(
		load(&mut *other, "scratch-b", neighbour.id)
			.await
			.unwrap()
			.is_some()
	);
	other.commit().await.unwrap();
}

#[test]
fn effective_operator_policy_applies_tenant_docker_and_host_restrictions() {
	let mut policy = crate::config::ScratchOperatorPolicy::default();
	let (limits, hosts) = effective_policy(&policy, "a");
	assert!(!limits.docker_allowed);
	assert!(limits.all_hosts_allowed);
	assert_eq!(hosts, HostAllowlist::All);
	policy.docker_tenants.insert("a".into());
	policy
		.tenant_hosts
		.insert("a".into(), vec!["example.com".into()]);
	let (limits, hosts) = effective_policy(&policy, "a");
	assert!(limits.docker_allowed);
	assert_eq!(
		hosts,
		HostAllowlist::Hosts(BTreeSet::from(["example.com".into()]))
	);
	assert!(!effective_policy(&policy, "b").0.docker_allowed);
	policy.tenant_hosts.insert("a".into(), vec!["*".into()]);
	assert_eq!(effective_policy(&policy, "a").1, HostAllowlist::All);
}

#[rstest]
#[tokio::test]
async fn remote_runs_share_the_receiving_node_default(
	#[future] database: DatabaseFixture,
	#[values("user", "service", "agent")] mapped_kind: &str,
) {
	use crate::apps::identity::services::{access::Access, identity::SubjectIdentity};
	use aidash_application::scratch::ScratchScope;
	use reinhardt::db::orm::execution::convert_values;
	use reinhardt::query::{
		IntoValue as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	use serde_json::json;
	let database = database.await;
	// Peer Mappings may name a person or an exportable service credential.
	let tenant = &format!("scratch-delegated-{mapped_kind}");
	let mapped = match mapped_kind {
		"user" => "alice",
		"service" => "remote-alice",
		_ => "remote-agent",
	};
	let scope = database.tenant(tenant).await;
	let node = NodeName::derived(tenant);
	let credential = Uuid::new_v4();
	let tasks = [Uuid::new_v4(), Uuid::new_v4()];
	let thread = Uuid::new_v4();
	let run_ids = [Uuid::new_v4(), Uuid::new_v4()];
	let peer_credentials = [Uuid::new_v4(), Uuid::new_v4()];
	let bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
        "tenant": tenant,
        "subjects": {mapped: {"kind":mapped_kind, "node": if mapped_kind == "user" { None } else { Some(node.as_str()) }}, "node-peer": {"kind":"service", "node":node.as_str()}, "service-peer": {"kind":"service", "node":node.as_str()}},
        "policies": [{"id":"node-use", "effect":"allow", "subjects":{"any":true}, "actions":["node.use", "scratch.create"], "resources":{"kinds":["node"]}}]
    })).unwrap();
	let mut tx = database.begin_in(&scope).await;
	let (sql, vals) = Query::insert()
		.into_table(Alias::new("authorization_bundles"))
		.columns(["tenant", "revision", "document"].map(Alias::new))
		.values_panic([
			tenant.into_value(),
			1_i64.into_value(),
			serde_json::to_value(&bundle).unwrap().into_value(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(vals)).await.unwrap();
	let (sql, vals) = Query::insert()
		.into_table(Alias::new("authorization_credentials"))
		.columns(
			[
				"id",
				"tenant",
				"subject",
				"token_hash",
				"expires_at",
				"issued_by",
			]
			.map(Alias::new),
		)
		.values_panic([
			credential.into_value(),
			tenant.into_value(),
			mapped.into_value(),
			vec![7_u8; 32].into_value(),
			(Utc::now() + chrono::Duration::days(1)).into_value(),
			"alice".into_value(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(vals)).await.unwrap();
	for (((id, task), peer), peer_credential) in run_ids
		.into_iter()
		.zip(tasks)
		.zip(["node-peer", "service-peer"])
		.zip(peer_credentials)
	{
		let (sql, vals) = Query::insert()
			.into_table(Alias::new("authorization_credentials"))
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"token_hash",
					"expires_at",
					"issued_by",
				]
				.map(Alias::new),
			)
			.values_panic([
				peer_credential.into_value(),
				tenant.into_value(),
				peer.into_value(),
				vec![if peer == "node-peer" { 8_u8 } else { 9_u8 }; 32].into_value(),
				(Utc::now() + chrono::Duration::days(1)).into_value(),
				"alice".into_value(),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(vals)).await.unwrap();
		crate::database::lock_order::execute_fresh_row(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"home_node",
							"node",
							"created_at",
							"agent_id",
							"agent_version",
						]
						.map(Alias::new),
					)
					.values_panic([
						id.into_value(),
						tenant.into_value(),
						task.into_value(),
						thread.into_value(),
						"aidash://home".into_value(),
						node.as_str().into_value(),
						Utc::now().into_value(),
						"agent".into_value(),
						"1".into_value(),
					]);
			},
		)
		.await
		.unwrap();
		let (sql, vals) = Query::insert()
			.into_table(Alias::new("authorization_remote_admissions"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"source_node",
					"grant_id",
					"task_id",
					"credential_id",
					"subject_chain",
					"description",
				]
				.map(Alias::new),
			)
			.values_panic([
				id.into_value(),
				tenant.into_value(),
				node.as_str().into_value(),
				"aidash://home".into_value(),
				Uuid::new_v4().into_value(),
				task.into_value(),
				credential.into_value(),
				reinhardt::query::Value::Array(
					reinhardt::query::ArrayType::String,
					Some(Box::new(vec![mapped.into_value(), peer.into_value()])),
				),
				json!({}).into_value(),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(vals)).await.unwrap();
	}
	tx.commit().await.unwrap();
	let pool = database.pool().await;
	let mut spaces = Vec::new();
	for (((id, task), peer), peer_credential) in run_ids
		.into_iter()
		.zip(tasks)
		.zip(["node-peer", "service-peer"])
		.zip(peer_credentials)
	{
		let raw: aidash_domain::RawRun = serde_json::from_value(json!({
			"id":id, "task_id":task, "thread_id":thread, "node":node,
			"home_node":"aidash://home", "agent_id":"agent", "agent_version":"1",
			"phase":"READY", "control":"ACTIVE", "step":0, "revision":0,
			"observed_input_seq":0, "ledger_worker_ready":true, "error":null,
			"lease_owner":null, "updated_at":Utc::now(),
			"context":aidash_domain::context::Context::default(),
			"pending":{"state_version":1,"data":{},"recovery":{"retry":null,"lease_recoveries":0}}
		}))
		.unwrap();
		let run = raw.decode().unwrap();
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: peer_credential,
			tenant: tenant.into(),
			subject: peer.into(),
		};
		let snapshot = aidash_application::authorization::Snapshot {
			revision: 1,
			bundle: bundle.clone(),
		};
		let mut access = Access::from_transaction(
			database.begin_in(&scope).await,
			&pool,
			"aidash://receiver",
			None,
			&identity,
			snapshot,
		);
		access.subjects = vec![mapped.into(), peer.into()];
		access.audit = false;
		let policy = crate::config::ScratchOperatorPolicy::default();
		let mut services = NativeScratchServices { policy: &policy };
		// A foreign-key check on this Node must not block reuse of a space.
		let mut held_node = if spaces.is_empty() {
			None
		} else {
			let mut tx = database.begin_in(&scope).await;
			crate::database::lock_order::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Nodes,
				vec![crate::database::lock_order::LockKey::Text(format!(
					"{tenant}:{node}"
				))],
				crate::database::lock_order::LockMode::KeyShare,
				None,
				Query::select()
					.column(Alias::new("name"))
					.from(Alias::new("nodes"))
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("name").eq(node.as_str()))
					.to_owned(),
				None,
			)
			.await
			.unwrap()
			.unwrap();
			Some(tx)
		};
		let mut adapter = ScratchAdapter {
			access: &mut access,
			services: &mut services,
			person_override: None,
		};
		let (id, starter) =
			tokio::time::timeout(std::time::Duration::from_secs(5), adapter.run_binding(&run))
				.await
				.expect("reusing a delegated space must not wait for a Node foreign-key lock")
				.unwrap();
		if let Some(tx) = held_node.take() {
			tx.rollback().await.unwrap();
		}
		assert_eq!(starter, mapped);
		let space = adapter.load_for_update(id).await.unwrap();
		assert!(space.is_default);
		assert!(space.may_use(mapped));
		// Outside delegated allocation, users and services may own a space.
		adapter.person_override = None;
		assert_eq!(
			adapter.validate_owner(mapped).await.is_ok(),
			mapped_kind != "agent"
		);
		if mapped_kind == "service" {
			let dedicated = aidash_application::scratch::select_for_thread(
				&mut adapter,
				&node,
				None,
				Utc::now(),
			)
			.await
			.unwrap();
			assert_eq!(dedicated, id);
		}
		spaces.push(id);
		drop(adapter);
		let inherited = crate::apps::identity::repositories::subnodes::subnode_scratch_binding(
			&mut access,
			&run.metadata(),
			&policy,
		)
		.await
		.unwrap();
		assert_eq!(inherited, (id, mapped.to_owned()));
		if spaces.len() == 2 {
			let mut adapter = ScratchAdapter {
				access: &mut access,
				services: &mut services,
				person_override: None,
			};
			assert_eq!(
				aidash_application::scratch::scratch_space_for_run(
					&mut adapter,
					&run,
					Utc::now() + chrono::Duration::days(16),
				)
				.await
				.unwrap(),
				id
			);
		}
		services.clear_contents(&mut access, id).await.unwrap();
		let reloaded = load(&mut **access.tx, tenant, id).await.unwrap().unwrap();
		assert_eq!(reloaded.wipe_generation as usize, spaces.len());
		assert_eq!(reloaded.state, ScratchState::Active);
		// Capability maintenance completes the requested wipe; until then a
		// Run may not start in the space.
		let mut record = SpaceRecord::objects()
			.filter(SpaceRecord::field_tenant().eq(tenant))
			.filter(SpaceRecord::field_id().eq(id))
			.all_with_executor(&mut **access.tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		record.wipe_completed_generation = record.wipe_generation;
		SpaceRecord::objects()
			.save_with_executor(&mut **access.tx, &record)
			.await
			.unwrap();
		access.finish(Ok(())).await.unwrap();
	}
	assert_eq!(spaces[0], spaces[1]);
}

#[rstest]
#[tokio::test]
async fn thread_run_loses_scratch_authority_when_starter_is_removed(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::services::{access::Access, identity::SubjectIdentity};
	use aidash_application::scratch::scratch_space_for_run;
	use reinhardt::query::IntoValue as _;
	use serde_json::json;

	let database = database.await;
	let tenant = "thread-scratch-revoke";
	let scope = database.tenant(tenant).await;
	let node = NodeName::derived(tenant);
	let thread = Uuid::new_v4();
	let now = clock();
	let mut space = ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: node.clone(),
		name: "Shared".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings::default(),
		members: BTreeSet::from(["bob".into()]),
		created_at: now,
		last_used_at: now,
	};
	let mut tx = database.begin_in(&scope).await;
	insert(&mut *tx, tenant, &space).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		&mut *tx,
		crate::database::lock_order::LockResource::Threads,
		crate::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					thread.into_value(),
					tenant.into_value(),
					node.as_str().into_value(),
					"Shared work".into_value(),
					0_i64.into_value(),
					space.id.into_value(),
					"bob".into_value(),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
        "tenant":tenant,"subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},
        "policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]
    })).unwrap();
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: Uuid::new_v4(),
		tenant: tenant.into(),
		subject: "alice".into(),
	};
	let snapshot = aidash_application::authorization::Snapshot {
		revision: 1,
		bundle,
	};
	let pool = database.pool().await;
	let mut access = Access::from_transaction(
		database.begin_in(&scope).await,
		&pool,
		"aidash://receiver",
		None,
		&identity,
		snapshot,
	);
	access.subjects = vec!["alice".into()];
	access.audit = false;
	let raw: aidash_domain::RawRun = serde_json::from_value(json!({
		"id":Uuid::new_v4(), "task_id":Uuid::new_v4(), "thread_id":thread, "node":node,
		"home_node":format!("aidash://receiver/{node}"), "agent_id":"agent", "agent_version":"1",
		"phase":"READY", "control":"ACTIVE", "step":0, "revision":0, "observed_input_seq":0,
		"ledger_worker_ready":true, "error":null, "lease_owner":null,
		"updated_at":now, "context":aidash_domain::context::Context::default(),
		"pending":{"state_version":1,"data":{},"recovery":{"retry":null,"lease_recoveries":0}}
	}))
	.unwrap();
	let run = raw.decode().unwrap();
	let policy = crate::config::ScratchOperatorPolicy::default();
	let mut services = NativeScratchServices { policy: &policy };
	let mut adapter = ScratchAdapter {
		access: &mut access,
		services: &mut services,
		person_override: None,
	};
	assert_eq!(
		scratch_space_for_run(&mut adapter, &run, now)
			.await
			.unwrap(),
		space.id
	);
	// A tool in another transaction keeps membership and settings stable.
	// Resolving this Run must not queue behind it just to record activity.
	let mut holder = database.begin_in(&scope).await;
	hold_for_use(&mut *holder, tenant, space.id)
		.await
		.unwrap()
		.unwrap();
	let later = now + chrono::Duration::minutes(2);
	let resolved = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		scratch_space_for_run(&mut adapter, &run, later),
	)
	.await
	.expect("recording a use must not wait for a space held for use")
	.unwrap();
	assert_eq!(resolved, space.id);
	// #1847: the use is recorded in the heartbeat row, so the Space held
	// for use neither blocks nor loses it.
	let last_used = read(&mut **adapter.access.tx, tenant, space.id)
		.await
		.unwrap()
		.unwrap()
		.last_used_at;
	assert_eq!(last_used.timestamp_micros(), later.timestamp_micros());
	holder.rollback().await.unwrap();
	assert_eq!(
		scratch_space_for_run(&mut adapter, &run, later)
			.await
			.unwrap(),
		space.id
	);
	let touched = read(&mut **adapter.access.tx, tenant, space.id)
		.await
		.unwrap()
		.unwrap()
		.last_used_at;
	assert_eq!(touched.timestamp_micros(), later.timestamp_micros());
	adapter
		.access
		.snapshot
		.bundle
		.subjects
		.get_mut("bob")
		.unwrap()
		.enabled = false;
	assert!(
		matches!(&scratch_space_for_run(&mut adapter, &run, now).await, Err(error) if error.is_forbidden())
	);
	adapter
		.access
		.snapshot
		.bundle
		.subjects
		.get_mut("bob")
		.unwrap()
		.enabled = true;
	space.members.clear();
	save(&mut **adapter.access.tx, tenant, &space)
		.await
		.unwrap();
	assert!(
		matches!(&scratch_space_for_run(&mut adapter, &run, now).await, Err(error) if error.is_forbidden())
	);
	drop(adapter);
	access.finish(Ok(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn listing_filters_by_membership_and_loads_members(#[future] database: DatabaseFixture) {
	let database = database.await;
	let tenant = database.tenant("scratch-list").await;
	let now = clock();
	let mut space = ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: NodeName::derived("scratch-list"),
		name: "Private".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings::default(),
		members: BTreeSet::new(),
		created_at: now,
		last_used_at: now,
	};
	let mut tx = database.begin_in(&tenant).await;
	insert(&mut *tx, "scratch-list", &space).await.unwrap();
	let hidden = space.id;
	space.id = Uuid::new_v4();
	space.creator = "carol".into();
	space.members.insert("bob".into());
	insert(&mut *tx, "scratch-list", &space).await.unwrap();
	let result = list_visible(&mut *tx, "scratch-list", space.node.as_str(), "bob")
		.await
		.unwrap();
	// The Node's default space is listed first for everyone who may give the
	// Node work (ADR 0162); named spaces follow membership.
	assert_eq!(result.len(), 2);
	assert!(result[0].is_default);
	let result = &result[1..];
	assert_ne!(result[0].id, hidden);
	assert_eq!(result[0].members, BTreeSet::from(["bob".into()]));
	assert_eq!(result[0].id, space.id);
	tx.rollback().await.unwrap();
}

#[test]
fn only_an_active_space_lets_its_threads_continue() {
	// Deleting a named space tombstones it (`deleted`). Spaces deleted before
	// #724, and those `workspaces/0071_node_scratch_spaces` wiped, stay
	// `cleared` and can never be used again (#724 decision 6).
	assert!(!space_state_deleted(None));
	assert!(!space_state_deleted(Some("active")));
	assert!(space_state_deleted(Some("cleared")));
	assert!(space_state_deleted(Some("deleted")));
}

struct TestGate {
	entered: tokio::sync::Notify,
	release: tokio::sync::Notify,
}

impl TestGate {
	async fn wait_for_runner(&self, exec: &mut tokio::task::JoinHandle<Result<()>>) {
		tokio::select! {
			_ = self.entered.notified() => {}
			result = &mut *exec => panic!("wipe finished before reaching Runner: {result:?}"),
			_ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
				exec.abort();
				panic!("timed out waiting for Runner: {:?}", exec.await);
			}
		}
	}
}

async fn gated_runner(
	route: &str,
	reply: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
	gate: std::sync::Arc<TestGate>,
) -> String {
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let clear_status = route
		.strip_suffix("/runs/stop")
		.map(|base| format!("{base}/files/clear-status"));
	let route = route.to_owned();
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let (reply, gate) = (reply.clone(), gate.clone());
			let (route, clear_status) = (route.clone(), clear_status.clone());
			tokio::spawn(async move {
				let mut raw = Vec::new();
				loop {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap_or(0);
					if read == 0 {
						return;
					}
					raw.extend_from_slice(&chunk[..read]);
					if raw.windows(4).any(|w| w == b"\r\n\r\n") {
						break;
					}
				}
				let head = String::from_utf8_lossy(&raw);
				let path = head.split_whitespace().nth(1).unwrap_or_default();
				let (status, body) = if path == route {
					gate.entered.notify_one();
					gate.release.notified().await;
					("200 OK", reply.lock().unwrap().to_string())
				} else if clear_status.as_deref() == Some(path) {
					(
						"200 OK",
						serde_json::json!({"wiped": false, "volume": "absent"}).to_string(),
					)
				} else {
					(
						"404 Not Found",
						serde_json::json!({"code": "not_found"}).to_string(),
					)
				};
				let response = format!(
					"HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
					body.len()
				);
				let _ = stream.write_all(response.as_bytes()).await;
			});
		}
	});
	url
}

async fn runner_store(
	db: &DatabaseFixture,
	endpoint: &str,
) -> (
	Store,
	tempfile::TempDir,
	aidash_integrations::runner::fixture::Fixture,
) {
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://scratch-wipe-tests").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	let fixture = aidash_integrations::runner::fixture::Fixture::new(endpoint).await;
	let mut profile = (*store.capabilities.0).clone();
	profile.runner = Some(
		serde_json::from_value(serde_json::json!({
			"endpoint": fixture.endpoint,
			"image": format!("sandbox@sha256:{}", "a".repeat(64)),
			"runtime_class": "fixture",
			"namespace": "fixture"
		}))
		.unwrap(),
	);
	profile.storage = blobs.path().join("storage");
	store.capabilities = crate::capabilities::Runtime::new(profile)
		.unwrap()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		))
		.with_runner_tls(fixture.tls());
	(store, blobs, fixture)
}

async fn place_wipe_task(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings {
	let settings = aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings {
		fallback_images: Vec::new(),
		command_slots: 8,
		scratch_space_id: space.to_string(),
		image: format!("host/image@sha256:{}", "a".repeat(64)),
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
			start_cpu_millis: 250,
			floor_cpu_millis: 250,
			start_memory_bytes: 512 << 20,
			floor_memory_bytes: 512 << 20,
		},
		memory_bytes: 4 << 30,
		capacity_bytes: 40 << 30,
		docker_enabled: false,
		tenant_id: Some("acme".into()),
	};
	crate::apps::execution::repositories::task_pods::place(
		store, tx, "acme", space, task, &settings,
	)
	.await
	.unwrap()
	.unwrap();
	settings
}

#[rstest]
#[tokio::test]
async fn wipe_pending_space_commits_discards_before_legacy_purge_without_holding_locks(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::models::task_pods::{
		SpaceBaseVersion, TaskLayer, TaskLayerCommand, TaskPod,
	};
	use crate::apps::execution::repositories::task_pods::lifecycle;
	use aidash_domain::scratch::lifecycle::{Command, LayerState, PodState};

	let db = database.await;
	db.tenant("acme").await;
	let reply = std::sync::Arc::new(std::sync::Mutex::new(serde_json::json!({"deleted": false})));
	let gate = std::sync::Arc::new(TestGate {
		entered: tokio::sync::Notify::new(),
		release: tokio::sync::Notify::new(),
	});
	let endpoint = gated_runner("/v3/legacy-spaces/purge", reply.clone(), gate.clone()).await;
	let (store, _blobs, _fixture) = runner_store(&db, &endpoint).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Space wipe")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
	let task = Uuid::new_v4();
	let pool = store.pool.fixture_driver();
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread.id)
		.fetch_one(pool)
		.await
		.unwrap();
	let mut seed_tx = store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		crate::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"node",
						"title",
						"description",
						"status",
						"created_by",
						"owner",
					]
					.map(Alias::new),
				)
				.values_panic([
					task.into_value(),
					"acme".into_value(),
					thread.id.into_value(),
					node.as_str().into_value(),
					"Wipe task".into_value(),
					"Desc".into_value(),
					"RUNNING".into_value(),
					"alice".into_value(),
					"alice".into_value(),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();

	test_root(async |outside| {
		crate::apps::execution::repositories::task_pods::ensure_base(outside, &store, "acme", space)
			.await
	})
	.await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let settings = place_wipe_task(&store, &mut tx, space, task).await;
	let warm_id = Uuid::new_v4();
	let warm = lifecycle::pod_template(
		warm_id,
		"acme",
		space,
		None,
		None,
		&settings.image,
		aidash_domain::scratch::execution_pod::PodCapacity::default(),
		settings.task_reservation,
		chrono::Utc::now(),
	);
	lifecycle::insert_warm(&mut tx, warm, chrono::Utc::now())
		.await
		.unwrap();
	tx.commit().await.unwrap();

	sqlx::query("UPDATE scratch_spaces SET wipe_generation = wipe_generation + 1 WHERE id = $1")
		.bind(space)
		.execute(pool)
		.await
		.unwrap();

	// 1. Runner rejects legacy purge: discards/retirements are still committed,
	// and wipe_completed_generation stays behind wipe_generation for retry.
	let store_fail = store.clone();
	let mut first = tokio::spawn(async move {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| wipe_pending_space(outside, &store_fail).await,
		))
		.await
	});
	gate.wait_for_runner(&mut first).await;
	gate.release.notify_one();
	let err = first.await.unwrap().expect_err("deleted=false must error");
	let Error::Upstream(failure) = err else {
		panic!("expected Runner purge failure, got {err:?}");
	};
	assert_eq!(
		failure.service,
		aidash_application::upstream::Service::Runner
	);
	assert_eq!(failure.operation, "purge Scratch Space");
	assert_eq!(
		failure.to_string(),
		"legacy Scratch Space retirement unconfirmed"
	);

	let (wg, wcg): (i64, i64) = sqlx::query_as(
		"SELECT wipe_generation, wipe_completed_generation FROM scratch_spaces WHERE id = $1",
	)
	.bind(space)
	.fetch_one(pool)
	.await
	.unwrap();
	assert!(wg > wcg);

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.thread_deleted);
	assert!(layer.discarded);
	assert!(layer.task_ended);
	// Discarded files need no copy: the Pod stops and its volume goes with it.
	assert_eq!(layer.state, LayerState::Releasing.as_str());
	let warm_row = TaskPod::objects()
		.filter(TaskPod::field_id().eq(warm_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(warm_row.state, PodState::Draining.as_str());
	let cmds = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_scratch_space_id().eq(space))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert!(cmds.iter().any(|c| matches!(
		serde_json::from_value::<Command>(c.command.0.clone()),
		Ok(Command::StopPod { .. })
	)));
	let current_bases = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_is_current().eq(true))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert!(current_bases.is_empty());
	tx.commit().await.unwrap();

	// 2. Clear local backoff and confirm that while /v3/legacy-spaces/purge is
	// in flight, neither the scratch_spaces row lock nor the Space lock is held.
	wipe_done(space);
	*reply.lock().unwrap() = serde_json::json!({"deleted": true});
	let store_ok = store.clone();
	let mut second = tokio::spawn(async move {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| wipe_pending_space(outside, &store_ok).await,
		))
		.await
	});
	gate.wait_for_runner(&mut second).await;

	let mut check_tx = db.begin_in(&scope).await;
	let locked_row = crate::database::lock_order::query_optional(
		check_tx.as_mut(),
		crate::database::lock_order::LockResource::ScratchSpaces,
		vec![crate::database::lock_order::LockKey::Uuid(space)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("id").eq(Expr::value(space)))
			.to_owned(),
		None,
	)
	.await
	.map(|row| row.is_some());
	assert!(
		matches!(locked_row, Ok(true)),
		"scratch_spaces lock must not be held across Runner call: {locked_row:?}"
	);
	let space_lock_ok: bool = crate::database::lock_order::try_advisory_xact(
		check_tx.as_mut(),
		crate::database::lock_order::LockResource::AdvisoryScratchSpace,
		crate::database::lock_order::LockKey::Uuid(space),
		vec![reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				Expr::value(format!("task-pods:acme:{space}")).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	assert!(
		space_lock_ok,
		"Space advisory lock must not be held across Runner call"
	);
	check_tx.rollback().await.unwrap();

	gate.release.notify_one();
	second.await.unwrap().unwrap();

	let (wg, wcg): (i64, i64) = sqlx::query_as(
		"SELECT wipe_generation, wipe_completed_generation FROM scratch_spaces WHERE id = $1",
	)
	.bind(space)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(wg, wcg);
}

#[rstest]
#[tokio::test]
async fn wipe_pending_thread_releases_row_lock_before_runner_and_wipe_thread(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let reply = std::sync::Arc::new(std::sync::Mutex::new(serde_json::json!({"stopped": []})));
	let gate = std::sync::Arc::new(TestGate {
		entered: tokio::sync::Notify::new(),
		release: tokio::sync::Notify::new(),
	});
	let task = Uuid::new_v4();
	let endpoint = gated_runner(&format!("/v3/tasks/{task}/runs/stop"), reply, gate.clone()).await;
	let (store, _blobs, _fixture) = runner_store(&db, &endpoint).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Thread wipe")
		.await
		.unwrap();
	let pool = store.pool.fixture_driver();
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread.id)
		.fetch_one(pool)
		.await
		.unwrap();
	let mut seed_tx = store.pool.begin(&scope).await.unwrap();
	let run_id = Uuid::new_v4();
	crate::database::lock_order::execute_fresh_row(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		crate::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"node",
						"title",
						"description",
						"status",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					task.into_value(),
					"acme".into_value(),
					thread.id.into_value(),
					node.as_str().into_value(),
					"Run task".into_value(),
					"Desc".into_value(),
					"CANCELLED".into_value(),
					"alice".into_value(),
				]);
		},
	)
	.await
	.unwrap();
	crate::database::lock_order::execute_fresh_row(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(run_id),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
					]
					.map(Alias::new),
				)
				.values_panic([
					run_id.into_value(),
					"acme".into_value(),
					task.into_value(),
					thread.id.into_value(),
					node.as_str().into_value(),
					format!("aidash://machines/{node}").into_value(),
					"agent".into_value(),
					"1".into_value(),
					"CANCELLED".into_value(),
					"CANCELLED".into_value(),
					serde_json::json!({"data": {}, "state_version": 1}).into_value(),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	// stop_run only contacts the Runner for placements with a volume.
	test_root(async |outside| {
		crate::apps::execution::repositories::task_pods::ensure_base(
			outside,
			&store,
			"acme",
			thread.scratch_space_id,
		)
		.await
	})
	.await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	place_wipe_task(&store, &mut tx, thread.scratch_space_id, task).await;
	tx.commit().await.unwrap();

	let mut mark_tx = store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		mark_tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("scratch_wipe_requested"), true)
				.value_expr(Alias::new("deleted_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(thread.id)));
		},
	)
	.await
	.unwrap();
	mark_tx.commit().await.unwrap();

	let image = format!("sandbox@sha256:{}", "a".repeat(64));
	let policy = crate::config::ScratchOperatorPolicy::default();
	let wipe = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| claim_pending_thread_wipe(outside, &store, &image, &policy).await,
	))
	.await
	.unwrap()
	.expect("pending thread wipe claimed");
	assert!(wipe.deleted);
	assert_eq!(wipe.runs.len(), 1);

	let store_exec = store.clone();
	let mut exec = tokio::spawn(async move {
		test_root(async |outside| execute_thread_wipe(outside, &store_exec, &wipe).await).await
	});
	gate.wait_for_runner(&mut exec).await;

	// While stop_run is stalled at the Runner, no threads row lock is held.
	let mut check_tx = db.begin_in(&scope).await;
	let locked = crate::database::lock_order::query_optional(
		check_tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread.id)))
			.and_where(Expr::col("scratch_wipe_requested").eq(true))
			.to_owned(),
		None,
	)
	.await
	.map(|row| row.is_some());
	assert!(
		matches!(locked, Ok(true)),
		"the pending request must remain visible and unlocked during stop_run: {locked:?}"
	);
	check_tx.rollback().await.unwrap();

	gate.release.notify_one();
	exec.await.unwrap().unwrap();

	// The same generation-checked operation commits the acknowledgment.
	let pending: bool =
		sqlx::query_scalar("SELECT scratch_wipe_requested FROM threads WHERE id = $1")
			.bind(thread.id)
			.fetch_one(pool)
			.await
			.unwrap();
	assert!(!pending);
}

/// #1847: two Tools that use a new Space at once both insert its first
/// heartbeat. The later one skips instead of waiting for the earlier Tool to
/// finish, and its own transaction stays usable.
#[rstest]
#[tokio::test]
async fn a_second_first_use_skips_the_heartbeat_instead_of_waiting(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let tenant = database.tenant("scratch-a").await;
	let now = clock();
	let space = ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: NodeName::derived("scratch-a"),
		name: "First use".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings::default(),
		members: BTreeSet::new(),
		created_at: now,
		last_used_at: now,
	};
	let mut tx = database.begin_in(&tenant).await;
	insert(&mut *tx, "scratch-a", &space).await.unwrap();
	tx.commit().await.unwrap();

	let first_use = now + chrono::Duration::minutes(2);
	let mut first = database.begin_in(&tenant).await;
	touch(&mut *first, "scratch-a", space.id, first_use)
		.await
		.unwrap();
	let mut second = database.begin_in(&tenant).await;
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		touch(
			&mut *second,
			"scratch-a",
			space.id,
			first_use + chrono::Duration::seconds(1),
		),
	)
	.await
	.expect("a second first use must not wait for the first Tool")
	.unwrap();
	// The skipped insert did not abort the second Tool's transaction.
	assert!(
		read(&mut *second, "scratch-a", space.id)
			.await
			.unwrap()
			.is_some()
	);
	second.commit().await.unwrap();
	first.commit().await.unwrap();
	let mut check = database.begin_in(&tenant).await;
	let used = read(&mut *check, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap()
		.last_used_at;
	assert_eq!(used.timestamp_micros(), first_use.timestamp_micros());
	check.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn heartbeat_gateway_and_rollback_preserve_wipe_order(#[future] database: DatabaseFixture) {
	use reinhardt::db::migrations::{
		FilesystemSource, MigrationSource, executor::DatabaseMigrationExecutor,
	};
	let database = database.await;
	let tenant = database.tenant("scratch-a").await;
	let now = clock();
	let mut space = ScratchSpace {
		is_default: false,
		id: Uuid::new_v4(),
		node: NodeName::derived("scratch-a"),
		name: "First use".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings::default(),
		members: BTreeSet::new(),
		created_at: now,
		last_used_at: now,
	};

	space.wipe_generation = 1;
	let later = ScratchSpace {
		id: Uuid::new_v4(),
		name: "Second".into(),
		last_used_at: now + chrono::Duration::minutes(4),
		..space.clone()
	};
	let mut tx = database.begin_in(&tenant).await;
	for row in [&space, &later] {
		insert(&mut *tx, "scratch-a", row).await.unwrap();
	}
	let used = now + chrono::Duration::minutes(6);
	touch(&mut *tx, "scratch-a", space.id, used).await.unwrap();
	touch(
		&mut *tx,
		"scratch-a",
		later.id,
		now + chrono::Duration::minutes(2),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let url = crate::apps::execution::test_database::with_login(&database.url, "aidash_egress");
	let gateway = crate::database::native::Pool::from(sqlx::PgPool::connect(&url).await.unwrap());
	let mut tx = gateway.begin(&tenant).await.unwrap();
	assert_eq!(
		read(&mut *tx, "scratch-a", space.id)
			.await
			.unwrap()
			.unwrap()
			.last_used_at
			.timestamp_micros(),
		used.timestamp_micros()
	);
	tx.commit().await.unwrap();
	let migration = FilesystemSource::new(
		std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"),
	)
	.all_migrations()
	.await
	.unwrap()
	.into_iter()
	.find(|m| m.app_label == "workspaces" && m.name == "0146_scratch_space_heartbeats")
	.unwrap();
	DatabaseMigrationExecutor::new(database.owner_connection.clone())
		.rollback_migrations(&[migration])
		.await
		.unwrap();
	let mut check = database.begin_in(&tenant).await;
	let sql = Query::select()
		.columns(["id", "last_used_at"].map(Alias::new))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("wipe_generation").gt(0))
		.order_by("last_used_at", reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut *check)
		.await
		.unwrap();
	assert_eq!(rows.len(), 2);
	for (row, (id, time)) in rows
		.iter()
		.zip([(later.id, later.last_used_at), (space.id, used)])
	{
		assert_eq!(row.try_get::<Uuid>("id").unwrap(), id);
		assert_eq!(
			row.try_get::<chrono::DateTime<Utc>>("last_used_at")
				.unwrap()
				.timestamp_micros(),
			time.timestamp_micros()
		);
	}
	check.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn late_space_reads_refuse_a_writer_and_retry_in_participant_order(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let tenant_a = database.tenant("scratch-a").await;
	let now = clock();
	let space = ScratchSpace {
		is_default: false,
		id: Uuid::from_u128(1),
		node: NodeName::derived("scratch-a"),
		name: "Project".into(),
		creator: "alice".into(),
		state: ScratchState::Active,
		revision: 4,
		wipe_generation: 3,
		wipe_completed_generation: 3,
		settings: ScratchSettings::default(),
		members: BTreeSet::from(["bob".into()]),
		created_at: now,
		last_used_at: now,
	};
	let mut tx = database.begin_in(&tenant_a).await;
	insert(&mut *tx, "scratch-a", &space).await.unwrap();
	let later = ScratchSpace {
		id: Uuid::from_u128(2),
		name: "Other".into(),
		..space.clone()
	};
	insert(&mut *tx, "scratch-a", &later).await.unwrap();
	tx.commit().await.unwrap();
	let mut writer = database.begin_in(&tenant_a).await;
	load(&mut *writer, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap();
	let mut probe = database.begin_in(&tenant_a).await;
	hold_for_use(&mut *probe, "scratch-a", later.id)
		.await
		.unwrap()
		.unwrap();
	let busy = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		hold_for_use(&mut *probe, "scratch-a", space.id),
	)
	.await
	.expect("a late evidence read must not wait for the writer")
	.expect_err("a busy space is not missing");
	assert!(busy.has_database_code("55P03"));
	probe.rollback().await.unwrap();
	writer.rollback().await.unwrap();
	let mut retry = database.begin_in(&tenant_a).await;
	hold_for_use(&mut *retry, "scratch-a", later.id)
		.await
		.unwrap()
		.unwrap();
	let found = hold_for_use(&mut *retry, "scratch-a", space.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(found.members, space.members);
	assert_eq!(found.revision, space.revision);
	retry.commit().await.unwrap();
}
