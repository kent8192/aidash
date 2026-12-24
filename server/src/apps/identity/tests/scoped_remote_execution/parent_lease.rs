//! The active child and its admitting Run have different credentials and subjects.
use super::*;
use aidash_server::authorization::{
	Authorization,
	execution::testing::recheck_admitting_run,
	identity::{Actor, SubjectIdentity},
	models::AuthorizationDecision,
};
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::db::orm::Model;
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

async fn child(p: &Pair) -> SubjectIdentity {
	let mut policy = p.receiver_policy.clone();
	policy["subjects"]["child"] = json!({"kind":"user"});
	common::replace_policy(&p.b.store, "acme", policy).await;
	let token = common::issued_credential(&p.b.store, "acme", "child").await;
	let auth = Authorization {
		pool: p.b.store.pool.clone(),
	};
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		auth.authenticate(outside, token["token"].as_str().unwrap())
			.await
	})
	.await
	.unwrap() else {
		panic!("the child needs an independent credential")
	};
	identity
}

#[rstest::rstest]
#[tokio::test]
async fn borrowed_parent_rechecks_receiver_policy_and_audits_denial(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let child = child(&p).await;
	let parent = p.run().await;
	recheck_admitting_run(&p.b, &child, &parent, async || {})
		.await
		.unwrap();
	let auth = Authorization {
		pool: p.b.store.pool.clone(),
	};
	let current =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut policy = serde_json::to_value(&current.bundle).unwrap();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-parent-only","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["federation.execute"],"resources":{"kinds":["node"]}
	}));
	let result = recheck_admitting_run(&p.b, &child, &parent, async || {
		common::replace_policy(&p.b.store, "acme", policy).await;
	})
	.await;
	assert!(
		result.as_ref().is_err_and(|error| error.is_forbidden()),
		"{result:?}"
	);
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let decisions = AuthorizationDecision::objects()
		.filter(AuthorizationDecision::field_revision().eq(current.revision + 1))
		.filter(AuthorizationDecision::field_action().eq("federation.execute"))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(decisions.len(), 1);
	assert_eq!(decisions[0].subject, "alice");
	assert_eq!(decisions[0].decision.0["allowed"], false);
	assert_eq!(decisions[0].decision.0["reason"], "explicit_deny");
	common::replace_policy(
		&p.b.store,
		"acme",
		serde_json::to_value(current.bundle).unwrap(),
	)
	.await;
	recheck_admitting_run(&p.b, &child, &parent, async || {})
		.await
		.unwrap();
	p.close().await;
}

#[rstest::rstest]
#[case::mapping(true)]
#[case::credential(false)]
#[tokio::test]
async fn borrowed_parent_rejects_a_withdrawal_after_home_describes_the_grant(
	#[case] mapping: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let child = child(&p).await;
	let parent = p.run().await;
	recheck_admitting_run(&p.b, &child, &parent, async || {})
		.await
		.unwrap();
	let auth = Authorization {
		pool: p.b.store.pool.clone(),
	};
	let credential: Uuid = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("credential_id"))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(parent.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(p.b.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let result = recheck_admitting_run(&p.b, &child, &parent, async || {
		if mapping {
			let (status, body) = common::set_peer_mapping(
				&p.b,
				"acme",
				"alice",
				json!({
					"node":aidash_domain::nodes::NodeName::derived("acme"),
					"source_node":node_of(&p.a),"source_subject":"alice","credential_id":credential,
					"enabled":false,"expected_revision":1
				}),
			)
			.await;
			assert_eq!(status, 200, "{body}");
		} else {
			aidash_server::database::test_root(async |outside| {
				auth.revoke_credential(outside, "acme", credential).await
			})
			.await
			.unwrap();
		}
	})
	.await;
	assert!(
		result.as_ref().is_err_and(|error| error.is_forbidden()),
		"{result:?}"
	);
	p.close().await;
}
