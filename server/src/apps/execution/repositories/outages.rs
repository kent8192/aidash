//! Tenant-scoped coordination of real dependency retries. The database lock
//! covers only election or settlement. External I/O occurs between the two.
use super::super::models::dependency_outages::DependencyOutage;
use crate::{Result, store::Store};
use aidash_application::{recovery::DependencyWait, tenancy::TenancyScope};
use chrono::{Duration, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::{Model, execution::convert_values},
	query::{Alias, IntoValue, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) use aidash_domain::outages::Ticket;
use aidash_domain::outages::{Probe, State};
#[cfg(test)]
use std::collections::BTreeSet;
pub(crate) struct Gate {
	pool: crate::database::native::Pool,
	tenant: String,
	kind: &'static str,
	id: String,
	run: Uuid,
}

impl Gate {
	pub(crate) fn new(
		pool: &crate::database::native::Pool,
		tenant: &str,
		kind: &'static str,
		parts: &[&str],
		run: Uuid,
	) -> Self {
		let mut hash = Sha256::new();
		for part in [tenant, kind].into_iter().chain(parts.iter().copied()) {
			hash.update((part.len() as u64).to_be_bytes());
			hash.update(part.as_bytes());
		}
		Self {
			pool: pool.clone(),
			tenant: tenant.to_owned(),
			kind,
			id: format!("{:x}", hash.finalize()),
			run,
		}
	}

	async fn change<T: Send>(&self, change: impl FnOnce(&mut State) -> T + Send) -> Result<T> {
		let scope = TenancyScope::tenant(&self.tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		let load = || {
			DependencyOutage::objects()
				.filter(DependencyOutage::field_id().eq(self.id.clone()))
				.filter(DependencyOutage::field_tenant().eq(self.tenant.clone()))
				.select_for_update()
		};
		let mut row = load()
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		if row.is_none() {
			let (sql, values) = Query::insert()
				.into_table(Alias::new(DependencyOutage::table_name()))
				.columns(["id", "tenant", "kind", "state"].map(Alias::new))
				.values_panic([
					IntoValue::into_value(self.id.as_str()),
					IntoValue::into_value(self.tenant.as_str()),
					IntoValue::into_value(self.kind),
					IntoValue::into_value(serde_json::to_value(State::default())?),
				])
				.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
				.build(PostgresQueryBuilder);
			reinhardt::db::backends::TransactionExecutor::execute(
				&mut *tx,
				&sql,
				convert_values(values),
			)
			.await?;
			row = load()
				.all_with_executor(&mut *tx)
				.await
				.map_err(FrameworkError::from)?
				.pop();
		}
		let row = row.ok_or_else(|| crate::Error::Conflict("dependency scope changed".into()))?;
		let mut state: State = serde_json::from_value(row.state.0.clone())?;
		let result = change(&mut state);
		let updated = serde_json::to_value(state)?;
		if updated != row.state.0 {
			save_state(&mut *tx, &self.id, updated).await?;
		}
		tx.commit().await?;
		Ok(result)
	}

	fn probe(&self) -> Probe<'_> {
		Probe {
			kind: self.kind,
			run: self.run,
			now: Utc::now(),
		}
	}
	pub(super) async fn admit(&self, timeout: Duration) -> aidash_application::Result<Ticket> {
		self.admit_with(timeout, |wait| {
			aidash_application::Error::Port(Box::new(wait))
		})
		.await
	}

	async fn admit_with(
		&self,
		timeout: Duration,
		on_wait: fn(DependencyWait) -> aidash_application::Error,
	) -> aidash_application::Result<Ticket> {
		let decision = self
			.change(|state| self.probe().admit(state, timeout, Uuid::new_v4()))
			.await?;
		decision.map_err(on_wait)
	}

	pub(super) async fn failed(
		&self,
		ticket: Ticket,
		reason: &str,
		minimum: Duration,
	) -> Result<Option<DependencyWait>> {
		self.failed_with_owner(ticket, reason, minimum, None).await
	}

	async fn failed_with_owner(
		&self,
		ticket: Ticket,
		reason: &str,
		minimum: Duration,
		asked: Option<&str>,
	) -> Result<Option<DependencyWait>> {
		self.change(|state| {
			self.probe()
				.failed(state, ticket, reason, minimum, asked, Uuid::new_v4())
		})
		.await
	}

	pub(super) async fn answered(&self, ticket: Ticket) {
		if ticket.lease.is_none() {
			return;
		}
		let result = self
			.change(|state| self.probe().answered(state, ticket))
			.await;
		if let Err(error) = result {
			// The caller must keep its actual successful receipt. Lease expiry
			// guarantees that the remaining waiters can elect a new representative.
			tracing::warn!(%error, "could not settle dependency retry");
		}
	}
}

use aidash_application::ports::capabilities::{
	execution_pod::{
		self, ExecutionPodError, ExecutionPodErrorCode as Code, PodReceipt, RunnerTimeout,
	},
	pod_operations::{PodAdmission, PodContext},
};

pub(super) struct PodGates {
	pub pod: Gate,
	pub runner: Gate,
}

#[async_trait::async_trait]
impl PodAdmission for PodGates {
	async fn ensure(&self, pod: &PodContext) -> execution_pod::Result<PodReceipt> {
		// Ensure is idempotent. Command submission and receipt reconciliation
		// stay outside the gate and retain their own delivery evidence.
		let timeout = Duration::seconds(1900);
		let runner_ticket = self.runner.admit(timeout).await?;
		let pod_ticket = match self.pod.admit(timeout).await {
			Ok(ticket) => ticket,
			Err(error) => {
				self.runner.yield_retry(runner_ticket).await;
				return Err(error.into());
			}
		};
		let response = {
			let renewal = async {
				loop {
					tokio::time::sleep(std::time::Duration::from_secs(30)).await;
					self.runner.renew(runner_ticket).await;
					self.pod.renew(pod_ticket).await;
				}
			};
			tokio::select! {
				response = pod.runtime.ensure(&pod.settings) => response,
				_ = renewal => unreachable!("the lease renewal loop never finishes"),
			}
		};
		let runner_failure = match &response {
			Err(ExecutionPodError::Transport(aidash_application::Error::Port(error)))
				if error.is::<RunnerTimeout>() =>
			{
				Some("timeout")
			}
			Err(ExecutionPodError::Transport(
				aidash_application::Error::Upstream(_)
				| aidash_application::Error::Internal(_)
				| aidash_application::Error::Unavailable(_),
			)) => Some("transport"),
			Err(ExecutionPodError::Remote {
				code: Code::RunnerDiskFull,
				..
			}) => Some("runner_disk_full"),
			Err(ExecutionPodError::Remote {
				code: Code::RunnerUnavailable,
				..
			}) => Some("runner_unavailable"),
			Err(ExecutionPodError::Remote {
				code: Code::RunnerProtocolMismatch,
				..
			}) => Some("version_skew"),
			_ => None,
		};
		if let Some(reason) = runner_failure {
			self.pod.yield_retry(pod_ticket).await;
			if let Some(wait) = self
				.runner
				.failed(runner_ticket, reason, Duration::zero())
				.await
				.map_err(aidash_application::Error::from)?
			{
				return Err(aidash_application::Error::Port(Box::new(wait)).into());
			}
		} else {
			if matches!(response, Ok(_) | Err(ExecutionPodError::Remote { .. })) {
				self.runner.answered(runner_ticket).await;
			} else {
				self.runner.yield_retry(runner_ticket).await;
			}
			match &response {
				Err(ExecutionPodError::Remote {
					code:
						code @ (Code::StartupTimeout
						| Code::AdmissionUnverified
						| Code::AdmissionFailed
						| Code::StartupFailed
						| Code::VolumeAttachFailed
						| Code::VolumeMountFailed
						| Code::VolumeUnprovisionable
						| Code::SettingsMismatch
						| Code::CapacityMismatch
						| Code::ImagePull
						| Code::ImageMissing
						| Code::ImageUnauthorized
						| Code::CrashLoop
						| Code::NodeLost
						| Code::Unschedulable
						| Code::PodUpdating
						| Code::PodUnavailable),
					message,
					..
				}) => {
					let asked = match code {
						Code::VolumeUnprovisionable => Some("operator"),
						Code::SettingsMismatch | Code::CapacityMismatch => Some("manager"),
						_ => ["manager", "operator"]
							.into_iter()
							.find(|who| message.ends_with(&format!("{who} action required"))),
					};
					if let Some(wait) = self
						.pod
						.failed_with_owner(pod_ticket, &code.to_string(), Duration::zero(), asked)
						.await
						.map_err(aidash_application::Error::from)?
					{
						return Err(aidash_application::Error::Port(Box::new(wait)).into());
					}
				}
				Ok(_) => self.pod.answered(pod_ticket).await,
				_ => self.pod.yield_retry(pod_ticket).await,
			}
		}
		response
	}

	async fn refused(
		&self,
		_context: &PodContext,
		code: &Code,
		_message: &str,
	) -> aidash_application::Result<Option<DependencyWait>> {
		let (gate, reason) = match code {
			Code::RunnerDiskFull => (&self.runner, "runner_disk_full".to_owned()),
			Code::PodUnavailable | Code::PodUpdating => (&self.pod, code.to_string()),
			_ => return Ok(None),
		};
		Ok(Some(
			gate.refused(&reason)
				.await
				.map_err(aidash_application::Error::from)?,
		))
	}
}

impl Gate {
	// A different dependency or a personal refusal prevented the real retry.
	// Leave the circuit open, allowing a different Run to take over.
	pub(super) async fn yield_retry(&self, ticket: Ticket) {
		if ticket.lease.is_some() {
			let result = self
				.change(|state| self.probe().yield_retry(state, ticket))
				.await;
			if let Err(error) = result {
				tracing::warn!(%error, "could not release dependency retry");
			}
		}
	}

	/// Keep the representative lease alive while its probe still runs.
	pub(super) async fn renew(&self, ticket: Ticket) {
		if ticket.lease.is_none() {
			return;
		}
		let result = self.change(|state| self.probe().renew(state, ticket)).await;
		if let Err(error) = result {
			tracing::warn!(%error, "could not renew dependency retry lease");
		}
	}

	/// Open or join the shared Outage for a refusal raised before a probe.
	pub(super) async fn refused(&self, reason: &str) -> Result<DependencyWait> {
		self.change(|state| self.probe().refused(state, reason))
			.await
	}
}

use aidash_application::ports::{InferenceProgressSink, ModelProvider};
use aidash_domain::{
	model::ModelConfig,
	provider::{ModelRequest, ModelResponse},
};
use std::sync::Arc;

pub(crate) struct RunProvider {
	pub store: Store,
	pub run: Uuid,
	pub tenant: String,
	pub config: ModelConfig,
	pub inner: Arc<dyn ModelProvider>,
}

impl RunProvider {
	/// Record the Throttle on the Run's pending Inference Attempt and say whether
	/// the Run belongs to a Work Queue item's Task tree.
	async fn note_throttle(
		&self,
		throttle: &aidash_application::recovery::ProviderThrottle,
	) -> Result<bool> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(&self.tenant)?)
			.await?;
		super::work_queue_signals::record_throttle(
			tx.as_mut(),
			self.run,
			throttle.status,
			throttle.retry_after,
		)
		.await?;
		let queue_item =
			super::work_queue_signals::run_is_queue_item(tx.as_mut(), self.run).await?;
		tx.commit().await?;
		Ok(queue_item)
	}

	async fn gate(&self) -> aidash_application::Result<Gate> {
		// Catalog names alone do not identify a quota domain. Admission pins
		// the actual credential or connection separately for each Run.
		let pin = if let Some(name) = self.config.plan_connection.as_deref() {
			let provider = aidash_domain::provider_credentials::Provider::plan(name)?;
			crate::apps::identity::repositories::plan_connections::pinned(
				&self.store.control_pool,
				&self.tenant,
				self.run,
				provider,
			)
			.await?
			.connection
			.to_string()
		} else if let Some(name) = self.config.provider_credential.as_deref() {
			use crate::apps::identity::models::provider_credentials::RunProviderCredential as Pin;
			let mut tx = self
				.store
				.control_pool
				.begin(&TenancyScope::tenant(&self.tenant)?)
				.await?;
			let pin = Pin::objects()
				.filter(Pin::field_run_id().eq(self.run))
				.filter(Pin::field_provider().eq(name))
				.filter(Pin::field_tenant().eq(self.tenant.as_str()))
				.all_with_executor(&mut *tx)
				.await
				.map_err(FrameworkError::from)
				.map_err(crate::Error::from)?
				.pop()
				.ok_or_else(|| aidash_application::Error::ProviderUnbound {
					provider: name.to_string(),
				})?;
			tx.commit().await?;
			pin.provider_credential_id.to_string()
		} else {
			String::from("keyless")
		};
		Ok(Gate::new(
			&self.store.pool,
			&self.tenant,
			"Provider",
			&[&self.config.provider, &self.config.endpoint, &pin],
			self.run,
		))
	}
}

