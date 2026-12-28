use super::*;
use crate::apps::marketplace::repositories::announcements::{self, Ticket};
use crate::{Result, authorization::access::Access, store::Store};
use aidash_application::{
	marketplace::publication::Shared,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use std::collections::BTreeSet;

pub(super) async fn detail(access: &mut Access, key: &str, node: &str) -> Result<Detail> {
	aidash_application::marketplace::distribution::detail(
		&mut crate::bootstrap::marketplace_distribution_scope(access),
		key,
		node,
	)
	.await
	.map_err(Into::into)
}

pub(super) fn command(
	input: &Publish,
) -> aidash_application::marketplace::publication::PublishCommand {
	aidash_application::marketplace::publication::PublishCommand {
		source: input.source.clone(),
		package_id: input.package_id.clone(),
		author: input.author.clone(),
		permissions: input.permissions.clone(),
		dependencies: input.dependencies.clone(),
		document_digest: input.document_digest.clone(),
		idempotency_key: input.idempotency_key,
	}
}

pub(super) async fn publish(store: &Store, access: &mut Access, input: &Publish) -> Result<Value> {
	aidash_application::marketplace::publication::publish(
		&mut crate::bootstrap::marketplace_publication_scope(store, access),
		&crate::bootstrap::registry_validation_for(store),
		&command(input),
		store.deployment.as_str(),
	)
	.await
	.map_err(Into::into)
}
pub(super) async fn share(
	store: &Store,
	access: &mut Access,
	key: &str,
	redistributor: Option<&str>,
	input: AudienceInput,
) -> Result<Shared> {
	aidash_application::marketplace::publication::share(
		&mut crate::bootstrap::marketplace_publication_scope(store, access),
		key,
		redistributor,
		aidash_application::marketplace::publication::AudienceChange {
			expected_revision: input.expected_revision,
			tenants: input.tenants,
		},
	)
	.await
	.map_err(Into::into)
}

/// Keep the publisher's audience, its own event and the obligation to
/// notify other Tenants in the same authorization transaction.
pub(super) async fn prepare(
	access: &mut Access,
	package: &str,
	shared: Shared,
) -> Result<(aidash_domain::marketplace::Audience, Option<Ticket>)> {
	let ticket = announcements::stage(
		&mut access.tx,
		&access.identity.tenant,
		package,
		shared.audience.revision,
		shared.announcements,
	)
	.await?;
	Ok((shared.audience, ticket))
}

/// Deliver a specific revision after handoff or resume one outstanding
/// revision. Never replay the publisher's operation. If COMMIT went through,
/// its request disappeared together with publication of all eligible copies.
pub(crate) async fn deliver(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	ticket: &Ticket,
) -> Result<bool> {
	attempt(outside, store, Some(ticket), &mut None).await
}

async fn attempt(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	ticket: Option<&Ticket>,
	cursor: &mut Option<Ticket>,
) -> Result<bool> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::MarketplaceDistribution);
	store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			let Some((request, pending)) = announcements::take(tx, ticket, cursor).await? else {
				return Ok(false);
			};
			let announcements = pending.notices(&request.tenant);
			let named = announcements
				.iter()
				.flat_map(|a| a.tenants.iter().cloned())
				.collect::<BTreeSet<_>>();
			let recipients = crate::apps::identity::repositories::tenants::undeleted(
				tx,
				named.into_iter().collect(),
			)
			.await?;
			for announcement in &announcements {
				for tenant in announcement.tenants.intersection(&recipients) {
					crate::apps::execution::models::event_records::append_for_tenant(
						tx,
						tenant,
						announcement.kind,
						announcement.payload.clone(),
					)
					.await?;
				}
			}
			Ok(true)
		})
		.await
}

