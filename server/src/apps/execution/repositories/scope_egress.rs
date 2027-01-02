//! Egress accounting shares the Run's private durable context. Admission and
//! high-water updates are serialized by the same Workspace lock as takeovers.
use super::{Store, database, denied, resolve, scope, task_of};
use aidash_application::{
	Error, Result,
	coordination::WorkspaceState,
	egress::{
		Admission, ConnectionRecord, Direction, EgressScopes, ExternalAdmission, Meter,
		RefusalTally, RequestTimes, ScopeSettings, Transfer,
	},
	ports::WorkspaceRepository,
	tenants::TenantDirectory,
	workspace_secrets::{SecretCall, endpoint_destination},
};
use aidash_capability::workspace_secret::Attach;
use aidash_domain::{
	ExecutionGeneration, TaskId,
	egress::{ExternalService, ScopeId},
	external_operations::{
		Dispatch, DispatchPermit, Receipt, ReceiptCheck, ReceiptOutcome, ReceiptSource,
		VerifiedReceipt,
	},
	ids::OperationId,
	keyless::{Destination, PermittedOrigins, destination},
};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

#[path = "scope_egress/own_task.rs"]
mod own_task;

#[derive(Clone)]
pub(super) struct DurableScopes {
	pub(super) store: Store,
	pub(super) tools: Option<aidash_application::provider_access::KeylessAccess>,
}
struct CallerTask(DurableScopes);

#[derive(Serialize, Deserialize, Default)]
struct Ledger {
	usage: BTreeMap<NaiveDate, [u64; 2]>,
	refundable: BTreeMap<String, [u64; 2]>,
	charged: BTreeMap<String, [u64; 2]>,
	forwarded: BTreeMap<String, [u64; 2]>,
	records: BTreeMap<Uuid, Value>,
	refusals: BTreeMap<String, u64>,
}

fn exhausted() -> Error {
	Error::Refused("egress_budget_exhausted".into())
}

fn index(direction: Direction) -> usize {
	match direction {
		Direction::Sent => 0,
		Direction::Received => 1,
	}
}
impl Ledger {
	fn require_room(&self, settings: &ScopeSettings, day: NaiveDate) -> Result<()> {
		let [sent, received] = self.usage.get(&day).copied().unwrap_or_default();
		if sent >= settings.budget.sent_bytes || received >= settings.budget.received_bytes {
			return Err(exhausted());
		}
		Ok(())
	}
	fn release(
		&mut self,
		generation: ExecutionGeneration,
		day: NaiveDate,
		d: usize,
		bytes: u64,
	) -> Result<()> {
		let reserved = &mut self
			.refundable
			.entry(format!("{generation}/{day}"))
			.or_default()[d];
		*reserved = reserved
			.checked_sub(bytes)
			.ok_or_else(|| Error::Invalid("Unreserved egress bytes".into()))?;
		Ok(())
	}
}

async fn account<T: Send + 'static>(
	store: &Store,
	id: ScopeId,
	change: impl FnOnce(&mut WorkspaceState, TaskId, DateTime<Utc>, &mut Ledger) -> Result<T> + Send,
) -> Result<T> {
	database::run_root(async move |outside| {
		store
			.transact(outside, id.workspace_id, move |state, now| {
				let task_id = task_of(state, id)?;
				let context = state.task(task_id)?.contexts.get(&id.run_id);
				let mut ledger = context
					.and_then(|v| v.get("egress"))
					.map(|v| serde_json::from_value(v.clone()))
					.transpose()?
					.unwrap_or_default();
				let result = change(state, task_id, now, &mut ledger)?;
				state
					.task_mut(task_id)?
					.contexts
					.entry(id.run_id)
					.or_insert_with(|| json!({}))["egress"] = serde_json::to_value(ledger)?;
				Ok(result)
			})
			.await
	})
	.await
}

