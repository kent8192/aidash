//! Source-side discovery never falls back to the privileged legacy endpoint.
use super::super::{access::Access, catalog, identity::SubjectIdentity};
use crate::{
	Result,
	apps::federation::remote::repositories::routes,
	federation::{DiscoveredAgent, Discovery, Federation},
	registry::{Entry, Search},
};
use aidash_domain::federation::{
	PeerError,
	route::{Route, Sender},
};
use aidash_domain::nodes::{NodeAddress, NodeName};
use futures_util::{Stream, StreamExt, stream};
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) async fn discover(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	node: Option<NodeName>,
	search: &Search,
) -> Result<Discovery> {
	Access::scoped(outside, &f.store, identity, async |access| {
		discover_in(f, access, node, search).await
	})
	.await
}

/// Discovery from `node` of the caller's Tenant, its default Node when none is
/// named: the Nodes it addresses are asked, each as the caller's subject.
pub(crate) async fn discover_in(
	f: &Federation,
	access: &mut Access,
	node: Option<NodeName>,
	search: &Search,
) -> Result<Discovery> {
	discover_from(f, access, node, search, None).await
}

/// Limit a discovery check to one destination when authorizing a model picker.
pub(crate) async fn discover_from(
	f: &Federation,
	access: &mut Access,
	node: Option<NodeName>,
	search: &Search,
	target: Option<&NodeAddress>,
) -> Result<Discovery> {
	discover_scoped(f, access, node, search, target, Caller::Subject).await
}

/// A Conductor searches its own Node and routed Nodes unless it names one.
pub(crate) async fn discover_conductor(
	f: &Federation,
	access: &mut Access,
	node: Option<NodeName>,
	search: &Search,
	target: Option<&NodeAddress>,
) -> Result<Discovery> {
	discover_scoped(f, access, node, search, target, Caller::Conductor).await
}

/// Check the single exact Agent named in a Topology. This admission check does
/// not disclose the other cards returned by the destination to the model.
pub(crate) async fn visible_agent(
	f: &Federation,
	access: &mut Access,
	node: NodeName,
	target: &NodeAddress,
	agent: &aidash_domain::registry::EntityRef,
) -> Result<bool> {
	let search = Search {
		query: Some(agent.id.clone()),
		..Search::default()
	};
	let result = discover_scoped(
		f,
		access,
		Some(node),
		&search,
		Some(target),
		Caller::Topology,
	)
	.await?;
	Ok(result
		.agents
		.iter()
		.any(|found| found.entity.id == agent.id && found.entity.version == agent.version))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
	Subject,
	Conductor,
	Topology,
}

