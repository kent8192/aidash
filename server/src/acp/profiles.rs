//! Interactive sign-in for a Personal Tenant's Claude Code subscription (ADR 0295 OA4, OA6).
//!
//! A sign-in runs in a short-lived auth Pod (`Call::Authenticate`) with no Workspace data, no
//! packages and no prompt. The Pod uploads only the four OAuth fields via
//! `PUT /internal/acp/v1/auth-jobs/{op}/auth/credential`; whole-HOME profile archives and
//! turn-time credential lending are gone.
use super::{
	accounts::{
		self, Hold, MAX_CREDENTIAL_BYTES, RENEWAL_TIMEOUT_SECONDS, SignIn, find, hold, put,
	},
	*,
};
use crate::{
	http::{Reply, Request},
	identity::crypto,
	models::ExternalAgentProfiles,
};
use aidash_domain::{
	Tenant,
	external_agent::{
		AcpProfileKey, SIGN_IN_SECONDS,
		sign_in::{Challenge, validate_callback_url, validate_challenge},
	},
	ids::IdentityId,
};
use aidash_runner_protocol::job::{
	AcpControl, Call, Job, JobRequest, LocalAuthBundleUpload, MAX_AUTH_BUNDLE_BYTES,
	OAuthCredentialUpload,
};
use reinhardt::db::orm::AtomicTransaction as Tx;
use secrecy::{ExposeSecret, SecretString};

/// How long the vendor's page may take to come up, a cold Pod included.
const CHALLENGE_TIME: Duration = Duration::from_secs(90);
/// How long the vendor may take to confirm what the person brought back.
const CONFIRM_TIME: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(500);

fn absent() -> crate::Error {
	crate::Error::NotFound("External Agent account".into())
}

fn view(row: &ExternalAgentProfiles) -> Value {
	json!({
		"harness": row.harness,
		"state": row.state,
		"account_label": row.account_label,
		"credential_generation": row.credential_generation,
		"updated_at": row.updated_at,
	})
}

