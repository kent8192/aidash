//! Server-held Claude Code OAuth login and out-of-band renewal (ADR 0295 OA4, OA6, OA8).
//!
//! Turn Pods never receive OAuth access or refresh tokens. Sign-in and renewal run in separate
//! short-lived auth Pods (`Call::Authenticate` / `Call::Renew`) under a `Purpose::SignIn` token
//! and upload only the typed four-field OAuth credential (`OAuthCredentialUpload`, <= 16 KiB).
//! Refresh tokens are single-use: once handed out (`was_taken = true`), a failed renewal never
//! retries with that refresh token and falls back to `needs_reconnection` once the existing access
//! token expires.
use super::*;
use crate::{
	identity::crypto,
	models::{CredentialStoreVersions, ExternalAgentProfiles},
};
use aidash_domain::external_agent::{AcpProfileKey, sign_in::Challenge};
use aidash_runner_protocol::job::{
	AcpControl, Call, Job, JobRequest, OAuthCredentialUpload, OAuthRefreshGrant,
};
use reinhardt::db::orm::AtomicTransaction as Tx;
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroizing;

/// Renew before a turn starts if fewer than 45 minutes remain on the access token (a turn runs
/// for at most 1,800 seconds).
pub(super) const RENEW_BEFORE: chrono::Duration = chrono::Duration::minutes(45);
/// Lease duration for one out-of-band renewal Pod claim.
const RENEWAL_LEASE: chrono::Duration = chrono::Duration::seconds(180);
/// Grace beyond `lease_until` matching `SignInClaims::exp` (`+300 s`) during which a renewal Pod
/// that already consumed the single-use refresh token (`was_taken = true`) may still upload its
/// vendor-issued successor credential (ADR 0295 M-R4-01).
const RENEWAL_UPLOAD_GRACE: chrono::Duration = chrono::Duration::seconds(300);
/// Timeout configured on the Runner for a `Call::Renew {}` auth job.
pub(super) const RENEWAL_TIMEOUT_SECONDS: u32 = 180;
/// Maximum serialized plaintext size of a stored OAuth login JSON payload (16 KiB).
pub(super) const MAX_CREDENTIAL_BYTES: usize = 16 * 1024;
const RENEW_POLL: Duration = Duration::from_millis(200);

/// Plaintext OAuth login sealed inside `Hold.login` (never sent to turn Pods or logged).
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Login {
	pub access_token: String,
	pub refresh_token: String,
	pub expires_at: DateTime<Utc>,
	#[serde(default)]
	pub scopes: Vec<String>,
}

/// Active interactive browser sign-in attempt kept inside `hold_state`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SignIn {
	pub operation_id: OperationId,
	/// The login generation that this sign-in replaces.
	pub credential_generation: i64,
	pub expires_at: DateTime<Utc>,
	pub challenge: Option<Challenge>,
	/// The callback URL the person pasted, sealed until the Pod fetches it.
	pub callback: Option<CredentialStoreVersions>,
	/// Whether the person has already supplied a callback URL.
	pub is_answered: bool,
	/// Newly uploaded sealed OAuth login waiting for `/complete`.
	#[serde(default)]
	pub login: Option<CredentialStoreVersions>,
	#[serde(default)]
	pub access_expires_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub account_label: Option<String>,
}

/// Out-of-band renewal claim kept inside `hold_state`. No transaction spans the renewal Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Renewal {
	pub operation_id: OperationId,
	pub lease_until: DateTime<Utc>,
	/// Latest timestamp at which a `was_taken` renewal Pod may still upload its successor
	/// credential (matches `SignInClaims::exp`, `lease_until + 300 s`, and never shrinks when
	/// `finish_renewal` expires `lease_until`; ADR 0295 M-R4-01).
	#[serde(default)]
	pub upload_until: Option<DateTime<Utc>>,
	pub credential_generation: i64,
	/// Once true, the single-use refresh token was handed to a Pod and must never be handed out
	/// again for this `credential_generation`.
	pub was_taken: bool,
	#[serde(default)]
	pub uploaded: Option<CredentialStoreVersions>,
	#[serde(default)]
	pub uploaded_expires_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub uploaded_label: Option<String>,
}

impl Renewal {
	fn upload_deadline(&self) -> DateTime<Utc> {
		self.upload_until
			.unwrap_or_else(|| self.lease_until + RENEWAL_UPLOAD_GRACE)
	}
}

