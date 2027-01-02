//! What a Service, or a Store without the namespace asked for, refuses, and
//! what a write that did not finish leaves behind.
use super::*;

/// Store a pasted key, as only a Self-hosted Deployment does.
async fn paste(s: &Service, provider: Provider, target: Target) -> Result<Validated> {
	OutsideTx::test_root(async |outside| {
		s.supply(
			outside,
			ALPHA,
			provider,
			target,
			"pasted-provider-key-1234".into(),
			KeyOrigin::Pasted,
			owner(ALPHA),
		)
		.await
	})
	.await
}
async fn reconcile(s: &Service) -> Result<usize> {
	OutsideTx::test_root(async |outside| s.reconcile(outside, ALPHA).await).await
}
fn pasting() -> (Service, Repo, FakeStore) {
	let (mut s, repo, store) = service();
	s.supplied_keys = true;
	(s, repo, store)
}

#[tokio::test]
async fn a_store_refuses_the_secrets_that_it_has_no_place_for() {
	let store = FakeStore::default();
	let id = Uuid::now_v7();
	OutsideTx::test_root(async |outside| {
		assert!(matches!(
			store.create_oauth_client(outside, ALPHA, id).await,
			Err(Error::OAuthClientSecretsUnavailable)
		));
		assert!(matches!(
			store.create_connection(outside, ALPHA, id).await,
			Err(Error::ConnectionStoreUnavailable)
		));
		assert!(matches!(
			store.create_plan(outside, ALPHA, id).await,
			Err(Error::Invalid(_))
		));
		assert!(matches!(
			store.create_secret(outside, ALPHA, id).await,
			Err(Error::Invalid(_))
		));
	})
	.await;
	assert!(!store.supports_oauth_client_secrets());
	assert!(!store.seals_secret_hosts());
	assert!(store.state.lock().await.is_empty());
	// One id never names the same resource for two purposes.
	let resources = std::collections::BTreeSet::from([
		store.resource(id),
		store.oauth_client_resource(id),
		store.connection_resource(id),
		store.plan_resource(id),
		store.secret_resource(id),
	]);
	assert_eq!(resources.len(), 5);
}

/// Somebody else wrote the version after the cleanup had destroyed the others.
#[tokio::test]
async fn a_resource_that_holds_a_version_is_not_deleted_as_emptied() {
	let store = FakeStore::default();
	let id = Uuid::now_v7();
	let resource = store.resource(id);
	let value = SecretString::from("a-value-of-a-secret");
	OutsideTx::test_root(async |outside| {
		store.create(outside, ALPHA, id).await.unwrap();
		let hosts = ["api.example".to_owned()];
		let version = store
			.add_secret_version(outside, ALPHA, &resource, &hosts, &value)
			.await
			.unwrap();
		assert!(matches!(
			store.delete_emptied(outside, ALPHA, &resource).await,
			Err(Error::Conflict(_))
		));
		let (kept, state) = store.state.lock().await[&resource][&version].clone();
		assert_eq!(
			(kept.expose_secret(), state),
			(value.expose_secret(), "enabled")
		);

		let emptied = Uuid::now_v7();
		store.create(outside, ALPHA, emptied).await.unwrap();
		let emptied = store.resource(emptied);
		store
			.delete_emptied(outside, ALPHA, &emptied)
			.await
			.unwrap();
		assert!(!store.state.lock().await.contains_key(&emptied));
	})
	.await;
}

