//! The caller supplies the transaction timestamp and a fresh nonce. Only a
//! ticket authorizes a probe. A wait schedules the caller's next wakeup.
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

type Time = DateTime<Utc>;
/// A real retry is already scheduled for this authorized dependency.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{service} is waiting for recovery ({reason})")]
pub struct DependencyWait {
	pub service: String,
	pub reason: String,
	/// The manager or operator the representative asked for help, if any.
	pub asked: Option<String>,
	/// The shared dependency outage row (`dependency_outages.id`) when coordinated.
	pub outage_id: Option<String>,
	/// `next_try` is this Run's own probe of the shared Outage, so it must wake then.
	/// Otherwise `next_try` is only a safety net and a wake may already be saved.
	pub probes: bool,
	pub started_at: chrono::DateTime<chrono::Utc>,
	pub next_try: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Open {
	pub started: Time,
	pub reason: String,
	attempt: u32,
	pub due: Time,
	pub representative: Uuid,
	pub lease: Option<(Uuid, Time)>,
	pub members: BTreeSet<Uuid>,
	#[serde(default)]
	joined: BTreeMap<Uuid, Time>,
	#[serde(default)]
	pub asked: Option<String>,
}

/// Members stay parked until their first resumed call ends, or their slot
/// expires when no call started.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderRelease {
	since: Time,
	pub members: BTreeSet<Uuid>,
	// A fixed cohort. A lost worker lease allows only the same member to retry.
	pub cohort: BTreeMap<Uuid, Option<(Uuid, Time)>>,
	#[serde(default)]
	confirmed: BTreeSet<Uuid>,
	/// When a cohort slot was granted but its member has not called yet.
	#[serde(default)]
	pub idle: BTreeMap<Uuid, Time>,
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
pub struct State {
	generation: u64,
	pub open: Option<Open>,
	#[serde(default, deserialize_with = "read_release")]
	pub release: Option<ProviderRelease>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
	generation: u64,
	pub lease: Option<Uuid>,
}

pub struct Probe<'a> {
	pub kind: &'a str,
	pub run: Uuid,
	pub now: Time,
}

