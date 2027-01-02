//! A plan whose provider refuses, does not answer or ends the grant, on the durable journal and the
//! encrypted versions. Only the endpoints of the provider are fake.
use super::*;
use aidash_domain::plan_connections::{self as domain, Failure, Scope, State};
use app::plan_connections::{
	self as plans, Authorization, ExchangeRequest, Issued, RefreshFailure, Repository,
};
use std::sync::Mutex;

/// Every sign-in authenticates `account`. The next refresh answers what was planned.
struct Openai {
	account: Mutex<String>,
	issued: Mutex<u8>,
	refresh: Mutex<Option<RefreshFailure>>,
	revoked: Mutex<Vec<String>>,
}

#[async_trait]
impl Authorization for Openai {
	async fn exchange(&self, request: ExchangeRequest<'_>) -> app::Result<Issued> {
		assert_eq!(request.client_id, "client");
		let mut issued = self.issued.lock().unwrap();
		*issued += 1;
		Ok(Issued {
			access_token: format!("access-{issued}").into(),
			refresh_token: format!("refresh-{issued}").into(),
			id_token: Some("id-token".into()),
			expires_in: 3600,
			scope: None,
			earliest_refresh_at: None,
		})
	}
	async fn verify_id_token(&self, _: &SecretString, _: &str, _: &str) -> app::Result<String> {
		Ok(self.account.lock().unwrap().clone())
	}
	async fn refresh(
		&self,
		_: &str,
		_: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		Err(self
			.refresh
			.lock()
			.unwrap()
			.take()
			.expect("a planned answer"))
	}
	async fn revoke(&self, client_id: &str, token: &SecretString) -> app::Result<()> {
		assert_eq!(client_id, "client");
		let token = token.expose_secret().to_owned();
		self.revoked.lock().unwrap().push(token);
		Ok(())
	}
	async fn models(&self, _: &SecretString) -> app::Result<Vec<domain::PlanModel>> {
		panic!("nobody asks for models here")
	}
}

fn faked(store: &Store) -> (plans::Service, Arc<Openai>) {
	let openai = Arc::new(Openai {
		account: Mutex::new("account".into()),
		issued: Mutex::new(0),
		refresh: Mutex::new(None),
		revoked: Mutex::new(Vec::new()),
	});
	let mut service = plan::service(store).unwrap();
	service.authorization = openai.clone();
	(service, openai)
}

/// Sign in, with the client that the plan has already if it has one.
async fn sign_in(
	service: &plans::Service,
	outside: &mut OutsideTx,
	scope: &Scope,
) -> app::Result<plans::Outcome> {
	let saved = service.check(outside, scope).await?;
	let verifier = SecretString::from("verifier");
	let redirect = domain::redirect_uri(domain::PASTE_PORT)?;
	let pending = plans::Pending {
		scope: *scope,
		state: "state",
		verifier: &verifier,
		nonce: "nonce",
		redirect_uri: &redirect,
		saved_client: saved.as_deref(),
	};
	let callback = domain::parse_callback(
		&format!("{redirect}?state=state&code=code&client_id=client"),
		&redirect,
	)?;
	Box::pin(service.complete(outside, scope, pending, &callback, "owner")).await
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_grant_only_if_its_token_was_not_spent() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let scope = Scope::of(&tenant, person).unwrap();
		let offline = || app::Error::Unavailable("offline".into());
		for (failure, state, confirmed) in [
			(RefreshFailure::Unavailable(offline()), State::Active, true),
			(RefreshFailure::Terminal, State::NeedsReconnection, false),
			(
				RefreshFailure::Ambiguous(offline()),
				State::NeedsReconnection,
				false,
			),
		] {
			let (service, openai) = faked(&store);
			let connected = sign_in(&service, outside, &scope).await.unwrap();
			assert_eq!(connected, plans::Outcome::Connected);
			let row = store.read_snapshot(outside, &scope).await.unwrap().row;
			let pin = row.unwrap().pin();
			*openai.refresh.lock().unwrap() = Some(failure);
			assert!(
				Box::pin(service.refresh_rejected(outside, &scope, &pin))
					.await
					.is_err()
			);

			let status = Box::pin(service.status(outside, &scope)).await.unwrap();
			let status = status.unwrap();
			assert_eq!(status.state, state);
			let bearer = Box::pin(service.bearer(outside, &scope, &pin)).await;
			match state {
				State::Active => assert_eq!(bearer.unwrap().expose_secret(), "access-1"),
				_ => assert!(matches!(
					bearer,
					Err(app::Error::Plan(Failure::NeedsReconnection))
				)),
			}
			// Whoever disconnects is told whether the provider confirmed the end of every grant.
			let ended =
				Box::pin(service.disconnect(outside, &scope, status.revision, "owner")).await;
			assert_eq!(ended.unwrap().revoked, confirmed);
			assert!(service.check(outside, &scope).await.unwrap().is_none());
		}
	})
	.await;
}

