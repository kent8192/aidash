//! Approved data flows of Script tool versions (`registry/0143_script_tool_flows.rs`).
use crate::apps::registry::models::ScriptToolFlowRow;
use crate::{Error, Result};
use aidash_domain::app_api::flows::{
	ApprovedFlow, DeclaredFlow, FlowDestination, FlowSource, FlowTarget,
};
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as _;
use uuid::Uuid;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// One approval: `source` may go to `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Approval {
	pub source: FlowSource,
	pub target: FlowTarget,
	pub destination: FlowDestination,
	pub approved_by: String,
	pub approved_at: chrono::DateTime<Utc>,
}

impl Approval {
	/// The single flows this approval stands for: what the version declares to
	/// read for the target. Another version's declaration never applies, because
	/// an approval names its exact version.
	fn flows<'a>(
		&'a self,
		declared: &'a [DeclaredFlow],
	) -> impl Iterator<Item = ApprovedFlow> + 'a {
		declared
			.iter()
			.filter(|flow| flow.to == self.target)
			.flat_map(|flow| flow.read.iter().map(|read| (read, flow.coverage)))
			.map(|(read, coverage)| ApprovedFlow {
				source: self.source.clone(),
				read: read.clone(),
				destination: self.destination.clone(),
				coverage,
			})
	}
}

impl TryFrom<ScriptToolFlowRow> for Approval {
	type Error = Error;
	fn try_from(row: ScriptToolFlowRow) -> Result<Self> {
		let target: FlowTarget = row.target.parse()?;
		let destination = match (&target, row.collection_id) {
			(FlowTarget::Bell, _) => FlowDestination::RequesterBell,
			(FlowTarget::Collection(_), Some(id)) => FlowDestination::Collection { id },
			(FlowTarget::Collection(_), None) => {
				return Err(Error::Internal(
					"an approved data flow names no Collection".into(),
				));
			}
			(FlowTarget::Topic(topic), _) => FlowDestination::Topic {
				topic: topic.clone(),
			},
		};
		Ok(Self {
			source: FlowSource::try_from(row.source)?,
			target,
			destination,
			approved_by: row.approved_by,
			approved_at: row.approved_at,
		})
	}
}

/// What is approved now for `tool` when its Run works in `node`.
pub(crate) async fn approvals(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &NodeName,
	tool: &EntityRef,
) -> Result<Vec<Approval>> {
	ScriptToolFlowRow::objects()
		.filter(ScriptToolFlowRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolFlowRow::field_node().eq(node.to_string()))
		.filter(ScriptToolFlowRow::field_tool_id().eq(tool.id.clone()))
		.filter(ScriptToolFlowRow::field_tool_version().eq(tool.version.clone()))
		.filter(ScriptToolFlowRow::field_withdrawn_at().is_null())
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(Approval::try_from)
		.collect()
}

/// The approved flows of `tool` in `node`, one for each kind of data it reads.
pub(crate) async fn approved_flows(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &NodeName,
	tool: &EntityRef,
	declared: &[DeclaredFlow],
) -> Result<Vec<ApprovedFlow>> {
	if declared.is_empty() {
		return Ok(Vec::new());
	}
	Ok(approvals(tx, tenant, node, tool)
		.await?
		.iter()
		.flat_map(|approval| approval.flows(declared))
		.collect())
}

/// Takes back one approval. Returns whether there was one.
pub(crate) async fn withdraw(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(node, tool): (&NodeName, &EntityRef),
	(source, target): (&FlowSource, &FlowTarget),
	by: &str,
) -> Result<bool> {
	let mut rows = ScriptToolFlowRow::objects()
		.filter(ScriptToolFlowRow::field_tenant().eq(tenant.to_owned()))
		.filter(ScriptToolFlowRow::field_node().eq(node.to_string()))
		.filter(ScriptToolFlowRow::field_tool_id().eq(tool.id.clone()))
		.filter(ScriptToolFlowRow::field_tool_version().eq(tool.version.clone()))
		.filter(ScriptToolFlowRow::field_withdrawn_at().is_null())
		.filter(ScriptToolFlowRow::field_source().eq(source.to_string()))
		.filter(ScriptToolFlowRow::field_target().eq(target.to_string()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	for row in &mut rows {
		row.withdrawn_by = Some(by.to_owned());
		row.withdrawn_at = Some(Utc::now());
		ScriptToolFlowRow::objects()
			.save_with_executor(&mut *tx, row)
			.await
			.map_err(framework)?;
	}
	Ok(!rows.is_empty())
}

/// Approves one flow, in the place of an earlier approval of the same flow.
pub(crate) async fn approve(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(node, tool): (&NodeName, &EntityRef),
	(source, target): (&FlowSource, &FlowTarget),
	collection: Option<Uuid>,
	by: &str,
) -> Result<()> {
	withdraw(&mut *tx, tenant, (node, tool), (source, target), by).await?;
	let row = ScriptToolFlowRow {
		id: Uuid::now_v7(),
		tenant: tenant.to_owned(),
		node: node.to_string(),
		tool_id: tool.id.clone(),
		tool_version: tool.version.clone(),
		source: source.to_string(),
		target: target.to_string(),
		collection_id: collection,
		approved_by: by.to_owned(),
		approved_at: Utc::now(),
		withdrawn_by: None,
		withdrawn_at: None,
	};
	ScriptToolFlowRow::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}
