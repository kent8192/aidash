//! Exercise the application lifecycle against the durable plan and encrypted
//! version repositories. Only the external OAuth and inference endpoints are fake.
use super::*;
use aidash_domain::plan_connections::{self as domain, Scope};
use app::plan_connections::{
	self as plans, Authorization, ExchangeRequest, Issued, RefreshFailure, Repository,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct ProviderGrant {
	revoked: AtomicBool,
	/// Holds the answer to a refresh back until the test lets it arrive.
	gate: Option<Arc<Gate>>,
}

#[derive(Default)]
struct Gate {
	arrived: tokio::sync::Notify,
	answer: tokio::sync::Notify,
}

fn issue(n: u8) -> Issued {
	Issued {
		access_token: format!("access-{n}").into(),
		refresh_token: format!("refresh-{n}").into(),
		id_token: Some("id-token".into()),
		expires_in: 3600,
		scope: Some(domain::SCOPES.into()),
		earliest_refresh_at: None,
	}
}

#[async_trait]
impl Authorization for ProviderGrant {
	async fn exchange(&self, request: ExchangeRequest<'_>) -> app::Result<Issued> {
		assert_eq!(request.code, "code");
		assert_eq!(request.verifier.expose_secret(), "verifier");
		Ok(issue(1))
	}
	async fn verify_id_token(
		&self,
		id_token: &SecretString,
		client_id: &str,
		nonce: &str,
	) -> app::Result<String> {
		assert_eq!(id_token.expose_secret(), "id-token");
		assert_eq!(client_id, "client");
		assert_eq!(nonce, "nonce");
		Ok("account".into())
	}
	async fn refresh(
		&self,
		client_id: &str,
		token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		assert_eq!(client_id, "client");
		assert_eq!(token.expose_secret(), "refresh-1");
		if let Some(gate) = &self.gate {
			gate.arrived.notify_one();
			gate.answer.notified().await;
		}
		Ok(issue(2))
	}
	async fn revoke(&self, client_id: &str, token: &SecretString) -> app::Result<()> {
		assert_eq!(client_id, "client");
		if token.expose_secret() == "refresh-2" {
			self.revoked.store(true, Ordering::Release)
		}
		Ok(())
	}
	async fn models(&self, _: &SecretString) -> app::Result<Vec<domain::PlanModel>> {
		panic!("model discovery is separate from authorization")
	}
}

async fn connect(service: &plans::Service, outside: &mut OutsideTx, scope: Scope) {
	let verifier = SecretString::from("verifier");
	let redirect = domain::redirect_uri(domain::PASTE_PORT).unwrap();
	let pending = plans::Pending {
		scope,
		state: "state",
		verifier: &verifier,
		nonce: "nonce",
		redirect_uri: &redirect,
		saved_client: None,
	};
	let callback = domain::parse_callback(
		&format!("{redirect}?state=state&code=code&client_id=client"),
		&redirect,
	)
	.unwrap();
	assert_eq!(
		Box::pin(service.complete(outside, &scope, pending, &callback, "owner"))
			.await
			.unwrap(),
		plans::Outcome::Connected
	);
}

#[tokio::test]
async fn personal_plan_refresh_rotates_its_pin_and_disconnect_erases_the_grant() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let scope = Scope::of(&tenant, person).unwrap();
		let provider = Arc::new(ProviderGrant::default());
		let mut service = plan::service(&store).unwrap();
		service.authorization = provider.clone();
		connect(&service, outside, scope).await;
		let first = store
			.read_snapshot(outside, &scope)
			.await
			.unwrap()
			.row
			.unwrap();
		let pin = first.pin();
		assert_eq!(
			Box::pin(service.bearer(outside, &scope, &pin))
				.await
				.unwrap()
				.expose_secret(),
			"access-1"
		);
		assert!(
			Box::pin(service.refresh_rejected(outside, &scope, &pin))
				.await
				.unwrap()
		);
		let next = store
			.read_snapshot(outside, &scope)
			.await
			.unwrap()
			.row
			.unwrap();
		assert_eq!(next.pin(), pin);
		assert_ne!(first.pinned_version, next.pinned_version);
		assert_eq!(next.revision, first.revision + 1);
		assert_eq!(
			Box::pin(service.bearer(outside, &scope, &pin))
				.await
				.unwrap()
				.expose_secret(),
			"access-2"
		);
		assert!(
			Box::pin(service.disconnect(outside, &scope, first.revision, "owner"))
				.await
				.is_err()
		);
		let ending = Box::pin(service.disconnect(outside, &scope, next.revision, "owner"))
			.await
			.unwrap();
		assert!(ending.revoked && provider.revoked.load(Ordering::Acquire));
		assert!(
			store
				.read_snapshot(outside, &scope)
				.await
				.unwrap()
				.row
				.is_none()
		);
		assert!(
			service
				.store
				.versions(outside, tenant.id, &first.secret_resource)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			service
				.store
				.add_version(
					outside,
					tenant.id,
					&first.secret_resource,
					&SecretString::from("late"),
				)
				.await
				.is_err()
		);
	})
	.await
}

