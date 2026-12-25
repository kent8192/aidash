//! Credentials of Script tool commands and their App API admission (#1657 d7,
//! d13).
//!
//! A [`SCRIPT_COMMAND`] credential belongs to one running invocation and its
//! Run. It is never kept in `#1822`'s `RunCredentials`: each command gets its
//! own, which goes when the command ends. An [`INLINE_SCRIPT`] credential
//! belongs to the Run of a Duty's inline Router or Watcher and ends with it.
//!
//! [`admit_app_api`] refuses every other kind and mints a
//! short-lived signed `aidash_app_` bearer token with
//! `crate::apps::collections::scope_token`, so there is one token format.

use super::super::egress_credentials::{self, Owner};
use crate::apps::collections::scope_token;
use crate::apps::execution::capabilities::models::egress::{EgressCredential, RunRevocation};
use crate::apps::identity::models::AuthorizationCatalog;
use crate::apps::registry::models::Definition;
use crate::database::native;
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::OutsideTx;
use aidash_application::egress::AppApiAdmission;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::{AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects};
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::ToolConfig;
use aidash_domain::tool::providers::ToolDescriptor;
use aidash_domain::tool::script::parse_declared_effects;
use chrono::{DateTime, TimeDelta, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;
use uuid::Uuid;

pub(crate) mod command;
pub(crate) mod completion;
pub(crate) mod settlement;

/// Credential prefix for a registered Script tool command running inside a Pod.
pub const SCRIPT_COMMAND: &str = "aidash-script-v1";

/// Credential prefix for an inline Router/Watcher script (Records only, #1866 d6).
pub const INLINE_SCRIPT: &str = "aidash-inline-script-v1";

/// Maximum encoded byte length of a command credential.
pub const MAX_APP_API_TOKEN_BYTES: usize = 512;

/// Longest lifetime of a signed App API bearer token. A request that started
/// with one may run on until its command ends.
pub const MAX_BEARER_TTL: TimeDelta = TimeDelta::seconds(300);
/// How long a request of an app may outlast its Viewer Token: a Script tool it
/// waits for has 60 seconds after the Pod is ready.
const VIEWER_REQUEST_GRACE: TimeDelta = TimeDelta::seconds(120);

/// The command a Script tool credential is issued for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommandCredential<'a> {
	pub tenant: &'a str,
	pub space: Uuid,
	pub run: Uuid,
	pub invocation: Uuid,
	pub subject: &'a str,
	pub ttl: Duration,
}

/// Issues the credential of one Script tool command. The database keeps only
/// its digest.
pub(crate) async fn issue_command_credential(
	outside: &mut OutsideTx,
	store: &Store,
	request: CommandCredential<'_>,
) -> Result<String> {
	let ttl = TimeDelta::from_std(request.ttl)
		.map_err(|_| Error::Invalid("script command credential TTL out of range".into()))?;
	let scope = TenancyScope::tenant(request.tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let token = Owner {
				kind: SCRIPT_COMMAND,
				tenant: request.tenant,
				space: Some(request.space),
				run: Some(request.run),
				id: request.run,
				invocation: Some(request.invocation),
				subject: Some(request.subject),
				key_owner: None,
				expires: Some((Utc::now() + ttl).timestamp()),
			}
			.issue(tx)
			.await?;
			if token.len() > MAX_APP_API_TOKEN_BYTES {
				return Err(Error::Invalid(format!(
					"script command credential exceeds {MAX_APP_API_TOKEN_BYTES}-byte limit"
				)));
			}
			Ok(token)
		})
		.await
}

