use super::*;
use crate::{Result, authorization::access::Access, store::Store};
use aidash_application::{
	marketplace::publication::Shared,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::marketplace::events::Announcement;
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

/// Write each announcement's copies once the change that owes them has
/// committed. An event belongs to one Tenant, so each recipient gets its own,
/// all in one transaction. A recipient with no Tenant root or under a Tenant
/// Deletion gets none: the name came from the owner's input, and a purge must
/// not leave rows behind.
pub(super) async fn deliver(store: &Store, announcements: Vec<Announcement>) -> Result<()> {
	let named = announcements
		.iter()
		.flat_map(|announcement| announcement.tenants.iter().cloned())
		.collect::<BTreeSet<_>>();
	if named.is_empty() {
		return Ok(());
	}
	let scope = TenancyScope::Deployment(DeploymentScopeReason::MarketplaceDistribution);
	store
		.pool
		.atomic(&scope, async |tx| {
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
			Ok(())
		})
		.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use reinhardt::core::validators::Validate as _;
	use rstest::rstest;
	use uuid::Uuid;

	use crate::apps::execution::test_database::{DatabaseFixture, database};

	#[rstest]
	#[tokio::test]
	async fn publication_retries_the_whole_marketplace_delivery_without_leaking_tenants(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::marketplace::events::{DISTRIBUTION_CHANGED, PUBLISHED};
		let db = database.await;
		let a = db.tenant("alpha").await;
		let b = db.tenant("beta").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://marketplace-events").unwrap(),
		)
		.await
		.unwrap();
		store.pool = store.pool.clone().with_staged_events();
		let announcements = [PUBLISHED, DISTRIBUTION_CHANGED]
			.map(|kind| Announcement {
				kind,
				payload: serde_json::json!({"key":"package", "revision":1}),
				tenants: ["beta", "unknown", "alpha"].map(String::from).into(),
			})
			.to_vec();
		let mut holder = db.begin_fixture().await;
		crate::apps::execution::models::event_records::hold_sequence(&mut *holder).await;
		let failure = tokio::time::timeout(
			std::time::Duration::from_secs(3),
			deliver(&store, announcements.clone()),
		)
		.await
		.expect("delivery must yield")
		.unwrap_err();
		assert!(failure.has_database_code("55P03"), "{failure:?}");
		for scope in [&a, &b] {
			assert!(store.events(scope, 0, None, 10).await.unwrap().is_empty());
		}
		holder.rollback().await.unwrap();
		deliver(&store, announcements).await.unwrap();
		let alpha = store.events(&a, 0, None, 10).await.unwrap();
		let beta = store.events(&b, 0, None, 10).await.unwrap();
		for rows in [&alpha, &beta] {
			assert_eq!(
				rows.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
				[PUBLISHED, DISTRIBUTION_CHANGED]
			);
			assert!(
				rows.iter()
					.all(|row| row.node.is_none() && row.thread_id.is_none())
			);
		}
		let all = store
			.events(&aidash_application::tenancy::TEST_FIXTURE, 0, None, 10)
			.await
			.unwrap();
		assert_eq!(
			all.iter().map(|e| e.id).collect::<Vec<_>>(),
			[alpha[0].id, beta[0].id, alpha[1].id, beta[1].id]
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