impl DurableScopes {
	pub(super) async fn settings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		credential: &str,
	) -> Result<(aidash_domain::RunAuthority, ScopeSettings)> {
		if credential.starts_with("aidash-script-v1.workspace.") {
			let (auth, services) =
				crate::registry::script_scope(&self.store, outside, credential).await?;
			let tenant = self
				.store
				.workspace_tenant(outside, auth.workspace_id)
				.await?
				.ok_or_else(denied)?;
			let policy = self.store.effective_dependency_policy(tenant);
			let mut settings = scope(auth);
			settings.tenant_id = tenant;
			settings.services = Some(services);
			settings.inspect_downloads = policy.inspect_before_install;
			settings.denied_hosts = super::packages::denied_hosts_from_policy(&policy);
			// Script credentials can reach declared services through consented
			// operations. They confer no opaque CONNECT tunnel access.
			settings.allowed_hosts.allow_all = false;
			settings.allowed_hosts.hosts.clear();
			Ok((auth, settings))
		} else {
			resolve(&self.store, outside, credential).await
		}
	}

	async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		credential: &str,
		service: &str,
		permit: DispatchPermit,
	) -> Result<ExternalAdmission> {
		let (admitted, _, _) = self
			.admit_for_wire(outside, credential, service, permit)
			.await?;
		Ok(admitted)
	}

	pub(super) async fn admit_for_wire(
		&self,
		outside: &mut aidash_application::OutsideTx,
		credential: &str,
		service: &str,
		permit: DispatchPermit,
	) -> Result<(ExternalAdmission, Option<Transfer>, ScopeSettings)> {
		let (auth, settings) = self.settings(outside, credential).await?;
		let call = permit.call();
		if !settings.permits_service(service)
			|| *permit.authority() != auth
			|| call.connection_id.to_string() != service
		{
			return Err(denied());
		}
		let host = &call.destination;
		let method = if self.tools.is_none() {
			call.operation.clone()
		} else {
			"POST".into()
		};
		let definition = ExternalService {
			base_url: format!("https://{host}/"),
			methods: vec![method],
			authentication: Default::default(),
			secret: Some(format!("connection-{service}")),
			oauth_connection: None,
			limits: None,
		};
		definition.validate()?;
		let url = reqwest::Url::parse(&definition.base_url).map_err(|_| denied())?;
		if url.host_str() != Some(host.as_str()) {
			return Err(denied());
		}
		let destination = match &self.tools {
			Some(access) => access.destination(&definition.base_url)?,
			None => destination(&definition.base_url, &PermittedOrigins::default())?,
		};
		if destination == Destination::Forbidden {
			return Err(denied());
		}
		let request = Uuid::new_v4();
		// A Connection is the Tenant's. Look it up there and nowhere else.
		let tenant = self
			.store
			.read_workspace(outside, auth.workspace_id, |state, _| Ok(state.tenant.id))
			.await?;
		// A failed mint must not leave an unsettled transfer. Recheck the
		// dispatch after remote I/O before recording the admission.
		let (secret, route) = if self.store.connection_broker.is_some() {
			let grant = SecretCall {
				destination: endpoint_destination(&definition.base_url)?,
				methods: definition.methods.clone(),
				attach: Attach::Bearer,
				subject: crate::identity::run_subject(tenant, auth, request),
				max_response_bytes: Some(settings.budget.received_bytes),
			};
			let route =
				crate::identity::forward(&self.store, outside, tenant, call.connection_id, grant)
					.await?;
			(None, Some(route))
		} else {
			let (bound, secret) =
				crate::identity::credential(&self.store, outside, tenant, call.connection_id, host)
					.await?;
			if bound != *host {
				return Err(denied());
			}
			(Some(secret), None)
		};
		let (transfer, expires_at) = self
			.store
			.transact(outside, auth.workspace_id, |state, now| {
				let transfer = Transfer::admit(state, &settings, service, &permit, now)?;
				let task = state.task_mut(auth.task_id)?;
				let context = task
					.contexts
					.entry(auth.run_id)
					.or_insert_with(|| json!({}));
				let mut ledger: Ledger = context
					.get("egress")
					.map(|v| serde_json::from_value(v.clone()))
					.transpose()?
					.unwrap_or_default();
				ledger.require_room(&settings, now.date_naive())?;
				let mut path = call.target.splitn(2, '?');
				ledger.records.insert(
					request,
					json!({
						"operation_id":permit.operation_id(),"service":service,
						"execution_generation":auth.generation,"method":call.operation,
						"path":path.next(),"query_digest":path.next(),
						"sent_bytes":0,"received_bytes":0,"status":0
					}),
				);
				context["egress"] = serde_json::to_value(ledger)?;
				Ok((transfer, now + chrono::Duration::hours(1)))
			})
			.await?;
		let wire_transfer = transfer.clone();
		let wire_settings = settings.clone();
		let meter = Arc::new(ScopedMeter {
			settle_gateway: self.tools.is_none(),
			store: self.store.clone(),
			settings,
			transfer: Arc::new(transfer),
			request,
			dispatch: permit.dispatch(),
			operation: permit.operation_id(),
		});
		Ok((
			ExternalAdmission::Admitted(Box::new(Admission {
				permit,
				destination,
				request,
				service: service.into(),
				definition,
				expires_at,
				credential: secret,
				route,
				meter,
			})),
			Some(wire_transfer),
			wire_settings,
		))
	}
}

