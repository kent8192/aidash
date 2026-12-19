//! Per-command Script tool credentials and App API admission (#1657 d7, d13).
//!
//! Credentials issued here (`SCRIPT_COMMAND` and `INLINE_SCRIPT`) are **never**
//! inserted into or read from `#1822`'s `RunCredentials` cache: each command
//! receives its own short-lived credential bound to one invocation UUID and is
//! revoked on command exit or cancellation.
//!
//! [`admit_app_api`] strictly refuses normal `RUN`, `BROWSER`, `PREPARATION`,
//! and `EXTERNAL` credentials (`Error::Forbidden`), and mints a short-lived
//! HMAC-SHA256 signed [`AppTokenClaims`] bearer token guaranteed to fit under
//! the gateway's 512-byte ceiling.

use super::super::egress_credentials::{self, BROWSER, EXTERNAL, Owner, PREPARATION, RUN};
use crate::database::native;
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::egress::AppApiAdmission;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::{AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects};
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::ToolConfig;
use aidash_domain::tool::providers::ToolDescriptor;
use aidash_domain::tool::script::parse_declared_effects;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Credential prefix for a registered Script tool command running inside a Pod.
pub const SCRIPT_COMMAND: &str = "aidash-script-v1";

/// Credential prefix for an inline Router/Watcher script (Records only, #1866 d6).
pub const INLINE_SCRIPT: &str = "aidash-inline-script-v1";

/// Maximum encoded byte length for both proxy credentials and signed App API bearer tokens.
pub const MAX_APP_API_TOKEN_BYTES: usize = 512;

/// Default lifetime of a signed App API bearer token returned by [`admit_app_api`].
pub const DEFAULT_BEARER_TTL: Duration = Duration::from_secs(300);

/// Parameters for issuing a short-lived per-command credential outside `#1822` `RunCredentials`.
#[derive(Debug, Clone)]
pub struct CommandCredentialRequest<'a> {
	pub kind: &'static str,
	pub tenant: &'a str,
	pub space: Option<Uuid>,
	pub run_id: Option<Uuid>,
	pub invocation_id: Uuid,
	pub subject: Option<&'a str>,
	pub ttl: Duration,
}

fn validate_script_kind(kind: &'static str) -> Result<()> {
	if kind != SCRIPT_COMMAND && kind != INLINE_SCRIPT {
		return Err(Error::Invalid(format!(
			"unsupported script command credential kind '{kind}'"
		)));
	}
	Ok(())
}

/// Issues a fresh per-command credential stored only as a SHA-256 digest in
/// `workload_egress_credentials`, **explicitly bypassing** `#1822` `RunCredentials`.
pub(crate) async fn issue_command_credential(
	store: &Store,
	request: CommandCredentialRequest<'_>,
) -> Result<String> {
	validate_script_kind(request.kind)?;
	let delta = TimeDelta::from_std(request.ttl)
		.map_err(|_| Error::Invalid("script command credential TTL out of range".into()))?;
	if delta <= TimeDelta::zero() {
		return Err(Error::Invalid(
			"script command credential TTL must be positive".into(),
		));
	}
	let expires = (Utc::now() + delta).timestamp();
	let mut tx = store
		.pool
		.begin(&TenancyScope::tenant(request.tenant)?)
		.await?;
	let token = Owner {
		kind: request.kind,
		tenant: request.tenant,
		space: request.space,
		run: request.run_id,
		id: request.invocation_id,
		subject: request.subject,
		expires: Some(expires),
	}
	.issue(&mut tx)
	.await?;
	if token.len() > MAX_APP_API_TOKEN_BYTES {
		return Err(Error::Invalid(format!(
			"script command credential exceeds {MAX_APP_API_TOKEN_BYTES}-byte limit"
		)));
	}
	tx.commit().await?;
	Ok(token)
}