/// Revokes every credential of one invocation, in the transaction that ends it.
pub(crate) async fn revoke_invocation_credentials_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	invocation: Uuid,
) -> Result<u64> {
	Ok(native::query(
		// orm-query-exception: the ORM deletes by filter only on an `OrmExecutor`
		&Query::delete()
			.from_table(Alias::new("workload_egress_credentials"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("invocation_id").eq(Expr::value(invocation)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected())
}

/// Revokes every credential of one invocation once its command is over.
pub(crate) async fn revoke_invocation_credentials(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	invocation: Uuid,
) -> Result<u64> {
	store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			revoke_invocation_credentials_in(&mut **tx, tenant, invocation).await
		})
		.await
}

/// Signs [`AppTokenClaims`] using the unified `aidash_app_` token format.
pub fn sign_app_token(signing_key: &[u8], claims: &AppTokenClaims) -> Result<String> {
	scope_token::mint_with_key(signing_key, claims)
}

/// Verifies an `aidash_app_` bearer token signed with the derived App API key.
pub fn verify_app_token(
	signing_key: &[u8],
	token: &str,
) -> Result<(
	crate::authorization::identity::SubjectIdentity,
	aidash_domain::app_api::AppCallerScope,
)> {
	scope_token::verify_with_key(signing_key, token)
}

/// A Script tool command that may act now.
pub(crate) struct ActiveCommand {
	invocation: Uuid,
	node: NodeName,
	tool: EntityRef,
	/// The built-in app that brought the tool.
	builtin_app: Option<EntityRef>,
	subject: String,
	task: Option<Uuid>,
	duty: Option<Uuid>,
	effects: DeclaredEffects,
}

impl ActiveCommand {
	/// The External services the tool declares.
	pub(crate) fn external_services(&self) -> BTreeSet<String> {
		self.effects
			.iter()
			.filter_map(|effect| match effect {
				DeclaredEffect::ExternalService(service) => Some(service.clone()),
				_ => None,
			})
			.collect()
	}
}

/// The invocation a command credential of `run` belongs to, while it runs and
/// its tool version is still approved on its Node.
pub(crate) async fn active_command(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	invocation: Option<Uuid>,
) -> Result<ActiveCommand> {
	use crate::apps::registry::repositories::script_tools::{InvocationStatus, get_invocation};
	let record = get_invocation(
		tx,
		tenant,
		invocation.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?,
	)
	.await?
	.filter(|record| record.status == InvocationStatus::Running && record.run_id == Some(run))
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::PolicyDenied,
	))?;
	let approved = AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_node().eq(record.node.clone()))
		.filter(AuthorizationCatalog::field_entry_key().eq(record.tool_id.clone()))
		.filter(AuthorizationCatalog::field_entry_version().eq(record.tool_version.clone()))
		.filter(AuthorizationCatalog::field_enabled().eq(true))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	if approved.is_empty() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		));
	}
	let definition = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_id().eq(record.tool_id.clone()))
		.filter(Definition::field_version().eq(record.tool_version.clone()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
	let entry: crate::registry::Entry = serde_json::from_value(definition.metadata.0)?;
	let descriptor: ToolDescriptor = serde_json::from_value(entry.config)?;
	let Some(ToolConfig::Script {
		declared_effects,
		bundled_app,
		..
	}) = descriptor.transport
	else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	};
	Ok(ActiveCommand {
		invocation: record.id,
		node: NodeName::parse(&record.node)?,
		tool: EntityRef {
			id: record.tool_id,
			version: record.tool_version,
		},
		// A Marketplace app cannot use the prefix, and the Registry refuses
		// `bundled_app` from an owner.
		builtin_app: bundled_app
			.filter(|app| app.id.starts_with(aidash_domain::apps::BUILTIN_APP_PREFIX)),
		subject: record.caller_subject,
		task: record.task_id,
		duty: record.duty_id,
		effects: parse_declared_effects(&declared_effects)?,
	})
}

/// The open Run of an inline Router or Watcher: its Node, Task, Duty and person.
async fn inline_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<(NodeName, Uuid, Uuid, String)> {
	let (runs, tasks, grants) = (
		Alias::new("task_executions"),
		Alias::new("tasks"),
		Alias::new("authorization_execution"),
	);
	let row = native::query(
		&Query::select()
			.column((runs.clone(), Alias::new("node")))
			.column((runs.clone(), Alias::new("task_id")))
			.column((tasks.clone(), Alias::new("started_by_duty")))
			.column((grants.clone(), Alias::new("root_subject")))
			.from(runs.clone())
			.inner_join(
				tasks.clone(),
				Expr::col((tasks.clone(), Alias::new("id")))
					.equals((runs.clone(), Alias::new("task_id"))),
			)
			.inner_join(
				grants.clone(),
				Expr::col((grants.clone(), Alias::new("run_id")))
					.equals((runs.clone(), Alias::new("id"))),
			)
			.and_where(Expr::col((runs.clone(), Alias::new("tenant"))).eq(Expr::value(tenant)))
			.and_where(Expr::col((runs.clone(), Alias::new("id"))).eq(Expr::value(run)))
			.and_where(Expr::col((runs, Alias::new("phase"))).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
			]))
			.and_where(Expr::col((tasks, Alias::new("duty_script"))).eq(Expr::value(true)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::PolicyDenied,
	))?;
	let node: String = row.try_get("node")?;
	let duty: Option<Uuid> = row.try_get("started_by_duty")?;
	Ok((
		NodeName::parse(&node)?,
		row.try_get("task_id")?,
		duty.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?,
		row.try_get("root_subject")?,
	))
}

