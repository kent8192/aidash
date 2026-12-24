//! The real response and purge share this transaction-local projection owner.
use super::*;
use crate::{Error, Result};
use aidash_domain::{
	federation::execution::admission::{
		Activation, RemoteExecutionControlState as Control, RemoteExecutionPhase as Phase,
	},
	nodes::{DeploymentId, NodeAddress},
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{OnConflict, Order};
const TABLE: &str = "authorization_remote_terminal_receipts";
use aidash_domain::federation::execution::admission::REMOTE_WAIT_SENTENCE;
struct Receipt {
	id: Uuid,
	tenant: String,
	node: String,
	source_node: String,
	grant_id: Uuid,
	activation: Value,
}
crate::native_record!(Receipt {
	id,
	tenant,
	node,
	source_node,
	grant_id,
	activation
});
fn blocked() -> Error {
	Error::Conflict("Node purge cannot verify terminal execution recovery evidence; retain the original admission and receiving trust".into())
}
fn terminal(value: &Activation) -> bool {
	matches!(
		value.phase,
		Phase::Completed | Phase::Failed | Phase::Cancelled
	) && !matches!(value.control, Control::Inactive)
		|| (matches!(value.phase, Phase::Admitted)
			&& matches!(value.control, Control::Cancelled)
			&& value.semantic_reason.is_none()
			&& value.context_reason.is_none()
			&& value.summary_exhaustion.is_none()
			&& value.causes == Default::default())
}
// Before 0310 the only allowed non-null error was the redacted sentence.
// Map it exactly as the Run backfill does, then validate the entire projection.
fn decoded(mut value: Value) -> Result<Activation> {
	use aidash_domain::run_state::{RunCauses, TerminalCause, TerminalKind};
	if let Some(error) = value
		.as_object_mut()
		.and_then(|object| object.remove("error"))
	{
		if value.get("causes").is_some() || !(error.is_null() || error == REMOTE_WAIT_SENTENCE) {
			return Err(blocked());
		}
		let mut causes = RunCauses::default();
		if !error.is_null() {
			match value["phase"].as_str() {
				Some("FAILED") => causes.end(TerminalCause::new(TerminalKind::HarnessFailure)),
				Some("CANCELLED") => causes.end(TerminalCause::new(TerminalKind::Cancelled)),
				Some("COMPLETED") => {}
				_ => return Err(blocked()),
			}
		}
		value["causes"] = serde_json::to_value(causes)?;
	}
	let activation: Activation = serde_json::from_value(value.clone()).map_err(|_| blocked())?;
	if serde_json::to_value(&activation)? != value {
		return Err(blocked());
	}
	Ok(activation)
}

fn checked(receipt: &Receipt) -> Result<Activation> {
	let activation = decoded(receipt.activation.clone())?;
	aidash_domain::tenancy::TenantName::new(&receipt.tenant).map_err(|_| blocked())?;
	if NodeAddress::parse(&receipt.source_node)
		.map_err(|_| blocked())?
		.to_string()
		!= receipt.source_node
	{
		return Err(blocked());
	}
	stored_name(&receipt.node)?;
	if activation.admission_id != receipt.id
		|| activation.run_id != receipt.id
		|| activation.grant_id != receipt.grant_id
		|| !terminal(&activation)
		|| activation.causes != activation.causes.redact(REMOTE_WAIT_SENTENCE)
	{
		return Err(blocked());
	}
	Ok(activation)
}
fn stored_name(node: &str) -> Result<aidash_domain::nodes::NodeName> {
	aidash_domain::nodes::NodeName::parse(node).map_err(|_| blocked())
}
async fn receipt(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	tenant: &str,
) -> Result<Option<Receipt>> {
	// Purge reads a receipt after it locked the Runs, and an absent receipt left
	// no lock behind.
	let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
	let resource = crate::database::lock_order::LockResource::AuthorizationRemoteTerminalReceipts;
	let behavior = crate::database::lock_order::late_in(&mut *tx, resource, &keys).await?;
	crate::database::lock_order::queries::query_optional_as(
		tx,
		resource,
		keys,
		crate::database::lock_order::LockMode::Share,
		behavior,
		Query::select()
			.column(Asterisk)
			.from(Alias::new(TABLE))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant))
			.to_owned(),
	)
	.await
}
/// Caller holds current Tenant policy before capacity/receiving-owner locks.
/// No catalog or deletion-history fallback; permanent names prove ownership.
pub(crate) async fn replay_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver: &NodeAddress,
	source: &NodeAddress,
	subject: &str,
	request: &aidash_application::federation::inbound::RequestDigest<'_>,
) -> Result<Option<Activation>> {
	let Some((id, grant)) =
		crate::apps::identity::serializers::peer_admission::cancel_request(request)
	else {
		return Ok(None);
	};
	if !subject.is_empty()
		|| super::super::tenant_deletions::is_deleted(tx, tenant).await?
		|| super::super::node_registrations::name_tenant(tx, receiver.node.as_str())
			.await?
			.as_deref()
			!= Some(tenant)
	{
		return Ok(None);
	}
	match crate::apps::identity::models::AuthorizationBundle::lock_snapshot(tx, tenant, false).await
	{
		Err(Error::NotFound(_) | Error::TenantDeleted) => return Ok(None),
		other => {
			other?;
		}
	}
	let Some(saved) = receipt(tx, id, tenant).await? else {
		return Ok(None);
	};
	let activation = checked(&saved)?;
	if saved.node != receiver.node.as_str()
		|| saved.source_node != source.to_string()
		|| saved.grant_id != grant
	{
		return Ok(None);
	}
	Ok(Some(activation))
}
/// Existing evidence must agree with the same locked authoritative projection
/// both before physical unlink and when the response/Rows owner persists it.
fn agrees(saved: &Receipt, record: &Record, activation: &Activation) -> Result<()> {
	let retained = checked(saved)?;
	if saved.id != record.id
		|| saved.tenant != record.tenant
		|| saved.node != record.node
		|| saved.source_node != record.source_node
		|| saved.grant_id != record.grant_id
		|| &retained != activation
	{
		return Err(blocked());
	}
	Ok(())
}
async fn persist(
	tx: &mut dyn TransactionExecutor,
	record: &Record,
	activation: &Activation,
) -> Result<()> {
	let value = serde_json::to_value(activation)?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new(TABLE))
		.columns(
			[
				"id",
				"tenant",
				"node",
				"source_node",
				"grant_id",
				"activation",
			]
			.map(Alias::new),
		)
		.values_panic([
			Expr::value(record.id),
			Expr::value(record.tenant.clone()),
			Expr::value(record.node.clone()),
			Expr::value(record.source_node.clone()),
			Expr::value(record.grant_id),
			Expr::value(value.clone()),
		])
		.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	let saved = receipt(tx, record.id, &record.tenant)
		.await?
		.ok_or_else(blocked)?;
	agrees(&saved, record, activation)
}
/// Project from the exact locked admission and its actual Run, never a cached response.
/// A terminal projection is compact; output/context/description are not retained.
async fn project(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	record: &Record,
) -> Result<Activation> {
	let source = NodeAddress::parse(&record.source_node).map_err(|_| blocked())?;
	let receiver = deployment.node(stored_name(&record.node)?);
	let description: Description =
		serde_json::from_value(record.description.clone()).map_err(|_| blocked())?;
	if source.to_string() != record.source_node
		|| source == receiver
		|| description.grant_id != record.grant_id
		|| description.source_node != record.source_node
		|| description.target_node != receiver.to_string()
		|| description.task.id != record.task_id
	{
		return Err(blocked());
	}
	let keys = vec![crate::database::lock_order::LockKey::Uuid(record.id)];
	let resource = crate::database::lock_order::LockResource::TaskExecutions;
	let behavior = crate::database::lock_order::late_in(&mut *tx, resource, &keys).await?;
	let raw: Option<aidash_domain::run_state::RawRun> =
		crate::database::lock_order::queries::query_optional_record(
			&mut *tx,
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			Query::select()
				.column(Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(record.id)))
				.and_where(Expr::col("tenant").eq(record.tenant.clone()))
				.to_owned(),
		)
		.await?;
	let (
		phase,
		control,
		semantic_reason,
		context_reason,
		summary_exhaustion,
		causes,
		declinable_call,
		wait,
	) = if let Some(raw) = raw {
		let state: State = Record {
			cancelled: record.cancelled,
			id: record.id,
			node: record.node.clone(),
			source_node: record.source_node.clone(),
			grant_id: record.grant_id,
			task_id: record.task_id,
			tenant: record.tenant.clone(),
			credential_id: record.credential_id,
			subject_chain: record.subject_chain.clone(),
			description: record.description.clone(),
		}
		.into();
		if raw.metadata.node != receiver.node || !state.matches_run(&raw.metadata, &description) {
			return Err(blocked());
		}
		let run = raw.inspect();
		// Only cancellation delivery and terminal Runs can be projected here.
		if !run.phase().is_terminal() && run.control != aidash_domain::RunControl::Cancelled {
			return Err(blocked());
		}
		let wait = project_wait(tx, &run, false).await?;
		let summary_exhaustion = (run.control == aidash_domain::RunControl::Paused
			&& !run.phase().is_terminal())
		.then_some(run.recovery.as_ref())
		.flatten()
		.filter(|r| {
			r.context_reason
				== Some(aidash_domain::context::recovery::Failure::SummaryAllowanceExhausted)
		})
		.and_then(|r| r.summary_exhaustion);
		(
			run.phase().into(),
			run.control.into(),
			run.recovery.as_ref().and_then(|r| r.semantic_reason),
			run.recovery.as_ref().and_then(|r| r.context_reason),
			summary_exhaustion,
			run.causes.redact(REMOTE_WAIT_SENTENCE),
			run.declinable_call.clone(),
			wait,
		)
	} else if record.cancelled {
		(
			Phase::Admitted,
			Control::Cancelled,
			None,
			None,
			None,
			Default::default(),
			None,
			PeerWait::default(),
		)
	} else {
		return Err(blocked());
	};
	Ok(Activation {
		wait_resolver: wait.wait_resolver,
		intervention: wait.intervention,
		grant_id: record.grant_id,
		admission_id: record.id,
		run_id: record.id,
		phase,
		control,
		semantic_reason,
		context_reason,
		summary_exhaustion,
		causes,
		declinable_call,
	})
}
/// The response owner calls this before committing; purge uses the same projection.
pub(super) async fn response_in(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	record: &Record,
) -> Result<Activation> {
	let activation = project(tx, deployment, record).await?;
	if terminal(&activation) {
		persist(tx, record, &activation).await?;
	}
	Ok(activation)
}
/// Preflight validates every planned receipt before files; Rows captures first,
/// before registration dependencies and the destructive CTID snapshot are computed.
pub(crate) async fn purge_in(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	tenant: &str,
	node: &str,
	capture: bool,
) -> Result<Vec<String>> {
	let records: Vec<Record> = crate::database::lock_order::queries::query_all_as(
		&mut *tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node))
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	// Pre-lock receipts (1339) before runs (1720) in ascending ID order so
	// multiple admissions in one purge never invert 1720 -> 1339.
	if !records.is_empty() {
		let ids: Vec<Uuid> = records.iter().map(|record| record.id).collect();
		crate::database::lock_order::query_all(
			&mut *tx,
			crate::database::lock_order::LockResource::AuthorizationRemoteTerminalReceipts,
			ids.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(TABLE))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
				.order_by(Alias::new("id"), Order::Asc)
				.to_owned(),
			None,
			Some("id"),
		)
		.await?;
		crate::database::lock_order::query_all(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			ids.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
				.order_by(Alias::new("id"), Order::Asc)
				.to_owned(),
			None,
			Some("id"),
		)
		.await?;
	}
	let mut sources = Vec::new();
	for record in records {
		let activation = project(tx, deployment, &record).await?;
		if !terminal(&activation) {
			return Err(blocked());
		}
		if let Some(saved) = receipt(tx, record.id, &record.tenant).await? {
			agrees(&saved, &record, &activation)?;
		}
		if capture {
			persist(tx, &record, &activation).await?;
		}
		sources.push(record.source_node);
	}
	Ok(sources)
}
/// Validate all retained evidence and return only its exact original Home sources.
pub(crate) async fn sources_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
) -> Result<Vec<String>> {
	let keys = vec![crate::database::lock_order::LockKey::Text(format!(
		"{tenant}:{node}"
	))];
	let resource = crate::database::lock_order::LockResource::AuthorizationRemoteTerminalReceipts;
	let behavior = crate::database::lock_order::late_in(&mut *tx, resource, &keys).await?;
	let saved: Vec<Receipt> = crate::database::lock_order::queries::query_all_as(
		&mut *tx,
		resource,
		keys,
		crate::database::lock_order::LockMode::Share,
		behavior,
		Query::select()
			.column(Asterisk)
			.from(Alias::new(TABLE))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node))
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	saved
		.into_iter()
		.map(|r| {
			checked(&r)?;
			Ok(r.source_node)
		})
		.collect()
}

#[cfg(test)]
#[test]
fn legacy_receipts_accept_only_the_original_redacted_projection() {
	use serde_json::json;
	let mut saved = json!({"grant_id":Uuid::nil(),"admission_id":Uuid::nil(),"run_id":Uuid::nil(),
		"phase":"FAILED","control":"ACTIVE","semantic_reason":null,"error":null});
	assert_eq!(decoded(saved.clone()).unwrap().causes, Default::default());
	saved["error"] = json!(REMOTE_WAIT_SENTENCE);
	assert_eq!(
		decoded(saved.clone()).unwrap().causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::HarnessFailure)
	);
	saved["error"] = json!("private");
	assert!(decoded(saved.clone()).is_err());
	saved["error"] = Value::Null;
	saved["causes"] = json!({});
	assert!(decoded(saved).is_err());
}