/// Durable JSON state stored in `identity.external_agent_profiles.hold_state`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Hold {
	pub login: Option<CredentialStoreVersions>,
	/// Timestamp when `login` was last installed or renewed (distinct from `row.updated_at`,
	/// which also changes when starting a sign-in or renewal claim).
	pub login_updated_at: Option<DateTime<Utc>>,
	pub sign_in: Option<SignIn>,
	pub renewal: Option<Renewal>,
	/// Most recent finished sign-in attempt and whether it activated a new login, so callback
	/// waiters never mistake a concurrent renewal's generation bump for sign-in success (M4).
	pub last_sign_in_operation: Option<OperationId>,
	pub last_sign_in_succeeded: bool,
	/// Most recent renewal operation promoted to `active` and whether `settle_tenant` still
	/// needs to wake waiting Runs, making retried `PUT auth/credential` and `/complete`
	/// idempotent even if `settle_tenant` failed transiently after commit (ADR 0295 M-R5-04).
	pub last_renewal_operation: Option<OperationId>,
	pub last_renewal_generation: Option<i64>,
	pub renewal_settle_pending: bool,
}

pub(super) fn hold(row: &ExternalAgentProfiles) -> crate::Result<Hold> {
	Ok(serde_json::from_value(row.hold_state.clone())?)
}