#[async_trait]
impl EgressScopes for CallerTask {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings> {
		database::run_root(async |outside| {
			self.0
				.settings(outside, credential)
				.await
				.map(|(_, scope)| scope)
		})
		.await
	}
	async fn check_active(
		&self,
		settings: &ScopeSettings,
		credential: &str,
	) -> Result<ScopeSettings> {
		let current = self.resolve(credential).await?;
		if current.id != settings.id
			|| current.execution_generation != settings.execution_generation
		{
			return Err(denied());
		}
		Ok(current)
	}
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		permit: DispatchPermit,
	) -> Result<ExternalAdmission> {
		database::run_root(async move |outside| {
			self.0.admit(outside, credential, service, permit).await
		})
		.await
	}
	async fn admit_connection(&self, settings: &ScopeSettings) -> Result<()> {
		database::run_root(async |outside| {
			self.0
				.store
				.read_workspace(outside, settings.id.workspace_id, |state, now| {
					let task = task_of(state, settings.id)?;
					state.check_egress(settings, task, now)?;
					if let Some(saved) = state
						.task(task)?
						.contexts
						.get(&settings.id.run_id)
						.and_then(|v| v.get("egress"))
					{
						serde_json::from_value::<Ledger>(saved.clone())?
							.require_room(settings, now.date_naive())?;
					}
					Ok(())
				})
				.await
		})
		.await
	}
	async fn debit(
		&self,
		s: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	) -> Result<()> {
		account(&self.0.store, s.id, |state, task, now, ledger| {
			state.check_egress(s, task, now)?;
			let d = index(direction);
			let generation = s.execution_generation;
			let record = ledger.records.get(&connection).ok_or_else(denied)?;
			if record["execution_generation"] != json!(generation)
				|| record["outcome"] != "unsettled"
			{
				return Err(denied());
			}
			let charged = &mut ledger
				.charged
				.entry(format!("{generation}/{connection}"))
				.or_default()[d];
			let delta = cumulative.saturating_sub(*charged);
			if delta == 0 {
				return Ok(());
			}
			let total = &mut ledger.usage.entry(day).or_default()[d];
			let limit = [s.budget.sent_bytes, s.budget.received_bytes][d];
			*total = total
				.checked_add(delta)
				.filter(|n| *n <= limit)
				.ok_or_else(exhausted)?;
			ledger
				.refundable
				.entry(format!("{generation}/{day}"))
				.or_default()[d] += delta;
			*charged = cumulative;
			Ok(())
		})
		.await
	}
	async fn report_forwarded(
		&self,
		s: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	) -> Result<()> {
		account(&self.0.store, s.id, |_, _, _, ledger| {
			let d = index(direction);
			let key = format!("{}/{connection}", s.execution_generation);
			let previous = ledger.forwarded.get(&key).copied().unwrap_or_default()[d];
			if cumulative <= previous {
				return Ok(());
			}
			if cumulative > ledger.charged.get(&key).copied().unwrap_or_default()[d] {
				return Err(Error::Invalid("Forwarding exceeded reservation".into()));
			}
			ledger.release(s.execution_generation, day, d, cumulative - previous)?;
			ledger.forwarded.entry(key).or_default()[d] = cumulative;
			let record = ledger.records.get_mut(&connection).ok_or_else(denied)?;
			if record["execution_generation"] != json!(s.execution_generation) {
				return Err(denied());
			}
			let key = ["sent_bytes", "received_bytes"][d];
			record[key] = json!(record[key].as_u64().unwrap_or_default().max(cumulative));
			Ok(())
		})
		.await
	}
	async fn refund(
		&self,
		s: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	) -> Result<()> {
		account(&self.0.store, s.id, |_, _, _, ledger| {
			let d = index(direction);
			ledger.release(s.execution_generation, day, d, bytes)?;
			let total = &mut ledger.usage.entry(day).or_default()[d];
			*total = total
				.checked_sub(bytes)
				.ok_or_else(|| Error::Invalid("Refund exceeded debit".into()))?;
			Ok(())
		})
		.await
	}
	async fn record(&self, r: ConnectionRecord) -> Result<()> {
		account(&self.0.store, r.scope, move |_, _, _, ledger| {
			let record = ledger.records.entry(r.id).or_default();
			if !record.is_null() {
				if record["execution_generation"] != json!(r.execution_generation)
					|| record["host"] != r.host
					|| record["port"] != r.port
				{
					return Err(denied());
				}
				if r.outcome == "unsettled" {
					return Ok(());
				}
			}
			let sent = record["sent_bytes"]
				.as_u64()
				.unwrap_or_default()
				.max(r.sent_bytes);
			let received = record["received_bytes"]
				.as_u64()
				.unwrap_or_default()
				.max(r.received_bytes);
			*record = json!({
				"execution_generation":r.execution_generation,"host":r.host,"port":r.port,
				"sent_bytes":sent,"received_bytes":received,"duration_ms":r.duration_ms,
				"admission_ms":r.admission_ms,"settle_ms":r.settle_ms,"outcome":r.outcome,
				"error":r.error,"wait_ms":r.wait_ms
			});
			Ok(())
		})
		.await
	}
	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> Result<()> {
		for t in tallies {
			account(&self.0.store, t.scope, move |_, _, _, ledger| {
				let key = format!(
					"{}/{}/{}/{}",
					t.execution_generation, t.minute, t.host, t.reason
				);
				let count = ledger.refusals.entry(key).or_default();
				*count = count.saturating_add(t.count);
				Ok(())
			})
			.await?;
		}
		Ok(())
	}
	async fn notify_many_hosts(&self, id: &ScopeId, hosts: usize) -> Result<()> {
		tracing::warn!(workspace=%id.workspace_id,run=%id.run_id,hosts,"Egress host anomaly");
		Ok(())
	}
}

