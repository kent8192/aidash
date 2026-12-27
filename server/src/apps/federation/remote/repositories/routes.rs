//! The way from a sending Node to a target (ADR 0064). A Node reaches the
//! other Nodes of its own Tenant, and the Nodes its Tenant Administrators
//! registered at it.
use crate::apps::identity::repositories::{node_registrations as registrations, nodes};
use crate::{Error, Result};
use aidash_domain::federation::route::{Route, Sender};
use aidash_domain::nodes::{DeploymentId, NodeAddress, NodeName, registration::Counterpart};
use reinhardt::db::backends::TransactionExecutor;

/// The sending Node, in the sender's Tenant scope. A named Node must belong to
/// the sender's Tenant: the name may come from a request (the dashboard's Node
/// selector) or a Run's chain, and a Node of another Tenant is refused as an
/// unknown Node is, so a sender cannot speak as a Node it does not hold. A
/// sender that names no Node is its Tenant's default Node: the one seam that
/// stands in until Threads carry their own Node.
pub(crate) async fn sending_node(
	tx: &mut dyn TransactionExecutor,
	sender: &Sender,
) -> Result<NodeName> {
	match &sender.node {
		Some(node) => {
			nodes::get_live_claimed(tx, sender.tenant.as_str(), node.as_str())
				.await
				.map_err(|error| match error {
					Error::NotFound(_) => unregistered(),
					other => other,
				})?;
			Ok(node.clone())
		}
		None => {
			let node = nodes::default_of(tx, sender.tenant.as_str()).await?.name;
			nodes::require_live(tx, sender.tenant.as_str(), node.as_str()).await?;
			Ok(node)
		}
	}
}

fn sibling(sender: &Sender, from: NodeAddress, to: NodeAddress) -> Route {
	Route {
		tenant: sender.tenant.clone(),
		sender: from,
		subject: sender.subject.clone(),
		target: to,
		counterpart: Counterpart::SameDeployment,
		// Within a Tenant the policy decides, so its Nodes trust each other.
		atomic_transactions: true,
	}
}

/// Whether `target` is a Node of `tenant` in this Deployment, whose name claim `tenant` holds.
/// Not the same as [`Route::local`], which also covers another Tenant's Node of this Deployment.
pub(crate) async fn is_tenant_node(
	tx: &mut dyn TransactionExecutor,
	own: &DeploymentId,
	tenant: &str,
	target: &NodeAddress,
) -> Result<bool> {
	Ok(target.deployment == *own
		&& registrations::name_tenant(tx, target.node.as_str())
			.await?
			.as_deref()
			== Some(tenant))
}

/// The route to `target`, or `None` when the sender has none: the target is
/// itself, or is neither a Node of the sender's Tenant nor registered and
/// enabled at the sending Node. `lock` holds the registration until the
/// transaction ends, so a read that depends on it finishes before it changes.
pub(crate) async fn route(
	tx: &mut dyn TransactionExecutor,
	own: &DeploymentId,
	sender: &Sender,
	target: &NodeAddress,
	lock: bool,
) -> Result<Option<Route>> {
	let tenant = sender.tenant.as_str();
	if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await? {
		return Err(unregistered());
	}
	let node = sending_node(tx, sender).await?;
	let from = own.node(node.clone());
	if *target == from {
		return Ok(None);
	}
	if is_tenant_node(tx, own, tenant, target).await? {
		if !nodes::is_live(tx, tenant, target.node.as_str()).await? {
			return Ok(None);
		}
		return Ok(Some(sibling(sender, from, target.clone())));
	}
	let Some(registration) =
		registrations::get_locked(tx, tenant, node.as_str(), target, lock).await?
	else {
		return Ok(None);
	};
	if !registration.enabled {
		return Ok(None);
	}
	Ok(Some(Route {
		tenant: sender.tenant.clone(),
		sender: from,
		subject: sender.subject.clone(),
		target: target.clone(),
		counterpart: registration.counterpart,
		atomic_transactions: registration.atomic_transactions,
	}))
}

/// [`route`] for a target given as text. A value that is no Node address names
/// no route.
pub(crate) async fn route_to(
	tx: &mut dyn TransactionExecutor,
	own: &DeploymentId,
	sender: &Sender,
	target: &str,
	lock: bool,
) -> Result<Option<Route>> {
	let Ok(target) = NodeAddress::parse(target) else {
		return Ok(None);
	};
	route(tx, own, sender, &target, lock).await
}

/// Every Node the sender addresses: the other Nodes of its Tenant, then the
/// Nodes registered and enabled at it.
pub(crate) async fn all(
	tx: &mut dyn TransactionExecutor,
	own: &DeploymentId,
	sender: &Sender,
	lock: bool,
) -> Result<Vec<Route>> {
	let tenant = sender.tenant.as_str();
	if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await? {
		return Err(unregistered());
	}
	let node = sending_node(tx, sender).await?;
	let from = own.node(node.clone());
	let mut routes = vec![];
	for sibling_node in nodes::list_live(tx, tenant).await? {
		if sibling_node.name != node {
			routes.push(sibling(sender, from.clone(), own.node(sibling_node.name)));
		}
	}
	for registration in registrations::enabled_of(tx, tenant, node.as_str()).await? {
		if let Some(route) = route(tx, own, sender, &registration.source_node, lock).await? {
			routes.push(route);
		}
	}
	Ok(routes)
}