pub(super) async fn find(
	tx: &mut Tx,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Option<ExternalAgentProfiles>> {
	let harness = harness.to_string();
	Ok(ExternalAgentProfiles::rows(tx, tenant.get())
		.await?
		.into_iter()
		.find(|row| row.harness == harness))
}

pub(super) async fn put(
	tx: &mut Tx,
	mut row: ExternalAgentProfiles,
	hold: &Hold,
) -> crate::Result<()> {
	row.hold_state = serde_json::to_value(hold)?;
	row.updated_at = crate::store::clock(tx).await?;
	row.put(tx).await
}

fn login_resource(profile_id: Uuid) -> String {
	format!("external-agent-login/{profile_id}")
}

fn unbound() -> app::Error {
	app::Error::ProviderUnbound {
		provider: Harness::ClaudeCode.as_str().into(),
	}
}

/// Validate and seal a four-field OAuth credential upload (<= 16 KiB serialized JSON).
pub(super) fn seal_login(
	store: &Store,
	tenant: TenantId,
	profile_id: Uuid,
	version: i64,
	upload: &OAuthCredentialUpload,
) -> crate::Result<(CredentialStoreVersions, DateTime<Utc>)> {
	let access_token = upload.access_token.trim();
	let refresh_token = upload.refresh_token.trim();
	if access_token.is_empty() || refresh_token.is_empty() {
		return Err(crate::Error::Invalid(
			"OAuth credential upload requires non-empty access_token and refresh_token".into(),
		));
	}
	let expires_at = DateTime::from_timestamp_millis(upload.expires_at_ms).ok_or_else(|| {
		crate::Error::Invalid("OAuth credential upload has an invalid expires_at_ms".into())
	})?;
	let login = Login {
		access_token: access_token.to_owned(),
		refresh_token: refresh_token.to_owned(),
		expires_at,
		scopes: upload.scopes.clone(),
	};
	let encoded = Zeroizing::new(serde_json::to_string(&login)?);
	if encoded.len() > MAX_CREDENTIAL_BYTES {
		return Err(crate::Error::Invalid(
			"OAuth credential upload exceeds 16 KiB limit".into(),
		));
	}
	let secret = SecretString::from(encoded.as_str().to_owned());
	let sealed = crypto::seal(store, tenant, &login_resource(profile_id), version, &secret)?;
	Ok((sealed, expires_at))
}

pub(super) fn open_login(store: &Store, sealed: &CredentialStoreVersions) -> crate::Result<Login> {
	let text = crypto::open(store, sealed)?;
	serde_json::from_str(text.expose_secret())
		.map_err(|_| crate::Error::Internal("invalid stored OAuth login".into()))
}

/// Hand the single-use refresh token to a renewal Pod once and mark `was_taken = true`.
pub(super) async fn take_refresh(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	operation: OperationId,
) -> app::Result<OAuthRefreshGrant> {
	let refused = || app::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	let sealed = store
		.in_tenant(outside, tenant, async |tx| {
			let Some(row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Err(crate::Error::Application(Box::new(refused())));
			};
			let now = crate::store::clock(tx).await?;
			let mut kept = hold(&row)?;
			let Some(renewal) = kept.renewal.as_mut() else {
				return Err(crate::Error::Application(Box::new(refused())));
			};
			if row.state != "active"
				|| renewal.operation_id != operation
				|| renewal.credential_generation != row.credential_generation
				|| renewal.lease_until <= now
				|| renewal.was_taken
			{
				return Err(crate::Error::Conflict(
					"OAuth refresh token is no longer available for this renewal".into(),
				));
			}
			let Some(login) = kept.login.clone() else {
				return Err(crate::Error::Application(Box::new(refused())));
			};
			renewal.was_taken = true;
			put(tx, row, &kept).await?;
			Ok(login)
		})
		.await?;
	let login = open_login(store, &sealed)?;
	Ok(OAuthRefreshGrant {
		refresh_token: login.refresh_token,
		scopes: login.scopes,
	})
}

async fn settle_renewal_and_clear(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	operation: OperationId,
) -> app::Result<()> {
	store.settle_tenant(outside, tenant).await?;
	let _ = store
		.in_tenant(outside, tenant, async |tx| {
			let Some(row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok(());
			};
			let mut kept = hold(&row)?;
			if kept.last_renewal_operation == Some(operation) && kept.renewal_settle_pending {
				kept.renewal_settle_pending = false;
				put(tx, row, &kept).await?;
			}
			Ok(())
		})
		.await;
	Ok(())
}

/// Stage an uploaded four-field OAuth credential on the matching sign-in operation, or
/// atomically promote a verified `was_taken` renewal upload directly into `active` generation
/// `G + 1` and settle waiting Runs (ADR 0295 H-R4-01, M-R4-01, M-R5-04).
pub(super) async fn store_credential(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	operation: OperationId,
	upload: OAuthCredentialUpload,
) -> app::Result<()> {
	let refused = || crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	let settle = store
		.in_tenant(outside, tenant, async |tx| {
			let mut row = find(tx, tenant, Harness::ClaudeCode)
				.await?
				.ok_or_else(refused)?;
			let now = crate::store::clock(tx).await?;
			let mut kept = hold(&row)?;
			let label = upload
				.account_label
				.as_deref()
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.map(str::to_owned);
			if let Some(open) = kept
				.sign_in
				.as_mut()
				.filter(|open| open.operation_id == operation)
			{
				let version = row.credential_generation + 1;
				let (sealed, expires_at) = seal_login(store, tenant, row.id, version, &upload)?;
				open.login = Some(sealed);
				open.access_expires_at = Some(expires_at);
				open.account_label = label;
				put(tx, row, &kept).await?;
				return Ok(false);
			}
			// M-R5-04: Idempotent retry of a renewal PUT that already promoted `G -> G + 1`
			// (e.g. lost HTTP response or transient `settle_tenant` failure after commit).
			if kept.last_renewal_operation == Some(operation)
				&& kept.last_renewal_generation == Some(row.credential_generation)
				&& row.state == "active"
			{
				return Ok(kept.renewal_settle_pending);
			}
			let accept_renewal = matches!(row.state.as_str(), "active" | "needs_reconnection")
				&& kept.renewal.as_ref().is_some_and(|r| {
					r.operation_id == operation
						&& r.credential_generation == row.credential_generation
						&& r.was_taken && r.upload_deadline() > now
				});
			if accept_renewal {
				let version = row.credential_generation + 1;
				let (sealed, expires_at) = seal_login(store, tenant, row.id, version, &upload)?;
				let renewal = kept.renewal.as_mut().expect("checked above");
				renewal.uploaded = Some(sealed);
				renewal.uploaded_expires_at = Some(expires_at);
				renewal.uploaded_label = label;
				// H-R4-01: Promote atomically in the same Tenant tx so even if `/complete` and
				// the renewal-owning Worker disappear right after PUT, the account is already
				// `active` at `G + 1` and waiting Runs wake via `settle_tenant` below.
				let promoted = promote_uploaded_renewal(&mut row, &mut kept, now, Some(operation));
				debug_assert_eq!(promoted, Some(operation));
				put(tx, row, &kept).await?;
				return Ok(true);
			}
			Err(refused())
		})
		.await?;
	if settle {
		settle_renewal_and_clear(store, outside, tenant, operation).await?;
	}
	Ok(())
}

/// Idempotently promote a verified renewal upload into `kept.login` when the renewal consumed
/// the single-use refresh token (`was_taken`) and matches the current `credential_generation`
/// (ADR 0295 H2). Preserves newly issued credentials even when `/complete` or the owning Worker
/// disappears after `PUT auth/credential`.
fn promote_uploaded_renewal(
	row: &mut ExternalAgentProfiles,
	kept: &mut Hold,
	now: DateTime<Utc>,
	operation: Option<OperationId>,
) -> Option<OperationId> {
	let ready = kept.renewal.as_ref().is_some_and(|r| {
		operation.is_none_or(|op| r.operation_id == op)
			&& r.credential_generation == row.credential_generation
			&& r.was_taken
			&& r.uploaded.is_some()
	});
	if !ready {
		return None;
	}
	let mut renewal = kept.renewal.take().expect("checked above");
	let op_id = renewal.operation_id;
	let sealed = renewal.uploaded.take().expect("checked above");
	kept.login = Some(sealed);
	kept.login_updated_at = Some(now);
	row.access_expires_at = renewal.uploaded_expires_at;
	if let Some(label) = renewal.uploaded_label.take() {
		row.account_label = Some(label);
	}
	row.state = "active".into();
	row.credential_generation += 1;
	kept.last_renewal_operation = Some(op_id);
	kept.last_renewal_generation = Some(row.credential_generation);
	kept.renewal_settle_pending = true;
	Some(op_id)
}

/// Complete a renewal operation (called either from `auth-jobs/{op}/complete` or when the renewal
/// job finishes/crashes without reporting).
pub(super) async fn finish_renewal(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	operation: OperationId,
	_succeeded: bool,
) -> app::Result<()> {
	let (settle, promoted_op) = store
		.in_tenant(outside, tenant, async |tx| {
			let Some(mut row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok((false, None));
			};
			let now = crate::store::clock(tx).await?;
			let mut kept = hold(&row)?;
			if let Some(op_id) = promote_uploaded_renewal(&mut row, &mut kept, now, Some(operation))
			{
				put(tx, row, &kept).await?;
				return Ok((true, Some(op_id)));
			}
			// M-R5-04: Retry pending post-promotion wakeups when `/complete` arrives after a
			// transient `settle_tenant` failure on `store_credential`.
			if kept.last_renewal_operation == Some(operation) && kept.renewal_settle_pending {
				return Ok((true, Some(operation)));
			}
			let matches = kept
				.renewal
				.as_ref()
				.is_some_and(|r| r.operation_id == operation);
			if !matches {
				return Ok((false, None));
			}
			let mut renewal = kept.renewal.take().expect("checked above");
			if !renewal.was_taken {
				// The refresh token was never handed out, so clearing the claim allows a retry.
				put(tx, row, &kept).await?;
				return Ok((false, None));
			}
			// The single-use refresh token was handed out and no new login arrived: keep
			// `was_taken = true` with an expired lease so it is never sent again.
			renewal.lease_until = now;
			renewal.uploaded = None;
			kept.renewal = Some(renewal);
			let expired = row.access_expires_at.is_none_or(|exp| exp <= now);
			if expired && row.state == "active" {
				row.state = "needs_reconnection".into();
				put(tx, row, &kept).await?;
				return Ok((true, None));
			}
			put(tx, row, &kept).await?;
			Ok((false, None))
		})
		.await?;
	if settle {
		if let Some(op) = promoted_op {
			settle_renewal_and_clear(store, outside, tenant, op).await?;
		} else {
			store.settle_tenant(outside, tenant).await?;
		}
	}
	Ok(())
}

enum ReadyStep {
	/// Token is valid with plenty of time left, or a lost `was_taken` renewal leaves a still-live
	/// access token that may continue to be served until it expires. Carries the active
	/// `credential_generation` so callers can bind rejection checks to it (M6).
	Usable(i64),
	/// We claimed a fresh renewal operation and must submit `Call::Renew {}` outside any tx.
	Submit {
		profile_id: Uuid,
		renewal: Renewal,
		scope_key: String,
	},
	/// Another turn already claimed an active renewal; poll until it finishes.
	Wait(Renewal),
	/// Renewal is still needed, but `allow_new_claim == false` prevented creating an orphan claim (M5).
	NeedsSubmit,
	/// Account is not active or expired after a failed `was_taken` renewal.
	NeedsReconnection,
}

async fn claim_renewal(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	allow_new_claim: bool,
) -> app::Result<ReadyStep> {
	let (step, settle, promoted_op) = store
		.in_tenant(outside, tenant, async |tx| {
			let Some(mut row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok((ReadyStep::NeedsReconnection, false, None));
			};
			if row.state != "active" && row.state != "needs_reconnection" {
				return Ok((ReadyStep::NeedsReconnection, false, None));
			}
			let now = crate::store::clock(tx).await?;
			let mut kept = hold(&row)?;
			let promoted = if kept.renewal.as_ref().is_some_and(|r| {
				r.credential_generation == row.credential_generation
					&& r.was_taken && r.uploaded.is_some()
			}) {
				promote_uploaded_renewal(&mut row, &mut kept, now, None)
			} else {
				None
			};
			if row.state != "active" {
				// H-R3-01: If an in-flight `was_taken` renewal is still live after an old
				// turn's rejection marked `needs_reconnection`, let callers wait for its
				// successor upload instead of failing immediately.
				if let Some(existing) = kept.renewal.clone().filter(|r| {
					r.credential_generation == row.credential_generation
						&& r.was_taken && r.lease_until > now
				}) {
					return Ok((ReadyStep::Wait(existing), false, None));
				}
				return Ok((ReadyStep::NeedsReconnection, false, None));
			}
			if kept.login.is_none() {
				row.state = "needs_reconnection".into();
				put(tx, row, &kept).await?;
				return Ok((ReadyStep::NeedsReconnection, true, None));
			}
			if row
				.access_expires_at
				.is_some_and(|exp| exp > now + RENEW_BEFORE)
			{
				if promoted.is_some() {
					put(tx, row.clone(), &kept).await?;
				}
				return Ok((
					ReadyStep::Usable(row.credential_generation),
					promoted.is_some(),
					promoted,
				));
			}
			if let Some(existing) = kept
				.renewal
				.clone()
				.filter(|r| r.credential_generation == row.credential_generation)
			{
				if existing.lease_until > now {
					return Ok((ReadyStep::Wait(existing), false, None));
				}
				if existing.was_taken {
					// Never reuse a spent single-use refresh token.
					if row.access_expires_at.is_some_and(|exp| exp > now) {
						return Ok((ReadyStep::Usable(row.credential_generation), false, None));
					}
					row.state = "needs_reconnection".into();
					put(tx, row, &kept).await?;
					return Ok((ReadyStep::NeedsReconnection, true, None));
				}
			}
			if !allow_new_claim {
				if promoted.is_some() {
					let usable = row.access_expires_at.is_some_and(|exp| exp > now);
					let generation = row.credential_generation;
					put(tx, row, &kept).await?;
					return Ok((
						if usable {
							ReadyStep::Usable(generation)
						} else {
							ReadyStep::NeedsSubmit
						},
						true,
						promoted,
					));
				}
				return Ok((ReadyStep::NeedsSubmit, false, None));
			}
			let owner = tenants::read_tenant(tx, tenant).await?;
			let scope_key = AcpProfileKey::of(&owner, Harness::ClaudeCode)?.scope_key();
			let lease_until = now + RENEWAL_LEASE;
			let renewal = Renewal {
				operation_id: Uuid::new_v4().into(),
				lease_until,
				upload_until: Some(lease_until + RENEWAL_UPLOAD_GRACE),
				credential_generation: row.credential_generation,
				was_taken: false,
				uploaded: None,
				uploaded_expires_at: None,
				uploaded_label: None,
			};
			let profile_id = row.id;
			kept.renewal = Some(renewal.clone());
			put(tx, row, &kept).await?;
			Ok((
				ReadyStep::Submit {
					profile_id,
					renewal,
					scope_key,
				},
				promoted.is_some(),
				promoted,
			))
		})
		.await?;
	if settle {
		if let Some(op_id) = promoted_op {
			settle_renewal_and_clear(store, outside, tenant, op_id).await?;
		} else {
			store.settle_tenant(outside, tenant).await?;
		}
	}
	Ok(step)
}

fn renew_job_request(
	store: &Store,
	runner: &Runner,
	tenant: TenantId,
	profile_id: Uuid,
	scope_key: &str,
	renewal: &Renewal,
) -> app::Result<JobRequest> {
	let operation = renewal.operation_id;
	let claims = tokens::SignInClaims {
		tenant_id: tenant,
		profile_id,
		harness: Harness::ClaudeCode,
		credential_generation: renewal.credential_generation,
		operation_id: operation,
		exp: renewal.upload_deadline().timestamp(),
	};
	Ok(JobRequest {
		operation_id: operation.get(),
		profile_id: jobs::profile_id(scope_key),
		tenant: Some(tenant.to_string()),
		job: Job {
			harness: Harness::ClaudeCode.to_string(),
			timeout_seconds: RENEWAL_TIMEOUT_SECONDS,
			request: Call::Renew {},
			permission_wait_seconds: None,
			gateway: None,
		},
		files: None,
		instance: None,
		control: Some(AcpControl {
			url: format!(
				"{}{ROUTES}auth-jobs/{operation}",
				runner.external_agents()?.control_url
			),
			token: tokens::of_sign_in(store, &claims)?.expose_secret().into(),
			egress_ip: None,
			egress_port: None,
		}),
	})
}

/// Ensure the Tenant's Claude Code OAuth access token is ready for a turn, running an out-of-band
/// `Call::Renew {}` auth Pod if fewer than 45 minutes remain. Concurrent turns coalesce onto one
/// renewal operation. No database transaction spans the renewal Pod. Returns the usable
/// `credential_generation`.
pub(super) async fn ready(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
) -> app::Result<i64> {
	let quick = store
		.tenant_tx(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let Some(row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok(Some(None));
			};
			if row.state != "active" {
				// H-R3-01: Do not short-circuit while a `was_taken` renewal is still in flight
				// or has an unpromoted upload on a `needs_reconnection` row.
				let kept = hold(&row)?;
				let pending_successor = row.state == "needs_reconnection"
					&& kept.renewal.as_ref().is_some_and(|r| {
						r.credential_generation == row.credential_generation
							&& r.was_taken && (r.uploaded.is_some() || r.lease_until > now)
					});
				return Ok(if pending_successor { None } else { Some(None) });
			}
			if row
				.access_expires_at
				.is_some_and(|exp| exp > now + RENEW_BEFORE)
			{
				return Ok(Some(Some(row.credential_generation)));
			}
			Ok(None)
		})
		.await?;
	if let Some(usable) = quick {
		return usable.ok_or_else(unbound);
	}

	let runner = Runner::for_agents(store)
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	for _attempt in 0..2 {
		let (renewal, is_owner) = match claim_renewal(store, outside, tenant, true).await? {
			ReadyStep::Usable(generation) => return Ok(generation),
			ReadyStep::NeedsReconnection => return Err(unbound()),
			ReadyStep::NeedsSubmit => unreachable!("allow_new_claim is true"),
			ReadyStep::Submit {
				profile_id,
				renewal,
				scope_key,
			} => {
				// M-R2-06: Clean up the persisted claim on BOTH request-construction and
				// submit errors so no orphan claim blocks concurrent turns for 180s.
				let submitted = async {
					let request = renew_job_request(
						store, &runner, tenant, profile_id, &scope_key, &renewal,
					)?;
					let job = jobs::Remote::new(runner.clone(), renewal.operation_id);
					job.submit(outside, &request).await
				}
				.await;
				if let Err(error) = submitted {
					let _ =
						finish_renewal(store, outside, tenant, renewal.operation_id, false).await;
					return Err(error);
				}
				(renewal, true)
			}
			ReadyStep::Wait(renewal) => (renewal, false),
		};
		let job = jobs::Remote::new(runner.clone(), renewal.operation_id);
		loop {
			let status = store
				.tenant_tx(outside, tenant, async |tx| {
					let now = crate::store::clock(tx).await?;
					let Some(row) = find(tx, tenant, Harness::ClaudeCode).await? else {
						return Ok(None);
					};
					let kept = hold(&row)?;
					Ok(Some((row, kept, now)))
				})
				.await?;
			let Some((row, kept, now)) = status else {
				return Err(unbound());
			};
			if row.credential_generation > renewal.credential_generation {
				if is_owner {
					job.forget(outside).await;
				}
				return if row.state == "active" {
					Ok(row.credential_generation)
				} else {
					Err(unbound())
				};
			}
			if row.state != "active" {
				let pending_successor = row.state == "needs_reconnection"
					&& kept.renewal.as_ref().is_some_and(|r| {
						r.credential_generation == renewal.credential_generation
							&& r.was_taken && (r.uploaded.is_some() || r.lease_until > now)
					});
				if !pending_successor {
					return Err(unbound());
				}
			}
			match kept.renewal.as_ref() {
				None => break, // Cleared without `was_taken`; retry loop.
				Some(cur) if cur.operation_id != renewal.operation_id => break,
				Some(cur) if cur.lease_until <= now => {
					if cur.uploaded.is_some() {
						// Recover verified upload from an expired claim (ADR 0295 H2).
						finish_renewal(store, outside, tenant, renewal.operation_id, false).await?;
						continue;
					}
					if cur.was_taken {
						return if row.access_expires_at.is_some_and(|exp| exp > now) {
							Ok(row.credential_generation)
						} else {
							finish_renewal(store, outside, tenant, renewal.operation_id, false)
								.await?;
							Err(unbound())
						};
					}
					finish_renewal(store, outside, tenant, renewal.operation_id, false).await?;
					break;
				}
				Some(_) => {}
			}
			if is_owner
				&& let Ok(found) = job.look(outside).await
				&& found.as_ref().is_none_or(jobs::has_ended)
			{
				finish_renewal(store, outside, tenant, renewal.operation_id, false).await?;
				job.forget(outside).await;
				// Re-check row state on next iteration (may have promoted a verified upload,
				// or may still have a usable old token after a `was_taken` crash).
				continue;
			}
			tokio::time::sleep(RENEW_POLL).await;
		}
	}
	// Final check without creating an orphan claim (ADR 0295 M5).
	match claim_renewal(store, outside, tenant, false).await? {
		ReadyStep::Usable(generation) => Ok(generation),
		ReadyStep::NeedsReconnection => Err(unbound()),
		ReadyStep::Submit { .. } | ReadyStep::Wait(_) | ReadyStep::NeedsSubmit => Err(
			app::Error::Unavailable("Claude Code account renewal did not finish in time".into()),
		),
	}
}

