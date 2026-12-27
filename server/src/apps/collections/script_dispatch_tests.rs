//! Who may send and who may end a Script tool call when two workers hold it
//! (#1657 d18): one ending stands, and an ended call is never sent. The same
//! goes for two repeats of a keyed request.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::repository::request_keys::{self, Claim, RequestKey};
use super::tests::{TestEnv, full_policy};
use crate::apps::execution::repositories::tools::script::settlement;
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::registry::repositories::script_tools::{
	Dispatch, Ending, InvocationStatus, NewInvocation, get_invocation, mark_dispatched,
	start_invocation,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::tool::script::ScriptReplay;
use chrono::Utc;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const TENANT: &str = "acme";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
	/// A worker sends the command.
	Send,
	/// A worker finds that the call may not start.
	Refuse,
	/// The Run ends, or the Runner says how the command ended.
	End,
}

#[rstest]
#[case::sent_twice(&[Step::Send, Step::Send], InvocationStatus::Running, &["first", "repeated"])]
#[case::refused_after_another_sent(&[Step::Send, Step::Refuse], InvocationStatus::Running, &["first", "kept"])]
#[case::sent_after_a_refusal(&[Step::Refuse, Step::Send], InvocationStatus::Refused, &["ended", "over"])]
#[case::sent_after_the_run_ended(&[Step::End, Step::Send], InvocationStatus::Cancelled, &["ended", "over"])]
#[case::refused_after_the_run_ended(&[Step::End, Step::Refuse], InvocationStatus::Cancelled, &["ended", "kept"])]
#[tokio::test]
async fn one_worker_decides_what_becomes_of_a_call(
	#[from(database)] database: DatabaseFuture,
	#[case] steps: &[Step],
	#[case] status: InvocationStatus,
	#[case] expected: &[&str],
) {
	let env = TestEnv::new(database.await).await;
	let (node, _) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let pool = &env.federation.store.pool;
	let id = Uuid::now_v7();
	let input = json!({});
	pool.scoped(&scope, async |tx| {
		start_invocation(
			&mut **tx,
			NewInvocation {
				id,
				tenant: TENANT,
				node: &node,
				tool_id: "report",
				tool_version: "1.0.0",
				run_id: None,
				task_id: None,
				duty_id: None,
				caller_kind: "browser_session",
				caller_subject: "alice",
				parent_invocation_id: None,
				input: &input,
				idempotency_key: None,
				replay: ScriptReplay::Unsafe,
				started_at: Utc::now(),
			},
		)
		.await
	})
	.await
	.unwrap();
	let mut seen = vec![];
	for step in steps {
		seen.push(
			pool.scoped(&scope, async |tx| {
				let tx = &mut **tx;
				Ok(match step {
					Step::Send => match mark_dispatched(tx, TENANT, id, Utc::now()).await? {
						Dispatch::First => "first",
						Dispatch::Repeated => "repeated",
						Dispatch::Ended(record) => {
							assert_eq!(record.status, status);
							"over"
						}
					},
					Step::Refuse => {
						match settlement::refuse_unsent(tx, TENANT, id, "gone").await? {
							Some(_) => "ended",
							None => "kept",
						}
					}
					Step::End => {
						let ending = Ending::without_output(InvocationStatus::Cancelled, None);
						match settlement::end(tx, TENANT, id, ending).await? {
							Some(_) => "ended",
							None => "kept",
						}
					}
				})
			})
			.await
			.unwrap(),
		);
	}
	assert_eq!(seen, expected);
	let stored = pool
		.scoped(&scope, async |tx| {
			get_invocation(&mut **tx, TENANT, id).await
		})
		.await
		.unwrap()
		.unwrap();
	assert_eq!(stored.status, status);
	// An ended call was never sent, so nobody waits for the Runner about it.
	assert_eq!(stored.dispatched_at.is_some(), steps[0] == Step::Send);
}

/// Two repeats of a model question whose first attempt ended without an answer
/// both find it over. Only one of them may ask again.
#[rstest]
#[tokio::test]
async fn a_repeat_waits_for_an_earlier_repeat_of_the_same_request(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, _) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let pool = &env.federation.store.pool;
	let key = RequestKey {
		id: Uuid::now_v7(),
		digest: "asked".into(),
	};
	let claim_and_keep = async |attempt: &str, held: std::time::Duration| {
		pool.scoped(&scope, async |tx| {
			let tx = &mut **tx;
			let claim = request_keys::claim(tx, TENANT, &node, &key).await?;
			tokio::time::sleep(held).await;
			request_keys::keep(tx, TENANT, key.id, json!(attempt)).await?;
			Ok(claim)
		})
		.await
		.unwrap()
	};
	let none = std::time::Duration::ZERO;
	assert_eq!(claim_and_keep("first", none).await, Claim::New);
	let held = std::time::Duration::from_millis(500);
	let (one, two) = tokio::join!(claim_and_keep("a", held), claim_and_keep("b", held));
	let first = || Claim::Repeated(Some(json!("first")));
	let after = |attempt: &str| Claim::Repeated(Some(json!(attempt)));
	assert!(
		(one == first() && two == after("a")) || (two == first() && one == after("b")),
		"{one:?} {two:?}"
	);
}
