//! What an open app page is told (#1658 d21): every committed change once,
//! however long its transaction ran and whatever else was committed meanwhile.
#![allow(clippy::disallowed_methods)] // Fixtures write rows outside a tenancy scope.

use super::service::{self, CallContext};
use super::tests::{TestEnv, full_policy};
use crate::apps::execution::{
	models::event_records,
	test_database::{DatabaseFuture, database},
};
use crate::apps::tenant_apps::events_sse::Position;
use crate::database::{fixture::PoolFixture as _, test_root};
use aidash_application::preview::{AppEventStream, AppNotice};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::AidashDataKind;
use aidash_domain::nodes::NodeName;
use chrono::Utc;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const TENANT: &str = "acme";

fn stream(node: &str) -> AppEventStream {
	AppEventStream {
		preview_id: Uuid::nil(),
		placement_id: Uuid::nil(),
		app_version_id: Uuid::nil(),
		tenant: TENANT.into(),
		session: Uuid::nil(),
		frame_ancestor: String::new(),
		cdn_allowlist: vec![],
		subject: "alice".into(),
		records: true,
		declared_kinds: vec![AidashDataKind::Tasks],
		allowed_nodes: vec![NodeName::parse(node).unwrap()],
	}
}

async fn look(env: &TestEnv, position: &mut Position, stream: &AppEventStream) -> Vec<AppNotice> {
	env.federation
		.store
		.pool
		.scoped(&TenancyScope::tenant(TENANT).unwrap(), async |tx| {
			position.look(tx, stream, Utc::now()).await
		})
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn a_change_committed_late_is_still_told_once(#[from(database)] database: DatabaseFuture) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let collection = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"invoices",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let insert = async |amount: i64| {
		test_root(async |outside| {
			service::insert_record(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				collection.id,
				None,
				&json!({ "amount": amount }),
				vec![],
				&CallContext::default(),
			)
			.await
		})
		.await
		.unwrap()
	};
	let first = insert(1).await;
	let stream = stream(&node);
	let mut position = Position::default();
	assert_eq!(look(&env, &mut position, &stream).await, []);
	assert_eq!(look(&env, &mut position, &stream).await, []);

	// A write dated five minutes ago, under a savepoint, is not committed yet.
	let mut slow = env.driver().begin().await.unwrap();
	sqlx::query("SAVEPOINT write")
		.execute(&mut *slow)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO collection_record_versions SELECT (jsonb_populate_record(v, jsonb_build_object('id', gen_random_uuid(), 'version', 2, 'changed_at', now() - interval '5 minutes'))).* FROM collection_record_versions v WHERE v.record_id = $1",
	)
	.bind(first.id)
	.execute(&mut *slow)
	.await
	.unwrap();
	sqlx::query("RELEASE SAVEPOINT write")
		.execute(&mut *slow)
		.await
		.unwrap();
	for amount in 2..5 {
		insert(amount).await;
	}
	assert_eq!(look(&env, &mut position, &stream).await.len(), 3);
	assert_eq!(look(&env, &mut position, &stream).await, []);

	slow.commit().await.unwrap();
	let late = look(&env, &mut position, &stream).await;
	assert_eq!(late.len(), 1, "{late:?}");
	assert_eq!(late[0].pointer["record_id"], json!(first.id));
	assert_eq!(late[0].pointer["version"], 2);
	assert_eq!(look(&env, &mut position, &stream).await, []);

	// Work is one notice for each kind the app declares.
	let (_, run) = env.seed_run(TENANT, &node, &alice).await;
	env.federation
		.store
		.pool
		.scoped(&TenancyScope::tenant(TENANT).unwrap(), async |tx| {
			event_records::append_for_run(tx.as_mut(), run.id, "task.updated", json!({})).await
		})
		.await
		.unwrap();
	let work = look(&env, &mut position, &stream).await;
	assert_eq!(work.len(), 1, "{work:?}");
	assert_eq!(work[0].kind, Some(AidashDataKind::Tasks));
	assert_eq!(look(&env, &mut position, &stream).await, []);
}
