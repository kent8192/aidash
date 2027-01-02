//! In-memory gateway authority for one Run. Credits belong to the Run,
//! credentials and reservations belong to a specific execution.
use super::{ConnectionRecord, Direction, EgressScopes, RefusalTally, ScopeSettings};
use crate::{Error, Result};
use aidash_domain::{
	ExecutionGeneration, ForbiddenReason, egress::ScopeId, external_operations::DispatchPermit,
};
use async_trait::async_trait;
use chrono::NaiveDate;
use std::{
	collections::{HashMap, HashSet},
	sync::Mutex,
};
use uuid::Uuid;

type Stream = (ExecutionGeneration, Uuid, Direction);

#[derive(Default)]
struct Accounting {
	notifications: u32,
	refusals: Vec<RefusalTally>,
	checks: u32,
	usage: HashMap<NaiveDate, (u64, u64)>,
	records: Vec<ConnectionRecord>,
	charged: HashMap<Stream, u64>,
	forwarded: HashMap<Stream, u64>,
	refundable: HashMap<(ExecutionGeneration, NaiveDate, Direction), u64>,
}

struct State {
	credential: Option<String>,
	issued: HashSet<String>,
	settings: ScopeSettings,
	accounting: Accounting,
}

impl State {
	fn authenticate(&self, supplied: &str) -> Result<()> {
		if supplied.is_empty()
			|| self.settings.execution_generation == ExecutionGeneration::FIRST
			|| self
				.credential
				.as_ref()
				.is_none_or(|expected| !super::credentials_match(expected, supplied))
		{
			return Err(Error::Unauthorized);
		}
		Ok(())
	}

	fn check(&self, id: ScopeId) -> Result<()> {
		if id != self.settings.id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(())
	}

	fn active(&self, scope: &ScopeSettings) -> Result<()> {
		self.check(scope.id)?;
		if self.credential.as_ref().is_none_or(String::is_empty)
			|| scope.execution_generation == ExecutionGeneration::FIRST
			|| scope.execution_generation != self.settings.execution_generation
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		Ok(())
	}
}

pub struct MemoryScopes {
	state: Mutex<State>,
}

impl MemoryScopes {
	pub fn new(credential: String, settings: ScopeSettings) -> Self {
		Self {
			state: Mutex::new(State {
				issued: HashSet::from([credential.clone()]),
				credential: Some(credential),
				settings,
				accounting: Accounting::default(),
			}),
		}
	}

	pub fn records(&self) -> Vec<ConnectionRecord> {
		self.state.lock().unwrap().accounting.records.clone()
	}

	pub fn notifications(&self) -> u32 {
		self.state.lock().unwrap().accounting.notifications
	}

	pub fn revoke(&self) {
		self.state.lock().unwrap().credential = None;
	}

	/// Atomically invalidate existing connections without resetting usage.
	pub fn take_over(&self, credential: String, generation: ExecutionGeneration) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		if generation <= state.settings.execution_generation
			|| credential.is_empty()
			|| !state.issued.insert(credential.clone())
		{
			return Err(Error::Conflict(
				"expected a new execution and credential".into(),
			));
		}
		state.settings.execution_generation = generation;
		state.credential = Some(credential);
		Ok(())
	}

	pub fn refusals(&self) -> Vec<RefusalTally> {
		self.state.lock().unwrap().accounting.refusals.clone()
	}

	pub fn checks(&self) -> u32 {
		self.state.lock().unwrap().accounting.checks
	}

	pub fn usage(&self, day: NaiveDate) -> (u64, u64) {
		self.state
			.lock()
			.unwrap()
			.accounting
			.usage
			.get(&day)
			.copied()
			.unwrap_or_default()
	}
}

fn exhausted() -> Error {
	Error::Refused("egress_budget_exhausted".into())
}

#[async_trait]
impl EgressScopes for MemoryScopes {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings> {
		let state = self.state.lock().unwrap();
		state.authenticate(credential)?;
		Ok(state.settings.clone())
	}

	async fn admit_external(
		&self,
		credential: &str,
		_: &str,
		permit: DispatchPermit,
	) -> Result<super::ExternalAdmission> {
		let settings = self.resolve(credential).await?;
		let authority = permit.authority();
		if authority.workspace_id != settings.id.workspace_id
			|| authority.run_id != settings.id.run_id
			|| authority.generation != settings.execution_generation
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		// This test scope has no External services configured.
		Ok(super::ExternalAdmission::Refused(super::ServiceRefusal {
			code: aidash_domain::egress::SERVICE_NOT_AVAILABLE,
			available: Vec::new(),
		}))
	}

