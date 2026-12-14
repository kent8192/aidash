//! Tenant-scoped coordination of real dependency retries. The database lock
//! covers only election or settlement. External I/O occurs between the two.
use super::super::models::dependency_outages::DependencyOutage;
use crate::{Result, store::Store};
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
	/// Reason of the outage that opened this release (for safety-net cadence).
	#[serde(default)]
	reason: Option<String>,
}

impl ProviderRelease {
	fn new(since: Time, members: BTreeSet<Uuid>, reason: Option<String>) -> Self {
		let mut release = Self {
			since,
			members,
			cohort: BTreeMap::new(),
			confirmed: BTreeSet::new(),
			idle: BTreeMap::new(),
			reason,
		};
		release.select_cohort(since);
		release
	}

	fn select_cohort(&mut self, now: Time) -> Vec<Uuid> {
		if self.cohort.is_empty() {
			let selected: Vec<Uuid> = self.members.iter().take(5).copied().collect();
			for &id in &selected {
				self.cohort.insert(id, None);
				self.idle.insert(id, now);
			}
			return selected;
		}
		Vec::new()
	}

	fn remove(&mut self, run: Uuid, now: Time) -> Vec<Uuid> {
		self.members.remove(&run);
		self.cohort.remove(&run);
		self.idle.remove(&run);
		self.select_cohort(now)
	}

	/// A slot may not hold the next group for more than a minute without a call.
	fn expire(&mut self, now: Time) -> Vec<Uuid> {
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
		self.select_cohort(now)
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
			Stored::Window((since, _, members)) => ProviderRelease::new(since, members, None),
		}),
	)
}

fn next_representative(open: &Open, excluding: Option<Uuid>) -> Option<Uuid> {
	open.members
		.iter()
		.copied()
		.filter(|id| Some(*id) != excluding)
		.min_by_key(|id| (open.joined.get(id).copied().unwrap_or(open.started), *id))
}

async fn wake_runs(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	kind: &str,
	transition: &'static str,
	runs: &[Uuid],
) -> Result<()> {
	if runs.is_empty() {
		return Ok(());
	}
	crate::apps::execution::activation::repositories::durable::request_many_in(tx, runs, "outage")
		.await?;
	metrics::counter!(
		"aidash_outage_wakes_total",
		"kind" => kind.to_owned(),
		"transition" => transition
	)
	.increment(runs.len() as u64);
	Ok(())
}

struct Wake {
	runs: Vec<Uuid>,
	transition: &'static str,
}