async fn discover_scoped(
	f: &Federation,
	access: &mut Access,
	node: Option<NodeName>,
	search: &Search,
	target: Option<&NodeAddress>,
	caller: Caller,
) -> Result<Discovery> {
	let mut query = search.clone();
	query.kind = Some("agent".into());
	let sender = Sender {
		tenant: aidash_domain::tenancy::TenantName::new(access.identity.tenant.clone())?,
		node,
		subject: Some(access.identity.subject.clone()),
	};
	// The agents found here are the sending Node's, and carry its address.
	let sending = routes::sending_node(&mut *access.tx, &sender).await?;
	access.use_node(sending.clone()).await?;
	let own = f.config.deployment.node(sending);
	let local = if target.is_none_or(|target| target == &own) {
		catalog::list_in(access, &query).await?
	} else {
		Vec::new()
	};
	let mut result = Discovery {
		agents: local
			.into_iter()
			.filter(discoverable)
			.map(|entity| DiscoveredAgent {
				node_id: own.to_string(),
				entity,
			})
			.collect(),
		errors: vec![],
	};
	// Configuration changes wait for this admitted read: the routes are held
	// with a shared lock until the authority transaction ends.
	let routes = match target {
		Some(target) if target == &own => Vec::new(),
		Some(target) => routes::route(&mut *access.tx, &f.config.deployment, &sender, target, true)
			.await?
			.into_iter()
			.collect(),
		None => routes::all(&mut *access.tx, &f.config.deployment, &sender, true).await?,
	};
	let mut targets = vec![];
	let mut responses_from_catalog = Vec::new();
	// Nodes of the caller's own Tenant: their reads are decided by policy alone (#769).
	let mut same_tenant = BTreeSet::new();
	for route in routes {
		let target = route.target.to_string();
		let resource = access.resource("node", &target, json!({"remote_node":target}));
		if access.decide(&resource, "federation.discover").await? {
			if routes::is_tenant_node(
				&mut *access.tx,
				&f.config.deployment,
				sender.tenant.as_str(),
				&route.target,
			)
			.await?
			{
				same_tenant.insert(target.clone());
				if caller != Caller::Subject {
					let entries = sibling_cards(access, &route, &query).await;
					responses_from_catalog.push((target, entries));
					continue;
				}
			}
			targets.push(target);
		}
	}
	// Older peers can answer the same live request. Apply Skill matching to
	// their returned cards here, along with the other source-side filters.
	let peer_query = Search {
		skill: None,
		..query.clone()
	};
	let body = json!({"search":peer_query});
	let responses = peer_responses(targets, |target| {
		let body = &body;
		let sender = &sender;
		async move {
			let response = f
				.request::<Vec<Entry>>(
					sender,
					&target,
					reqwest::Method::POST,
					"/scoped/discover",
					Some(body),
				)
				.await;
			(target, response)
		}
	});
	let responses = stream::iter(responses_from_catalog).chain(responses);
	tokio::pin!(responses);
	while let Some((node, response)) = responses.next().await {
		let entries = match response {
			Ok(entries) => entries,
			Err(error) => {
				tracing::warn!(%node, %error, "authorized peer discovery unavailable");
				result.errors.push(PeerError {
					node_id: node,
					error: "authorized peer discovery unavailable".into(),
				});
				continue;
			}
		};
		// Validate a whole peer response before admitting any of its records.
		// Untrusted metadata cannot select another node's resource namespace.
		let mut ids = BTreeSet::new();
		if entries.len() > 1024
			|| entries.iter().any(|entry| {
				entry.kind != "agent"
					|| crate::registry::validate(entry).is_err()
					|| !ids.insert((&entry.id, &entry.version))
			}) {
			result.errors.push(PeerError {
				node_id: node,
				error: "invalid peer discovery response".into(),
			});
			continue;
		}
		for entity in entries
			.into_iter()
			.filter(|entry| query.matches(entry) && discoverable(entry))
		{
			// The Tenant's own Agent keeps its id; another Tenant's is named by its Node (#856).
			let resource = aidash_application::federation::registry_reads::remote_agent_resource(
				catalog::resource(access, &entity),
				&node,
				&entity.version,
				same_tenant.contains(&node),
			);
			if access.decide(&resource, "registry.read").await?
				&& access.decide(&resource, "agent.execute").await?
			{
				result.agents.push(DiscoveredAgent {
					node_id: node.clone(),
					entity,
				});
			}
		}
	}
	result.agents.sort_by(|left, right| {
		(&left.node_id, &left.entity.id, &left.entity.version).cmp(&(
			&right.node_id,
			&right.entity.id,
			&right.entity.version,
		))
	});
	result
		.errors
		.sort_by(|left, right| left.node_id.cmp(&right.node_id));
	if caller != Caller::Topology {
		access
			.track_discovery(&result.agents, &same_tenant, caller == Caller::Conductor)
			.await?;
	}
	Ok(result)
}

/// The source has already established that this is a live routed sibling.
async fn sibling_cards(access: &mut Access, route: &Route, search: &Search) -> Result<Vec<Entry>> {
	crate::database::held::check_released("peer_request");
	let subject = route
		.subject
		.clone()
		.ok_or_else(|| crate::Error::Internal("a routed sibling has no subject".into()))?;
	let sending = route.sender.node.clone();
	let mut reader = access.scratch_reader_view(subject.clone()).await?;
	reader.set_node(route.target.node.clone());
	let result = async {
		let mut resource = reader.node_resource(&route.target.node).await?;
		resource.id = route.target.to_string();
		reader.environment = json!({"transport":"federation"});
		reader
			.require(
				&resource,
				aidash_domain::identity::tenant_administration::NODE_USE,
			)
			.await?;
		reader.environment = json!({
			"node_id": reader.node_id,
			"transport": "federation",
			"source_node": route.sender,
			"source_scope": "tenant",
		});
		reader.context = json!({"source_node": route.sender,"source_subject": subject});
		super::discovery_cards(&mut reader, &route.target.node, search, None).await
	}
	.await;
	reader.set_node(sending);
	result
}

/// Discovery offers delegation targets. The Tenant Configurator is never one:
/// only a Tenant Administrator starts it, from the dashboard, and no other Run
/// or Remote Grant can (ADR 0151), so no Node lists it. The Conductor is the
/// caller's own role rather than a delegation target, so it is not listed
/// either.
pub(crate) fn discoverable(entity: &Entry) -> bool {
	entity.id != aidash_application::registry::system::configurator::ID
		&& entity.id != aidash_application::registry::system::conductor::ID
}

fn peer_responses<T, F: Future<Output = T>>(
	targets: Vec<String>,
	request: impl FnMut(String) -> F,
) -> impl Stream<Item = T> {
	// Bound concurrent remote Node requests to one page of 25 Nodes.
	// allow-same-task-mux: remote peer HTTP fan-out bounded to 25 Nodes; each route lookup runs its DB tx on its own task
	stream::iter(targets).map(request).buffer_unordered(25)
}

#[cfg(test)]
#[path = "discovery/tests.rs"]
mod tests;