	async fn admit_connection(&self, scope: &ScopeSettings) -> Result<()> {
		let state = self.state.lock().unwrap();
		state.active(scope)?;
		let usage = state
			.accounting
			.usage
			.get(&chrono::Utc::now().date_naive())
			.copied()
			.unwrap_or_default();
		let budget = state.settings.budget;
		if usage.0 >= budget.sent_bytes || usage.1 >= budget.received_bytes {
			return Err(exhausted());
		}
		Ok(())
	}

	async fn check_active(&self, scope: &ScopeSettings, credential: &str) -> Result<ScopeSettings> {
		let mut state = self.state.lock().unwrap();
		state.authenticate(credential)?;
		state.active(scope)?;
		state.accounting.checks += 1;
		Ok(state.settings.clone())
	}

	async fn debit(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.active(scope)?;
		let key = (scope.execution_generation, connection, direction);
		let budget = state.settings.budget;
		let accounting = &mut state.accounting;
		let charged = accounting.charged.get(&key).copied().unwrap_or_default();
		let bytes = cumulative.saturating_sub(charged);
		if bytes == 0 {
			return Ok(());
		}
		let entry = accounting.usage.entry(day).or_default();
		let (counter, limit) = match direction {
			Direction::Sent => (&mut entry.0, budget.sent_bytes),
			Direction::Received => (&mut entry.1, budget.received_bytes),
		};
		*counter = counter
			.checked_add(bytes)
			.filter(|next| *next <= limit)
			.ok_or_else(exhausted)?;
		*accounting
			.refundable
			.entry((scope.execution_generation, day, direction))
			.or_default() += bytes;
		accounting.charged.insert(key, cumulative);
		Ok(())
	}

	async fn report_forwarded(
		&self,
		scope: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.check(scope.id)?;
		let accounting = &mut state.accounting;
		let key = (scope.execution_generation, connection, direction);
		let previous = accounting.forwarded.get(&key).copied().unwrap_or_default();
		if cumulative <= previous {
			return Ok(());
		}
		if cumulative > accounting.charged.get(&key).copied().unwrap_or_default() {
			return Err(Error::Invalid("forwarding exceeds reservation".into()));
		}
		release(
			accounting,
			scope.execution_generation,
			day,
			direction,
			cumulative - previous,
		)?;
		accounting.forwarded.insert(key, cumulative);
		Ok(())
	}

	async fn refund(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.check(scope.id)?;
		let accounting = &mut state.accounting;
		release(
			accounting,
			scope.execution_generation,
			day,
			direction,
			bytes,
		)?;
		let entry = accounting.usage.entry(day).or_default();
		match direction {
			Direction::Sent => entry.0 -= bytes,
			Direction::Received => entry.1 -= bytes,
		}
		Ok(())
	}

	async fn record(&self, record: ConnectionRecord) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.check(record.scope)?;
		let records = &mut state.accounting.records;
		if let Some(existing) = records.iter_mut().find(|existing| {
			existing.id == record.id && existing.execution_generation == record.execution_generation
		}) {
			*existing = record;
		} else {
			records.push(record);
		}
		Ok(())
	}

	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		for tally in &tallies {
			state.check(tally.scope)?;
		}
		state.accounting.refusals.extend(tallies);
		Ok(())
	}

	async fn notify_many_hosts(&self, scope: &ScopeId, _: usize) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.check(*scope)?;
		state.accounting.notifications += 1;
		Ok(())
	}
}

