//! Tenant-owned Profile Coordinator repository (ADR 0252 §6).
//!
//! Coordinates credential generations, coalesced sign-in / missing-API-key /
//! allowance-outage holds, durable per-Run / per-Work-Queue wait subscriptions,
//! and uncertain-Operation reconciliation requests.
//!
//! Lock hierarchy invariant: coordinator mutations NEVER acquire Card head
//! locks. The Card-locked wake drainer queries `external_agent_profile_waits`
//! (never locking `external_agent_profiles`) and applies
//! `JournalChange::ProfileHoldResolved` under the Card lock.

use super::super::models::external_agent_profiles::{
	ExternalAgentProfile, ExternalAgentProfileWait,
};
use super::outages;
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::{recovery::DependencyWait, tenancy::TenancyScope};
use aidash_domain::{
	HumanRequest, Run,
	external_agent::{
		AcpProfileKey, CLAUDE_API_ORIGIN, DispatchProof, ExternalAgentSignal, Harness,
		ProfileHoldKind, ProfileHoldResolution, RECONCILIATION_CHOICES, ReconciliationChoice,
		SIGN_IN_SECONDS, SecretOwnerScope,
	},
	topology::work_queue::ProfileHoldRecord,
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{
		backends::TransactionExecutor,
		orm::{Json, Model, execution::convert_values},
	},
	query::{
		Alias, Expr, ExprTrait as _, IntoValue, OnConflict, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder,
	},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const WAIT_WAITING: &str = "waiting";
const WAIT_READY: &str = "ready";
const WAIT_DELIVERED: &str = "delivered";

const HOLD_KIND_SIGN_IN: &str = "sign_in";
const HOLD_KIND_API_KEY: &str = "api_key";
const HOLD_KIND_ALLOWANCE_OUTAGE: &str = "allowance_outage";

/// Deterministic namespace for `external_agent_profiles.id`.
const PROFILE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2076_0238_0001_4000_8000_0000_0000_0001);

pub(crate) fn hold_kind_str(kind: ProfileHoldKind) -> &'static str {
	match kind {
		ProfileHoldKind::SignIn => HOLD_KIND_SIGN_IN,
		ProfileHoldKind::ApiKey => HOLD_KIND_API_KEY,
		ProfileHoldKind::AllowanceOutage => HOLD_KIND_ALLOWANCE_OUTAGE,
	}
}

pub(crate) fn parse_hold_kind(raw: &str) -> Result<ProfileHoldKind> {
	match raw {
		HOLD_KIND_SIGN_IN => Ok(ProfileHoldKind::SignIn),
		HOLD_KIND_API_KEY => Ok(ProfileHoldKind::ApiKey),
		HOLD_KIND_ALLOWANCE_OUTAGE => Ok(ProfileHoldKind::AllowanceOutage),
		other => Err(Error::Invalid(format!(
			"Unknown external agent profile hold kind: {other}"
		))),
	}
}

fn parse_harness(raw: &str) -> Result<Harness> {
	match raw {
		"claude_code" => Ok(Harness::ClaudeCode),
		"codex" => Ok(Harness::Codex),
		"antigravity" => Ok(Harness::Antigravity),
		other => Err(Error::Invalid(format!(
			"Unknown external agent harness: {other}"
		))),
	}
}

/// Metadata persisted per active hold kind inside `external_agent_profiles.state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileHoldEntry {
	pub hold_id: Uuid,
	pub hold_generation: u64,
	pub credential_generation: u64,
	pub kind: ProfileHoldKind,
	pub reason: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub human_request_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub login_job_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret_name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage_scope: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resets_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub expired: bool,
	pub opened_at: DateTime<Utc>,
}

impl ProfileHoldEntry {
	pub(crate) fn to_record(&self, profile: &AcpProfileKey) -> ProfileHoldRecord {
		ProfileHoldRecord {
			hold_id: self.hold_id,
			profile: profile.clone(),
			kind: self.kind,
			hold_generation: self.hold_generation,
			credential_generation: self.credential_generation,
			reason: self.reason.clone(),
			resets_at: self.resets_at,
			expired: self.expired,
		}
	}
}

/// Structured coordinator state stored in `external_agent_profiles.state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileCoordinatorState {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sign_in: Option<ProfileHoldEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub api_key: Option<ProfileHoldEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowance_outage: Option<ProfileHoldEntry>,
	/// Highest generation ever assigned per hold kind so reopening after
	/// resolution always advances strictly monotonically.
	#[serde(default)]
	pub next_sign_in_generation: u64,
	#[serde(default)]
	pub next_api_key_generation: u64,
	#[serde(default)]
	pub next_allowance_generation: u64,
}

impl ProfileCoordinatorState {
	fn allocate_generation(&mut self, kind: ProfileHoldKind) -> u64 {
		let slot = match kind {
			ProfileHoldKind::SignIn => &mut self.next_sign_in_generation,
			ProfileHoldKind::ApiKey => &mut self.next_api_key_generation,
			ProfileHoldKind::AllowanceOutage => &mut self.next_allowance_generation,
		};
		let next = slot.saturating_add(1).max(1);
		*slot = next;
		next
	}
}