pub(crate) fn unregistered() -> Error {
	Error::Unauthorized
}

impl crate::authorization::access::Access {
	/// The route from the Node this authority acts for to `node`, read in its
	/// transaction and held there, so a read that depends on the registration
	/// finishes before the registration changes.
	pub(crate) async fn route_to(&mut self, node: &str) -> Result<Option<Route>> {
		let sender = Sender {
			tenant: aidash_domain::tenancy::TenantName::new(self.identity.tenant.clone())?,
			node: self.node.clone(),
			subject: Some(self.identity.subject.clone()),
		};
		let own = DeploymentId::parse(&self.node_id)?;
		route_to(&mut **self.tx, &own, &sender, node, true).await
	}
}

/// Reusable by the receiving crypto CAS on its own locked transaction. The
/// caller already verified the complete cryptographic receiver/caller binding.
pub(crate) async fn closed_node_request_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver: &NodeAddress,
	sender: &NodeAddress,
	subject: &str,
	request: &aidash_application::federation::inbound::RequestDigest<'_>,
) -> Result<bool> {
	if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await?
		|| registrations::name_tenant(tx, receiver.node.as_str())
			.await?
			.as_deref()
			!= Some(tenant)
	{
		return Ok(false);
	}
	if crate::apps::federation::transactions::repositories::recovery_admission::inbound(
		tx, receiver, sender, subject, request,
	)
	.await?
	{
		return Ok(true);
	}
	crate::apps::execution::repositories::node_cancellations::allows_closed_node_request_in(
		tx, tenant, receiver, sender, subject, request,
	)
	.await
}

/// A retained route exists only after proving this exact durable outbound work.
/// This is not a caller-selectable deleted-Node bypass.
pub(crate) async fn route_delivery(
	tx: &mut dyn TransactionExecutor,
	own: &DeploymentId,
	sender: &Sender,
	target: &NodeAddress,
	request: &aidash_application::federation::inbound::RequestDigest<'_>,
) -> Result<Option<Route>> {
	match route(tx, own, sender, target, false).await {
		Ok(Some(route)) => return Ok(Some(route)),
		Ok(None) | Err(Error::Unauthorized | Error::ForbiddenBecause(_) | Error::NotFound(_)) => {}
		Err(error) => return Err(error),
	}
	let Some(node) = &sender.node else {
		return Ok(None);
	};
	let tenant = sender.tenant.as_str();
	if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await?
		|| registrations::name_tenant(tx, node.as_str())
			.await?
			.as_deref()
			!= Some(tenant)
	{
		return Ok(None);
	}
	let from = own.node(node.clone());
	if !crate::apps::federation::transactions::repositories::recovery_admission::outbound(
		tx,
		&from,
		target,
		sender.subject.as_deref().unwrap_or_default(),
		request,
	)
	.await?
		&& !crate::apps::execution::repositories::node_cancellations::allows_closed_node_delivery_in(
			tx, own, sender, target, request,
		).await?
	{
		return Ok(None);
	}
	if target.deployment == *own
		&& registrations::name_tenant(tx, target.node.as_str())
			.await?
			.as_deref()
			== Some(tenant)
	{
		return Ok(Some(sibling(sender, from, target.clone())));
	}
	let Some(registration) =
		registrations::get_locked(tx, tenant, node.as_str(), target, false).await?
	else {
		return Ok(None);
	};
	Ok(Some(Route {
		tenant: sender.tenant.clone(),
		sender: from,
		subject: sender.subject.clone(),
		target: target.clone(),
		counterpart: registration.counterpart,
		atomic_transactions: registration.atomic_transactions,
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::apps::identity::{
		models::AdministrationActor,
		repositories::{node_deletions, tenants::Creator},
	};
	use crate::egress_tests::statements::recorded;

	#[rstest::rstest]
	#[tokio::test]
	async fn named_sender_checks_ownership_and_liveness_in_one_statement(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let scope = database.tenant("acme").await;
		let _ = database.tenant("other").await;
		let deleted = database
			.fixture(async |tx| {
				let node = nodes::create(tx, "acme", "Retired", false, Creator::HostAccess).await?;
				let actor = AdministrationActor::Agent {
					subject: "alice".into(),
				};
				node_deletions::record(tx, "acme", node.name.as_str(), &actor, 1).await?;
				Ok(node.name)
			})
			.await;
		let mut tx = database.begin_in(&scope).await;
		let own = NodeName::derived("acme");
		let mut sender = Sender {
			tenant: aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			node: Some(own.clone()),
			subject: None,
		};
		let (sending, statements) = recorded(sending_node(&mut *tx, &sender)).await;
		assert_eq!(sending.unwrap(), own);
		assert_eq!(statements.len(), 1, "{statements:?}");
		for refused in [
			NodeName::derived("other"),
			NodeName::derived("missing"),
			deleted,
		] {
			sender.node = Some(refused);
			assert!(matches!(
				sending_node(&mut *tx, &sender).await,
				Err(Error::Unauthorized)
			));
		}
		tx.rollback().await.unwrap();
	}
}