/// Read the current active Claude Code OAuth access token and its `credential_generation`
/// for gateway injection. Recovers any verified upload from an expired renewal claim before
/// marking an expired token `needs_reconnection` (ADR 0295 H2, M6).
pub(super) async fn access(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
) -> app::Result<(SecretString, i64)> {
	let snapshot = store
		.tenant_tx(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let Some(row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok(None);
			};
			let kept = hold(&row)?;
			let recoverable = matches!(row.state.as_str(), "active" | "needs_reconnection")
				&& kept.renewal.as_ref().is_some_and(|r| {
					r.credential_generation == row.credential_generation
						&& r.was_taken && r.uploaded.is_some()
				});
			if row.state != "active" && !recoverable {
				return Ok(None);
			}
			Ok(Some((
				row.state,
				row.credential_generation,
				kept.login,
				now,
				recoverable,
			)))
		})
		.await?;
	let Some((mut state, mut generation, mut maybe_sealed, mut now, recoverable)) = snapshot else {
		return Err(unbound());
	};
	if recoverable {
		// M-R3-01: Always return the current row state/generation/login from inside the lock,
		// even when a concurrent caller already promoted G -> G+1 before we entered.
		let reloaded = store
			.in_tenant(outside, tenant, async |tx| {
				let now = crate::store::clock(tx).await?;
				let Some(mut row) = find(tx, tenant, Harness::ClaudeCode).await? else {
					return Ok(None);
				};
				let mut kept = hold(&row)?;
				let promoted = promote_uploaded_renewal(&mut row, &mut kept, now, None);
				if promoted.is_some() {
					put(tx, row.clone(), &kept).await?;
				}
				Ok(Some((
					row.state,
					row.credential_generation,
					kept.login,
					now,
					promoted,
				)))
			})
			.await?;
		if let Some((next_state, next_gen, next_login, next_now, promoted)) = reloaded {
			if let Some(op_id) = promoted {
				settle_renewal_and_clear(store, outside, tenant, op_id).await?;
			}
			state = next_state;
			generation = next_gen;
			maybe_sealed = next_login;
			now = next_now;
		}
	}
	if state != "active" {
		return Err(unbound());
	}
	let Some(sealed) = maybe_sealed else {
		return Err(unbound());
	};
	let login = open_login(store, &sealed)?;
	if login.expires_at > now {
		return Ok((SecretString::from(login.access_token), generation));
	}
	// Token has expired; before marking `needs_reconnection`, promote any verified renewal
	// upload or adopt a newer active generation created concurrently (ADR 0295 H-R2-01, M-R3-01).
	enum ExpiryAction {
		Active(
			i64,
			CredentialStoreVersions,
			DateTime<Utc>,
			Option<OperationId>,
		),
		MarkedNeedsReconnection,
		Unchanged,
	}
	let action = store
		.in_tenant(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let Some(mut row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok(ExpiryAction::Unchanged);
			};
			let mut kept = hold(&row)?;
			if let Some(op_id) = promote_uploaded_renewal(&mut row, &mut kept, now, None) {
				let next_gen = row.credential_generation;
				let next_login = kept.login.clone().expect("promoted login present");
				put(tx, row, &kept).await?;
				return Ok(ExpiryAction::Active(next_gen, next_login, now, Some(op_id)));
			}
			if row.state == "active" && row.credential_generation != generation {
				if let Some(current_login) = kept.login {
					return Ok(ExpiryAction::Active(
						row.credential_generation,
						current_login,
						now,
						None,
					));
				}
				return Ok(ExpiryAction::Unchanged);
			}
			if row.state != "active" {
				return Ok(ExpiryAction::Unchanged);
			}
			row.state = "needs_reconnection".into();
			put(tx, row, &kept).await?;
			Ok(ExpiryAction::MarkedNeedsReconnection)
		})
		.await?;
	match action {
		ExpiryAction::Active(next_gen, next_sealed, next_now, promoted) => {
			if let Some(op_id) = promoted {
				settle_renewal_and_clear(store, outside, tenant, op_id).await?;
			}
			let current_login = open_login(store, &next_sealed)?;
			if current_login.expires_at > next_now {
				return Ok((SecretString::from(current_login.access_token), next_gen));
			}
		}
		ExpiryAction::MarkedNeedsReconnection => {
			store.settle_tenant(outside, tenant).await?;
		}
		ExpiryAction::Unchanged => {}
	}
	Err(unbound())
}