/// Per-Run and/or per-Work-Queue target subscribed to a profile hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WaitSubscriptionTarget {
	pub run_id: Option<Uuid>,
	pub card_thread_id: Option<Uuid>,
	pub queue_name: Option<String>,
	pub item_id: Option<String>,
	pub attempt: Option<u32>,
	pub participant: Option<String>,
}

/// Result of attempting to open or join a coalesced `SignIn` hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SignInHoldJoin {
	StaleGeneration {
		current_generation: u64,
	},
	Opened {
		hold: ProfileHoldRecord,
		is_new_hold: bool,
	},
}

/// Result of attempting to open or join a coalesced `ApiKey` hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApiKeyHoldJoin {
	pub hold: ProfileHoldRecord,
	pub is_new_hold: bool,
}

/// Result of attempting to open or join a shared `AllowanceOutage` hold.
#[derive(Clone, Debug)]
pub(crate) struct AllowanceOutageJoin {
	pub hold: ProfileHoldRecord,
	pub is_new_hold: bool,
	#[allow(dead_code)] // Consumed by direct-seat Run suspension in PR 4.
	pub dependency_wait: DependencyWait,
}

fn profile_row_id(tenant: &str, scope_key: &str) -> Uuid {
	Uuid::new_v5(
		&PROFILE_ID_NAMESPACE,
		format!("{tenant}\0{scope_key}").as_bytes(),
	)
}

fn db_err(error: impl Into<FrameworkError>) -> Error {
	Error::from(error.into())
}

async fn load_or_create_profile_for_update(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
) -> Result<(ExternalAgentProfile, ProfileCoordinatorState)> {
	profile.validate()?;
	let scope_key = profile.scope_key();
	let now = Utc::now();
	let load = || {
		ExternalAgentProfile::objects()
			.filter(ExternalAgentProfile::field_tenant().eq(profile.tenant.clone()))
			.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.clone()))
			.select_for_update()
	};
	let mut row = load()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop();
	if row.is_none() {
		let id = profile_row_id(&profile.tenant, &scope_key);
		let initial_state = serde_json::to_value(ProfileCoordinatorState::default())?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new(ExternalAgentProfile::table_name()))
			.columns(
				[
					"id",
					"tenant",
					"scope_key",
					"requester_subject",
					"harness",
					"credential_generation",
					"state",
					"updated_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(id),
				IntoValue::into_value(profile.tenant.as_str()),
				IntoValue::into_value(scope_key.as_str()),
				IntoValue::into_value(profile.requester_subject.as_str()),
				IntoValue::into_value(profile.harness.as_str()),
				IntoValue::into_value(1_i64),
				IntoValue::into_value(initial_state),
				IntoValue::into_value(now),
			])
			.on_conflict(
				OnConflict::columns([Alias::new("tenant"), Alias::new("scope_key")])
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		row = load()
			.all_with_executor(&mut *tx)
			.await
			.map_err(db_err)?
			.pop();
	}
	let row = row.ok_or_else(|| Error::Conflict("External Agent profile row missing".into()))?;
	let state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
	Ok((row, state))
}

async fn save_profile(
	tx: &mut dyn TransactionExecutor,
	row: &mut ExternalAgentProfile,
	state: &ProfileCoordinatorState,
	now: DateTime<Utc>,
) -> Result<()> {
	row.state = Json(serde_json::to_value(state)?);
	row.updated_at = now;
	ExternalAgentProfile::objects()
		.save_with_executor(&mut *tx, row)
		.await
		.map_err(db_err)?;
	Ok(())
}

async fn insert_wait(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	hold_id: Uuid,
	hold_generation: u64,
	kind: ProfileHoldKind,
	target: WaitSubscriptionTarget,
	now: DateTime<Utc>,
) -> Result<Uuid> {
	let wait_id = Uuid::new_v4();
	let row = ExternalAgentProfileWait {
		id: wait_id,
		tenant: profile.tenant.clone(),
		scope_key: profile.scope_key(),
		hold_id,
		hold_generation: i64::try_from(hold_generation).unwrap_or(i64::MAX),
		hold_kind: hold_kind_str(kind).to_owned(),
		run_id: target.run_id,
		card_thread_id: target.card_thread_id,
		queue_name: target.queue_name,
		item_id: target.item_id,
		attempt: target.attempt.and_then(|a| i32::try_from(a).ok()),
		participant: target.participant,
		status: WAIT_WAITING.to_owned(),
		resolution: None,
		created_at: now,
		resolved_at: None,
		delivered_at: None,
	};
	ExternalAgentProfileWait::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.map_err(db_err)?;
	Ok(wait_id)
}

