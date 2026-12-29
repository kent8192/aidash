//! Tenant-scoped coordination of real dependency retries. The database lock
//! covers only election or settlement. External I/O occurs between the two.
use super::super::models::dependency_outages::DependencyOutage;
use crate::{
	Result,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	store::Store,
};
use aidash_application::{
	ports::activation::OutageTurn, recovery::DependencyWait, tenancy::TenancyScope,
};
use aidash_domain::run_state::OutageCadence;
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

/// How long a due representative may take to start its probe. A representative
/// parked on another dependency never starts it, so the next member takes over.
const HANDOFF_GRACE: Duration = Duration::seconds(30);
/// The shared Outage of an External Agent account. Its subscriptions wake the
/// Runs, and nobody probes it.
const ALLOWANCE_KIND: &str = "external_agent_allowance";

/// Runs whose turn an Outage change brought, by the change that did.
#[derive(Default)]
struct Wakes(Vec<(&'static str, Vec<Uuid>)>);

impl Wakes {
	fn push(&mut self, transition: &'static str, runs: Vec<Uuid>) {
		if !runs.is_empty() {
			self.0.push((transition, runs));
		}
	}

	/// Ask for the named Runs in the transaction that changed the Outage.
	async fn publish(
		self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		kind: &str,
	) -> Result<()> {
		if kind == ALLOWANCE_KIND {
			return Ok(());
		}
		for (transition, runs) in self.0 {
			let woken = crate::apps::execution::activation::repositories::durable::request_many_in(
				tx, &runs, "outage",
			)
			.await?;
			metrics::counter!(
				"aidash_outage_wakes_total",
				"kind" => kind.to_owned(),
				"transition" => transition
			)
			.increment(woken);
		}
		Ok(())
	}
}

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
	/// Members that were representative and could not probe. They come last when
	/// the next one is chosen, until every member had its chance.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	passed: BTreeSet<Uuid>,
}

impl Open {
	/// When the representative may probe: after the running probe's lease, if any.
	fn ready(&self) -> Time {
		self.lease.map_or(self.due, |(_, expiry)| expiry)
	}

	/// Whether the representative left its probe unstarted for too long.
	fn overdue(&self, now: Time) -> bool {
		self.ready() + HANDOFF_GRACE <= now
	}

	/// When `run` joined. A member of a row that predates the join times counts
	/// from the start of the Outage.
	fn join(&mut self, run: Uuid, now: Time) -> Time {
		let since = if self.members.insert(run) {
			now
		} else {
			self.started
		};
		*self.joined.entry(run).or_insert(since)
	}

	fn leave(&mut self, run: Uuid) {
		self.members.remove(&run);
		self.joined.remove(&run);
		self.passed.remove(&run);
	}

	/// Name the member that joined earliest as the representative, among those
	/// that did not yet fail to probe. `None` leaves the Outage unchanged.
	fn hand_over(&mut self, due: Time) -> Option<Uuid> {
		let current = self.representative;
		let earliest = |open: &Self, all: bool| {
			open.members
				.iter()
				.copied()
				.filter(|id| *id != current && (all || !open.passed.contains(id)))
				.min_by_key(|id| (open.joined.get(id).copied().unwrap_or(open.started), *id))
		};
		let next = earliest(self, false).or_else(|| {
			let next = earliest(self, true);
			if next.is_some() {
				self.passed.clear();
			}
			next
		})?;
		if self.members.contains(&current) {
			self.passed.insert(current);
		}
		self.representative = next;
		self.lease = None;
		self.due = due;
		Some(next)
	}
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
	/// Reason of the Outage that opened this release, for the safety net's cadence.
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

	/// Fill an empty group and name the Runs that got a place.
	fn select_cohort(&mut self, now: Time) -> Vec<Uuid> {
		if !self.cohort.is_empty() {
			return Vec::new();
		}
		let selected: Vec<Uuid> = self.members.iter().take(5).copied().collect();
		for id in &selected {
			self.cohort.insert(*id, None);
			self.idle.insert(*id, now);
		}
		selected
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

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct State {
	generation: u64,
	open: Option<Open>,
	#[serde(default, deserialize_with = "read_release")]
	release: Option<ProviderRelease>,
}

/// What [`turn`] needs to answer for one Outage.
pub(crate) fn turn_query(outage_id: &str) -> reinhardt::query::SelectStatement {
	use reinhardt::query::{Expr, ExprTrait as _};
	Query::select()
		.columns(["kind", "state"].map(Alias::new))
		.from(Alias::new(DependencyOutage::table_name()))
		.and_where(Expr::col("id").eq(Expr::value(outage_id)))
		.to_owned()
}

/// Whether it is `run`'s turn in the Outage of the read row. [`Gate::admit`] decides
/// again under the row lock, by the same rules.
pub(crate) fn turn(
	row: Option<reinhardt::db::backends::Row>,
	run: Uuid,
	now: Time,
) -> Result<OutageTurn> {
	let Some(row) = row else {
		return Ok(OutageTurn::Now);
	};
	let mut data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
	let kind: String = serde_json::from_value(data["kind"].take())?;
	let state: State = serde_json::from_value(data["state"].take())?;
	Ok(state.turn(kind, run, now))
}

impl State {
	fn turn(&self, kind: String, run: Uuid, now: Time) -> OutageTurn {
		if let Some(open) = &self.open {
			return if !open.members.contains(&run) || open.overdue(now) {
				OutageTurn::Now
			} else if open.representative != run {
				OutageTurn::Wait { kind }
			} else if open.ready() <= now {
				OutageTurn::Now
			} else {
				OutageTurn::At {
					due: open.ready(),
					kind,
				}
			};
		}
		match &self.release {
			Some(release)
				if release.members.contains(&run)
					&& !release.confirmed.contains(&run)
					&& !release.cohort.contains_key(&run) =>
			{
				OutageTurn::Wait { kind }
			}
			_ => OutageTurn::Now,
		}
	}
}

/// `seconds` with ±20% jitter.
fn jittered(seconds: i64) -> Duration {
	let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
	Duration::milliseconds(seconds * permille)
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
		self.change_with_wakes(outside, |state, _| change(state))
			.await
	}

	/// Change the Outage and wake the Runs whose turn that brings, in one transaction.
	async fn change_with_wakes<T: Send>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		change: impl FnOnce(&mut State, &mut Wakes) -> T + Send,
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
				let mut wakes = Wakes::default();
				let result = change(&mut state, &mut wakes);
				let updated = serde_json::to_value(state)?;
				if updated != row.state.0 {
					save_state(&mut **tx, &self.id, updated).await?;
				}
				wakes.publish(&mut **tx, self.kind).await?;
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
			outage_id: Some(self.id.clone()),
			probes: false,
			started_at,
			next_try,
		}
	}

	/// The wait of a member: the representative wakes for its probe, everyone else
	/// sleeps until an Outage change names it.
	fn member_wait(&self, open: &Open, since: Time, now: Time) -> DependencyWait {
		let probes = open.representative == self.run;
		let next_try = if probes {
			open.ready()
		} else {
			self.safety_net(now, &open.reason)
		};
		DependencyWait {
			probes,
			..self.wait(&open.reason, since, next_try, open.asked.as_deref())
		}
	}

	/// When a member looks again although nothing woke it (ADR 0184's intervals).
	fn safety_net(&self, now: Time, reason: &str) -> Time {
		let cadence = OutageCadence::for_dependency(self.kind, reason);
		now + jittered(cadence.safety_net_seconds(self.kind))
	}

	/// When the representative probes after `attempt` failed probes.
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
		now + minimum.max(jittered(seconds))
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
			aidash_application::Error::Port(wait)
		})
		.await
	}

	async fn admit_with(
		&self,
		outside: &mut aidash_application::OutsideTx,
		timeout: Duration,
		on_wait: fn(Box<DependencyWait>) -> aidash_application::Error,
	) -> aidash_application::Result<Ticket> {
		let decision = self
			.change_with_wakes(outside, |state, wakes| {
				let now = Utc::now();
				if let Some(open) = &mut state.open {
					let since = open.join(self.run, now);
					let probes = if open.representative == self.run {
						open.ready() <= now
					} else {
						open.overdue(now)
					};
					if !probes {
						return Err(Box::new(self.member_wait(open, since, now)));
					}
					let lease = Uuid::new_v4();
					let span = if self.kind == "Provider" {
						// The configured request may outlast the normal recovery lease.
						self.lease_span().max(timeout + Duration::seconds(5))
					} else {
						self.lease_span()
					};
					open.lease = Some((lease, now + span));
					open.passed.remove(&self.run);
					if open.representative != self.run {
						open.passed.insert(open.representative);
						open.representative = self.run;
					}
					return Ok(Ticket {
						generation: state.generation,
						lease: Some(lease),
					});
				}
				if let Some(release) = &mut state.release {
					let mut selected = release.expire(now);
					if release.members.is_empty() {
						state.release = None;
						return Ok(Ticket {
							generation: state.generation,
							lease: None,
						});
					}
					if release.confirmed.contains(&self.run) {
						wakes.push("cohort", selected);
						return Ok(Ticket {
							generation: state.generation,
							lease: None,
						});
					}
					release.members.insert(self.run);
					selected.extend(release.select_cohort(now));
					// This Run is awake already.
					selected.retain(|run| *run != self.run);
					wakes.push("cohort", selected);
					// A Run whose worker stopped during its call takes its own place again.
					if let Some(slot) = release.cohort.get_mut(&self.run) {
						let lease = Uuid::new_v4();
						*slot = Some((lease, now + timeout + Duration::seconds(5)));
						release.idle.remove(&self.run);
						return Ok(Ticket {
							generation: state.generation,
							lease: Some(lease),
						});
					}
					let reason = match release.reason.as_deref() {
						Some("plan_allowance") => "plan_allowance",
						_ => "resuming",
					};
					return Err(Box::new(self.wait(
						reason,
						release.since,
						self.safety_net(now, reason),
						None,
					)));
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
					passed: BTreeSet::new(),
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
			let since = open.join(self.run, now);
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
			let mut wait = self.member_wait(open, since, now);
			wait.next_try = wait.next_try.max(now + Duration::milliseconds(100));
			Some(wait)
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
			.change_with_wakes(outside, |state, wakes| {
				if state.generation != ticket.generation {
					return;
				}
				let now = Utc::now();
				if let Some(release) = &mut state.release {
					if release.holds(self.run, lease) {
						// The first resumed call answered: this member leaves the
						// confirmation group whether or not it succeeded.
						release.confirmed.insert(self.run);
						wakes.push("cohort", release.remove(self.run, now));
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
				open.leave(self.run);
				if open.members.is_empty() {
					return;
				}
				if self.kind == "Provider" {
					let mut release = ProviderRelease::new(now, open.members, Some(open.reason));
					release.confirmed.insert(self.run);
					wakes.push("recovery", release.cohort.keys().copied().collect());
					state.release = Some(release);
				} else {
					wakes.push("recovery", open.members.into_iter().collect());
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
		self, ExecutionPodError, ExecutionPodErrorCode as Code, ExecutionPodErrorRecovery as _,
		PodReceipt, RunnerTimeout, WaitClass,
	},
	pod_operations::{PodAdmission, PodContext},
};

pub(super) struct PodGates {
	pub pod: Gate,
	pub runner: Gate,
	pub waiter: Waiter,
}

/// Who waits out a refused `ensure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Waiter {
	/// A Run's step. It joins no Outage for a refusal only a person can end:
	/// the step's own bounded retries reach the person (#2188).
	Step,
	/// The sweep of durable commands, which has no person to pause for.
	Sweep,
}

impl PodGates {
	/// The lease of `gate`. A step that meets an Outage only a person can end
	/// calls the Runner anyway, to read the refusal itself, holding no lease.
	async fn ticket(
		&self,
		outside: &mut aidash_application::OutsideTx,
		gate: &Gate,
		timeout: Duration,
	) -> aidash_application::Result<Ticket> {
		match gate.admit(outside, timeout).await {
			Err(aidash_application::Error::Port(error))
				if self.waiter == Waiter::Step
					&& error
						.downcast_ref::<DependencyWait>()
						.is_some_and(|wait| person_ends(&wait.reason)) =>
			{
				// No generation matches, so a failure of this call changes no Outage.
				Ok(Ticket {
					generation: u64::MAX,
					lease: None,
				})
			}
			admitted => admitted,
		}
	}
}

/// Whether an Outage's reason names a cause only a person ends.
fn person_ends(reason: &str) -> bool {
	reason == "version_skew"
		|| match Code::from(reason).wait_class() {
			WaitClass::NeedsPerson => true,
			// Reasons that are not codes, such as "transport", parse as unknown.
			// No Outage opens under an unknown code.
			WaitClass::Unknown | WaitClass::Agent(_) | WaitClass::EndsByItself => false,
		}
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
		let runner_ticket = self.ticket(outside, &self.runner, timeout).await?;
		let pod_ticket = match self.ticket(outside, &self.pod, timeout).await {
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
		if self.waiter == Waiter::Step
			&& let Err(ExecutionPodError::Remote { code, .. }) = &response
			&& code.wait_class().needs_person()
		{
			// The Runner answered. The step waits this refusal out on its own.
			self.runner.answered(outside, runner_ticket).await;
			self.pod.yield_retry(outside, pod_ticket).await;
			return response;
		}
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
				.change_with_wakes(outside, |state, wakes| {
					if state.generation != ticket.generation {
						return;
					}
					let now = Utc::now();
					if let Some(release) = &mut state.release
						&& release.holds(self.run, lease)
					{
						// No provider call happened, so this member does not confirm
						// the stage and does not hold its slot for the next group.
						wakes.push("cohort", release.remove(self.run, now));
						if release.members.is_empty() {
							state.release = None;
						}
						return;
					}
					if let Some(open) = &mut state.open
						&& open.lease.map(|(id, _)| id) == Some(lease)
					{
						open.lease = None;
						open.due = now + Duration::seconds(2);
						// This Run has to deal with something else first.
						wakes.push(
							"representative",
							open.hand_over(open.due).into_iter().collect(),
						);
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
							due: gate.probe_at(now, &reason, 1, Duration::zero()),
							representative: gate.run,
							lease: None,
							members,
							joined: BTreeMap::new(),
							asked: None,
							passed: BTreeSet::new(),
						});
					}
					let open = state.open.as_mut().expect("outage opened");
					let since = open.join(gate.run, now);
					let mut wait = gate.member_wait(open, since, now);
					wait.next_try = wait.next_try.max(now + Duration::milliseconds(100));
					wait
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
					aidash_application::recovery::ProviderAdmissionWait(*wait),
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
	const KIND: &str = ALLOWANCE_KIND;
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
			passed: BTreeSet::new(),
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
		// The account's own subscriptions wake these Runs.
		outage_id: None,
		probes: true,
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
	const KIND: &str = ALLOWANCE_KIND;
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
		.to_owned(),
		None,
		None,
	)
		.await?;
	let rows: Vec<(String, String, serde_json::Value)> = raw_rows
		.iter()
		.map(|row| {
			Ok((
				row.try_get("id")?,
				row.try_get("kind")?,
				row.try_get("state")?,
			))
		})
		.collect::<Result<_>>()?;
	let now = Utc::now();
	for (id, kind, value) in rows {
		let mut state: State = serde_json::from_value(value)?;
		let mut wakes = Wakes::default();
		if let Some(open) = &mut state.open {
			open.leave(run);
			if open.members.is_empty() {
				state.open = None;
				state.generation += 1;
			} else if open.representative == run {
				wakes.push(
					"representative",
					open.hand_over(open.due.max(now)).into_iter().collect(),
				);
			}
		}
		if let Some(release) = &mut state.release {
			wakes.push("cohort", release.remove(run, now));
			if release.members.is_empty() {
				state.release = None;
			}
		}
		save_state(tx, &id, serde_json::to_value(state)?).await?;
		wakes.publish(tx, &kind).await?;
	}
	Ok(())
}

/// Gauges for one dependency kind. Releasing Runs remain parked after the
/// incident closes, but no longer contribute to the open incident gauges.
#[derive(Default)]
pub(crate) struct Sample {
	pub(crate) open: usize,
	pub(crate) oldest: Option<Time>,
	pub(crate) waiting: BTreeMap<String, usize>,
	pub(crate) parked: usize,
}

/// Sample both open and releasing Outages from the same database snapshot.
pub(crate) async fn sample(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
) -> Result<BTreeMap<String, Sample>> {
	let mut samples = BTreeMap::<String, Sample>::new();
	for (_, _, kind, state) in active(outside, pool, DeploymentScopeReason::UsageSampling).await? {
		let sample = samples.entry(kind).or_default();
		if let Some(open) = state.open {
			sample.open += 1;
			sample.oldest = Some(sample.oldest.map_or(open.started, |t| t.min(open.started)));
			*sample.waiting.entry(open.reason).or_default() += open.members.len();
			sample.parked += open.members.len();
		}
		if let Some(release) = state.release {
			sample.parked += release.members.len();
		}
	}
	Ok(samples)
}

/// Every Outage that is open or releases its members, as (id, tenant, kind, state).
async fn active(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	scope: DeploymentScopeReason,
) -> Result<Vec<(String, String, String, State)>> {
	use reinhardt::query::{Condition, Expr, ExprTrait as _};
	let rows: Vec<(String, String, String, serde_json::Value)> = pool
		.scoped_with(outside, &TenancyScope::Deployment(scope), async |tx| {
			let sql = Query::select()
				.columns(["id", "tenant", "kind", "state"].map(Alias::new))
				.from(Alias::new(DependencyOutage::table_name()))
				.cond_where(
					Condition::any()
						.add(Expr::cust("state->>'open'").is_not_null())
						.add(Expr::cust("state->>'release'").is_not_null()),
				)
				.to_string(PostgresQueryBuilder);
			crate::database::native::query_as(&sql)
				.columns(&["id", "tenant", "kind", "state"])
				.fetch_all(&mut **tx)
				.await
		})
		.await?;
	rows.into_iter()
		.map(|(id, tenant, kind, state)| Ok((id, tenant, kind, serde_json::from_value(state)?)))
		.collect()
}

impl State {
	/// Take back turns that nobody used: a release place held without a call, and a
	/// representative that did not start its due probe.
	fn sweep(&mut self, kind: &str, now: Time) -> Wakes {
		let mut wakes = Wakes::default();
		if kind == ALLOWANCE_KIND {
			return wakes;
		}
		if let Some(release) = &mut self.release {
			wakes.push("cohort", release.expire(now));
			if release.members.is_empty() {
				self.release = None;
			}
		}
		if let Some(open) = &mut self.open
			&& open.overdue(now)
		{
			wakes.push("representative", open.hand_over(now).into_iter().collect());
		}
		wakes
	}
}

/// Give unused turns of every shared Outage to the next Runs and wake those.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
) -> Result<()> {
	for (id, tenant, kind, mut state) in
		active(outside, pool, DeploymentScopeReason::ActivationClaim).await?
	{
		let before = state.clone();
		state.sweep(&kind, Utc::now());
		if state == before {
			continue;
		}
		// Decide again under the row lock; another node may have swept it.
		pool.scoped_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
			let Some(row) = locked_scope(&mut **tx, &tenant, &id).await? else {
				return Ok(());
			};
			let mut state: State = serde_json::from_value(row.state.0.clone())?;
			let wakes = state.sweep(&kind, Utc::now());
			let updated = serde_json::to_value(state)?;
			if updated != row.state.0 {
				save_state(&mut **tx, &id, updated).await?;
			}
			wakes.publish(&mut **tx, &kind).await
		})
		.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