/// The Tenant, if `person` may keep accounts in it.
async fn own(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> crate::Result<Tenant> {
	tenants::tenant_access(tx, tenant, person).await?;
	let tenant = tenants::read_tenant(tx, tenant).await?;
	tenant.require_personal_account()?;
	Ok(tenant)
}

/// Claude Code and Antigravity use `/api/tenants/{tenant}/external-agent-profiles/{harness}/…`
/// (Codex uses ChatGPT Plan Connections, ADR 0295 OA5 / ADR 0298).
fn profile_harness(name: &str) -> crate::Result<Harness> {
	match name.parse::<Harness>() {
		Ok(harness @ (Harness::ClaudeCode | Harness::Antigravity)) => Ok(harness),
		_ => Err(absent()),
	}
}

/// `/api/tenants/{tenant}/external-agent-profiles/…`
pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	tail: &[&str],
	req: &Request,
) -> crate::Result<Reply> {
	match (req.method.as_str(), tail) {
		("GET", []) => {
			let rows = store
				.tenant_tx(outside, tenant, async |tx| {
					own(tx, tenant, person).await?;
					ExternalAgentProfiles::rows(tx, tenant.get()).await
				})
				.await?;
			Reply::json(
				rows.iter()
					.filter(|row| {
						row.harness == Harness::ClaudeCode.as_str()
							|| row.harness == Harness::Antigravity.as_str()
					})
					.map(view)
					.collect::<Vec<_>>(),
			)
		}
		("POST", [name, "sign-in"]) => {
			sign_in(store, outside, person, tenant, profile_harness(name)?).await
		}
		("POST", [name, "callback"]) => {
			#[derive(Deserialize)]
			#[serde(deny_unknown_fields)]
			struct Callback {
				callback_url: SecretString,
			}
			let Callback { callback_url } = serde_json::from_slice(&req.body)?;
			callback(
				store,
				outside,
				person,
				tenant,
				profile_harness(name)?,
				callback_url,
			)
			.await
		}
		("DELETE", [name]) => {
			remove(store, outside, person, tenant, profile_harness(name)?).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		_ => Err(absent()),
	}
}

/// The Runner that has the sign-in. A Deployment without one says so to the person: a 503 would
/// tell them to wait for what only its operator can change.
async fn runner(store: &Store) -> crate::Result<Runner> {
	let reason = match Runner::for_agents(store).await? {
		Some(runner) => match runner.external_agents() {
			Ok(_) => return Ok(runner),
			Err(error) => error.to_string(),
		},
		None => "External Agents are not enabled here: the capability profile \
			(AIDASH_CAPABILITY_PROFILE) is missing, has no runner, or does not set admission"
			.into(),
	};
	Err(crate::Error::Unprocessable(reason))
}

/// Begin a sign-in, or go on with the one that waits for the person.
async fn sign_in(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Reply> {
	let (owner, open, workspace_ids) = store
		.tenant_tx(outside, tenant, async |tx| {
			let owner = own(tx, tenant, person).await?;
			let row = find(tx, tenant, harness).await?;
			let workspace_ids: Vec<WorkspaceId> =
				crate::store::tenants::read_workspaces(tx, owner.owner_identity_id)
					.await?
					.into_iter()
					.map(|(ws, _)| ws.id)
					.collect();
			Ok((
				owner,
				row.as_ref().map(hold).transpose()?.and_then(|h| h.sign_in),
				workspace_ids,
			))
		})
		.await?;
	let runner = runner(store).await?;
	let isolation = store.isolation_for_tenant_workspaces(tenant, workspace_ids);
	ExternalAgentAuthMode::select(harness, None, &owner, crate::store::offering(), isolation)?;
	// Refuse before anybody signs in for nothing.
	crypto::seal(store, tenant, "probe", 1, &SecretString::from("probe"))?;
	let mut dead = None;
	if let Some(open) = open {
		let job = jobs::Remote::new(runner.clone(), open.operation_id);
		let runs = open.expires_at > Utc::now()
			&& job
				.look(outside)
				.await?
				.is_some_and(|job| !jobs::has_ended(&job));
		if !runs {
			dead = Some(open.operation_id);
		}
	}
	let attempt = store
		.in_tenant(outside, tenant, async |tx| {
			let owner = own(tx, tenant, person).await?;
			let now = crate::store::clock(tx).await?;
			let row = find(tx, tenant, harness).await?;
			let mut kept = row.as_ref().map(hold).transpose()?.unwrap_or_default();
			if let Some(open) = &kept.sign_in
				&& Some(open.operation_id) != dead
			{
				return Ok(open.clone());
			}
			let attempt = SignIn {
				operation_id: Uuid::new_v4().into(),
				credential_generation: row.as_ref().map_or(1, |row| row.credential_generation),
				expires_at: now + chrono::Duration::seconds(SIGN_IN_SECONDS),
				challenge: None,
				callback: None,
				is_answered: false,
				login: None,
				access_expires_at: None,
				account_label: None,
			};
			kept.sign_in = Some(attempt.clone());
			match row {
				Some(row) => put(tx, row, &kept).await?,
				None => {
					ExternalAgentProfiles {
						id: Uuid::new_v4(),
						tenant_id: tenant.get(),
						owner_identity_id: owner.owner_identity_id.get(),
						harness: harness.to_string(),
						state: "pending".into(),
						credential_generation: attempt.credential_generation,
						access_expires_at: None,
						account_label: None,
						hold_state: serde_json::to_value(&kept)?,
						created_at: now,
						updated_at: now,
					}
					.add(tx)
					.await?;
				}
			}
			Ok(attempt)
		})
		.await?;
	let job = jobs::Remote::new(runner.clone(), attempt.operation_id);
	if attempt.challenge.is_none() {
		let request = job_of(store, outside, &runner, tenant, harness, &attempt).await?;
		if let Err(error) = job.submit(outside, &request).await {
			end_attempt(store, outside, tenant, harness, attempt.operation_id).await?;
			return Err(error.into());
		}
	}

	let until = tokio::time::Instant::now() + CHALLENGE_TIME;
	loop {
		let open = attempt_of(store, outside, tenant, harness).await?;
		let Some(open) = open.filter(|open| open.operation_id == attempt.operation_id) else {
			return Err(failed());
		};
		if let Some(challenge) = open.challenge {
			return Reply::json(json!({
				"authorization_url": challenge.authorization_url,
				"expires_at": open.expires_at,
			}));
		}
		if job
			.look(outside)
			.await?
			.is_none_or(|job| jobs::has_ended(&job))
		{
			end_attempt(store, outside, tenant, harness, attempt.operation_id).await?;
			return Err(failed());
		}
		if tokio::time::Instant::now() >= until {
			// The same request goes on with this attempt.
			return Err(crate::Error::Unavailable(
				"The sign-in is still starting".into(),
			));
		}
		tokio::time::sleep(LOOK).await;
	}
}

fn failed() -> crate::Error {
	crate::Error::Unprocessable("The sign-in did not succeed. Start it again.".into())
}

async fn job_of(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &Runner,
	tenant: TenantId,
	harness: Harness,
	attempt: &SignIn,
) -> crate::Result<JobRequest> {
	let (key, profile_id) = store
		.tenant_tx(outside, tenant, async |tx| {
			let key = AcpProfileKey::of(&tenants::read_tenant(tx, tenant).await?, harness)?;
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok((key, row.id))
		})
		.await?;
	let operation = attempt.operation_id;
	let claims = tokens::SignInClaims {
		tenant_id: tenant,
		profile_id,
		harness,
		credential_generation: attempt.credential_generation,
		operation_id: operation,
		// The Pod saves the login after the person's time is over.
		exp: attempt.expires_at.timestamp() + 540,
	};
	Ok(JobRequest {
		operation_id: operation.get(),
		profile_id: jobs::profile_id(&key.scope_key()),
		tenant: Some(tenant.to_string()),
		job: Job {
			harness: harness.to_string(),
			timeout_seconds: SIGN_IN_SECONDS as u32,
			request: Call::Authenticate {},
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

async fn attempt_of(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Option<SignIn>> {
	Ok(store
		.tenant_tx(outside, tenant, async |tx| {
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok(hold(&row)?.sign_in)
		})
		.await?)
}

/// Change the attempt of `operation`. `None` once another one has taken its place, or it is over.
async fn change<T>(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
	change: impl FnOnce(&mut ExternalAgentProfiles, &mut Hold, DateTime<Utc>) -> crate::Result<T>,
) -> app::Result<Option<T>> {
	store
		.in_tenant(outside, tenant, async |tx| {
			let Some(mut row) = find(tx, tenant, harness).await? else {
				return Ok(None);
			};
			let mut kept = hold(&row)?;
			if kept
				.sign_in
				.as_ref()
				.is_none_or(|open| open.operation_id != operation)
			{
				return Ok(None);
			}
			let now = crate::store::clock(tx).await?;
			let result = change(&mut row, &mut kept, now)?;
			put(tx, row, &kept).await?;
			Ok(Some(result))
		})
		.await
}

/// Forget an attempt that brought no login. The account stays as it was.
async fn end_attempt(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
) -> app::Result<()> {
	change(store, outside, tenant, harness, operation, |_, kept, _| {
		kept.sign_in = None;
		kept.last_sign_in_operation = Some(operation);
		kept.last_sign_in_succeeded = false;
		Ok(())
	})
	.await?;
	Ok(())
}

async fn callback(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
	url: SecretString,
) -> crate::Result<Reply> {
	let open = store
		.in_tenant(outside, tenant, async |tx| {
			own(tx, tenant, person).await?;
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok(hold(&row)?.sign_in)
		})
		.await?
		.filter(|open| open.expires_at > Utc::now())
		.ok_or_else(|| crate::Error::Conflict("The sign-in is over. Start it again.".into()))?;
	let challenge = open.challenge.as_ref().ok_or_else(|| {
		crate::Error::Conflict("The sign-in has not reached the vendor's page yet".into())
	})?;
	validate_callback_url(challenge, url.expose_secret())?;
	let resource = format!("external-agent-sign-in/{}", open.operation_id);
	let sealed = crypto::seal(store, tenant, &resource, 1, &url)?;
	change(
		store,
		outside,
		tenant,
		harness,
		open.operation_id,
		|_, kept, _| {
			if let Some(open) = &mut kept.sign_in
				&& !open.is_answered
			{
				open.callback = Some(sealed);
				open.is_answered = true;
			}
			Ok(())
		},
	)
	.await?;

	let until = tokio::time::Instant::now() + CONFIRM_TIME;
	loop {
		let row = store
			.tenant_tx(outside, tenant, async |tx| {
				find(tx, tenant, harness).await?.ok_or_else(absent)
			})
			.await?;
		let kept = hold(&row)?;
		if kept
			.sign_in
			.is_none_or(|now| now.operation_id != open.operation_id)
		{
			// Require exact operation match on `last_sign_in_operation` so a concurrent
			// renewal bumping `credential_generation` cannot disguise a failed re-login (M4).
			return if row.state == "active"
				&& kept.last_sign_in_operation == Some(open.operation_id)
				&& kept.last_sign_in_succeeded
			{
				Reply::json(view(&row))
			} else {
				Err(failed())
			};
		}
		if tokio::time::Instant::now() >= until {
			return Err(crate::Error::Unavailable(
				"The vendor has not confirmed the sign-in yet".into(),
			));
		}
		tokio::time::sleep(LOOK).await;
	}
}

/// Forget the login and end what still uses it.
async fn remove(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<()> {
	let old = store
		.in_tenant(outside, tenant, async |tx| {
			own(tx, tenant, person).await?;
			let mut row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			let old = hold(&row)?;
			row.state = "revoked".into();
			row.account_label = None;
			row.access_expires_at = None;
			row.credential_generation += 1;
			put(tx, row, &Hold::default()).await?;
			Ok(old)
		})
		.await?;
	if let Some(runner) = Runner::for_agents(store).await? {
		for op in old
			.sign_in
			.map(|open| open.operation_id)
			.into_iter()
			.chain(old.renewal.map(|r| r.operation_id))
		{
			let job = jobs::Remote::new(runner.clone(), op);
			if let Err(error) = job.cancel(outside).await {
				tracing::warn!(%error, operation = %op, "Could not cancel an auth job");
			}
		}
	}
	store.settle_tenant(outside, tenant).await?;
	Ok(())
}

/// `/internal/acp/v1/auth-jobs/{operation}/…`, called only by sign-in and renewal Pods.
pub(super) async fn serve(
	store: Store,
	claims: tokens::SignInClaims,
	method: &str,
	tail: &[&str],
	body: impl Upload,
) -> crate::Result<ResponseBody> {
	let (tenant, harness, operation) = (claims.tenant_id, claims.harness, claims.operation_id);
	if !matches!(harness, Harness::ClaudeCode | Harness::Antigravity) {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CredentialsNotIsolated,
		));
	}
	let over = || crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	match (method, tail) {
		("GET", ["manifest"]) => {
			let kind = detached(move |outside| {
				Box::pin(async move {
					store
						.tenant_tx(outside, tenant, async |tx| {
							let Some(row) = find(tx, tenant, harness).await? else {
								return Err(over());
							};
							let kept = hold(&row)?;
							if kept
								.sign_in
								.as_ref()
								.is_some_and(|open| open.operation_id == operation)
							{
								return Ok("authenticate");
							}
							if kept.renewal.as_ref().is_some_and(|r| {
								r.operation_id == operation
									&& r.credential_generation == row.credential_generation
							}) {
								return Ok("renew");
							}
							Err(over())
						})
						.await
				})
			})
			.await?;
			let timeout_seconds = if kind == "renew" {
				RENEWAL_TIMEOUT_SECONDS as i64
			} else {
				SIGN_IN_SECONDS
			};
			Ok(reply(
				StatusCode::OK,
				&json!({
					"harness": harness,
					"timeout_seconds": timeout_seconds,
					"request": {"operation": kind},
					"gateway": null,
					"session_archive_url": null,
					"work_archive_url": null,
				}),
			))
		}
		("GET", ["auth", "refresh"]) => {
			if harness != Harness::ClaudeCode {
				return Err(over());
			}
			let grant = detached(move |outside| {
				Box::pin(
					async move { accounts::take_refresh(&store, outside, tenant, operation).await },
				)
			})
			.await?;
			Ok(reply(StatusCode::OK, &json!(grant)))
		}
		("PUT", ["auth", "credential"]) => {
			if harness != Harness::ClaudeCode {
				return Err(over());
			}
			let upload: OAuthCredentialUpload =
				read_json(body, MAX_CREDENTIAL_BYTES + 4096).await?;
			detached(move |outside| {
				Box::pin(async move {
					accounts::store_credential(&store, outside, tenant, operation, upload).await
				})
			})
			.await?;
			Ok(nothing())
		}
		("GET", ["auth", "bundle"]) => {
			if harness != Harness::Antigravity {
				return Err(over());
			}
			let grant = detached(move |outside| {
				Box::pin(async move {
					accounts::take_renewal_bundle(&store, outside, tenant, operation).await
				})
			})
			.await?;
			Ok(reply(StatusCode::OK, &json!(grant)))
		}
		("PUT", ["auth", "bundle"]) => {
			if harness != Harness::Antigravity {
				return Err(over());
			}
			let upload: LocalAuthBundleUpload =
				read_json(body, MAX_AUTH_BUNDLE_BYTES * 2 + 4096).await?;
			detached(move |outside| {
				Box::pin(async move {
					accounts::store_auth_bundle(&store, outside, tenant, operation, upload).await
				})
			})
			.await?;
			Ok(nothing())
		}
		("POST", ["auth", "challenge"]) => {
			let challenge: Challenge = read_json(body, SMALL_BYTES).await?;
			validate_challenge(harness, &challenge)?;
			detached(move |outside| {
				Box::pin(async move {
					change(&store, outside, tenant, harness, operation, |_, hold, _| {
						if let Some(open) = &mut hold.sign_in {
							open.challenge = Some(challenge);
						}
						Ok(())
					})
					.await?
					.ok_or_else(|| over().into())
				})
			})
			.await?;
			Ok(nothing())
		}
		("GET", ["auth", "callback"]) => {
			let url = detached(move |outside| {
				Box::pin(async move {
					let open = attempt_of(&store, outside, tenant, harness)
						.await?
						.filter(|open| open.operation_id == operation)
						.ok_or_else(over)?;
					let url = open.callback.map(|row| crypto::open(&store, &row));
					Ok(url.transpose()?)
				})
			})
			.await?;
			let url = url.as_ref().map(ExposeSecret::expose_secret);
			Ok(reply(StatusCode::OK, &json!({ "callback_url": url })))
		}
		("POST", ["auth", "callback", "ack"]) => {
			detached(move |outside| {
				Box::pin(async move {
					change(&store, outside, tenant, harness, operation, |_, hold, _| {
						if let Some(open) = &mut hold.sign_in {
							open.callback = None;
						}
						Ok(())
					})
					.await
				})
			})
			.await?;
			Ok(nothing())
		}
		// What a sign-in or renewal tells is of no use to anybody.
		("POST", ["events"]) => Ok(reply(StatusCode::OK, &json!({}))),
		("POST", ["complete"]) => {
			let completion: Value = read_json(body, SMALL_BYTES).await?;
			let status = completion["reply"]["status"].as_str();
			let is_ok = matches!(status, Some("authenticated" | "renewed"))
				&& completion["write_back_failed"]
					.as_array()
					.is_none_or(Vec::is_empty);
			detached(move |outside| {
				Box::pin(
					async move { finish(&store, outside, tenant, harness, operation, is_ok).await },
				)
			})
			.await?;
			Ok(nothing())
		}
		_ => Err(no_route()),
	}
}

/// Put the new login in the place of the old one (for either sign-in or renewal).
async fn finish(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
	is_ok: bool,
) -> app::Result<()> {
	let is_sign_in = store
		.tenant_tx(outside, tenant, async |tx| {
			let Some(row) = find(tx, tenant, harness).await? else {
				return Ok(false);
			};
			Ok(hold(&row)?
				.sign_in
				.is_some_and(|open| open.operation_id == operation))
		})
		.await?;
	if !is_sign_in {
		return accounts::finish_renewal(store, outside, tenant, harness, operation, is_ok).await;
	}
	if !is_ok {
		return end_attempt(store, outside, tenant, harness, operation).await;
	}
	let activated = change(
		store,
		outside,
		tenant,
		harness,
		operation,
		|row, kept, now| {
			let Some(open) = kept.sign_in.take() else {
				return Ok(false);
			};
			let Some(sealed) = open.login else {
				kept.last_sign_in_operation = Some(operation);
				kept.last_sign_in_succeeded = false;
				return Ok(false);
			};
			match harness {
				Harness::ClaudeCode => kept.login = Some(sealed),
				Harness::Antigravity => kept.bundle = Some(sealed),
				Harness::Codex => {}
			}
			kept.login_updated_at = Some(now);
			kept.renewal = None;
			kept.last_sign_in_operation = Some(operation);
			kept.last_sign_in_succeeded = true;
			row.state = "active".into();
			row.access_expires_at = open.access_expires_at;
			if let Some(label) = open.account_label {
				row.account_label = Some(label);
			}
			row.credential_generation += 1;
			Ok(true)
		},
	)
	.await?
	.unwrap_or(false);
	if activated {
		// Runs that wait for this account go on.
		store.settle_tenant(outside, tenant).await?;
	}
	Ok(())
}