async fn mark_waits_ready(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope_key: &str,
	hold_id: Uuid,
	hold_generation: u64,
	resolution: &ProfileHoldResolution,
	now: DateTime<Utc>,
) -> Result<Vec<Uuid>> {
	let gen_i64 = i64::try_from(hold_generation).unwrap_or(i64::MAX);
	let waits = ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfileWait::field_scope_key().eq(scope_key.to_owned()))
		.filter(ExternalAgentProfileWait::field_hold_id().eq(hold_id))
		.filter(ExternalAgentProfileWait::field_hold_generation().eq(gen_i64))
		.filter(ExternalAgentProfileWait::field_status().eq(WAIT_WAITING))
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	if waits.is_empty() {
		return Ok(Vec::new());
	}
	let ids: Vec<Uuid> = waits.iter().map(|w| w.id).collect();
	let resolution_json = serde_json::to_value(resolution)?;
	let (sql, values) = Query::update()
		.table(Alias::new(ExternalAgentProfileWait::table_name()))
		.value_expr(Alias::new("status"), Expr::value(WAIT_READY))
		.value_expr(Alias::new("resolution"), Expr::value(resolution_json))
		.value_expr(Alias::new("resolved_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
		.and_where(Expr::col("status").eq(Expr::value(WAIT_WAITING)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;

	let mut cards = Vec::new();
	for wait in waits {
		if let Some(card) = wait.card_thread_id
			&& !cards.contains(&card)
		{
			cards.push(card);
		}
	}
	Ok(cards)
}

/// Returns the profile's current `credential_generation` (defaulting to `1`).
pub(crate) async fn current_credential_generation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	profile: &AcpProfileKey,
) -> Result<u64> {
	profile.validate()?;
	let row = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(profile.scope_key()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop();
	Ok(row
		.map(|r| u64::try_from(r.credential_generation.max(1)).unwrap_or(1))
		.unwrap_or(1))
}

/// The current generation of the credentials `access`'s person uses for `harness`.
pub(crate) async fn credential_generation_for(
	access: &mut Access,
	harness: Harness,
) -> Result<u64> {
	let tenant = access.identity.tenant.clone();
	let profile = AcpProfileKey::new(tenant.clone(), access.identity.subject.clone(), harness)?;
	current_credential_generation(access.tx.as_mut(), &tenant, &profile).await
}

/// Advance the credential generation after a sign-in job succeeded.
///
/// An open `SignIn` hold on the same profile is released, whichever job opened
/// it: they share the account.
pub(crate) async fn record_signed_in(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
) -> Result<Vec<Uuid>> {
	let (mut row, state) = load_or_create_profile_for_update(tx, profile).await?;
	let current = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
	if let Some(hold) = &state.sign_in {
		return resolve_sign_in(
			tx,
			&profile.tenant,
			profile,
			hold.hold_id,
			hold.hold_generation,
			ProfileHoldResolution::Released {
				credential_generation: current,
			},
		)
		.await;
	}
	row.credential_generation = i64::try_from(current.saturating_add(1)).unwrap_or(i64::MAX);
	save_profile(tx, &mut row, &state, Utc::now()).await?;
	Ok(Vec::new())
}

/// Coalesce onto an active `SignIn` hold or open a new `(hold_id, hold_generation)`.
/// Rejects stale `observed_credential_generation < current` without opening a hold.
pub(crate) async fn open_or_join_sign_in(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	observed_credential_generation: u64,
	login_job_id: Option<Uuid>,
	human_request_id: Option<Uuid>,
	target: WaitSubscriptionTarget,
) -> Result<SignInHoldJoin> {
	let (mut row, mut state) = load_or_create_profile_for_update(tx, profile).await?;
	let current_generation = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
	if observed_credential_generation < current_generation {
		return Ok(SignInHoldJoin::StaleGeneration { current_generation });
	}
	let now = Utc::now();
	let (entry, is_new_hold) = match state.sign_in.as_mut() {
		Some(existing) if !existing.expired => {
			if existing.login_job_id.is_none() {
				existing.login_job_id = login_job_id;
			}
			if existing.human_request_id.is_none() {
				existing.human_request_id = human_request_id;
			}
			(existing.clone(), false)
		}
		_ => {
			let hold_generation = state.allocate_generation(ProfileHoldKind::SignIn);
			let entry = ProfileHoldEntry {
				hold_id: Uuid::new_v4(),
				hold_generation,
				credential_generation: current_generation,
				kind: ProfileHoldKind::SignIn,
				reason: format!(
					"Sign in required for External Agent {}.",
					profile.harness.as_str()
				),
				human_request_id,
				login_job_id,
				secret_name: None,
				outage_scope: None,
				resets_at: None,
				expired: false,
				opened_at: now,
			};
			state.sign_in = Some(entry.clone());
			(entry, true)
		}
	};
	save_profile(tx, &mut row, &state, now).await?;
	insert_wait(
		tx,
		profile,
		entry.hold_id,
		entry.hold_generation,
		ProfileHoldKind::SignIn,
		target,
		now,
	)
	.await?;
	Ok(SignInHoldJoin::Opened {
		hold: entry.to_record(profile),
		is_new_hold,
	})
}

/// Resolve an active `SignIn` hold strictly fenced on `(hold_id, hold_generation)`.
/// Returns distinct affected `card_thread_id`s for post-commit wake hints.
pub(crate) async fn resolve_sign_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	profile: &AcpProfileKey,
	hold_id: Uuid,
	hold_generation: u64,
	resolution: ProfileHoldResolution,
) -> Result<Vec<Uuid>> {
	profile.validate()?;
	let scope_key = profile.scope_key();
	let Some(mut row) = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.clone()))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop()
	else {
		return Ok(Vec::new());
	};
	let mut state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
	let matches = state
		.sign_in
		.as_ref()
		.is_some_and(|h| h.hold_id == hold_id && h.hold_generation == hold_generation);
	if !matches {
		return Ok(Vec::new());
	}
	let now = Utc::now();
	let effective_resolution = match resolution {
		ProfileHoldResolution::Released {
			credential_generation,
		} => {
			let current = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
			let next = current.saturating_add(1).max(credential_generation);
			row.credential_generation = i64::try_from(next).unwrap_or(i64::MAX);
			state.sign_in = None;
			ProfileHoldResolution::Released {
				credential_generation: next,
			}
		}
		ProfileHoldResolution::Declined { reason } => {
			state.sign_in = None;
			ProfileHoldResolution::Declined { reason }
		}
		ProfileHoldResolution::Expired { reason } => {
			if let Some(active) = state.sign_in.as_mut() {
				active.expired = true;
				active.reason.clone_from(&reason);
			}
			ProfileHoldResolution::Expired { reason }
		}
	};
	save_profile(tx, &mut row, &state, now).await?;
	mark_waits_ready(
		tx,
		tenant,
		&scope_key,
		hold_id,
		hold_generation,
		&effective_resolution,
		now,
	)
	.await
}

