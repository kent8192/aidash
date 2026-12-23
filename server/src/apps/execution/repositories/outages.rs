//! Tenant-scoped coordination of real dependency retries. The database lock
//! covers only election or settlement. External I/O occurs between the two.
use super::super::models::dependency_outages::DependencyOutage;
use crate::{
	Result,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	store::Store,
};
use aidash_application::{recovery::DependencyWait, tenancy::TenancyScope};
use chrono::{DateTime, Duration, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::{Model, execution::convert_values},
	query::{Alias, IntoValue, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

type Time = DateTime<Utc>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Open {
	started: Time,
	reason: String,
	attempt: u32,
	due: Time,
	representative: Uuid,
	lease: Option<(Uuid, Time)>,
	members: BTreeSet<Uuid>,
	#[serde(default)]
	joined: BTreeMap<Uuid, Time>,
	#[serde(default)]
	asked: Option<String>,
}

/// Members stay parked until their first resumed call ends, or their slot
/// expires when no call started.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct ProviderRelease {
	since: Time,
	members: BTreeSet<Uuid>,
	// A fixed cohort. A lost worker lease allows only the same member to retry.
	cohort: BTreeMap<Uuid, Option<(Uuid, Time)>>,
	#[serde(default)]
	confirmed: BTreeSet<Uuid>,
	/// When a cohort slot was granted but its member has not called yet.
	#[serde(default)]
	idle: BTreeMap<Uuid, Time>,
}

impl ProviderRelease {
	fn new(since: Time, members: BTreeSet<Uuid>) -> Self {
		let mut release = Self {
			since,
			members,
			cohort: BTreeMap::new(),
			confirmed: BTreeSet::new(),
			idle: BTreeMap::new(),
		};
		release.select_cohort(since);
		release
	}

	fn select_cohort(&mut self, now: Time) {
		if self.cohort.is_empty() {
			for id in self.members.iter().take(5) {
				self.cohort.insert(*id, None);
				self.idle.insert(*id, now);
			}
		}
	}

	fn remove(&mut self, run: Uuid, now: Time) {
		self.members.remove(&run);
		self.cohort.remove(&run);
		self.idle.remove(&run);
		self.select_cohort(now);
	}

	/// A slot may not hold the next group for more than a minute without a call.
	fn expire(&mut self, now: Time) {
		let expired: Vec<Uuid> = self
			.cohort
			.iter()
			.filter_map(|(run, slot)| match slot {
				Some((_, until)) => (*until <= now).then_some(*run),
				None => (*self.idle.get(run).unwrap_or(&self.since) + Duration::seconds(60) <= now)
					.then_some(*run),
			})
			.collect();
		for run in expired {
			self.members.remove(&run);
			self.cohort.remove(&run);
			self.idle.remove(&run);
		}
		self.select_cohort(now);
	}

	fn holds(&self, run: Uuid, lease: Uuid) -> bool {
		matches!(self.cohort.get(&run), Some(Some((id, _))) if *id == lease)
	}
}

// Read release rows written by the earlier time-window implementation.
fn read_release<'de, D: serde::Deserializer<'de>>(
	d: D,
) -> std::result::Result<Option<ProviderRelease>, D::Error> {
	#[derive(Deserialize)]
	#[serde(untagged)]
	enum Stored {
		Cohort(ProviderRelease),
		Window((Time, u8, BTreeSet<Uuid>)),
	}
	Ok(
		Option::<Stored>::deserialize(d)?.map(|stored| match stored {
			Stored::Cohort(release) => release,
			Stored::Window((since, _, members)) => ProviderRelease::new(since, members),
		}),
	)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct State {
	generation: u64,
	open: Option<Open>,
	#[serde(default, deserialize_with = "read_release")]
	release: Option<ProviderRelease>,
}

#[derive(Clone, Copy)]
pub(super) struct Ticket {
	generation: u64,
	lease: Option<Uuid>,
}

#[derive(Clone)]
pub(crate) struct Gate {
	pool: crate::database::native::Pool,
	tenant: String,
	kind: &'static str,
	id: String,
	run: Uuid,
}

impl Gate {
	pub(crate) fn scope_id(tenant: &str, kind: &str, parts: &[&str]) -> String {
		let mut hash = Sha256::new();
		for part in [tenant, kind].into_iter().chain(parts.iter().copied()) {
			hash.update((part.len() as u64).to_be_bytes());
			hash.update(part.as_bytes());
		}
		format!("{:x}", hash.finalize())
	}

	pub(crate) fn new(
		pool: &crate::database::native::Pool,
		tenant: &str,
		kind: &'static str,
		parts: &[&str],
		run: Uuid,
	) -> Self {
		let id = Self::scope_id(tenant, kind, parts);
		Self {
			pool: pool.clone(),
			tenant: tenant.to_owned(),
			kind,
			id,
			run,
		}
	}

	async fn change<T: Send>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		change: impl FnOnce(&mut State) -> T + Send,
	) -> Result<T> {
		let scope = TenancyScope::tenant(&self.tenant)?;
		self.pool
			.scoped_with(outside, &scope, async |tx| {
				async fn load_row(
					tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
					id: &str,
					tenant: &str,
				) -> Result<Option<DependencyOutage>> {
					use reinhardt::query::ExprTrait as _;
					lock_order::queries::query_optional_model::<DependencyOutage>(
						tx,
						LockResource::DependencyOutages,
						vec![LockKey::Text(id.to_owned())],
						LockMode::Update,
						None,
						reinhardt::query::Query::select()
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(Alias::new(DependencyOutage::table_name()))
							.and_where(reinhardt::query::Expr::col("id").eq(id))
							.and_where(reinhardt::query::Expr::col("tenant").eq(tenant))
							.to_owned(),
					)
					.await
				}
				let mut row = load_row(&mut **tx, &self.id, &self.tenant).await?;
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
						&mut **tx,
						&sql,
						convert_values(values),
					)
					.await?;
					row = load_row(&mut **tx, &self.id, &self.tenant).await?;
				}
				let row =
					row.ok_or_else(|| crate::Error::Conflict("dependency scope changed".into()))?;
				let mut state: State = serde_json::from_value(row.state.0.clone())?;
				let result = change(&mut state);
				let updated = serde_json::to_value(state)?;
				if updated != row.state.0 {
					save_state(&mut **tx, &self.id, updated).await?;
				}
				Ok(result)
			})
			.await
	}

	fn wait(
		&self,
		reason: &str,
		started_at: Time,
		next_try: Time,
		asked: Option<&str>,
	) -> DependencyWait {
		DependencyWait {
			service: self.kind.into(),
			reason: reason.to_owned(),
			asked: asked.map(str::to_owned),
			started_at,
			next_try,
		}
	}

	/// How long a representative lease survives without a renewal. The probe
	/// renews it while it runs, so a crashed representative frees the others after
	/// three cadences instead of the whole probe timeout.
	fn lease_span(&self) -> Duration {
		if matches!(self.kind, "Execution Pod" | "Runner") {
			Duration::seconds(90)
		} else {
			Duration::minutes(15)
		}
	}

	pub(super) async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		timeout: Duration,
	) -> aidash_application::Result<Ticket> {
		self.admit_with(outside, timeout, |wait| {
			aidash_application::Error::Port(Box::new(wait))
		})
		.await
	}

	async fn admit_with(
		&self,
		outside: &mut aidash_application::OutsideTx,
		timeout: Duration,
		on_wait: fn(DependencyWait) -> aidash_application::Error,
	) -> aidash_application::Result<Ticket> {
		let decision = self
			.change(outside, |state| {
				let now = Utc::now();
				if let Some(open) = &mut state.open {
					let since = *open.joined.entry(self.run).or_insert(
						if open.members.contains(&self.run) {
							open.started
						} else {
							now
						},
					);
					open.members.insert(self.run);
					let due = open.lease.map_or(open.due, |(_, expiry)| expiry);
					// Give the elected Run two seconds to claim a due retry. A cancelled
					// or stopped worker cannot strand the other Runs.
					let eligible = if open.representative == self.run {
						due
					} else {
						due + Duration::seconds(2)
					};
					if now < eligible {
						return Err(self.wait(
							&open.reason,
							since,
							// The representative's own retry is the next real event for it.
							if open.representative == self.run {
								eligible
							} else {
								eligible.min(now + Duration::seconds(30))
							},
							open.asked.as_deref(),
						));
					}
					let lease = Uuid::new_v4();
					let span = if self.kind == "Provider" {
						// The configured request may outlast the normal recovery lease.
						self.lease_span().max(timeout + Duration::seconds(5))
					} else {
						self.lease_span()
					};
					open.lease = Some((lease, now + span));
					open.representative = self.run;
					return Ok(Ticket {
						generation: state.generation,
						lease: Some(lease),
					});
				}
				if let Some(release) = &mut state.release {
					release.expire(now);
					if release.members.is_empty() {
						state.release = None;
						return Ok(Ticket {
							generation: state.generation,
							lease: None,
						});
					}
					if release.confirmed.contains(&self.run) {
						return Ok(Ticket {
							generation: state.generation,
							lease: None,
						});
					}
					release.members.insert(self.run);
					release.select_cohort(now);
					if let Some(slot) = release.cohort.get_mut(&self.run)
						&& slot.is_none_or(|(_, until)| until <= now)
					{
						let lease = Uuid::new_v4();
						*slot = Some((lease, now + timeout + Duration::seconds(5)));
						release.idle.remove(&self.run);
						return Ok(Ticket {
							generation: state.generation,
							lease: Some(lease),
						});
					}
					// Wake on the next group change, or after ten seconds.
					return Err(self.wait(
						"resuming",
						release.since,
						now + Duration::seconds(10),
						None,
					));
				}
				Ok(Ticket {
					generation: state.generation,
					lease: None,
				})
			})
			.await?;
		decision.map_err(on_wait)
	}

	pub(super) async fn failed(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ticket: Ticket,
		reason: &str,
		minimum: Duration,
	) -> Result<Option<DependencyWait>> {
		self.failed_with_owner(outside, ticket, reason, minimum, None)
			.await
	}

	async fn failed_with_owner(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ticket: Ticket,
		reason: &str,
		minimum: Duration,
		asked: Option<&str>,
	) -> Result<Option<DependencyWait>> {
		self.change(outside, |state| {
			let now = Utc::now();
			if state.open.is_none() {
				if ticket.generation != state.generation {
					return None;
				}
				if let Some(lease) = ticket.lease
					&& !state
						.release
						.as_ref()
						.is_some_and(|release| release.holds(self.run, lease))
				{
					return None;
				}
				let members = state
					.release
					.take()
					.map(|release| release.members)
					.unwrap_or_default();
				state.generation += 1;
				state.open = Some(Open {
					started: now,
					reason: reason.to_owned(),
					attempt: 0,
					due: now,
					representative: self.run,
					lease: None,
					members,
					joined: BTreeMap::new(),
					asked: None,
				});
			}
			let open = state.open.as_mut().expect("outage opened");
			let elected = ticket.generation == state.generation
				&& ticket.lease.is_some()
				&& ticket.lease == open.lease.map(|(id, _)| id);
			// An in-flight first attempt may supply a later Retry-After for the
			// outage it witnessed. A fenced probe cannot change its successor.
			if open.attempt > 0
				&& !elected && (ticket.lease.is_some()
				|| ticket.generation.checked_add(1) != Some(state.generation))
			{
				return None;
			}
			let since =
				*open
					.joined
					.entry(self.run)
					.or_insert(if open.members.contains(&self.run) {
						open.started
					} else {
						now
					});
			open.members.insert(self.run);
			if open.attempt == 0 || elected {
				open.attempt = open.attempt.saturating_add(1);
				open.lease = None;
				open.reason = reason.to_owned();
				let threshold = match (self.kind, reason) {
					("Runner", "version_skew") => Some(Duration::minutes(30)),
					("Runner", "timeout" | "transport" | "runner_unavailable") => {
						Some(Duration::minutes(10))
					}
					_ => None,
				};
				open.asked = asked
					.or_else(|| {
						threshold
							.filter(|limit| now >= open.started + *limit)
							.map(|_| "operator")
					})
					.map(str::to_owned);
				let seconds = if reason == "plan_allowance" {
					3600
				} else if open.attempt <= 5 {
					1_i64 << open.attempt
				} else if matches!(self.kind, "Execution Pod" | "Runner") {
					30
				} else {
					300
				};
				let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
				open.due = now + minimum.max(Duration::milliseconds(seconds * permille));
			} else if minimum > Duration::zero() {
				open.due = open.due.max(now + minimum);
			}
			Some(
				self.wait(
					&open.reason,
					since,
					if open.representative == self.run {
						open.due
					} else {
						open.due.min(now + Duration::seconds(30))
					}
					.max(now + Duration::milliseconds(100)),
					open.asked.as_deref(),
				),
			)
		})
		.await
	}

	pub(super) async fn answered(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ticket: Ticket,
	) {
		let Some(lease) = ticket.lease else { return };
		let result = self
			.change(outside, |state| {
				if state.generation != ticket.generation {
					return;
				}
				if let Some(release) = &mut state.release {
					if release.holds(self.run, lease) {
						// The first resumed call answered: this member leaves the
						// confirmation group whether or not it succeeded.
						release.confirmed.insert(self.run);
						release.remove(self.run, Utc::now());
						if release.members.is_empty() {
							state.release = None;
						}
					}
					return;
				}
				if state.open.as_ref().and_then(|o| o.lease).map(|v| v.0) != Some(lease) {
					return;
				}
				let mut open = state.open.take().expect("lease matched");
				state.generation += 1;
				open.members.remove(&self.run);
				if self.kind == "Provider" && !open.members.is_empty() {
					let mut release = ProviderRelease::new(Utc::now(), open.members);
					release.confirmed.insert(self.run);
					state.release = Some(release);
				}
			})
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
	async fn ensure(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pod: &PodContext,
	) -> execution_pod::Result<PodReceipt> {
		// Ensure is idempotent. Command submission and receipt reconciliation
		// stay outside the gate and retain their own delivery evidence.
		let timeout = Duration::seconds(1900);
		let runner_ticket = self.runner.admit(outside, timeout).await?;
		let pod_ticket = match self.pod.admit(outside, timeout).await {
			Ok(ticket) => ticket,
			Err(error) => {
				self.runner.yield_retry(outside, runner_ticket).await;
				return Err(error.into());
			}
		};
		let response = {
			let runner_gate = self.runner.clone();
			let pod_gate = self.pod.clone();
			let _renewal = aidash_application::task_group::spawn_isolated(outside, async move {
				loop {
					tokio::time::sleep(std::time::Duration::from_secs(30)).await;
					let runner_gate = runner_gate.clone();
					let pod_gate = pod_gate.clone();
					let _ = crate::database::provider_io::try_isolated_root_scoped(move |child| {
						Box::pin(async move {
							runner_gate.renew(child, runner_ticket).await;
							pod_gate.renew(child, pod_ticket).await;
						})
					})
					.await;
				}
			});
			pod.runtime.ensure(outside, &pod.settings).await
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
			self.pod.yield_retry(outside, pod_ticket).await;
			if let Some(wait) = self
				.runner
				.failed(outside, runner_ticket, reason, Duration::zero())
				.await
				.map_err(aidash_application::Error::from)?
			{
				return Err(aidash_application::Error::Port(Box::new(wait)).into());
			}
		} else {
			if matches!(response, Ok(_) | Err(ExecutionPodError::Remote { .. })) {
				self.runner.answered(outside, runner_ticket).await;
			} else {
				self.runner.yield_retry(outside, runner_ticket).await;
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
						.failed_with_owner(
							outside,
							pod_ticket,
							&code.to_string(),
							Duration::zero(),
							asked,
						)
						.await
						.map_err(aidash_application::Error::from)?
					{
						return Err(aidash_application::Error::Port(Box::new(wait)).into());
					}
				}
				Ok(_) => self.pod.answered(outside, pod_ticket).await,
				_ => self.pod.yield_retry(outside, pod_ticket).await,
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
	pub(super) async fn yield_retry(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ticket: Ticket,
	) {
		if let Some(lease) = ticket.lease {
			let result = self
				.change(outside, |state| {
					if state.generation == ticket.generation
						&& let Some(release) = &mut state.release
						&& release.holds(self.run, lease)
					{
						// No provider call happened, so this member does not confirm
						// the stage and does not hold its slot for the next group.
						release.remove(self.run, Utc::now());
						if release.members.is_empty() {
							state.release = None;
						}
						return;
					}
					if let Some(open) = &mut state.open
						&& state.generation == ticket.generation
						&& open.lease.map(|(id, _)| id) == Some(lease)
					{
						open.lease = None;
						open.due = Utc::now() + Duration::seconds(2);
					}
				})
				.await;
			if let Err(error) = result {
				tracing::warn!(%error, "could not release dependency retry");
			}
		}
	}

	/// Keep the representative lease alive while its probe still runs.
	pub(super) async fn renew(&self, outside: &mut aidash_application::OutsideTx, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		let result = self
			.change(outside, |state| {
				if state.generation == ticket.generation
					&& let Some(open) = &mut state.open
					&& open.lease.map(|(id, _)| id) == Some(lease)
				{
					open.lease = Some((lease, Utc::now() + self.lease_span()));
				}
			})
			.await;
		if let Err(error) = result {
			tracing::warn!(%error, "could not renew dependency retry lease");
		}
	}

	/// Open or join the shared Outage for a refusal raised before a probe.
	pub(super) async fn refused(&self, reason: &str) -> Result<DependencyWait> {
		let gate = self.clone();
		let reason = reason.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				gate.change(outside, |state| {
					let now = Utc::now();
					if state.open.is_none() {
						let members = state
							.release
							.take()
							.map(|release| release.members)
							.unwrap_or_default();
						state.generation += 1;
						state.open = Some(Open {
							started: now,
							reason: reason.clone(),
							attempt: 1,
							due: now + Duration::seconds(30),
							representative: gate.run,
							lease: None,
							members,
							joined: BTreeMap::new(),
							asked: None,
						});
					}
					let open = state.open.as_mut().expect("outage opened");
					open.members.insert(gate.run);
					let since = *open.joined.entry(gate.run).or_insert(now);
					gate.wait(&open.reason, since, open.due, open.asked.as_deref())
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Internal(error.to_string()))?
		.value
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

/// A gate ticket until its call has settled it. Dropping it, on cancellation or
/// an error before the call, gives the lease back from a task that outlives the
/// caller, so no later probe waits for the lease to expire (#1707).
struct HeldTicket {
	gate: Gate,
	ticket: Option<Ticket>,
	releases: std::sync::Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
}

impl HeldTicket {
	fn ticket(&self) -> Ticket {
		self.ticket.expect("an unsettled gate ticket")
	}

	/// The gate has recorded how the call ended.
	fn settled(mut self) {
		self.ticket = None;
	}
}

impl Drop for HeldTicket {
	fn drop(&mut self) {
		let Some(ticket) = self.ticket.take() else {
			return;
		};
		if ticket.lease.is_none() || tokio::runtime::Handle::try_current().is_err() {
			return;
		}
		let gate = self.gate.clone();
		// A refusal means the node is stopping; the lease then expires by itself.
		let _ = crate::database::provider_io::spawn_detached_root_under(
			self.releases.clone(),
			move |outside| Box::pin(async move { gate.yield_retry(outside, ticket).await }),
		);
	}
}

impl RunProvider {
	/// Pass the shared gate, or report the wait it asks for.
	async fn enter(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<HeldTicket> {
		let gate = self.gate(outside).await?;
		let deadline = Duration::seconds(self.config.request_timeout()?.as_secs() as i64);
		// The gate can report the very same wait after a physical request.
		// Only a denial here proves there was no dispatch to count.
		let ticket = gate
			.admit_with(outside, deadline, |wait| {
				aidash_application::Error::Port(Box::new(
					aidash_application::recovery::ProviderAdmissionWait(wait),
				))
			})
			.await?;
		Ok(HeldTicket {
			gate,
			ticket: Some(ticket),
			releases: self.store.run_drains.service_slot("outage_gate_release"),
		})
	}

	/// Record the Throttle on the Run's pending Inference Attempt and say whether
	/// the Run belongs to a Work Queue item's Task tree.
	async fn note_throttle(
		&self,
		outside: &mut aidash_application::OutsideTx,
		throttle: &aidash_application::recovery::ProviderThrottle,
	) -> Result<bool> {
		let scope = TenancyScope::tenant(&self.tenant)?;
		self.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				super::work_queue_signals::record_throttle(
					tx.as_mut(),
					self.run,
					throttle.status,
					throttle.retry_after,
				)
				.await?;
				super::work_queue_signals::run_is_queue_item(tx.as_mut(), self.run).await
			})
			.await
	}

	async fn gate(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Gate> {
		// Catalog names alone do not identify a quota domain. Admission pins
		// the actual credential or connection separately for each Run.
		let pin = if let Some(name) = self.config.plan_connection.as_deref() {
			let provider = aidash_domain::provider_credentials::Provider::plan(name)?;
			crate::apps::identity::repositories::plan_connections::pinned(
				outside,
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
			let scope = TenancyScope::tenant(&self.tenant)?;
			let pin = self
				.store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					Pin::objects()
						.filter(Pin::field_run_id().eq(self.run))
						.filter(Pin::field_provider().eq(name))
						.filter(Pin::field_tenant().eq(self.tenant.as_str()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(FrameworkError::from)
						.map_err(crate::Error::from)?
						.pop()
						.ok_or_else(|| crate::Error::NotFound(name.to_string()))
				})
				.await
				.map_err(|error| match error {
					crate::Error::NotFound(provider) => {
						aidash_application::Error::ProviderUnbound { provider }
					}
					other => other.into(),
				})?;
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
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> aidash_application::Result<ModelResponse> {
		aidash_application::model_calls::PlanRetry::unmetered(outside, self, request, progress)
			.await
	}

	async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		retry: &mut aidash_application::model_calls::PlanRetry,
	) -> aidash_application::Result<()> {
		retry.hold_permit(self.enter(outside).await?);
		Ok(())
	}

	async fn infer_attempt(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut aidash_application::model_calls::PlanRetry,
	) -> aidash_application::Result<ModelResponse> {
		use aidash_application::Error;
		let held = match retry.take_permit::<HeldTicket>() {
			Some(held) => held,
			None => self.enter(outside).await?,
		};
		let (gate, ticket) = (&held.gate, held.ticket());
		let result = self
			.inner
			.infer_attempt(outside, request, progress, retry)
			.await;
		// A Throttle of a Work Queue item's Run is no outage: the Run waits for its
		// own `Retry-After` and the other Runs go on (#1403 decisions 7 and 10).
		let throttle = match &result {
			Err(error) => error.provider_throttle().cloned(),
			Ok(_) => None,
		};
		// Bookkeeping must not strand the gate ticket: a failed write only means
		// the Run is treated as an ordinary one.
		let skip_gate = match &throttle {
			Some(throttle) => match self.note_throttle(outside, throttle).await {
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
			let wait = gate.failed(outside, ticket, reason, minimum).await?;
			held.settled();
			if let Some(wait) = wait {
				return Err(Error::Port(Box::new(wait)));
			}
			return result;
		}
		if result.is_ok() {
			gate.answered(outside, ticket).await;
		} else {
			gate.yield_retry(outside, ticket).await;
		}
		held.settled();
		result
	}
}

use crate::apps::execution::capabilities::serializers::capacity::OutageRow;
use aidash_application::tenancy::DeploymentScopeReason;

// Select open incidents only. The API never returns quota-domain identifiers,
// endpoint addresses, credential material or the whole membership journal.
pub(crate) async fn list(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	scope: DeploymentScopeReason,
) -> Result<Vec<OutageRow>> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let tenancy = TenancyScope::Deployment(scope);
	let rows: Vec<(String, String, String, serde_json::Value)> = pool
		.scoped_with(outside, &tenancy, async |tx| {
			let sql = Query::select()
				.columns(["id", "tenant", "kind", "state"].map(Alias::new))
				.from(Alias::new("dependency_outages"))
				.and_where(Expr::cust("state->>'open'").is_not_null())
				.to_string(PostgresQueryBuilder);
			crate::database::native::query_as(&sql)
				.columns(&["id", "tenant", "kind", "state"])
				.fetch_all(&mut **tx)
				.await
		})
		.await?;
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
		outside: &mut aidash_application::OutsideTx,
		gate: &aidash_application::decision::DecisionGate<'_>,
		judgement: &aidash_application::decision::Judgement<'_>,
	) -> aidash_application::Result<aidash_application::decision::Ruling> {
		let routes = judgement.decider.config.routes.len().max(1) as i64;
		let ticket = self.admit(outside, Duration::seconds(60 * routes)).await?;
		// The worker step suspends its authority transaction around this
		// judgement, as around inference (ADR 0224).
		let result = gate.judge_approval(outside, judgement).await;
		match &result {
			Err(aidash_application::Error::DeciderOutage) => {
				if let Some(wait) = self
					.failed(outside, ticket, "unavailable", Duration::zero())
					.await?
				{
					return Err(aidash_application::Error::Port(Box::new(wait)));
				}
			}
			Ok(aidash_application::decision::Ruling::Decided(evidence))
				if evidence.route.is_some() =>
			{
				self.answered(outside, ticket).await
			}
			_ => self.yield_retry(outside, ticket).await,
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

/// Lock the outage of one scope inside the caller's transaction, which may hold
/// later locks already (ADR 0256 §1.8).
async fn locked_scope(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: &str,
) -> Result<Option<DependencyOutage>> {
	use reinhardt::query::{ColumnRef, Expr, ExprTrait as _};
	Ok(lock_order::late::query_all_models(
		tx,
		LockResource::DependencyOutages,
		vec![LockKey::Text(id.to_owned())],
		LockMode::Update,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(DependencyOutage::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id.to_owned())))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.to_owned(),
		None,
	)
	.await?
	.pop())
}

/// Open or join a shared `external_agent_allowance` outage inside the caller's
/// transaction (never opening an isolated untracked checkout; ADR 0252).
pub(crate) async fn refused_allowance_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	scope_key: &str,
	run: Uuid,
	reason: &str,
	resets_at: Option<Time>,
) -> Result<(String, DependencyWait)> {
	const KIND: &str = "external_agent_allowance";
	let id = Gate::scope_id(tenant, KIND, &[scope_key]);
	let mut row = locked_scope(&mut *tx, tenant, &id).await?;
	if row.is_none() {
		let (sql, values) = Query::insert()
			.into_table(Alias::new(DependencyOutage::table_name()))
			.columns(["id", "tenant", "kind", "state"].map(Alias::new))
			.values_panic([
				IntoValue::into_value(id.as_str()),
				IntoValue::into_value(tenant),
				IntoValue::into_value(KIND),
				IntoValue::into_value(serde_json::to_value(State::default())?),
			])
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		row = locked_scope(&mut *tx, tenant, &id).await?;
	}
	let row = row.ok_or_else(|| crate::Error::Conflict("dependency scope changed".into()))?;
	let mut state: State = serde_json::from_value(row.state.0.clone())?;
	let now = Utc::now();
	if state.open.is_none() {
		let members = state
			.release
			.take()
			.map(|release| release.members)
			.unwrap_or_default();
		state.generation += 1;
		state.open = Some(Open {
			started: now,
			reason: reason.to_owned(),
			attempt: 1,
			due: resets_at.unwrap_or(now + Duration::seconds(30)),
			representative: run,
			lease: None,
			members,
			joined: BTreeMap::new(),
			asked: resets_at.is_none().then(|| "operator".to_owned()),
		});
	}
	let open = state.open.as_mut().expect("outage opened");
	open.members.insert(run);
	let since = *open.joined.entry(run).or_insert(now);
	open.reason = reason.to_owned();
	if let Some(at) = resets_at {
		open.due = open.due.max(at);
		open.asked = None;
	} else if open.asked.is_none() {
		open.asked = Some("operator".to_owned());
	}
	let wait = DependencyWait {
		service: KIND.into(),
		reason: open.reason.clone(),
		asked: open.asked.clone(),
		started_at: since,
		next_try: open.due,
	};
	let updated = serde_json::to_value(state)?;
	if updated != row.state.0 {
		save_state(tx, &id, updated).await?;
	}
	Ok((id, wait))
}

/// Close an open `external_agent_allowance` outage inside the caller's transaction.
pub(crate) async fn resolve_allowance_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	scope_key: &str,
) -> Result<()> {
	const KIND: &str = "external_agent_allowance";
	let id = Gate::scope_id(tenant, KIND, &[scope_key]);
	let Some(row) = locked_scope(&mut *tx, tenant, &id).await? else {
		return Ok(());
	};
	let mut state: State = serde_json::from_value(row.state.0.clone())?;
	if state.open.take().is_some() {
		state.generation += 1;
		state.release = None;
		save_state(tx, &id, serde_json::to_value(state)?).await?;
	}
	Ok(())
}

/// Release a paused or cancelled Run in the same transaction as the control
/// decision. Lock matching dependencies in stable order across cascades.
pub(super) async fn detach(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<()> {
	use reinhardt::query::{Expr, Order, SimpleExpr};
	let member = serde_json::json!([run]);
	// detach runs after run_inbox_heads (3500) in save_run_fenced, settle::step,
	// and control_in_executor; keep this acquire non-blocking.
	let raw_rows = lock_order::query_all(
		tx,
		LockResource::DependencyOutages,
		vec![LockKey::All],
		LockMode::Update,
		Some(lock_order::NonBlocking::Nowait),
		Query::select()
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
		.to_owned(),
		None,
		None,
	)
		.await?;
	let rows: Vec<(String, serde_json::Value)> = raw_rows
		.iter()
		.map(|row| Ok((row.try_get("id")?, row.try_get("state")?)))
		.collect::<Result<_>>()?;
	for (id, value) in rows {
		let mut state: State = serde_json::from_value(value)?;
		if let Some(open) = &mut state.open {
			open.members.remove(&run);
			open.joined.remove(&run);
			if let Some(next) = open.members.first().copied() {
				if open.representative == run {
					open.representative = next;
					open.lease = None;
				}
			} else {
				state.open = None;
				state.generation += 1;
			}
		}
		if let Some(release) = &mut state.release {
			release.remove(run, Utc::now());
			if release.members.is_empty() {
				state.release = None;
			}
		}
		save_state(tx, &id, serde_json::to_value(state)?).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