impl Probe<'_> {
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
			outage_id: None,
			probes: false,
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

	#[allow(clippy::result_large_err)]
	pub fn admit(
		&self,
		state: &mut State,
		timeout: Duration,
		nonce: Uuid,
	) -> Result<Ticket, Box<DependencyWait>> {
		let now = self.now;
		if let Some(open) = &mut state.open {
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
			let due = open.lease.map_or(open.due, |(_, expiry)| expiry);
			// Give the elected Run two seconds to claim a due retry. A cancelled
			// or stopped worker cannot strand the other Runs.
			let eligible = if open.representative == self.run {
				due
			} else {
				due + Duration::seconds(2)
			};
			if now < eligible {
				return Err(Box::new(self.wait(
					&open.reason,
					since,
					eligible.min(now + Duration::seconds(30)),
					open.asked.as_deref(),
				)));
			}
			let lease = nonce;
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
				let lease = nonce;
				*slot = Some((lease, now + timeout + Duration::seconds(5)));
				release.idle.remove(&self.run);
				return Ok(Ticket {
					generation: state.generation,
					lease: Some(lease),
				});
			}
			// Wake on the next group change, or after ten seconds.
			return Err(Box::new(self.wait(
				"resuming",
				release.since,
				now + Duration::seconds(10),
				None,
			)));
		}
		Ok(Ticket {
			generation: state.generation,
			lease: None,
		})
	}
	pub fn failed(
		&self,
		state: &mut State,
		ticket: Ticket,
		reason: &str,
		minimum: Duration,
		asked: Option<&str>,
		nonce: Uuid,
	) -> Option<DependencyWait> {
		let now = self.now;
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
			&& open.representative == self.run
			&& ticket.lease == open.lease.map(|(id, _)| id);
		// An in-flight first attempt may supply a later Retry-After for the
		// outage it witnessed. A fenced probe cannot change its successor.
		if open.attempt > 0
			&& !elected
			&& (ticket.lease.is_some()
				|| ticket.generation.checked_add(1) != Some(state.generation))
		{
			return None;
		}
		let since = *open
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
			let permille = 800 + (nonce.as_u128() % 401) as i64;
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
	}
	pub fn answered(&self, state: &mut State, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		if state.generation != ticket.generation {
			return;
		}
		if let Some(release) = &mut state.release {
			if release.holds(self.run, lease) {
				// The first resumed call answered: this member leaves the
				// confirmation group whether or not it succeeded.
				release.confirmed.insert(self.run);
				release.remove(self.run, self.now);
				if release.members.is_empty() {
					state.release = None;
				}
			}
			return;
		}
		if state
			.open
			.as_ref()
			.filter(|o| o.representative == self.run)
			.and_then(|o| o.lease)
			.map(|v| v.0)
			!= Some(lease)
		{
			return;
		}
		let mut open = state.open.take().expect("lease matched");
		state.generation += 1;
		open.members.remove(&self.run);
		if self.kind == "Provider" && !open.members.is_empty() {
			let mut release = ProviderRelease::new(self.now, open.members);
			release.confirmed.insert(self.run);
			state.release = Some(release);
		}
	}
	pub fn yield_retry(&self, state: &mut State, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		if state.generation == ticket.generation
			&& let Some(release) = &mut state.release
			&& release.holds(self.run, lease)
		{
			// No provider call happened, so this member does not confirm
			// the stage and does not hold its slot for the next group.
			release.remove(self.run, self.now);
			if release.members.is_empty() {
				state.release = None;
			}
			return;
		}
		if let Some(open) = &mut state.open
			&& state.generation == ticket.generation
			&& open.representative == self.run
			&& open.lease.map(|(id, _)| id) == Some(lease)
		{
			open.lease = None;
			open.due = self.now + Duration::seconds(2);
		}
	}
	pub fn renew(&self, state: &mut State, ticket: Ticket) {
		let Some(lease) = ticket.lease else { return };
		if state.generation == ticket.generation
			&& let Some(open) = &mut state.open
			&& open.representative == self.run
			&& open.lease.map(|(id, _)| id) == Some(lease)
		{
			open.lease = Some((lease, self.now + self.lease_span()));
		}
	}
	pub fn refused(&self, state: &mut State, reason: &str) -> DependencyWait {
		let now = self.now;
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
				due: now + Duration::seconds(30),
				representative: self.run,
				lease: None,
				members,
				joined: BTreeMap::new(),
				asked: None,
			});
		}
		let open = state.open.as_mut().expect("outage opened");
		open.members.insert(self.run);
		let since = *open.joined.entry(self.run).or_insert(now);
		self.wait(&open.reason, since, open.due, open.asked.as_deref())
	}
}
impl State {
	pub fn detach(&mut self, run: Uuid, now: Time) {
		if let Some(open) = &mut self.open {
			open.members.remove(&run);
			open.joined.remove(&run);
			if let Some(next) = open.members.first().copied() {
				if open.representative == run {
					open.representative = next;
					open.lease = None;
				}
			} else {
				self.open = None;
				self.generation += 1;
			}
		}
		if let Some(release) = &mut self.release {
			release.remove(run, now);
			if release.members.is_empty() {
				self.release = None;
			}
		}
	}
}

/// Local to one queue item's Run. Uses the existing durable timer, which
/// survives checkpoints and is cleared by step progress and manual resume.
/// It never joins an outage gate or changes the queue's failure count.
impl crate::RecoveryState {
	const ITEM_THROTTLE: &'static str = "Work Queue Item Throttle";

	pub fn clear_item_throttle(&mut self) {
		self.outage.take_if(|o| o.service == Self::ITEM_THROTTLE);
	}

	pub fn item_throttle_exhausted(&self, now: Time) -> bool {
		self.outage.as_ref().is_some_and(|o| {
			o.service == Self::ITEM_THROTTLE && now - o.started_at >= crate::run_state::OUTAGE_BOUND
		})
	}

	pub fn throttle_item(&mut self, now: Time, retry_after: Option<std::time::Duration>) {
		use crate::run_state::{OUTAGE_BOUND, OutageTracking};
		let since = self
			.outage
			.as_ref()
			.filter(|o| o.service == Self::ITEM_THROTTLE)
			.map_or(now, |o| o.started_at);
		self.outage = Some(OutageTracking {
			service: Self::ITEM_THROTTLE.into(),
			started_at: since,
			short_retries_exhausted: false,
		});
		let delay = retry_after
			.filter(|d| !d.is_zero())
			.map(|d| Duration::from_std(d).unwrap_or(OUTAGE_BOUND))
			.unwrap_or(Duration::seconds(30));
		self.retry = Some(crate::RetryState {
			count: self.retry.as_ref().map_or(0, |r| r.count),
			at: (now + delay.min(OUTAGE_BOUND)).min(since + OUTAGE_BOUND),
			waits: 0,
		});
	}
}

#[cfg(test)]
mod tests;