/// Both run before every model call that a plan pays for, also while others change the Tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_plan_is_checked_without_waiting_for_the_tenant() {
	use crate::testing::{PATIENCE, rival, running};
	use app::ports::WorkspaceRepository;
	let (_db, store, _, person) = crate::testing::workspace().await;
	let (ws, auth, scope, pin) = test_root(async |outside| {
		let (tenant, workspace) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let scope = Scope::of(&tenant, person).unwrap();
		let mut service = plan::service(&store).unwrap();
		service.authorization = Arc::new(ProviderGrant::default());
		connect(&service, outside, scope).await;
		let auth = running(&store, outside, workspace.id, person).await;
		// The first turn pins the plan.
		let first = Box::pin(plan::plan_access(&store, outside, auth))
			.await
			.unwrap();
		(workspace.id, auth, scope, first.pin)
	})
	.await;

	let rival = rival(&store, ws).await;
	let (again, checked) = test_root(async |outside| {
		let again = Box::pin(plan::plan_access(&store, outside, auth));
		let again = tokio::time::timeout(PATIENCE, again).await;
		let checked = store.check_run(outside, &scope, auth, &pin);
		(again, tokio::time::timeout(PATIENCE, checked).await)
	})
	.await;
	rival.rollback().await.unwrap();
	let again = again.expect("waited for the lock of the Tenant").unwrap();
	assert_eq!(again.pin, pin);
	checked.expect("waited for the lock of the Tenant").unwrap();

	test_root(async |outside| {
		let pinned = store
			.transact(outside, ws, |state, _| {
				let contexts = &mut state.task_mut(auth.task_id)?.contexts;
				let context = contexts.get_mut(&auth.run_id).unwrap();
				Ok(std::mem::replace(
					&mut context["personal_plan"],
					json!(Uuid::new_v4()),
				))
			})
			.await
			.unwrap();
		assert_eq!(pinned, json!(pin.connection));
		// A Run never goes on with another account than the one it began with.
		assert!(
			Box::pin(plan::plan_access(&store, outside, auth))
				.await
				.is_err()
		);
	})
	.await;
}

/// Regression: a refresh stored its pair after another caller had given it up. Only a visit to the
/// Connections found that pair. A Run and the Configurator were asked to reconnect until then.
#[rstest::rstest]
#[case::a_run(true)]
#[case::the_configurator(false)]
#[tokio::test]
async fn the_first_call_finds_the_pair_that_a_given_up_refresh_stored(#[case] is_run: bool) {
	use crate::models::PlanConnections;
	let (_db, store, _, person) = crate::testing::workspace().await;
	let gate = Arc::new(Gate::default());
	let mut service = plan::service(&store).unwrap();
	service.authorization = Arc::new(ProviderGrant {
		gate: Some(gate.clone()),
		..Default::default()
	});
	test_root(async |outside| {
		let (tenant, workspace) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let scope = Scope::of(&tenant, person).unwrap();
		connect(&service, outside, scope).await;
		let auth = crate::testing::running(&store, outside, workspace.id, person).await;
		let row = async |outside: &mut OutsideTx| {
			let snapshot = store.read_snapshot(outside, &scope).await.unwrap();
			snapshot.row.unwrap()
		};
		let access = async |outside: &mut OutsideTx| {
			if is_run {
				Box::pin(plan::plan_access(&store, outside, auth)).await
			} else {
				Box::pin(plan::configurator_plan(&store, outside, tenant.id, person)).await
			}
		};
		let before = row(outside).await;

		let refresh = tokio::spawn({
			let (service, pin) = (service.clone(), before.pin());
			async move {
				test_root(async |outside| {
					Box::pin(service.refresh_rejected(outside, &scope, &pin)).await
				})
				.await
			}
		});
		gate.arrived.notified().await;
		store
			.in_tenant(outside, tenant.id, async |tx| {
				let mut held = PlanConnections::rows(tx, tenant.id.get())
					.await?
					.pop()
					.unwrap();
				held.claim_state["refresh_lease_until"] =
					json!(Utc::now() - chrono::Duration::minutes(1));
				held.put(tx).await
			})
			.await
			.unwrap();
		let status = Box::pin(service.status(outside, &scope)).await.unwrap();
		assert_eq!(status.unwrap().state, domain::State::NeedsReconnection);
		// Nothing is stored yet, so there is nothing to find.
		assert!(matches!(
			access(outside).await.map(drop),
			Err(app::Error::Plan(domain::Failure::NeedsReconnection))
		));
		gate.answer.notify_one();
		assert!(refresh.await.unwrap().is_err());
		assert_eq!(
			row(outside).await.state,
			domain::State::NeedsReconnection,
			"the refresh itself no longer decides"
		);

		let plan = access(outside).await.unwrap();
		assert_eq!(plan.pin, before.pin());
		let found = row(outside).await;
		assert_eq!(found.state, domain::State::Active);
		assert_ne!(found.pinned_version, before.pinned_version);
		let bearer = Box::pin(plan.service.bearer(outside, &scope, &plan.pin)).await;
		assert_eq!(bearer.unwrap().expose_secret(), "access-2");
	})
	.await;
}