/// Resolve any active `SignIn` hold bound to `request_id` (used when OAuth
/// completes or is declined via `close_external_agent_sign_in`).
pub(crate) async fn resolve_sign_in_for_request(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	request_id: Uuid,
	done: bool,
) -> Result<Vec<Uuid>> {
	let target_id = request_id.to_string();
	let rows = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	let mut cards = Vec::new();
	for row in rows {
		let state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
		let Some(sign_in) = state.sign_in else {
			continue;
		};
		if sign_in.human_request_id != Some(request_id)
			&& row.state.0["sign_in"]["human_request_id"].as_str() != Some(target_id.as_str())
		{
			continue;
		}
		let profile = AcpProfileKey::new(
			row.tenant.clone(),
			row.requester_subject.clone(),
			parse_harness(&row.harness)?,
		)?;
		let resolution = if done {
			ProfileHoldResolution::Released {
				credential_generation: u64::try_from(row.credential_generation.max(1)).unwrap_or(1),
			}
		} else {
			ProfileHoldResolution::Declined {
				reason: "Requester declined External Agent sign-in.".into(),
			}
		};
		cards.extend(
			resolve_sign_in(
				tx,
				tenant,
				&profile,
				sign_in.hold_id,
				sign_in.hold_generation,
				resolution,
			)
			.await?,
		);
	}
	cards.sort_unstable();
	cards.dedup();
	Ok(cards)
}