#[async_trait::async_trait]
impl ModelProvider for RunProvider {
	async fn infer(
		&self,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> aidash_application::Result<ModelResponse> {
		aidash_application::model_calls::PlanRetry::unmetered(self, request, progress).await
	}

	async fn infer_attempt(
		&self,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut aidash_application::model_calls::PlanRetry,
	) -> aidash_application::Result<ModelResponse> {
		use aidash_application::Error;
		let gate = self.gate().await?;
		let deadline = Duration::seconds(self.config.request_timeout()?.as_secs() as i64);
		// The gate can report the very same wait after a physical request.
		// Only a denial here proves there was no dispatch to count.
		let ticket = gate
			.admit_with(deadline, |wait| {
				Error::Port(Box::new(
					aidash_application::recovery::ProviderAdmissionWait(wait),
				))
			})
			.await?;
		let result = self.inner.infer_attempt(request, progress, retry).await;
		// A Throttle of a Work Queue item's Run is no outage: the Run waits for its
		// own `Retry-After` and the other Runs go on (#1403 decisions 7 and 10).
		let throttle = match &result {
			Err(error) => error.provider_throttle().cloned(),
			Ok(_) => None,
		};
		// Bookkeeping must not strand the gate ticket: a failed write only means
		// the Run is treated as an ordinary one.
		let skip_gate = match &throttle {
			Some(throttle) => match self.note_throttle(throttle).await {
				Ok(queue_item) => queue_item,
				Err(error) => {
					tracing::warn!(run_id = %self.run, %error, "could not record the Throttle");
					false
				}
			},
			None => false,
		};
		let failure = match &result {
			Err(Error::Plan(aidash_domain::plan_connections::Failure::UsageLimit)) => {
				Some(("plan_allowance", Duration::hours(1)))
			}
			Err(Error::ProviderRejected {
				status: 502..=504, ..
			}) => Some(("unavailable", Duration::zero())),
			Err(Error::Port(source)) => {
				if let Some(throttle) = &throttle {
					(!skip_gate).then(|| {
						(
							if throttle.status == 429 {
								"rate_limit"
							} else {
								"unavailable"
							},
							throttle
								.retry_after
								.and_then(|delay| Duration::from_std(delay).ok())
								.unwrap_or_else(Duration::zero),
						)
					})
				} else {
					source
						.downcast_ref::<aidash_application::recovery::ProviderBackoff>()
						.map(|backoff| {
							(
								if backoff.status == 429 {
									"rate_limit"
								} else {
									"unavailable"
								},
								backoff.minimum,
							)
						})
				}
			}
			_ => None,
		};
		if let Some((reason, minimum)) = failure {
			if let Some(wait) = gate.failed(ticket, reason, minimum).await? {
				return Err(Error::Port(Box::new(wait)));
			}
		} else if result.is_ok() {
			gate.answered(ticket).await;
		} else {
			gate.yield_retry(ticket).await;
		}
		result
	}
}

use crate::apps::execution::capabilities::serializers::capacity::OutageRow;
use aidash_application::tenancy::DeploymentScopeReason;

// Select open incidents only. The API never returns quota-domain identifiers,
// endpoint addresses, credential material or the whole membership journal.
pub(crate) async fn list(
	pool: &crate::database::native::Pool,
	scope: DeploymentScopeReason,
) -> Result<Vec<OutageRow>> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut tx = pool.begin(&TenancyScope::Deployment(scope)).await?;
	let sql = Query::select()
		.columns(["id", "tenant", "kind", "state"].map(Alias::new))
		.from(Alias::new("dependency_outages"))
		.and_where(Expr::cust("state->>'open'").is_not_null())
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(String, String, String, serde_json::Value)> =
		crate::database::native::query_as(&sql)
			.columns(&["id", "tenant", "kind", "state"])
			.fetch_all(&mut *tx)
			.await?;
	tx.commit().await?;
	let mut outages = Vec::with_capacity(rows.len());
	for (id, tenant, kind, state) in rows {
		if let Some(open) = serde_json::from_value::<State>(state)?.open {
			outages.push(OutageRow {
				id,
				tenant,
				kind,
				reason: open.reason,
				asked: open.asked,
				since: open.started,
				next_try: open.lease.map_or(open.due, |(_, expiry)| expiry),
				representative: open.representative,
				waiting: open.members.len(),
			});
		}
	}
	outages.sort_by_key(|row| row.since);
	Ok(outages)
}