/// A caller can disappear after the audience commit. The API process already
/// has the Deployment permissions for the cross-Tenant continuation.
pub(crate) async fn resume_deliveries(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	use std::time::Duration;
	let mut failures = aidash_application::repeats::Repeats::new();
	let mut cursor = None;
	while !*stopping.borrow() {
		let in_pass = cursor.is_some();
		let delay = match attempt(outside, &store, None, &mut cursor).await {
			Ok(delivered) => {
				failures.recover("marketplace delivery");
				if delivered {
					Duration::from_millis(25)
				} else if in_pass {
					// Wrap before sleeping for a fully idle pass.
					Duration::from_millis(100)
				} else {
					Duration::from_secs(5)
				}
			}
			Err(error) if crate::apps::execution::models::event_records::yielded(&error) => {
				// The publication owner accounts for repeated contention.
				Duration::from_secs(1)
			}
			Err(error) => {
				failures.warn(
					"marketplace delivery",
					&error.repeat_key(),
					&error,
					"Marketplace delivery remains pending",
				);
				Duration::from_secs(5)
			}
		};
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		if tokio::time::timeout(delay, stopping.changed())
			.await
			.is_ok()
		{
			return Ok(());
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::fixture::PoolFixture as _;
	use reinhardt::core::validators::Validate as _;
	use rstest::rstest;
	use uuid::Uuid;

	use crate::apps::execution::test_database::{DatabaseFixture, database};

	#[rstest]
	#[tokio::test]
	async fn publication_retries_the_whole_marketplace_delivery_without_leaking_tenants(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::marketplace::{
			Audience,
			events::{DISTRIBUTION_CHANGED, PUBLISHED, audience_announcements},
		};
		let db = database.await;
		let a = db.tenant("alpha").await;
		let b = db.tenant("beta").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://marketplace-events").unwrap(),
		)
		.await
		.unwrap();
		let owner = db.tenant("publisher").await;
		let previous = Audience {
			revision: 0,
			tenants: BTreeSet::new(),
		};
		let next = Audience {
			revision: 1,
			tenants: ["beta", "unknown", "alpha", "publisher"]
				.map(String::from)
				.into(),
		};
		let mut tx = store.pool.begin_elsewhere(&owner).await.unwrap();
		let ticket = announcements::stage(
			&mut tx,
			"publisher",
			"package",
			1,
			audience_announcements("package", "publisher", &previous, &next),
		)
		.await
		.unwrap()
		.unwrap();
		assert!(
			!crate::database::test_root(
				async |outside| attempt(outside, &store, None, &mut None).await
			)
			.await
			.unwrap(),
			"uncommitted audience became visible"
		);
		tx.commit().await.unwrap();
		let mut tx = store.pool.begin(&owner).await.unwrap();
		let later = Audience {
			revision: 2,
			tenants: ["beta".to_owned()].into(),
		};
		let followup = announcements::stage(
			&mut tx,
			"publisher",
			"package",
			2,
			audience_announcements("package", "publisher", &next, &later),
		)
		.await
		.unwrap()
		.unwrap();
		tx.commit().await.unwrap();
		assert!(
			!crate::database::test_root(async |outside| deliver(outside, &store, &followup).await)
				.await
				.unwrap(),
			"revision 2 bypassed revision 1"
		);
		let mut holder = store
			.pool
			.begin_elsewhere(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::apps::execution::models::event_records::hold_sequence(&mut *holder).await;
		let failure = tokio::time::timeout(
			std::time::Duration::from_secs(3),
			crate::database::test_root(async |outside| deliver(outside, &store, &ticket).await),
		)
		.await
		.expect("delivery must yield")
		.unwrap_err();
		assert!(failure.has_database_code("55P03"), "{failure:?}");
		for scope in [&a, &b] {
			assert!(
				crate::database::test_root(async |outside| store
					.events(outside, scope, 0, None, 10)
					.await)
				.await
				.unwrap()
				.is_empty()
			);
		}
		holder.rollback().await.unwrap();
		// Two continuations can race on one revision. A restarted service
		// must then find the remaining request without an HTTP ticket.
		let mut restarted = store.clone();
		restarted.pool = db.pool().await;
		let (one, two) = tokio::join!(
			async {
				tokio::spawn({
					let (restarted, ticket) = (restarted.clone(), ticket.clone());
					async move {
						crate::database::test_root(async |outside| {
							deliver(outside, &restarted, &ticket).await
						})
						.await
					}
				})
				.await
				.unwrap()
			},
			crate::database::test_root(async |outside| deliver(outside, &store, &ticket).await)
		);
		assert_ne!(one.unwrap(), two.unwrap());
		assert!(
			crate::database::test_root(async |outside| attempt(
				outside, &restarted, None, &mut None
			)
			.await)
			.await
			.unwrap()
		);
		assert!(
			!crate::database::test_root(async |outside| attempt(
				outside, &restarted, None, &mut None
			)
			.await)
			.await
			.unwrap()
		);
		assert!(
			!crate::database::test_root(async |outside| deliver(outside, &store, &followup).await)
				.await
				.unwrap()
		);
		assert!(
			!crate::database::test_root(async |outside| deliver(outside, &store, &ticket).await)
				.await
				.unwrap()
		);
		let alpha = crate::database::test_root(async |outside| {
			store.events(outside, &a, 0, None, 10).await
		})
		.await
		.unwrap();
		let beta = crate::database::test_root(async |outside| {
			store.events(outside, &b, 0, None, 10).await
		})
		.await
		.unwrap();
		assert_eq!(alpha.len(), 2);
		assert_eq!(beta.len(), 3);
		assert_eq!(beta[2].kind, DISTRIBUTION_CHANGED);
		assert_eq!(beta[1].data["revision"], 1);
		assert_eq!(beta[2].data["revision"], 2);
		for rows in [&alpha[..], &beta[..2]] {
			assert_eq!(
				rows.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
				[PUBLISHED, DISTRIBUTION_CHANGED]
			);
			assert!(
				rows.iter()
					.all(|row| row.node.is_none() && row.thread_id.is_none())
			);
		}
		let all = crate::database::test_root(async |outside| {
			store
				.events(
					outside,
					&aidash_application::tenancy::TEST_FIXTURE,
					0,
					None,
					10,
				)
				.await
		})
		.await
		.unwrap();
		assert_eq!(
			all.iter().map(|e| e.id).collect::<Vec<_>>(),
			[alpha[0].id, beta[0].id, alpha[1].id, beta[1].id, beta[2].id]
		);
	}

	#[rstest]
	#[tokio::test]
	async fn publication_recovery_rotates_packages_and_drains_after_a_restart(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::marketplace::{Audience, events::audience_announcements};
		use std::time::Duration;
		let db = database.await;
		let reader = db.tenant("reader").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://distribution-recovery").unwrap(),
		)
		.await
		.unwrap();
		db.tenant("alpha").await;
		db.tenant("beta").await;
		let submit = async |owner: &str, revision: i64| {
			let scope = TenancyScope::tenant(owner).unwrap();
			let members = ["reader".to_owned()];
			let before = Audience {
				revision: revision - 1,
				tenants: members.clone().into(),
			};
			let after = Audience {
				revision,
				tenants: members.into(),
			};
			let mut tx = store.pool.begin(&scope).await.unwrap();
			let notices = audience_announcements(owner, owner, &before, &after);
			announcements::stage(&mut tx, owner, owner, revision, notices)
				.await
				.unwrap()
				.unwrap();
			tx.commit().await.unwrap();
		};
		submit("alpha", 2).await;
		submit("beta", 2).await;
		let mut cursor = None;
		assert!(
			crate::database::test_root(
				async |outside| attempt(outside, &store, None, &mut cursor).await
			)
			.await
			.unwrap()
		);
		submit("alpha", 3).await;
		// A fresh revision sorting before beta must wait for the next pass.
		assert!(
			crate::database::test_root(
				async |outside| attempt(outside, &store, None, &mut cursor).await
			)
			.await
			.unwrap()
		);
		let rows = crate::database::test_root(async |outside| {
			store.events(outside, &reader, 0, None, 10).await
		})
		.await
		.unwrap();
		assert_eq!(rows.len(), 2);
		assert_eq!(rows[0].data["key"], "alpha");
		assert_eq!(rows[1].data["key"], "beta");
		let mut holder = store
			.pool
			.begin_elsewhere(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::apps::execution::models::event_records::hold_sequence(&mut *holder).await;
		let error = crate::database::test_root(async |outside| {
			attempt(outside, &store, None, &mut None).await
		})
		.await
		.unwrap_err();
		assert!(crate::apps::execution::models::event_records::yielded(
			&error
		));
		holder.rollback().await.unwrap();

		// Lose the caller and every in-memory hint. The actual bootstrap
		// service must discover the request and terminate on its stop signal.
		let mut fresh = store.clone();
		fresh.pool = db.pool().await;
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let wait = async {
			loop {
				let rows = crate::database::test_root(async |outside| {
					store.events(outside, &reader, 0, None, 10).await
				})
				.await
				.unwrap();
				if rows.len() > 2 {
					assert_eq!(rows.len(), 3);
					assert_eq!(rows[2].data["key"], "alpha");
					assert_eq!(rows[2].data["revision"], 3);
					assert!(rows[1].sequence < rows[2].sequence);
					stop.send(true).unwrap();
					return;
				}
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		};
		let resume_task = tokio::spawn(async move {
			crate::database::test_root(async |outside| {
				resume_deliveries(outside, fresh, stopping).await
			})
			.await
		});
		tokio::time::timeout(Duration::from_secs(5), async {
			let (result, ()) = tokio::join!(resume_task, wait);
			result.unwrap().unwrap();
		})
		.await
		.expect("recovery made no progress");
		assert!(
			!crate::database::test_root(
				async |outside| attempt(outside, &store, None, &mut None).await
			)
			.await
			.unwrap()
		);
	}

	#[rstest]
	fn publication_conversion_preserves_persisted_idempotency_bytes() {
		// Arrange: use nonempty optional fields so their ordering is observable.
		let input = Publish {
			source: EntityRef {
				id: "source".into(),
				version: "1.0.0".into(),
			},
			package_id: "package".into(),
			author: "Publisher".into(),
			permissions: vec!["thread.read".into()],
			dependencies: vec![EntityRef {
				id: "dependency".into(),
				version: "2.0.0".into(),
			}],
			document_digest: None,
			idempotency_key: Uuid::nil(),
		};
		input.validate().unwrap();
		// Act
		let converted = command(&input);
		// Assert: existing native request records remain replayable after extraction.
		assert_eq!(
			serde_json::to_vec(&input).unwrap(),
			serde_json::to_vec(&converted).unwrap()
		);
		assert_eq!(
			aidash_domain::marketplace::definitions::key(&input),
			aidash_domain::marketplace::definitions::key(&converted)
		);
	}
}