/// Transition active `SignIn` holds older than `SIGN_IN_SECONDS` into a
/// resumable expired hold without dropping waiting subscriptions (ADR 0252).
pub(crate) async fn expire_stale_sign_in_holds(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<Vec<Uuid>> {
	let cutoff = now - Duration::seconds(SIGN_IN_SECONDS);
	let rows = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	let mut cards = Vec::new();
	for row in rows {
		let state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
		let Some(sign_in) = state.sign_in else {
			continue;
		};
		if sign_in.expired || sign_in.opened_at > cutoff {
			continue;
		}
		let profile = AcpProfileKey::new(
			row.tenant.clone(),
			row.requester_subject.clone(),
			parse_harness(&row.harness)?,
		)?;
		cards.extend(
			resolve_sign_in(
				tx,
				tenant,
				&profile,
				sign_in.hold_id,
				sign_in.hold_generation,
				ProfileHoldResolution::Expired {
					reason: format!(
						"External Agent sign-in expired after {SIGN_IN_SECONDS} seconds."
					),
				},
			)
			.await?,
		);
	}
	cards.sort_unstable();
	cards.dedup();
	Ok(cards)
}

/// Release active `AllowanceOutage` holds whose `resets_at` deadline has passed
/// so subscribed Cards and Runs resume automatically (ADR 0252 §6).
pub(crate) async fn resolve_due_allowance_outages(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	now: DateTime<Utc>,
) -> Result<Vec<Uuid>> {
	let rows = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?;
	let mut cards = Vec::new();
	for row in rows {
		let state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
		let Some(outage) = state.allowance_outage else {
			continue;
		};
		if !outage.resets_at.is_some_and(|at| at <= now) {
			continue;
		}
		let profile = AcpProfileKey::new(
			row.tenant.clone(),
			row.requester_subject.clone(),
			parse_harness(&row.harness)?,
		)?;
		cards.extend(
			resolve_allowance_outage(tx, tenant, &profile, outage.hold_id, outage.hold_generation)
				.await?,
		);
	}
	cards.sort_unstable();
	cards.dedup();
	Ok(cards)
}

/// Open or join a coalesced `ApiKey` hold for a missing secret only (ADR 0188).
pub(crate) async fn open_or_join_api_key_hold(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	secret_name: &str,
	reason: &str,
	human_request_id: Option<Uuid>,
	target: WaitSubscriptionTarget,
) -> Result<ApiKeyHoldJoin> {
	let (mut row, mut state) = load_or_create_profile_for_update(tx, profile).await?;
	let current_generation = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
	let now = Utc::now();
	let (entry, is_new_hold) = match state.api_key.as_mut() {
		Some(existing)
			if !existing.expired && existing.secret_name.as_deref() == Some(secret_name) =>
		{
			if existing.human_request_id.is_none() {
				existing.human_request_id = human_request_id;
			}
			(existing.clone(), false)
		}
		_ => {
			let hold_generation = state.allocate_generation(ProfileHoldKind::ApiKey);
			let entry = ProfileHoldEntry {
				hold_id: Uuid::new_v4(),
				hold_generation,
				credential_generation: current_generation,
				kind: ProfileHoldKind::ApiKey,
				reason: reason.to_owned(),
				human_request_id,
				login_job_id: None,
				secret_name: Some(secret_name.to_owned()),
				outage_scope: None,
				resets_at: None,
				expired: false,
				opened_at: now,
			};
			state.api_key = Some(entry.clone());
			(entry, true)
		}
	};
	save_profile(tx, &mut row, &state, now).await?;
	insert_wait(
		tx,
		profile,
		entry.hold_id,
		entry.hold_generation,
		ProfileHoldKind::ApiKey,
		target,
		now,
	)
	.await?;
	Ok(ApiKeyHoldJoin {
		hold: entry.to_record(profile),
		is_new_hold,
	})
}

/// Produce an explicit `ExternalAgentSignal::ApiKeyRejected` for a refused
/// entered key without entering `ApiKeyHold` (ADR 0188, ADR 0252).
#[allow(dead_code)] // Consumed by direct-seat adapter observation mapping in PR 4.
pub(crate) fn classify_api_key_rejected(
	profile: AcpProfileKey,
	secret_name: impl Into<String>,
	owner_scope: SecretOwnerScope,
	reason: impl Into<String>,
	dispatch: DispatchProof,
) -> ExternalAgentSignal {
	ExternalAgentSignal::ApiKeyRejected {
		profile,
		secret_name: secret_name.into(),
		owner_scope,
		reason: reason.into(),
		dispatch,
	}
}

/// Re-evaluate open `ApiKey` holds on `secret_name` after a personal or Tenant
/// Secret write, respecting personal-over-Tenant precedence via
/// `call_secret_for`. Performs secret lookups outside database locks so no
/// transaction is held across secret-store I/O.
pub(crate) async fn re_evaluate_api_key_holds_for_secret(
	store: &Store,
	tenant: &str,
	secret_name: &str,
	affected_subject: Option<&str>,
) -> Result<Vec<Uuid>> {
	let Some(tenant_secrets) = store.tenant_secrets.as_ref() else {
		return Ok(Vec::new());
	};
	let scope = TenancyScope::tenant(tenant)?;
	let candidates: Vec<(AcpProfileKey, Uuid, u64, Option<Uuid>)> = {
		let mut tx = store.pool.begin(&scope).await?;
		let mut query = ExternalAgentProfile::objects()
			.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()));
		if let Some(subject) = affected_subject {
			query = query.filter(ExternalAgentProfile::field_requester_subject().eq(subject));
		}
		let rows = query.all_with_executor(&mut *tx).await.map_err(db_err)?;
		tx.commit().await?;
		let mut found = Vec::new();
		for row in rows {
			let state: ProfileCoordinatorState = serde_json::from_value(row.state.0)?;
			let Some(api_key) = state.api_key else {
				continue;
			};
			if api_key.secret_name.as_deref() != Some(secret_name) {
				continue;
			}
			let profile = AcpProfileKey::new(
				row.tenant,
				row.requester_subject,
				parse_harness(&row.harness)?,
			)?;
			found.push((
				profile,
				api_key.hold_id,
				api_key.hold_generation,
				api_key.human_request_id,
			));
		}
		found
	};
	if candidates.is_empty() {
		return Ok(Vec::new());
	}

	let mut usable = Vec::new();
	for (profile, hold_id, hold_generation, human_request_id) in candidates {
		let probe_id = Uuid::new_v4();
		let call = super::egress::claude_secret_call(probe_id, tenant);
		if tenant_secrets
			.call_secret_for(
				tenant,
				Some(&profile.requester_subject),
				secret_name,
				aidash_domain::tool::SecretOwner::Any,
				CLAUDE_API_ORIGIN,
				call,
			)
			.await
			.is_ok()
		{
			usable.push((profile, hold_id, hold_generation, human_request_id));
		}
	}
	if usable.is_empty() {
		return Ok(Vec::new());
	}

	let mut tx = store.pool.begin(&scope).await?;
	let mut cards = Vec::new();
	let now = Utc::now();
	for (profile, hold_id, hold_generation, human_request_id) in usable {
		let scope_key = profile.scope_key();
		let Some(mut row) = ExternalAgentProfile::objects()
			.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
			.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.clone()))
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(db_err)?
			.pop()
		else {
			continue;
		};
		let mut state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
		let matches = state
			.api_key
			.as_ref()
			.is_some_and(|h| h.hold_id == hold_id && h.hold_generation == hold_generation);
		if !matches {
			continue;
		}
		let credential_generation = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
		state.api_key = None;
		save_profile(&mut *tx, &mut row, &state, now).await?;
		if let Some(req_id) = human_request_id
			&& crate::apps::execution::models::HumanRequest::read_in(&mut *tx, req_id, false)
				.await?
				.is_some_and(|req| req.response.is_none())
		{
			store
				.answer_in(&mut *tx, req_id, json!({"done": true}), "system")
				.await?;
		}
		cards.extend(
			mark_waits_ready(
				&mut *tx,
				tenant,
				&scope_key,
				hold_id,
				hold_generation,
				&ProfileHoldResolution::Released {
					credential_generation,
				},
				now,
			)
			.await?,
		);
	}
	tx.commit().await?;
	cards.sort_unstable();
	cards.dedup();
	Ok(cards)
}