#[tokio::test]
async fn a_reconnection_serves_the_same_account_again_and_no_other_one() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let scope = Scope::of(&tenant, person).unwrap();
		let (service, openai) = faked(&store);
		sign_in(&service, outside, &scope).await.unwrap();
		let first = store
			.read_snapshot(outside, &scope)
			.await
			.unwrap()
			.row
			.unwrap();
		let pin = first.pin();
		Box::pin(service.mark_ineligible(outside, &scope, &pin))
			.await
			.unwrap();
		assert!(matches!(
			Box::pin(service.bearer(outside, &scope, &pin)).await,
			Err(app::Error::Plan(Failure::Ineligible))
		));

		*openai.account.lock().unwrap() = "another account".into();
		assert!(matches!(
			sign_in(&service, outside, &scope).await,
			Err(app::Error::Conflict(_))
		));
		assert_eq!(
			*openai.revoked.lock().unwrap(),
			["refresh-2"],
			"a grant that is not kept does not stay live"
		);
		*openai.account.lock().unwrap() = "account".into();
		assert_eq!(
			sign_in(&service, outside, &scope).await.unwrap(),
			plans::Outcome::Reconnected
		);
		assert_eq!(
			Box::pin(service.bearer(outside, &scope, &pin))
				.await
				.unwrap()
				.expose_secret(),
			"access-3",
			"the pin of a Run outlives the reconnection"
		);
		let versions = service
			.store
			.versions(outside, tenant.id, &first.secret_resource)
			.await
			.unwrap();
		assert_eq!(versions.len(), 1, "the former tokens are gone");
	})
	.await;
}

/// The row of a plan names its resource, so what was deleted may never hold a grant again.
#[tokio::test]
async fn the_vault_deletes_versions_for_good_and_a_replaced_secret_not_at_all() {
	let (_db, store, ws, _) = crate::testing::workspace().await;
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		let service = plan::service(&store).unwrap();
		let (vault, reader) = (service.store, service.reader);
		let id = Uuid::now_v7();
		let resource = vault.plan_resource(id);
		vault.delete(outside, tenant, &resource).await.unwrap();
		// A retried registration finds its resource there already.
		for _ in 0..2 {
			vault.create_plan(outside, tenant, id).await.unwrap();
		}
		let mut versions = Vec::new();
		for value in ["first", "second"] {
			let value = SecretString::from(value);
			let added = vault.add_version(outside, tenant, &resource, &value).await;
			versions.push(added.unwrap());
		}
		assert_eq!(
			vault.versions(outside, tenant, &resource).await.unwrap(),
			versions
		);
		// A second deletion of the same version finds nothing to do.
		for _ in 0..2 {
			vault.destroy(outside, tenant, &versions[0]).await.unwrap();
		}
		assert!(matches!(
			reader.read(outside, tenant, &resource, &versions[0]).await,
			Err(app::Error::Invalid(_))
		));
		let second = reader.read(outside, tenant, &resource, &versions[1]).await;
		assert_eq!(second.unwrap().expose_secret(), "second");
		let foreign = vault.plan_resource(Uuid::now_v7());
		assert!(
			reader
				.read(outside, tenant, &foreign, &versions[1])
				.await
				.is_err(),
			"a version belongs to its own resource"
		);
		assert!(matches!(
			vault.delete_emptied(outside, tenant, &resource).await,
			Err(app::Error::Conflict(_))
		));
		vault.delete(outside, tenant, &resource).await.unwrap();
		assert!(
			vault
				.versions(outside, tenant, &resource)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(matches!(
			vault.create_plan(outside, tenant, id).await,
			Err(app::Error::Conflict(_))
		));
	})
	.await;
}