pub(crate) fn turn_for_state(
	value: &serde_json::Value,
	kind: &str,
	run: Uuid,
	now: Time,
) -> Result<aidash_application::ports::activation::OutageTurn> {
	use aidash_application::ports::activation::OutageTurn;
	let state: State = serde_json::from_value(value.clone())?;
	if let Some(open) = &state.open {
		if open.members.contains(&run) {
			return Ok(if open.representative == run {
				let due = open.lease.map_or(open.due, |(_, expiry)| expiry);
				if due <= now {
					OutageTurn::Now
				} else {
					OutageTurn::At {
						due,
						kind: kind.to_owned(),
					}
				}
			} else {
				OutageTurn::Wait {
					kind: kind.to_owned(),
				}
			});
		}
		if state.release.is_none() {
			return Ok(OutageTurn::Now);
		}
	}
	if let Some(release) = &state.release {
		if release.confirmed.contains(&run) || !release.members.contains(&run) {
			return Ok(OutageTurn::Now);
		}
		return Ok(match release.cohort.get(&run) {
			Some(None) => OutageTurn::Now,
			Some(Some((_, until))) if *until <= now => OutageTurn::Now,
			Some(Some((_, until))) => OutageTurn::At {
				due: *until,
				kind: kind.to_owned(),
			},
			None => OutageTurn::Wait {
				kind: kind.to_owned(),
			},
		});
	}
	Ok(OutageTurn::Now)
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
		self.change_with_wakes(|state| (change(state), Vec::new()))
			.await
	}

	async fn change_with_wakes<T: Send>(
		&self,
		change: impl FnOnce(&mut State) -> (T, Vec<Wake>) + Send,
	) -> Result<T> {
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
		let (result, wakes) = change(&mut state);
		let updated = serde_json::to_value(state)?;
		if updated != row.state.0 {
			save_state(&mut *tx, &self.id, updated).await?;
		}
		for wake in wakes {
			wake_runs(&mut *tx, self.kind, wake.transition, &wake.runs).await?;
		}
		tx.commit().await?;
		Ok(result)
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
			outage_id: Some(self.id.clone()),
			started_at,
			next_try,
		}
	}

	fn probe_at(&self, now: Time, reason: &str, attempt: u32, minimum: Duration) -> Time {
		let seconds = if reason == "plan_allowance" {
			3600
		} else if attempt <= 5 {
			1_i64 << attempt
		} else if matches!(self.kind, "Execution Pod" | "Runner") {
			30
		} else {
			300
		};
		let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
		now + minimum.max(Duration::milliseconds(seconds * permille))
	}

	fn safety_net_wake(&self, now: Time, reason: &str) -> Time {
		let cadence = aidash_domain::run_state::OutageCadence::for_dependency(self.kind, reason);
		let seconds = cadence.safety_net_seconds(self.kind);
		let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
		now + Duration::milliseconds(seconds * permille)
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

	pub(super) async fn admit(&self, timeout: Duration) -> aidash_application::Result<Ticket> {
		let decision = self
			.change_with_wakes(|state| {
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
					if open.representative != self.run {
						return (
							Err(self.wait(
								&open.reason,
								since,
								self.safety_net_wake(now, &open.reason),
								open.asked.as_deref(),
							)),
							Vec::new(),
						);
					}
					if now < due {
						return (
							Err(self.wait(&open.reason, since, due, open.asked.as_deref())),
							Vec::new(),
						);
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
					return (
						Ok(Ticket {
							generation: state.generation,
							lease: Some(lease),
						}),
						Vec::new(),
					);
				}
				if let Some(release) = &mut state.release {
					let mut newly_selected = release.expire(now);
					if release.members.is_empty() {
						state.release = None;
						return (
							Ok(Ticket {
								generation: state.generation,
								lease: None,
							}),
							Vec::new(),
						);
					}
					if release.confirmed.contains(&self.run) {
						let wakes = if newly_selected.is_empty() {
							Vec::new()
						} else {
							vec![Wake {
								runs: newly_selected,
								transition: "cohort",
							}]
						};
						return (
							Ok(Ticket {
								generation: state.generation,
								lease: None,
							}),
							wakes,
						);
					}
					release.members.insert(self.run);
					newly_selected.extend(release.select_cohort(now));
					if let Some(slot) = release.cohort.get_mut(&self.run)
						&& slot.is_none_or(|(_, until)| until <= now)
					{
						let lease = Uuid::new_v4();
						*slot = Some((lease, now + timeout + Duration::seconds(5)));
						release.idle.remove(&self.run);
						newly_selected.retain(|id| *id != self.run);
						let wakes = if newly_selected.is_empty() {
							Vec::new()
						} else {
							vec![Wake {
								runs: newly_selected,
								transition: "cohort",
							}]
						};
						return (
							Ok(Ticket {
								generation: state.generation,
								lease: Some(lease),
							}),
							wakes,
						);
					}
					let next_try = match release.cohort.get(&self.run) {
						Some(Some((_, until))) => *until,
						_ => self
							.safety_net_wake(now, release.reason.as_deref().unwrap_or("resuming")),
					};
					let reason = if release.reason.as_deref() == Some("plan_allowance") {
						"plan_allowance"
					} else {
						"resuming"
					};
					let wakes = if newly_selected.is_empty() {
						Vec::new()
					} else {
						vec![Wake {
							runs: newly_selected,
							transition: "cohort",
						}]
					};
					return (Err(self.wait(reason, release.since, next_try, None)), wakes);
				}
				(
					Ok(Ticket {
						generation: state.generation,
						lease: None,
					}),
					Vec::new(),
				)
			})
			.await?;
		decision.map_err(|wait| aidash_application::Error::Port(Box::new(wait)))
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
				open.due = self.probe_at(now, reason, open.attempt, minimum);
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
						self.safety_net_wake(now, &open.reason)
					}
					.max(now + Duration::milliseconds(100)),
					open.asked.as_deref(),
				),
			)
		})
		.await
	}

	pub(super) async fn answered(&self, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		let result = self
			.change_with_wakes(|state| {
				if state.generation != ticket.generation {
					return ((), Vec::new());
				}
				let now = Utc::now();
				if let Some(release) = &mut state.release {
					if release.holds(self.run, lease) {
						// The first resumed call answered: this member leaves the
						// confirmation group whether or not it succeeded.
						release.confirmed.insert(self.run);
						let newly_selected = release.remove(self.run, now);
						if release.members.is_empty() {
							state.release = None;
						}
						let wakes = if newly_selected.is_empty() {
							Vec::new()
						} else {
							vec![Wake {
								runs: newly_selected,
								transition: "cohort",
							}]
						};
						return ((), wakes);
					}
					return ((), Vec::new());
				}
				if state.open.as_ref().and_then(|o| o.lease).map(|v| v.0) != Some(lease) {
					return ((), Vec::new());
				}
				let mut open = state.open.take().expect("lease matched");
				state.generation += 1;
				open.members.remove(&self.run);
				open.joined.remove(&self.run);
				if self.kind == "Provider" && !open.members.is_empty() {
					let mut release = ProviderRelease::new(now, open.members, Some(open.reason));
					release.confirmed.insert(self.run);
					let cohort: Vec<Uuid> = release.cohort.keys().copied().collect();
					state.release = Some(release);
					return (
						(),
						vec![Wake {
							runs: cohort,
							transition: "recovery",
						}],
					);
				}
				if !open.members.is_empty() {
					let members: Vec<Uuid> = open.members.into_iter().collect();
					return (
						(),
						vec![Wake {
							runs: members,
							transition: "recovery",
						}],
					);
				}
				((), Vec::new())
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
		if let Some(lease) = ticket.lease {
			let result = self
				.change_with_wakes(|state| {
					let now = Utc::now();
					if state.generation == ticket.generation
						&& let Some(release) = &mut state.release
						&& release.holds(self.run, lease)
					{
						// No provider call happened, so this member does not confirm
						// the stage and does not hold its slot for the next group.
						let newly_selected = release.remove(self.run, now);
						if release.members.is_empty() {
							state.release = None;
						}
						let wakes = if newly_selected.is_empty() {
							Vec::new()
						} else {
							vec![Wake {
								runs: newly_selected,
								transition: "cohort",
							}]
						};
						return ((), wakes);
					}
					if let Some(open) = &mut state.open
						&& state.generation == ticket.generation
						&& open.lease.map(|(id, _)| id) == Some(lease)
					{
						open.lease = None;
						open.due = now + Duration::seconds(2);
						if open.representative == self.run
							&& let Some(next) = next_representative(open, Some(self.run))
						{
							open.representative = next;
							return (
								(),
								vec![Wake {
									runs: vec![next],
									transition: "representative",
								}],
							);
						}
					}
					((), Vec::new())
				})
				.await;
			if let Err(error) = result {
				tracing::warn!(%error, "could not release dependency retry");
			}
		}
	}

	/// Keep the representative lease alive while its probe still runs.
	pub(super) async fn renew(&self, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		let result = self
			.change(|state| {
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
		self.change(|state| {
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
					due: self.probe_at(now, reason, 1, Duration::zero()),
					representative: self.run,
					lease: None,
					members,
					joined: BTreeMap::new(),
					asked: None,
				});
			}
			let open = state.open.as_mut().expect("outage opened");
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
			let next_try = if open.representative == self.run {
				open.due
			} else {
				self.safety_net_wake(now, &open.reason)
			};
			self.wait(&open.reason, since, next_try, open.asked.as_deref())
		})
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
		use aidash_application::Error;
		let gate = self.gate().await?;
		let deadline = Duration::seconds(self.config.request_timeout()?.as_secs() as i64);
		let ticket = gate.admit(deadline).await?;
		let result = self.inner.infer(request, progress).await;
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

/// Count parked Runs in open or releasing dependency outages per kind.
pub(crate) async fn parked_counts(
	pool: &crate::database::native::Pool,
	scope: DeploymentScopeReason,
) -> Result<BTreeMap<String, usize>> {
	use reinhardt::query::{Condition, Expr, ExprTrait as _};
	let mut tx = pool.begin(&TenancyScope::Deployment(scope)).await?;
	let sql = Query::select()
		.columns(["kind", "state"].map(Alias::new))
		.from(Alias::new("dependency_outages"))
		.cond_where(
			Condition::any()
				.add(Expr::cust("state->>'open'").is_not_null())
				.add(Expr::cust("state->>'release'").is_not_null()),
		)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(String, serde_json::Value)> = crate::database::native::query_as(&sql)
		.columns(&["kind", "state"])
		.fetch_all(&mut *tx)
		.await?;
	tx.commit().await?;
	let mut counts = BTreeMap::new();
	for (kind, value) in rows {
		let state: State = serde_json::from_value(value)?;
		let parked = state.open.as_ref().map_or(0, |open| open.members.len())
			+ state
				.release
				.as_ref()
				.map_or(0, |release| release.members.len());
		*counts.entry(kind).or_insert(0) += parked;
	}
	Ok(counts)
}

/// Expire idle (60 s) or expired cohort slots in `ProviderRelease` and wake the
/// newly selected cohort Runs inside the same transaction.
pub(crate) async fn expire_releases(pool: &crate::database::native::Pool) -> Result<()> {
	use reinhardt::query::{Expr, ExprTrait as _, LockBehavior, LockType};
	let mut tx = pool
		.begin(&TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::ActivationClaim,
		))
		.await?;
	let sql = Query::select()
		.columns(["id", "kind", "state"].map(Alias::new))
		.from(Alias::new(DependencyOutage::table_name()))
		.and_where(Expr::cust("state->>'release'").is_not_null())
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::SkipLocked)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(String, String, serde_json::Value)> = crate::database::native::query_as(&sql)
		.columns(&["id", "kind", "state"])
		.fetch_all(&mut *tx)
		.await?;
	let now = Utc::now();
	for (id, kind, value) in rows {
		let mut state: State = serde_json::from_value(value.clone())?;
		let mut newly_selected = Vec::new();
		if let Some(release) = &mut state.release {
			newly_selected = release.expire(now);
			if release.members.is_empty() {
				state.release = None;
			}
		}
		let updated = serde_json::to_value(state)?;
		if updated != value {
			save_state(&mut *tx, &id, updated).await?;
			wake_runs(&mut *tx, &kind, "cohort", &newly_selected).await?;
		}
	}
	tx.commit().await?;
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
		.columns(["id", "kind", "state"].map(Alias::new))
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
	let rows: Vec<(String, String, serde_json::Value)> = crate::database::native::query_as(&sql)
		.columns(&["id", "kind", "state"])
		.fetch_all(&mut *tx)
		.await?;
	let now = Utc::now();
	for (id, kind, value) in rows {
		let mut state: State = serde_json::from_value(value)?;
		let mut wakes = Vec::new();
		if let Some(open) = &mut state.open {
			open.members.remove(&run);
			open.joined.remove(&run);
			if let Some(next) = next_representative(open, None) {
				if open.representative == run {
					open.representative = next;
					open.lease = None;
					wakes.push(Wake {
						runs: vec![next],
						transition: "representative",
					});
				}
			} else {
				state.open = None;
				state.generation += 1;
			}
		}
		if let Some(release) = &mut state.release {
			let newly_selected = release.remove(run, now);
			if release.members.is_empty() {
				state.release = None;
			}
			if !newly_selected.is_empty() {
				wakes.push(Wake {
					runs: newly_selected,
					transition: "cohort",
				});
			}
		}
		save_state(tx, &id, serde_json::to_value(state)?).await?;
		for wake in wakes {
			wake_runs(tx, &kind, wake.transition, &wake.runs).await?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