/// Open or join a shared `AllowanceOutage` hold and its ADR 0184
/// `dependency_outages` record atomically inside the caller's transaction
/// (never opening an isolated untracked DB transaction; ADR 0252).
pub(crate) async fn open_or_join_allowance_outage(
	tx: &mut dyn TransactionExecutor,
	profile: &AcpProfileKey,
	resets_at: Option<DateTime<Utc>>,
	reason: &str,
	run_id: Uuid,
	target: WaitSubscriptionTarget,
) -> Result<AllowanceOutageJoin> {
	let (mut row, mut state) = load_or_create_profile_for_update(tx, profile).await?;
	let current_generation = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
	let scope_key = profile.scope_key();
	let (outage_id, dependency_wait) =
		outages::refused_allowance_in(tx, &profile.tenant, &scope_key, run_id, reason, resets_at)
			.await?;
	let now = Utc::now();
	let (entry, is_new_hold) = match state.allowance_outage.as_mut() {
		Some(existing) if !existing.expired => {
			if let Some(at) = resets_at {
				existing.resets_at = Some(existing.resets_at.map_or(at, |prev| prev.max(at)));
			}
			existing.reason = reason.to_owned();
			(existing.clone(), false)
		}
		_ => {
			let hold_generation = state.allocate_generation(ProfileHoldKind::AllowanceOutage);
			let entry = ProfileHoldEntry {
				hold_id: Uuid::new_v4(),
				hold_generation,
				credential_generation: current_generation,
				kind: ProfileHoldKind::AllowanceOutage,
				reason: reason.to_owned(),
				human_request_id: None,
				login_job_id: None,
				secret_name: None,
				outage_scope: Some(outage_id),
				resets_at,
				expired: false,
				opened_at: now,
			};
			state.allowance_outage = Some(entry.clone());
			(entry, true)
		}
	};
	save_profile(tx, &mut row, &state, now).await?;
	insert_wait(
		tx,
		profile,
		entry.hold_id,
		entry.hold_generation,
		ProfileHoldKind::AllowanceOutage,
		target,
		now,
	)
	.await?;
	Ok(AllowanceOutageJoin {
		hold: entry.to_record(profile),
		is_new_hold,
		dependency_wait,
	})
}

/// Resolve an active `AllowanceOutage` hold fenced on `(hold_id, hold_generation)`.
pub(crate) async fn resolve_allowance_outage(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	profile: &AcpProfileKey,
	hold_id: Uuid,
	hold_generation: u64,
) -> Result<Vec<Uuid>> {
	profile.validate()?;
	let scope_key = profile.scope_key();
	let Some(mut row) = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.clone()))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop()
	else {
		return Ok(Vec::new());
	};
	let mut state: ProfileCoordinatorState = serde_json::from_value(row.state.0.clone())?;
	let matches = state
		.allowance_outage
		.as_ref()
		.is_some_and(|h| h.hold_id == hold_id && h.hold_generation == hold_generation);
	if !matches {
		return Ok(Vec::new());
	}
	let credential_generation = u64::try_from(row.credential_generation.max(1)).unwrap_or(1);
	let now = Utc::now();
	state.allowance_outage = None;
	save_profile(tx, &mut row, &state, now).await?;
	outages::resolve_allowance_in(tx, tenant, &scope_key).await?;
	mark_waits_ready(
		tx,
		tenant,
		&scope_key,
		hold_id,
		hold_generation,
		&ProfileHoldResolution::Released {
			credential_generation,
		},
		now,
	)
	.await
}