/// A master key is trusted only after the check that is stored for its own id.
#[tokio::test]
async fn a_key_check_of_another_key_proves_nothing() {
	struct Stored(KeyCheck);
	#[async_trait]
	impl KeyCheckRepository for Stored {
		async fn register_or_load(&self, _: &mut OutsideTx, _: KeyCheck) -> Result<KeyCheck> {
			Ok(self.0.clone())
		}
		async fn registered(&self, _: &mut OutsideTx) -> Result<Vec<KeyCheck>> {
			Ok(vec![self.0.clone()])
		}
	}
	let check = |id: &str, ciphertext: &[u8]| KeyCheck {
		key_id: id.into(),
		check_nonce: [7; 12],
		check_ciphertext: ciphertext.into(),
		created_at: Utc::now(),
	};
	for (candidate, stored) in [
		(check("", &[9]), check("", &[9])),
		(check("key", &[]), check("key", &[9])),
		(check("key", &[9]), check("other", &[9])),
		(check("key", &[9]), check("key", &[])),
	] {
		let result = OutsideTx::test_root(async |outside| {
			register_key(outside, &Stored(stored), candidate, |_, _, _| {
				panic!("nothing is there to decrypt")
			})
			.await
		})
		.await;
		assert!(matches!(result, Err(Error::Invalid(_))));
	}
}

#[tokio::test]
async fn a_credential_serves_the_provider_that_it_was_made_for() {
	let (mut s, repo, store, exchange) = authorizing(&[("code", "sk-or-v1-issued-key")]);
	s.supplied_keys = true;
	let made = create(&s, ALPHA).await.provider_credential;
	let target = Target::Reconnect {
		id: made.id,
		expected_revision: made.revision,
	};
	assert!(matches!(
		paste(&s, Provider::Anthropic, target).await,
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		s.bind(ALPHA, Provider::Anthropic, made.id, 0, owner(ALPHA))
			.await,
		Err(Error::Invalid(_))
	));
	let failure = OutsideTx::test_root(async |outside| {
		s.authorize(
			outside,
			ALPHA,
			Provider::Anthropic,
			target,
			"code",
			&"fixture-verifier".into(),
			owner(ALPHA),
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(matches!(failure.error, Error::Invalid(_)));
	// The provider has issued no key that somebody would have to delete there.
	assert_eq!(failure.key_settings_url, None);
	assert_eq!(exchange.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	let data = repo.0.lock().await;
	assert_eq!(data.rows[&made.id].revision, made.revision);
	assert!(data.bindings.is_empty());
	assert_eq!(store.state.lock().await[&store.resource(made.id)].len(), 1);
}

#[tokio::test]
async fn a_new_credential_needs_an_id_that_sorts_by_time() {
	let (s, repo, store) = pasting();
	let id = Uuid::new_v4();
	assert!(matches!(
		paste(&s, Provider::Openrouter, Target::Connect { id }).await,
		Err(Error::Invalid(_))
	));
	assert!(repo.0.lock().await.rows.is_empty());
	assert!(store.state.lock().await.is_empty());
}

/// A row that names something else than what was asked for is never acted on.
#[tokio::test]
async fn a_row_of_another_credential_is_refused() {
	let (s, repo, store) = service();
	let made = create(&s, ALPHA).await.provider_credential;
	let asked = Uuid::now_v7();
	{
		let mut data = repo.0.lock().await;
		let row = data.rows[&made.id].clone();
		data.rows.insert(asked, row);
	}
	let result = OutsideTx::test_root(async |outside| {
		s.delete(outside, ALPHA, asked, made.revision, owner(ALPHA))
			.await
	})
	.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope
		))
	));
	assert_eq!(repo.0.lock().await.rows[&made.id].state, State::Active);
	assert_eq!(store.state.lock().await[&store.resource(made.id)].len(), 1);
}