/// Refuses a Run whose read authority was taken away (ADR 0136).
async fn require_unrevoked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<()> {
	let revoked = RunRevocation::objects()
		.filter(RunRevocation::field_tenant().eq(tenant.to_owned()))
		.filter(RunRevocation::field_run_id().eq(run))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	if revoked.is_empty() {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

/// The claims of a Viewer Token an App Pod passes on (#1658 d8, d22). `None` for
/// any other credential. A signed token of another kind never leaves Aidash, so
/// a Pod that shows one is refused.
fn viewer_claims(signing_key: &[u8], credential: &str, now: i64) -> Result<Option<AppTokenClaims>> {
	if !scope_token::recognizes(credential) {
		return Ok(None);
	}
	let claims = scope_token::verify_claims_at(signing_key, credential, now)?;
	if claims.caller_kind == AppCallerKind::ViewerToken {
		Ok(Some(claims))
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		))
	}
}

/// Verifies a credential that may call the App API. Only the two script kinds
/// may; an ordinary Run's command is refused.
async fn script_credential(
	outside: &mut OutsideTx,
	store: &Store,
	credential: &str,
) -> Result<(EgressCredential, Uuid)> {
	if credential.len() > MAX_APP_API_TOKEN_BYTES {
		return Err(Error::Unauthorized);
	}
	let row = egress_credentials::lookup(outside, store, credential).await?;
	if row.kind != SCRIPT_COMMAND && row.kind != INLINE_SCRIPT {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		));
	}
	let run = row.run_id().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::PolicyDenied,
	))?;
	Ok((row, run))
}

/// Whether the command behind `credential` may still call the App API. An open
/// request asks this again while it streams.
pub(crate) async fn app_api_active(
	outside: &mut OutsideTx,
	store: &Store,
	signing_key: &[u8],
	credential: &str,
) -> Result<()> {
	// A request that began with a valid token may outlast it a little.
	let since = (Utc::now() - VIEWER_REQUEST_GRACE).timestamp();
	if viewer_claims(signing_key, credential, since)?.is_some() {
		return Ok(());
	}
	let (row, run) = script_credential(outside, store, credential).await?;
	store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(&row.tenant)?, async |tx| {
			require_unrevoked(&mut **tx, &row.tenant, run).await?;
			if row.kind == SCRIPT_COMMAND {
				active_command(&mut **tx, &row.tenant, run, row.invocation_id).await?;
			} else {
				inline_run(&mut **tx, &row.tenant, run).await?;
			}
			Ok(())
		})
		.await
}