/// Open a person-owned `HumanRequest` offering `ReconciliationChoice` for an
/// uncertain External Agent Operation (ADR 0252 §4).
pub(crate) async fn open_reconciliation_request(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	operation_id: Uuid,
	exchange_id: Uuid,
	profile: &AcpProfileKey,
	detail: &str,
) -> Result<HumanRequest> {
	profile.validate()?;
	let prompt = json!({
		"kind": "external_agent_reconciliation",
		"operation_id": operation_id,
		"exchange_id": exchange_id,
		"profile": profile,
		"detail": detail,
		"choices": RECONCILIATION_CHOICES,
	});
	crate::apps::execution::models::HumanRequest::require_active_run(tx, run.id).await?;
	store
		.human_request_in(
			tx,
			run,
			"CONFIRMATION",
			&serde_json::to_string(&prompt)?,
			&format!("external-agent-reconcile:{operation_id}"),
		)
		.await
}

/// Strictly parse a person's answer to an uncertain External Agent Operation
/// reconciliation request into [`ReconciliationChoice`].
pub(crate) fn parse_reconciliation_choice(response: &Value) -> Result<ReconciliationChoice> {
	let raw = if let Some(choice) = response.as_str() {
		choice
	} else if let Some(object) = response.as_object()
		&& object.len() == 1
		&& let Some(choice) = object.get("choice").and_then(Value::as_str)
	{
		choice
	} else {
		return Err(Error::Invalid(
			"Choose one of: retry, accept_partial, fail.".into(),
		));
	};
	match raw {
		"retry" => Ok(ReconciliationChoice::Retry),
		"accept_partial" => Ok(ReconciliationChoice::AcceptPartial),
		"fail" => Ok(ReconciliationChoice::Fail),
		_ => Err(Error::Invalid(
			"Choose one of: retry, accept_partial, fail.".into(),
		)),
	}
}

/// Look up the concrete [`AcpProfileKey`] for `(tenant, scope_key)` without
/// taking a row lock (safe to call under a Card lock).
pub(crate) async fn profile_key_for_scope(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope_key: &str,
) -> Result<Option<AcpProfileKey>> {
	let row = ExternalAgentProfile::objects()
		.filter(ExternalAgentProfile::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfile::field_scope_key().eq(scope_key.to_owned()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)?
		.pop();
	let Some(row) = row else {
		return Ok(None);
	};
	Ok(Some(AcpProfileKey::new(
		row.tenant,
		row.requester_subject,
		parse_harness(&row.harness)?,
	)?))
}

/// List distinct `(tenant, card_thread_id)` pairs with `ready` wakes pending.
pub(crate) async fn list_ready_cards(
	tx: &mut dyn TransactionExecutor,
	limit: u64,
) -> Result<Vec<(String, Uuid)>> {
	let (sql, values) = Query::select()
		.distinct()
		.columns(["tenant", "card_thread_id"].map(Alias::new))
		.from(Alias::new(ExternalAgentProfileWait::table_name()))
		.and_where(Expr::col("status").eq(Expr::value(WAIT_READY)))
		.and_where(Expr::col("card_thread_id").is_not_null())
		.order_by(Alias::new("tenant"), Order::Asc)
		.order_by(Alias::new("card_thread_id"), Order::Asc)
		.limit(limit)
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	let mut out = Vec::with_capacity(rows.len());
	for row in rows {
		let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
		let Some(tenant) = data["tenant"].as_str() else {
			continue;
		};
		let Some(card) = data["card_thread_id"]
			.as_str()
			.and_then(|s| Uuid::parse_str(s).ok())
		else {
			continue;
		};
		out.push((tenant.to_owned(), card));
	}
	Ok(out)
}

/// Claim `ready` waits targeting `card_thread_id` with `SKIP LOCKED`.
pub(crate) async fn ready_waits_for_card(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	card_thread_id: Uuid,
) -> Result<Vec<ExternalAgentProfileWait>> {
	ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfileWait::field_card_thread_id().eq(card_thread_id))
		.filter(ExternalAgentProfileWait::field_status().eq(WAIT_READY))
		.order_by(&["resolved_at", "created_at"])
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)
}