pub(super) fn meter_from_wire(
	store: Store,
	settings: ScopeSettings,
	transfer: Transfer,
	request: Uuid,
	operation: OperationId,
	dispatch: Dispatch,
) -> Arc<dyn Meter> {
	Arc::new(ScopedMeter {
		settle_gateway: true,
		store,
		settings,
		transfer: Arc::new(transfer),
		request,
		operation,
		dispatch,
	})
}

#[derive(Clone)]
struct ScopedMeter {
	settle_gateway: bool,
	store: Store,
	settings: ScopeSettings,
	transfer: Arc<Transfer>,
	request: Uuid,
	operation: OperationId,
	dispatch: Dispatch,
}

impl ScopedMeter {
	async fn record_bytes(
		&self,
		direction: Direction,
		pending: usize,
		cumulative: Option<u64>,
	) -> Result<()> {
		let meter = self.clone();
		own_task::on_own_task(async move {
			let s = &meter.settings;
			// Once forwarded, settle even a late debit on the original Run.
			account(&meter.store, s.id, |state, _, now, ledger| {
				let record = ledger.records.get_mut(&meter.request).ok_or_else(denied)?;
				let d = index(direction);
				let field = ["sent_bytes", "received_bytes"][d];
				let previous = record[field].as_u64().unwrap_or_default();
				let next = cumulative
					.unwrap_or_else(|| previous.saturating_add(pending as u64))
					.max(previous);
				record[field] = json!(next);
				let total = &mut ledger.usage.entry(now.date_naive()).or_default()[d];
				*total = total.saturating_add(next - previous);
				Ok(meter
					.transfer
					.check_active(state, s, now)
					.and_then(|()| ledger.require_room(s, now.date_naive())))
			})
			.await?
		})
		.await
	}
}

#[async_trait]
impl Meter for ScopedMeter {
	async fn check_active(&self) -> Result<()> {
		let meter = self.clone();
		own_task::on_own_task(async move {
			database::run_root(async move |outside| {
				meter
					.store
					.read_workspace(outside, meter.settings.id.workspace_id, |state, now| {
						meter.transfer.check_active(state, &meter.settings, now)
					})
					.await
			})
			.await
		})
		.await
	}
	async fn charge(&self, direction: Direction, bytes: usize) -> Result<()> {
		self.record_bytes(direction, bytes, None).await
	}
	async fn charge_cumulative(
		&self,
		direction: Direction,
		pending: usize,
		cumulative: u64,
	) -> Result<()> {
		self.record_bytes(direction, pending, Some(cumulative))
			.await
	}
	async fn finish(&self, status: u16, times: RequestTimes, error: Option<&str>) -> Result<()> {
		let meter = self.clone();
		let error = error.map(str::to_owned);
		own_task::on_own_task(async move {
			account(
				&meter.store,
				meter.settings.id,
				move |state, task, now, ledger| {
					let record = ledger.records.get_mut(&meter.request).ok_or_else(denied)?;
					if record.get("duration_ms").is_some() {
						return Ok(());
					}
					record["status"] = json!(status);
					record["error"] = json!(error);
					record["duration_ms"] = json!(times.duration_ms);
					record["admission_ms"] = json!(times.admission_ms);
					record["settle_ms"] = json!(times.settle_ms);
					// Gateway errors and interrupted bodies are not receipts.
					if meter.settle_gateway && error.is_none() {
						let outcome = match status {
							200..=299 => ReceiptOutcome::Succeeded,
							429 => ReceiptOutcome::NotSent,
							408 => return Ok(()),
							400..=499 => ReceiptOutcome::Failed,
							_ => return Ok(()),
						};
						let receipt = VerifiedReceipt::new(
							meter.dispatch,
							Receipt {
								source: ReceiptSource::Response,
								reference: meter.request.to_string(),
								outcome,
								supplied_by: None,
								recorded_at: now,
							},
							ReceiptCheck::SameConnection,
						)?;
						state.settle_external(task, meter.operation, receipt, now)?;
					}
					Ok(())
				},
			)
			.await
		})
		.await
	}
}