/// Revokes a single per-command credential by its raw token digest on command exit/cancel.
pub(crate) async fn revoke_command_credential(
	store: &Store,
	tenant: &str,
	token: &str,
) -> Result<bool> {
	let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
	let mut tx = store.pool.begin(&TenancyScope::tenant(tenant)?).await?;
	let affected = native::query(
		&Query::delete()
			.from_table(Alias::new("workload_egress_credentials"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("digest").eq(Expr::value(digest)))
			.and_where(
				Expr::col("kind").is_in([Expr::value(SCRIPT_COMMAND), Expr::value(INLINE_SCRIPT)]),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	tx.commit().await?;
	Ok(affected > 0)
}

/// Revokes all script command credentials bound to `invocation_id` on command exit/cancel.
pub(crate) async fn revoke_invocation_credentials(
	store: &Store,
	tenant: &str,
	invocation_id: Uuid,
) -> Result<u64> {
	let mut tx = store.pool.begin(&TenancyScope::tenant(tenant)?).await?;
	let affected = native::query(
		&Query::delete()
			.from_table(Alias::new("workload_egress_credentials"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("owner_id").eq(Expr::value(invocation_id)))
			.and_where(
				Expr::col("kind").is_in([Expr::value(SCRIPT_COMMAND), Expr::value(INLINE_SCRIPT)]),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	tx.commit().await?;
	Ok(affected)
}

/// Signs [`AppTokenClaims`] into a compact `<payload>.<sig>` HMAC-SHA256 bearer
/// token and enforces the 512-byte ceiling required by the Egress gateway.
pub fn sign_app_token(signing_key: &[u8], claims: &AppTokenClaims) -> Result<String> {
	if signing_key.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	let payload = serde_json::to_vec(claims)?;
	let encoded_payload = URL_SAFE_NO_PAD.encode(payload);
	let mut mac = HmacSha256::new_from_slice(signing_key)
		.map_err(|_| Error::Internal("invalid HMAC signing key".into()))?;
	mac.update(encoded_payload.as_bytes());
	let encoded_sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
	let token = format!("{encoded_payload}.{encoded_sig}");
	if token.len() > MAX_APP_API_TOKEN_BYTES {
		return Err(Error::Invalid(format!(
			"signed App API bearer token is {} bytes, exceeding {MAX_APP_API_TOKEN_BYTES} bytes",
			token.len()
		)));
	}
	Ok(token)
}

/// Verifies an HMAC-SHA256 signed [`AppTokenClaims`] bearer token in constant
/// time and enforces expiration.
pub fn verify_app_token(signing_key: &[u8], token: &str) -> Result<AppTokenClaims> {
	if signing_key.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	if token.len() > MAX_APP_API_TOKEN_BYTES {
		return Err(Error::Unauthorized);
	}
	let Some((encoded_payload, encoded_sig)) = token.split_once('.') else {
		return Err(Error::Unauthorized);
	};
	if encoded_sig.contains('.') {
		return Err(Error::Unauthorized);
	}
	let sig_bytes = URL_SAFE_NO_PAD
		.decode(encoded_sig)
		.map_err(|_| Error::Unauthorized)?;
	let mut mac = HmacSha256::new_from_slice(signing_key)
		.map_err(|_| Error::Internal("invalid HMAC signing key".into()))?;
	mac.update(encoded_payload.as_bytes());
	mac.verify_slice(&sig_bytes)
		.map_err(|_| Error::Unauthorized)?;
	let payload_bytes = URL_SAFE_NO_PAD
		.decode(encoded_payload)
		.map_err(|_| Error::Unauthorized)?;
	let claims: AppTokenClaims =
		serde_json::from_slice(&payload_bytes).map_err(|_| Error::Unauthorized)?;
	if Utc::now().timestamp() >= claims.exp {
		return Err(Error::Unauthorized);
	}
	Ok(claims)
}

async fn resolve_subject(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	explicit: Option<&str>,
	run_id: Option<Uuid>,
) -> Result<String> {
	if let Some(subject) = explicit {
		return Ok(subject.to_owned());
	}
	if let Some(run_id) = run_id {
		let subject: Option<String> = native::query_scalar(
			&Query::select()
				.column(Alias::new("root_subject"))
				.from(Alias::new("authorization_execution"))
				.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(subject) = subject
			&& !subject.is_empty()
		{
			return Ok(subject);
		}
	}
	Err(Error::Forbidden)
}

fn bounded_expiry(credential_expires: Option<i64>) -> DateTime<Utc> {
	let now = Utc::now();
	let default_exp =
		now + TimeDelta::from_std(DEFAULT_BEARER_TTL).unwrap_or_else(|_| TimeDelta::seconds(300));
	match credential_expires {
		Some(ts) => DateTime::from_timestamp(ts, 0)
			.map(|cred_exp| cred_exp.min(default_exp))
			.unwrap_or(default_exp),
		None => default_exp,
	}
}

/// Admits one Pod request to `http://api.aidash.internal/...` (#1657 d7, d13).
///
/// Explicitly refuses normal `RUN`, `BROWSER`, `PREPARATION`, and `EXTERNAL`
/// credentials with `Error::Forbidden`. Only active `SCRIPT_COMMAND` and
/// `INLINE_SCRIPT` credentials are admitted, receiving a short-lived signed
/// [`AppTokenClaims`] bearer token under 512 bytes.
pub(crate) async fn admit_app_api(
	store: &Store,
	signing_key: &[u8],
	credential: &str,
	_method: &str,
	_path: &str,
) -> Result<AppApiAdmission> {
	if signing_key.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	if credential.len() > MAX_APP_API_TOKEN_BYTES {
		return Err(Error::Unauthorized);
	}
	let row = egress_credentials::lookup(store, credential).await?;
	match row.kind.as_str() {
		RUN | BROWSER | PREPARATION | EXTERNAL => return Err(Error::Forbidden),
		SCRIPT_COMMAND | INLINE_SCRIPT => {}
		_ => return Err(Error::Forbidden),
	}

	let tenant = row.tenant.clone();
	let run_id = row.run_id();
	let invocation_id = row.owner_id;
	let expires_at = bounded_expiry(row.expires);
	let now = Utc::now();
	if expires_at <= now {
		return Err(Error::Unauthorized);
	}

	let mut tx = store.pool.begin(&TenancyScope::tenant(&tenant)?).await?;
	let subject = resolve_subject(&mut *tx, row.subject.as_deref(), run_id).await?;

	let (node, task_id, duty_id, tool, declared_effects, caller_kind, script_tool_version) =
		if row.kind == SCRIPT_COMMAND {
			let inv_row = native::query(
				&Query::select()
					.columns(
						[
							"node",
							"tool_id",
							"tool_version",
							"task_id",
							"duty_id",
							"status",
						]
						.map(Alias::new),
					)
					.from(Alias::new("script_tool_invocations"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
					.and_where(Expr::col("id").eq(Expr::value(invocation_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(Error::Forbidden)?;
			let status: String = inv_row.try_get("status")?;
			if status != "running" {
				return Err(Error::Forbidden);
			}
			let node: String = inv_row.try_get("node")?;
			let tool_id: String = inv_row.try_get("tool_id")?;
			let tool_version: String = inv_row.try_get("tool_version")?;
			let task_id: Option<Uuid> = inv_row.try_get("task_id")?;
			let duty_id: Option<Uuid> = inv_row.try_get("duty_id")?;

			let metadata: Value = native::query_scalar(
				&Query::select()
					.column(Alias::new("metadata"))
					.from(Alias::new("registry"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
					.and_where(Expr::col("id").eq(Expr::value(tool_id.as_str())))
					.and_where(Expr::col("version").eq(Expr::value(tool_version.as_str())))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.ok_or(Error::Forbidden)?;
			let entry: crate::registry::Entry =
				serde_json::from_value(metadata).map_err(|_| Error::Forbidden)?;
			let descriptor: ToolDescriptor =
				serde_json::from_value(entry.config).map_err(|_| Error::Forbidden)?;
			let Some(ToolConfig::Script {
				declared_effects, ..
			}) = descriptor.transport
			else {
				return Err(Error::Forbidden);
			};
			let parsed_effects = parse_declared_effects(&declared_effects)?;
			let pinned = format!("{tool_id}@{tool_version}");
			(
				node,
				task_id,
				duty_id,
				Some(EntityRef {
					id: tool_id,
					version: tool_version,
				}),
				parsed_effects,
				AppCallerKind::ScriptRun,
				Some(pinned),
			)
		} else {
			// INLINE_SCRIPT: requires an active Run and clamps strictly to Records only (#1866 d6).
			let active_run = run_id.ok_or(Error::Forbidden)?;
			let run_row = native::query(
				&Query::select()
					.columns(["node", "task_id"].map(Alias::new))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
					.and_where(Expr::col("id").eq(Expr::value(active_run)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(Error::Forbidden)?;
			let node: String = run_row.try_get("node")?;
			let task_id: Uuid = run_row.try_get("task_id")?;
			let duty_id: Option<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("duty_id"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
					.and_where(Expr::col("id").eq(Expr::value(task_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.flatten();
			let records_only =
				DeclaredEffects::new([DeclaredEffect::RecordsRead, DeclaredEffect::RecordsWrite]);
			(
				node,
				Some(task_id),
				duty_id,
				None,
				records_only,
				AppCallerKind::InlineScript,
				None,
			)
		};
	tx.commit().await?;

	let claims = AppTokenClaims {
		tenant: tenant.clone(),
		subject,
		caller_kind,
		app_version_id: None,
		placement: None,
		placement_settings: Value::Null,
		declared_effects: declared_effects.clone(),
		run_id,
		run_task_id: task_id,
		duty_id,
		script_tool_version,
		exp: expires_at.timestamp(),
	};
	let bearer_token = sign_app_token(signing_key, &claims)?;

	Ok(AppApiAdmission {
		tenant,
		node,
		run_id,
		operation_id: Some(invocation_id),
		tool,
		declared_effects,
		bearer_token,
		expires_at,
	})
}