/// List distinct tenants that currently have `ready` standalone waits (no `card_thread_id`).
pub(crate) async fn list_ready_standalone_tenants(
	tx: &mut dyn TransactionExecutor,
	limit: u64,
) -> Result<Vec<String>> {
	let (sql, values) = Query::select()
		.distinct()
		.column(Alias::new("tenant"))
		.from(Alias::new(ExternalAgentProfileWait::table_name()))
		.and_where(Expr::col("status").eq(Expr::value(WAIT_READY)))
		.and_where(Expr::col("card_thread_id").is_null())
		.order_by(Alias::new("tenant"), Order::Asc)
		.limit(limit)
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	let mut tenants = Vec::with_capacity(rows.len());
	for row in rows {
		let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
		if let Some(tenant) = data["tenant"].as_str() {
			tenants.push(tenant.to_owned());
		}
	}
	Ok(tenants)
}

/// Claim `ready` standalone waits (no `card_thread_id`) for `tenant` with `SKIP LOCKED`.
pub(crate) async fn ready_standalone_waits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	limit: usize,
) -> Result<Vec<ExternalAgentProfileWait>> {
	ExternalAgentProfileWait::objects()
		.filter(ExternalAgentProfileWait::field_tenant().eq(tenant.to_owned()))
		.filter(ExternalAgentProfileWait::field_card_thread_id().is_null())
		.filter(ExternalAgentProfileWait::field_status().eq(WAIT_READY))
		.order_by(&["resolved_at", "created_at"])
		.limit(limit)
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(db_err)
}

/// List distinct tenants that currently have active `sign_in` or `allowance_outage` holds.
pub(crate) async fn active_tenants_for_sweep(
	tx: &mut dyn TransactionExecutor,
	limit: u64,
) -> Result<Vec<String>> {
	let (sql, values) = Query::select()
		.distinct()
		.column(Alias::new("tenant"))
		.from(Alias::new(ExternalAgentProfile::table_name()))
		.and_where(Expr::cust(
			"(state->'sign_in' IS NOT NULL OR state->'allowance_outage' IS NOT NULL)",
		))
		.order_by(Alias::new("tenant"), Order::Asc)
		.limit(limit)
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	let mut tenants = Vec::with_capacity(rows.len());
	for row in rows {
		let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
		if let Some(tenant) = data["tenant"].as_str() {
			tenants.push(tenant.to_owned());
		}
	}
	Ok(tenants)
}

/// Idempotently mark `ready` wait rows as `delivered`.
pub(crate) async fn mark_waits_delivered(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	ids: &[Uuid],
	now: DateTime<Utc>,
) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let (sql, values) = Query::update()
		.table(Alias::new(ExternalAgentProfileWait::table_name()))
		.value_expr(Alias::new("status"), Expr::value(WAIT_DELIVERED))
		.value_expr(Alias::new("delivered_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.and_where(Expr::col("status").eq(Expr::value(WAIT_READY)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[test]
	fn coordinator_state_allocates_monotonic_generations_per_kind() {
		let mut state = ProfileCoordinatorState::default();
		assert_eq!(state.allocate_generation(ProfileHoldKind::SignIn), 1);
		assert_eq!(state.allocate_generation(ProfileHoldKind::SignIn), 2);
		assert_eq!(state.allocate_generation(ProfileHoldKind::ApiKey), 1);
		assert_eq!(
			state.allocate_generation(ProfileHoldKind::AllowanceOutage),
			1
		);
		let encoded = serde_json::to_value(&state).unwrap();
		let decoded: ProfileCoordinatorState = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded, state);
	}

	#[rstest]
	#[case(json!("retry"), Some(ReconciliationChoice::Retry))]
	#[case(json!("accept_partial"), Some(ReconciliationChoice::AcceptPartial))]
	#[case(json!("fail"), Some(ReconciliationChoice::Fail))]
	#[case(json!({"choice": "retry"}), Some(ReconciliationChoice::Retry))]
	#[case(json!({"choice": "accept_partial"}), Some(ReconciliationChoice::AcceptPartial))]
	#[case(json!({"choice": "fail"}), Some(ReconciliationChoice::Fail))]
	#[case(json!({"choice": "ignore"}), None)]
	#[case(json!({"choice": "retry", "extra": true}), None)]
	#[case(json!({}), None)]
	#[case(json!(true), None)]
	fn parse_reconciliation_choice_is_closed(
		#[case] input: Value,
		#[case] expected: Option<ReconciliationChoice>,
	) {
		assert_eq!(parse_reconciliation_choice(&input).ok(), expected);
	}

	#[test]
	fn classify_api_key_rejected_preserves_owner_scope() {
		let profile = AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap();
		let signal = classify_api_key_rejected(
			profile.clone(),
			"anthropic_api_key",
			SecretOwnerScope::Personal,
			"401 unauthorized",
			DispatchProof::ProvenUnqueued,
		);
		assert_eq!(
			signal,
			ExternalAgentSignal::ApiKeyRejected {
				profile,
				secret_name: "anthropic_api_key".into(),
				owner_scope: SecretOwnerScope::Personal,
				reason: "401 unauthorized".into(),
				dispatch: DispatchProof::ProvenUnqueued,
			}
		);
	}
}