/// Mark the Claude Code account as needing a new sign-in when a turn's credential was refused
/// by the vendor. Promotes any verified renewal upload FIRST inside the Tenant lock, and
/// preserves an in-flight `was_taken` renewal whose single-use refresh token was already spent
/// so its incoming successor upload can still recover the account (ADR 0295 H-R2-01, H-R3-01, M6).
pub(super) async fn signed_out(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	rejected_generation: Option<i64>,
	started_at: DateTime<Utc>,
) -> app::Result<()> {
	let (settle, promoted_op) = store
		.in_tenant(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let Some(mut row) = find(tx, tenant, Harness::ClaudeCode).await? else {
				return Ok((false, None));
			};
			if row.state != "active" {
				return Ok((false, None));
			}
			let mut kept = hold(&row)?;
			let promoted = promote_uploaded_renewal(&mut row, &mut kept, now, None);
			let spared = if let Some(rejected) = rejected_generation {
				row.credential_generation != rejected
			} else {
				kept.login_updated_at.is_some_and(|at| at > started_at)
			};
			if spared {
				if promoted.is_some() {
					put(tx, row, &kept).await?;
				}
				return Ok((promoted.is_some(), promoted));
			}
			row.state = "needs_reconnection".into();
			// H-R3-01 & M-R4-01: Keep a spent (`was_taken`) renewal across its full upload
			// acceptance window (`upload_deadline`, matching `SignInClaims::exp`), even after
			// `lease_until` elapses, so a legitimate late `PUT auth/credential` still promotes.
			let keep_in_flight = kept.renewal.as_ref().is_some_and(|r| {
				r.credential_generation == row.credential_generation
					&& r.was_taken && r.upload_deadline() > now
			});
			if !keep_in_flight {
				kept.renewal = None;
			}
			put(tx, row, &kept).await?;
			Ok((true, None))
		})
		.await?;
	if settle {
		if let Some(op_id) = promoted_op {
			settle_renewal_and_clear(store, outside, tenant, op_id).await?;
		} else {
			store.settle_tenant(outside, tenant).await?;
		}
	}
	Ok(())
}