/// Late accounting can retire earlier reservations, never the successor's.
fn release(
	accounting: &mut Accounting,
	generation: ExecutionGeneration,
	day: NaiveDate,
	direction: Direction,
	amount: u64,
) -> Result<()> {
	let available = accounting
		.refundable
		.entry((generation, day, direction))
		.or_default();
	*available = available
		.checked_sub(amount)
		.ok_or_else(|| Error::Invalid("unreserved bytes".into()))?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::egress::{AllowedHosts, AnomalyRule, DailyBudget};

	#[test]
	fn credential_comparison_rejects_mismatches() {
		assert!(super::super::credentials_match(
			"fixed-token",
			"fixed-token"
		));
		assert!(!super::super::credentials_match(
			"fixed-token",
			"fixed-tokem"
		));
		assert!(!super::super::credentials_match("fixed-token", "short"));
	}

	fn settings() -> ScopeSettings {
		ScopeSettings {
			tenant_id: Uuid::new_v4().into(),
			execution_generation: ExecutionGeneration::FIRST.next().unwrap(),
			services: None,
			id: ScopeId {
				workspace_id: Uuid::new_v4().into(),
				run_id: Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts::default(),
			budget: DailyBudget {
				sent_bytes: 10,
				received_bytes: 10,
			},
			anomaly: AnomalyRule::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
			inspect_downloads: false,
			vendor_hosts: Vec::new(),
			denied_hosts: Default::default(),
		}
	}

	#[tokio::test]
	async fn credential_and_budget_are_scoped() {
		let settings = settings();
		let authority = MemoryScopes::new("token".into(), settings.clone());
		assert!(authority.resolve("wrong").await.is_err());
		let scope = authority.resolve("token").await.unwrap();
		let day = chrono::Utc::now().date_naive();
		authority
			.debit(&scope, Direction::Sent, 10, day, Uuid::new_v4())
			.await
			.unwrap();
		assert!(
			authority
				.debit(&scope, Direction::Sent, 1, day, Uuid::new_v4())
				.await
				.is_err()
		);
		assert!(
			authority
				.admit_connection(&scope)
				.await
				.unwrap_err()
				.to_string()
				.contains("egress_budget_exhausted")
		);
		authority
			.refund(&scope, Direction::Sent, 1, day)
			.await
			.unwrap();
		authority
			.debit(&scope, Direction::Sent, 1, day, Uuid::new_v4())
			.await
			.unwrap();
		authority
			.refund(&scope, Direction::Sent, 1, day)
			.await
			.unwrap();
		authority.admit_connection(&scope).await.unwrap();
		authority.admit_connection(&scope).await.unwrap();
	}

	#[tokio::test]
	async fn takeover_stops_idle_and_active_streams_and_settles_the_original_reservation() {
		let first = settings();
		let scopes = MemoryScopes::new("previous".into(), first.clone());
		let day = chrono::Utc::now().date_naive();
		let connection = Uuid::new_v4();
		let direction = Direction::Received;
		scopes
			.debit(&first, direction, 7, day, connection)
			.await
			.unwrap();
		scopes
			.take_over("current".into(), first.execution_generation.next().unwrap())
			.unwrap();
		assert!(scopes.check_active(&first, "previous").await.is_err());
		assert!(scopes.resolve("previous").await.is_err());
		assert!(scopes.check_active(&first, "current").await.is_err());
		assert!(scopes.admit_connection(&first).await.is_err());
		assert!(
			scopes
				.debit(&first, direction, 8, day, connection)
				.await
				.is_err()
		);
		let current = scopes.resolve("current").await.unwrap();
		scopes
			.debit(&current, direction, 3, day, connection)
			.await
			.unwrap();
		assert_eq!(scopes.usage(day), (0, 10));
		for _ in 0..2 {
			scopes
				.report_forwarded(&first, connection, direction, 5, day)
				.await
				.unwrap();
		}
		scopes.refund(&first, direction, 2, day).await.unwrap();
		assert!(scopes.refund(&first, direction, 1, day).await.is_err());
		assert_eq!(scopes.usage(day), (0, 8));
		scopes.check_active(&current, "current").await.unwrap();
		scopes.revoke();
		assert!(scopes.check_active(&current, "current").await.is_err());
		assert!(scopes.resolve("current").await.is_err());
		assert!(
			scopes
				.take_over(
					"previous".into(),
					current.execution_generation.next().unwrap()
				)
				.is_err()
		);
	}

	#[test]
	fn a_committed_dispatch_loses_access_on_connection_revocation_or_worker_takeover() {
		use crate::{
			egress::Transfer,
			external_operations::{Action, DispatchDecision},
			test_support::{connect, in_tenant, participants},
		};
		use aidash_domain::{consent::CallEffect, external_operations::Payload, task::Leave};
		use chrono::{Duration, Utc};
		use serde_json::json;

		let now = Utc::now();
		let (mut state, runs) = participants(1, now);
		let auth = runs[0];
		let scope = ScopeSettings {
			id: ScopeId {
				workspace_id: auth.workspace_id,
				run_id: auth.run_id,
			},
			execution_generation: auth.generation,
			services: Some(["docs".to_owned()].into()),
			..settings()
		};
		let owner = state.tenant.owner_identity_id;
		let connection_id = connect(&mut state, "docs", &["api.example"], &["read"], now);
		let op = state
			.reserve_external(
				auth,
				Action {
					request: None,
					connection_id,
					operation: "read".into(),
					target: "report".into(),
					payload: Payload {
						destination: "api.example".into(),
						arguments: json!({"page":1}),
					},
					effect: CallEffect::KnownRead,
					claim: None,
					attempt_id: None,
				},
				now,
			)
			.unwrap();
		let DispatchDecision::Send(permit) = state
			.dispatch_external(auth, op.id, CallEffect::KnownRead, now)
			.unwrap()
		else {
			panic!("read must be dispatched")
		};
		assert!(Transfer::admit(&state, &scope, "other", &permit, now).is_err());
		let response = Transfer::admit(&state, &scope, "docs", &permit, now).unwrap();
		assert_eq!(permit.into_arguments(), json!({"page":1}));
		response.check_active(&state, &scope, now).unwrap();
		let mut revoked = state.clone();
		in_tenant(&mut revoked, now, |tenant| {
			tenant.revoke_connection(owner, connection_id, now)
		})
		.unwrap();
		assert!(response.check_active(&revoked, &scope, now).is_err());
		state.leave(auth, Leave::Yield, now).unwrap();
		assert!(response.check_active(&state, &scope, now).is_err());
		let next = state
			.acquire(auth.task_id, auth.run_id, "new", Duration::hours(1), now)
			.unwrap();
		let current = ScopeSettings {
			execution_generation: next.generation,
			..scope.clone()
		};
		state.check_egress(&current, auth.task_id, now).unwrap();
		assert!(state.check_egress(&scope, auth.task_id, now).is_err());
		assert!(response.check_active(&state, &current, now).is_err());
	}

	#[test]
	fn grant_changes_are_local_to_one_workspace_run_and_generation() {
		use super::super::revoke_stale;
		use aidash_domain::{RunKind, RunPhase, TaskRun, egress::EgressGrant};
		use chrono::{Duration, Utc};
		let old = settings();
		let now = Utc::now();
		let mut run = TaskRun {
			id: old.id.run_id,
			workspace_id: old.id.workspace_id,
			task_id: Uuid::new_v4().into(),
			role_kind: RunKind::Participant,
			agent_id: "reader".into(),
			agent_version: "1".into(),
			is_task_local_specialist: false,
			phase: RunPhase::Running,
			wait_reason: None,
			execution_generation: old.execution_generation,
			lease_holder_worker_id: Some("lost".into()),
			lease_expires_at: Some(now + Duration::minutes(1)),
			last_progress_at: now,
			stall_warned_at: None,
			stall_paused_at: None,
			paused_at: None,
			peer_wait: None,
			peer_wait_history: Default::default(),
			scratch_checkpoint_id: None,
			scratch_gap_detected: false,
			image_digest: None,
		};
		let grant = EgressGrant::issue(&run, &run.authority(), now).unwrap();
		old.check_grant(&grant, &run, now).unwrap();
		let takeover = now + Duration::minutes(1);
		let next = run.acquire("new", Duration::minutes(1), takeover).unwrap();
		let new = EgressGrant::issue(&run, &next, takeover).unwrap();
		let mut grants = [
			EgressGrant {
				workspace_id: Uuid::new_v4().into(),
				..grant.clone()
			},
			EgressGrant {
				run_id: Uuid::new_v4().into(),
				..grant.clone()
			},
			grant,
			new,
		];
		revoke_stale(&mut grants, &run, takeover);
		assert_eq!(
			grants.each_ref().map(|grant| grant.revoked_at),
			[None, None, Some(takeover), None]
		);
		assert!(old.check_grant(&grants[3], &run, takeover).is_err());
		let current = ScopeSettings {
			execution_generation: next.generation,
			..old
		};
		current.check_grant(&grants[3], &run, takeover).unwrap();
		let stopped = takeover + Duration::seconds(1);
		run.stop();
		revoke_stale(&mut grants, &run, stopped);
		assert_eq!(grants[2].revoked_at, Some(takeover));
		assert_eq!(grants[3].revoked_at, Some(stopped));
	}
}
