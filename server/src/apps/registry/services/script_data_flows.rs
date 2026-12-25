//! What Tenant Administrators see and decide about the data flows of a Script
//! tool version (#1657 d7, #1868 d16, d17, d19). Everybody who may read the tool
//! sees what it asks for; only a Tenant Administrator approves.
use super::script_calls::script_config;
use crate::apps::collections::service::NodeCollections;
use crate::apps::registry::repositories::data_flows::{self as repository, Approval};
use crate::apps::tenant_apps::service::{administers, require_tenant_admin};
use crate::authorization::{access::Access, catalog};
use crate::database::native;
use crate::{Error, Result};
use aidash_domain::app_api::flows::{DeclaredFlow, FlowCoverage, FlowSource, FlowTarget};
use aidash_domain::app_api::{AidashDataKind, DeclaredEffect};
use aidash_domain::identity::tenant_administration::NODE_READ;
use aidash_domain::nodes::{Node, NodeName};
use aidash_domain::registry::EntityRef;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	TableRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A Node by its name and what people call it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FlowNode {
	pub name: String,
	pub label: String,
}

/// Somebody who can read a destination.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FlowReader {
	pub subject: String,
	pub display_name: Option<String>,
}

/// Who reads what a flow writes.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FlowReaders {
	/// Only the person the Run acts for.
	Requester,
	/// These people now, and whoever may read the Node later.
	People { people: Vec<FlowReader> },
}

/// One source of a declared flow.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FlowSourceState {
	/// A Node name, or `tenant` for data of no Node.
	pub source: String,
	/// The Node's label. Absent for `tenant`.
	pub label: Option<String>,
	pub approved: bool,
	pub approved_by: Option<String>,
	pub approved_at: Option<DateTime<Utc>>,
}

/// A declared flow with what is approved for it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DataFlowState {
	/// `bell`, `collection:<name>` or `topic:<topic>`.
	pub to: String,
	pub coverage: FlowCoverage,
	pub read: Vec<String>,
	pub readers: FlowReaders,
	/// Whether it can be approved. A Collection has to exist first.
	pub destination_exists: bool,
	pub sources: Vec<FlowSourceState>,
}

/// The data flows of one version for Runs in one Node.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ScriptDataFlowsResponse {
	pub id: String,
	pub version: String,
	/// The Node whose Runs these approvals are for.
	pub node: String,
	/// The Nodes to choose from.
	pub nodes: Vec<FlowNode>,
	pub may_approve: bool,
	pub flows: Vec<DataFlowState>,
}

/// Approves or withdraws one source for one destination.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecideDataFlowRequest {
	pub node: String,
	pub to: String,
	pub source: String,
	pub approved: bool,
}

/// The kinds of data that also exist for the Tenant and no Node: Budgets.
fn has_tenant_data(flow: &DeclaredFlow) -> bool {
	[AidashDataKind::Spend, AidashDataKind::Settings]
		.into_iter()
		.any(|kind| flow.read.contains(&DeclaredEffect::Aidash(kind)))
}

/// The Nodes of the Tenant this person may read, the default one first.
async fn readable_nodes(access: &mut Access) -> Result<Vec<Node>> {
	let tenant = access.identity.tenant.clone();
	let live =
		crate::apps::identity::repositories::nodes::list_live(&mut **access.tx, &tenant).await?;
	let mut readable = Vec::new();
	for node in live {
		let resource = access.node_resource(&node.name).await?;
		if access.decide(&resource, NODE_READ).await? {
			readable.push(node);
		}
	}
	Ok(readable)
}

