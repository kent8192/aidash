use super::*;
use crate::{
	database::{test_database::pool_of, test_root},
	testing::{connect, in_tenant, tenant_of, workspace},
};
use aidash_application::registry::{ConnectionState, INFERENCE};
use chrono::TimeDelta;
use uuid::Uuid;

/// A provider that answers every call with this status.
struct Refuses(u16);

#[async_trait]
impl ModelProvider for Refuses {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		_: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		Err(Error::ProviderRejected {
			status: self.0,
			reason: "upstream rejected the request".into(),
		})
	}
}

/// Without this a Run goes on asking with a key that nobody knows, and no person hears of it.
#[rstest::rstest]
#[case::the_key(401, 0, ConnectionState::NeedsReconnection)]
#[case::the_model(404, 0, ConnectionState::Active)]
#[case::a_key_that_was_replaced_meanwhile(401, 1, ConnectionState::Active)]
#[tokio::test]
async fn a_key_that_a_provider_refuses_is_not_sent_again(
	#[case] status: u16,
	#[case] seconds_before_the_key: i64,
	#[case] state: ConnectionState,
) {
	let (database, store, ws, _) = workspace().await;
	let mut worker = store.clone();
	worker.pool = pool_of(&database, "aidash_worker", 2).await;
	test_root(async |outside| {
		let connection = ConnectionId::from(Uuid::new_v4());
		connect(
			&store,
			outside,
			ws,
			connection,
			"api.anthropic.com",
			INFERENCE,
		)
		.await;
		let key_given_at = in_tenant(&store, outside, ws, move |tenant, _| {
			Ok(tenant.registry.connection(connection)?.updated_at)
		})
		.await;
		let watch = KeyWatch {
			tenant: tenant_of(&store, outside, ws).await,
			store: worker.clone(),
			connection,
			bound_at: key_given_at - TimeDelta::seconds(seconds_before_the_key),
			provider: Arc::new(Refuses(status)),
		};
		let answer = watch
			.infer_attempt(
				outside,
				ModelRequest::default(),
				&NoProgress,
				&mut PlanRetry::default(),
			)
			.await;
		assert!(
			matches!(answer, Err(Error::ProviderRejected { status: told, .. }) if told == status)
		);
		let now = in_tenant(&store, outside, ws, move |tenant, _| {
			Ok(tenant.registry.connection(connection)?.state)
		})
		.await;
		assert_eq!(now, state);
	})
	.await;
	worker.pool.close().await;
}

/// Every model call asks this right before it leaves, also while others change the Tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_call_is_checked_without_waiting_for_the_tenant() {
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::budgets::{NewReservation, Purpose};
	let (_database, store, ws, person) = workspace().await;
	let attempt = AttemptId::from(Uuid::new_v4());
	let route = InferenceRoute {
		model: "Local".into(),
		connection_id: None,
	};
	let (context, endpoint) = test_root(async |outside| {
		let auth = crate::testing::running(&store, outside, ws, person).await;
		let (tenant, model) = store
			.transact(outside, ws, |state, now| {
				let new = NewReservation {
					attempt_id: attempt,
					tenant_id: state.tenant.id,
					authority: auth,
					purpose: Purpose::Participant,
					request_digest: aidash_domain::registry::digest(&serde_json::json!({})),
					payment: route.payment(),
				};
				state.reserve_inference(new, route.clone(), now)?;
				let run = state.admit(auth, now)?;
				Ok((state.tenant.id, model(state, run)?.definition.clone()))
			})
			.await
			.unwrap();
		let context = aidash_integrations::inference::run_context(
			tenant,
			auth,
			attempt,
			None,
			Default::default(),
			&model.model_id,
		)
		.unwrap();
		(context, model.endpoint)
	})
	.await;
	let origin = reqwest::Url::parse(&endpoint)
		.unwrap()
		.origin()
		.ascii_serialization();
	let policy = AccessPolicy {
		store: store.clone(),
		route,
		keyless: KeylessAccess::permitting(PermittedOrigins::parse([&origin]).unwrap()),
	};
	let rival = crate::testing::rival(&store, ws).await;
	test_root(async |outside| {
		let checked = policy.check(outside, &context, &endpoint, &Source::Keyless);
		tokio::time::timeout(crate::testing::PATIENCE, checked).await
	})
	.await
	.expect("waited for the lock of the Tenant")
	.unwrap();
	rival.rollback().await.unwrap();
}