#[async_trait::async_trait]
impl aidash_application::ports::decision::ApprovalRecovery for Gate {
	async fn judge(
		&self,
		gate: &aidash_application::decision::DecisionGate<'_>,
		judgement: &aidash_application::decision::Judgement<'_>,
	) -> aidash_application::Result<aidash_application::decision::Ruling> {
		let routes = judgement.decider.config.routes.len().max(1) as i64;
		let ticket = self.admit(Duration::seconds(60 * routes)).await?;
		let result = gate.judge_approval(judgement).await;
		match &result {
			Err(aidash_application::Error::DeciderOutage) => {
				if let Some(wait) = self.failed(ticket, "unavailable", Duration::zero()).await? {
					return Err(aidash_application::Error::Port(Box::new(wait)));
				}
			}
			Ok(aidash_application::decision::Ruling::Decided(evidence))
				if evidence.route.is_some() =>
			{
				self.answered(ticket).await
			}
			_ => self.yield_retry(ticket).await,
		}
		result
	}
}

async fn save_state(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: &str,
	state: serde_json::Value,
) -> Result<()> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let (sql, values) = Query::update()
		.table(Alias::new(DependencyOutage::table_name()))
		.value(Alias::new("state"), state)
		.and_where(Expr::col("id").eq(id.to_owned()))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Release a paused or cancelled Run in the same transaction as the control
/// decision. Lock matching dependencies in stable order across cascades.
pub(super) async fn detach(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<()> {
	use reinhardt::query::{Expr, LockType, Order, SimpleExpr};
	let member = serde_json::json!([run]);
	let sql = Query::select()
		.columns(["id", "state"].map(Alias::new))
		.from(Alias::new(DependencyOutage::table_name()))
		.and_where(SimpleExpr::CustomWithExpr(
			"((state->'open'->'members') @> ?::jsonb OR COALESCE(state->'release'->'members', state->'release'->2) @> ?::jsonb)".into(),
			vec![
				Expr::value(member.clone()).into(),
				Expr::value(member).into(),
			],
		))
		.order_by(Alias::new("id"), Order::Asc)
		.lock(LockType::Update)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(String, serde_json::Value)> = crate::database::native::query_as(&sql)
		.columns(&["id", "state"])
		.fetch_all(&mut *tx)
		.await?;
	for (id, value) in rows {
		let mut state: State = serde_json::from_value(value)?;
		state.detach(run, Utc::now());
		save_state(tx, &id, serde_json::to_value(state)?).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