/// Reconciliation gave the pending row up while the key was still on its way.
#[tokio::test]
async fn a_creation_that_expired_meanwhile_leaves_no_key() {
	struct Slow(Repo);
	#[async_trait]
	impl KeyValidator for Slow {
		async fn validate(&self, _: Provider, _: &SecretString) -> Result<Validation> {
			for row in self.0.0.lock().await.rows.values_mut() {
				row.state = State::Deleted;
				row.revision += 1;
			}
			Ok(Validation { warnings: vec![] })
		}
	}
	let (mut s, repo, store) = pasting();
	s.validator = Arc::new(Slow(repo.clone()));
	let id = Uuid::now_v7();
	assert!(matches!(
		paste(&s, Provider::Openrouter, Target::Connect { id }).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(repo.0.lock().await.rows[&id].state, State::Deleted);
	assert!(store.state.lock().await.is_empty());
}

#[tokio::test]
async fn a_creation_that_was_not_recorded_leaves_no_key() {
	let (s, repo, store) = pasting();
	repo.0.lock().await.commit_failure = true;
	let id = Uuid::now_v7();
	assert!(matches!(
		paste(&s, Provider::Openrouter, Target::Connect { id }).await,
		Err(Error::Internal(_))
	));
	assert!(store.state.lock().await.is_empty());
	repo.0.lock().await.commit_failure = false;
	// Nobody can tell a young pending row from a creation that is under way.
	assert_eq!(reconcile(&s).await.unwrap(), 0);
	assert_eq!(repo.0.lock().await.rows[&id].state, State::Pending);
	let deletes = async || {
		let revision = repo.0.lock().await.rows[&id].revision;
		OutsideTx::test_root(async |outside| {
			s.delete(outside, ALPHA, id, revision, owner(ALPHA)).await
		})
		.await
	};
	assert!(matches!(deletes().await, Err(Error::Conflict(_))));
	repo.0.lock().await.rows.get_mut(&id).unwrap().created_at -= Duration::minutes(5);
	assert_eq!(reconcile(&s).await.unwrap(), 1);
	assert_eq!(repo.0.lock().await.rows[&id].state, State::Deleted);
	assert!(matches!(deletes().await, Err(Error::Conflict(_))));
}

#[tokio::test]
async fn a_creation_whose_commit_lost_its_answer_keeps_its_key() {
	let (s, repo, store) = pasting();
	repo.0.lock().await.lost_answer = true;
	let id = Uuid::now_v7();
	assert!(matches!(
		paste(&s, Provider::Openrouter, Target::Connect { id }).await,
		Err(Error::TemporaryDatabase(_))
	));
	let row = repo.0.lock().await.rows[&id].clone();
	let version = row.require_active().unwrap();
	assert_eq!(
		store.state.lock().await[&row.secret_resource][version].1,
		"enabled"
	);
}

/// The holder of the claim may still need what looks left behind.
#[tokio::test]
async fn reconciliation_leaves_a_claimed_credential_alone() {
	let (s, repo, store) = service();
	let row = create(&s, ALPHA).await.provider_credential;
	let resource = store.resource(row.id);
	let unpinned = OutsideTx::test_root(async |outside| {
		store
			.add_version(outside, ALPHA, &resource, &"the-key-under-way".into())
			.await
	})
	.await
	.unwrap();
	repo.0.lock().await.claim_busy = true;
	assert_eq!(reconcile(&s).await.unwrap(), 0);
	assert_eq!(store.state.lock().await[&resource][&unpinned].1, "enabled");
	repo.0.lock().await.claim_busy = false;
	assert_eq!(reconcile(&s).await.unwrap(), 0);
	assert_eq!(
		store.state.lock().await[&resource][&unpinned].1,
		"destroyed"
	);
}

#[tokio::test]
async fn a_purge_ends_more_credentials_than_one_page_holds() {
	let (s, repo, _) = service();
	let id = create(&s, ALPHA).await.provider_credential.id;
	{
		let mut data = repo.0.lock().await;
		let mut row = data.rows[&id].clone();
		row.state = State::Revoked;
		row.pinned_version = None;
		for _ in 0..PURGE_PAGE_SIZE {
			row.id = Uuid::now_v7();
			data.rows.insert(row.id, row.clone());
		}
	}
	OutsideTx::test_root(async |outside| s.purge_tenant(outside, ALPHA, owner(ALPHA)).await)
		.await
		.unwrap();
	let data = repo.0.lock().await;
	assert_eq!(data.rows.len(), PURGE_PAGE_SIZE + 1);
	assert!(data.rows.values().all(|row| row.state == State::Deleted));
}