/// Admits one Pod request to `http://api.aidash.internal/...` (#1657 d7, d13).
/// The signed claims carry the command's own Run, Node and invocation, so the
/// App API trusts nothing the script says about itself.
pub async fn admit_app_api(
	outside: &mut OutsideTx,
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
	let now = Utc::now();
	if let Some(claims) = viewer_claims(signing_key, credential, now.timestamp())? {
		// The App API checks the viewer, the Placement and the effects itself.
		return Ok(AppApiAdmission {
			tenant: claims.tenant,
			node: String::new(),
			run_id: None,
			operation_id: None,
			tool: None,
			declared_effects: claims.declared_effects,
			bearer_token: credential.to_owned(),
			expires_at: DateTime::from_timestamp(claims.exp, 0).unwrap_or(now)
				+ VIEWER_REQUEST_GRACE,
		});
	}
	let (row, run) = script_credential(outside, store, credential).await?;
	let tenant = row.tenant;
	// A request may last as long as its command. Only its start needs the bearer.
	let expires_at = row
		.expires
		.and_then(|at| DateTime::from_timestamp(at, 0))
		.unwrap_or(now + MAX_BEARER_TTL);
	let bearer_expires = expires_at.min(now + MAX_BEARER_TTL);

	let claims = store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
			require_unrevoked(&mut **tx, &tenant, run).await?;
			Ok(if row.kind == SCRIPT_COMMAND {
				let command = active_command(&mut **tx, &tenant, run, row.invocation_id).await?;
				AppTokenClaims {
					tenant: tenant.clone(),
					subject: command.subject,
					caller_kind: AppCallerKind::ScriptRun,
					app_version_id: None,
					app: command.builtin_app,
					placement: None,
					placement_settings: Value::Null,
					node: Some(command.node),
					declared_effects: command.effects,
					run_id: Some(run),
					run_task_id: command.task,
					duty_id: command.duty,
					script_tool_version: Some(format!(
						"{}@{}",
						command.tool.id, command.tool.version
					)),
					invocation_id: Some(command.invocation),
					exp: bearer_expires.timestamp(),
				}
			} else {
				let (node, task, duty, subject) = inline_run(&mut **tx, &tenant, run).await?;
				AppTokenClaims {
					tenant: tenant.clone(),
					subject,
					caller_kind: AppCallerKind::InlineScript,
					app_version_id: None,
					app: None,
					placement: None,
					placement_settings: Value::Null,
					node: Some(node),
					// Inline scripts read Records only (#1866 d6).
					declared_effects: DeclaredEffects::new([DeclaredEffect::RecordsRead]),
					run_id: Some(run),
					run_task_id: Some(task),
					duty_id: Some(duty),
					script_tool_version: None,
					invocation_id: None,
					exp: bearer_expires.timestamp(),
				}
			})
		})
		.await?;
	let bearer_token = sign_app_token(signing_key, &claims)?;
	let tool = claims
		.script_tool_version
		.as_deref()
		.and_then(|pin| pin.split_once('@'))
		.map(|(id, version)| EntityRef {
			id: id.to_owned(),
			version: version.to_owned(),
		});
	Ok(AppApiAdmission {
		tenant,
		node: claims.node.map(|node| node.to_string()).unwrap_or_default(),
		run_id: Some(run),
		operation_id: claims.invocation_id,
		tool,
		declared_effects: claims.declared_effects,
		bearer_token,
		expires_at,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::app_api::PlacementScope;

	const KEY: &[u8] = &[7; 32];

	fn viewer(exp: i64) -> AppTokenClaims {
		AppTokenClaims {
			tenant: "acme".into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::from_u128(1)),
			app: Some(EntityRef {
				id: "acme.board".into(),
				version: "1.0.0".into(),
			}),
			placement: Some(PlacementScope::Node {
				placement_id: Some(Uuid::from_u128(2)),
				node: NodeName::parse("calm-river-abcd1234").unwrap(),
			}),
			placement_settings: Value::Null,
			node: None,
			declared_effects: DeclaredEffects::default(),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp,
		}
	}

	#[test]
	fn an_app_pod_calls_only_with_a_viewer_token_that_still_holds() {
		let token = sign_app_token(KEY, &viewer(100)).unwrap();
		let claims = viewer_claims(KEY, &token, 99).unwrap().unwrap();
		assert_eq!(claims.subject, "alice");
		assert!(viewer_claims(KEY, &token, 101).is_err(), "expired");
		assert!(viewer_claims(&[8; 32], &token, 99).is_err(), "other key");
		// A Task Pod's credential is looked up in the database instead.
		assert!(
			viewer_claims(KEY, "a-command-credential", 99)
				.unwrap()
				.is_none()
		);
		// The gateway makes a script's token itself. A Pod never holds one.
		let script = AppTokenClaims {
			caller_kind: AppCallerKind::InlineScript,
			app_version_id: None,
			app: None,
			placement: None,
			node: Some(NodeName::parse("calm-river-abcd1234").unwrap()),
			run_id: Some(Uuid::from_u128(3)),
			..viewer(100)
		};
		let script = sign_app_token(KEY, &script).unwrap();
		assert!(matches!(
			viewer_claims(KEY, &script, 99),
			Err(Error::ForbiddenBecause(_))
		));
	}
}