/// The members of the Tenant who can read `node`, which lets them read its
/// Records and be woken by its topics.
async fn readers_of(access: &mut Access, node: &NodeName) -> Result<Vec<FlowReader>> {
	let tenant = access.identity.tenant.clone();
	let col = |table: &str, name: &str| Expr::col((Alias::new(table), Alias::new(name)));
	let rows = native::query(
		&Query::select()
			.expr_as(col("m", "subject"), Alias::new("subject"))
			.expr_as(col("i", "display_name"), Alias::new("display_name"))
			.expr_as(
				col("i", "display_erased_at"),
				Alias::new("display_erased_at"),
			)
			.from_as(Alias::new("dashboard_mappings"), Alias::new("m"))
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("dashboard_identities"), Alias::new("i")),
				col("i", "id").equals((Alias::new("m"), Alias::new("identity_id"))),
			)
			.and_where(col("m", "tenant").eq(tenant))
			.and_where(col("m", "enabled").eq(true))
			.and_where(col("i", "disabled_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let resource = access.node_resource(node).await?;
	let mut readers = BTreeMap::new();
	for row in rows {
		let subject: String = row.try_get("subject")?;
		let erased: Option<DateTime<Utc>> = row.try_get("display_erased_at")?;
		let name: Option<String> = row.try_get("display_name")?;
		let reads = access
			.snapshot
			.bundle
			.evaluate(&aidash_domain::policy::Evaluation {
				subject: subject.clone(),
				action: NODE_READ.to_owned(),
				resource: resource.clone(),
				environment: access.environment().clone(),
			})
			.allowed;
		if reads {
			readers.insert(subject, name.filter(|_| erased.is_none()));
		}
	}
	Ok(readers
		.into_iter()
		.map(|(subject, display_name)| FlowReader {
			subject,
			display_name,
		})
		.collect())
}

async fn declared(access: &mut Access, tool: &EntityRef) -> Result<Vec<DeclaredFlow>> {
	let entry = catalog::entry(access, tool, "registry.read").await?;
	Ok(script_config(&entry)?.data_flows)
}

/// The flows of `tool` for Runs in `node`, or in the default Node.
pub(crate) async fn list(
	access: &mut Access,
	tool: EntityRef,
	node: Option<&NodeName>,
) -> Result<ScriptDataFlowsResponse> {
	let flows = declared(access, &tool).await?;
	let nodes = readable_nodes(access).await?;
	let own = nodes
		.iter()
		.find(|candidate| node.is_none_or(|node| candidate.name == *node))
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?
		.name
		.clone();
	let tenant = access.identity.tenant.clone();
	let approvals = repository::approvals(&mut **access.tx, &tenant, &own, &tool).await?;
	let people = if flows.iter().any(|flow| flow.to != FlowTarget::Bell) {
		readers_of(access, &own).await?
	} else {
		Vec::new()
	};
	let collections = NodeCollections::load(&mut **access.tx, &tenant, &own).await?;
	let mut states = Vec::new();
	for flow in flows {
		let current = collections.destination(&flow.to);
		let approval = |source: &FlowSource| -> Option<&Approval> {
			approvals.iter().find(|approval| {
				approval.source == *source
					&& approval.target == flow.to
					&& Some(&approval.destination) == current.as_ref()
			})
		};
		let mut sources = Vec::new();
		let others = nodes
			.iter()
			.filter(|candidate| candidate.name != own)
			.map(|other| {
				(
					FlowSource::Node(other.name.clone()),
					Some(other.label.clone()),
				)
			});
		let tenant_data = has_tenant_data(&flow).then_some((FlowSource::Tenant, None));
		for (source, label) in others.chain(tenant_data) {
			let approval = approval(&source);
			sources.push(FlowSourceState {
				source: source.to_string(),
				label,
				approved: approval.is_some(),
				approved_by: approval.map(|approval| approval.approved_by.clone()),
				approved_at: approval.map(|approval| approval.approved_at),
			});
		}
		states.push(DataFlowState {
			to: flow.to.to_string(),
			coverage: flow.coverage,
			read: flow.read.iter().map(ToString::to_string).collect(),
			readers: match flow.to {
				FlowTarget::Bell => FlowReaders::Requester,
				_ => FlowReaders::People {
					people: people.clone(),
				},
			},
			destination_exists: current.is_some(),
			sources,
		});
	}
	Ok(ScriptDataFlowsResponse {
		id: tool.id,
		version: tool.version,
		node: own.to_string(),
		nodes: nodes
			.into_iter()
			.map(|node| FlowNode {
				name: node.name.to_string(),
				label: node.label,
			})
			.collect(),
		may_approve: administers(access).await?,
		flows: states,
	})
}

/// Approves or withdraws one source for one destination of `tool`. It answers
/// nothing about the tool: an administrator may withdraw what they cannot read.
pub(crate) async fn decide(
	access: &mut Access,
	tool: EntityRef,
	request: DecideDataFlowRequest,
) -> Result<()> {
	require_tenant_admin(access).await?;
	let node = NodeName::parse(&request.node)?;
	let source = FlowSource::try_from(request.source)?;
	let target: FlowTarget = request.to.parse()?;
	let tenant = access.identity.tenant.clone();
	let by = access.identity.subject.clone();
	let nodes = readable_nodes(access).await?;
	let known = |name: &NodeName| nodes.iter().any(|node| node.name == *name);
	if request.approved {
		let flow = declared(access, &tool)
			.await?
			.into_iter()
			.find(|flow| flow.to == target)
			.ok_or_else(|| {
				Error::Invalid(format!("this version declares no data flow to '{target}'"))
			})?;
		let sourced = match &source {
			FlowSource::Node(name) => *name != node && known(name),
			FlowSource::Tenant => has_tenant_data(&flow),
		};
		if !known(&node) || !sourced {
			return Err(Error::NotFound(format!(
				"no data of '{source}' for a Run in '{node}'"
			)));
		}
		let collection = match &target {
			FlowTarget::Collection(name) => Some(
				NodeCollections::load(&mut **access.tx, &tenant, &node)
					.await?
					.id(name)
					.ok_or_else(|| {
						Error::Conflict(format!(
							"the Collection '{name}' does not exist in this Node yet"
						))
					})?,
			),
			FlowTarget::Bell | FlowTarget::Topic(_) => None,
		};
		repository::approve(
			&mut **access.tx,
			&tenant,
			(&node, &tool),
			(&source, &target),
			collection,
			&by,
		)
		.await
		.map_err(|error| {
			if error.has_database_code("23505") {
				Error::Conflict("this data flow was approved at the same time".into())
			} else {
				error
			}
		})?;
	} else {
		repository::withdraw(
			&mut **access.tx,
			&tenant,
			(&node, &tool),
			(&source, &target),
			&by,
		)
		.await?;
	}
	Ok(())
}
