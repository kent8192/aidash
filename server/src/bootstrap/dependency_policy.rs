//! `manage dependency-policy`: Host Access CLI for Deployment-wide minimum dependency policy
//! and operator-granted Tenant exceptions (ADR 0295).

use crate::{
	Error, Result, Store,
	database::scope::DatabaseScope,
	models::TenantDependencyExceptions,
	store::{
		clock,
		registry::{load_deployment_policy, save_deployment_policy, write_audit_events},
		tenants,
	},
};
use aidash_application::OutsideTx;
use aidash_domain::{
	AuditEvent, TenantId,
	audit::{AuditAction, AuditActor},
	dependency_policy::{
		Approver, DeploymentPolicy, ExceptionScope, NewPolicyException, Policy, PolicyException,
		Rule,
	},
};
use chrono::Duration;
use clap::{Parser, Subcommand};
use reinhardt::db::orm::Model;
use serde_json::{Map, json, to_value};
use std::io::Read;
use uuid::Uuid;

pub(super) const NAME: &str = "dependency-policy";
const MAX_POLICY_BYTES: u64 = 512 * 1024;

#[derive(Debug, Parser)]
#[command(
	name = NAME,
	about = "Manage Deployment dependency policy minimums and operator exceptions"
)]
pub(crate) struct Command {
	#[command(subcommand)]
	action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
	/// Show the Deployment dependency policy, or the effective policy for a specific Tenant.
	Show {
		#[arg(long)]
		tenant: Option<TenantId>,
		/// Output format: `toml` (default) or `json`.
		#[arg(long, default_value = "toml")]
		format: String,
	},
	/// Replace the Deployment dependency policy from TOML on standard input.
	Set,
	/// Grant a Deployment-approved dependency policy exception for a Tenant (can waive mandatory rules).
	Except {
		#[arg(long)]
		tenant: TenantId,
		/// JSON object representing the `Rule` to waive.
		#[arg(long)]
		rule: String,
		/// JSON object representing the `ExceptionScope`.
		#[arg(long)]
		scope: String,
		#[arg(long)]
		reason: String,
		/// Lifetime in days (1 to 90).
		#[arg(long, default_value_t = 30)]
		expires_days: i64,
		#[arg(long, default_value = "deployment-operator")]
		approver: String,
	},
	/// Revoke an active dependency policy exception for a Tenant.
	Revoke {
		#[arg(long)]
		tenant: TenantId,
		#[arg(long)]
		id: Uuid,
		#[arg(long, default_value = "deployment-operator")]
		approver: String,
	},
	/// Offline export merging a Deployment TOML and Tenant TOML file.
	Export { deployment: String, tenant: String },
}

impl Command {
	pub(crate) fn parse(args: &[String]) -> Result<Self> {
		let args = std::iter::once(NAME).chain(args.iter().map(String::as_str));
		Self::try_parse_from(args).map_err(|error| Error::Invalid(error.to_string()))
	}

	pub(super) fn is_offline_export(&self) -> bool {
		matches!(self.action, Action::Export { .. })
	}

	pub(super) fn run_offline(self) -> Result<String> {
		let Action::Export { deployment, tenant } = self.action else {
			return Err(Error::Internal("expected offline export".into()));
		};
		let dep = DeploymentPolicy::parse(&std::fs::read_to_string(&deployment)?)?;
		let ten = Policy::parse(&std::fs::read_to_string(&tenant)?)?;
		Ok(dep.rules.tighten(ten).export()?)
	}

	pub(crate) async fn run(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		stdin: impl Read,
	) -> Result<String> {
		match self.action {
			Action::Export { .. } => self.run_offline(),
			Action::Show { tenant, format } => {
				if let Some(tid) = tenant {
					let deps = store
						.read_tenant(outside, tid, |state, _| {
							Ok(state.registry.dependencies.clone())
						})
						.await?;
					if format == "json" {
						Ok(serde_json::to_string_pretty(&json!({
							"revision": deps.revision,
							"deployment": deps.deployment,
							"tenant": deps.tenant,
							"effective": deps.effective(),
							"exceptions": deps.exceptions.values().collect::<Vec<_>>(),
						}))?)
					} else {
						Ok(deps.effective().export()?)
					}
				} else {
					let (policy, revision) = store
						.pool
						.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
							load_deployment_policy(tx).await
						})
						.await?;
					if format == "json" {
						Ok(serde_json::to_string_pretty(&json!({
							"revision": revision,
							"policy": policy,
						}))?)
					} else {
						Ok(policy.export()?)
					}
				}
			}
			Action::Set => {
				let mut input = String::new();
				stdin
					.take(MAX_POLICY_BYTES + 1)
					.read_to_string(&mut input)?;
				if input.len() as u64 > MAX_POLICY_BYTES {
					return Err(Error::Invalid(
						"Deployment policy TOML exceeds 512 KiB".into(),
					));
				}
				let policy = DeploymentPolicy::parse(&input)?;
				let revision = store
					.pool
					.atomic_with(outside, &DatabaseScope::Global, async |tx| {
						let now = clock(tx).await?;
						save_deployment_policy(tx, &policy, now).await
					})
					.await?;
				Ok(format!(
					"Deployment dependency policy updated (revision {revision})."
				))
			}
			Action::Except {
				tenant,
				rule,
				scope,
				reason,
				expires_days,
				approver,
			} => {
				let rule: Rule = serde_json::from_str(&rule)
					.map_err(|e| Error::Invalid(format!("Invalid --rule JSON: {e}")))?;
				let scope: ExceptionScope = serde_json::from_str(&scope)
					.map_err(|e| Error::Invalid(format!("Invalid --scope JSON: {e}")))?;
				let id = Uuid::now_v7();
				let ex = store
					.in_tenant(outside, tenant, async |tx| {
						let (state, now) = tenants::load(tx, tenant).await?;
						if let Some(workspaces) = &scope.workspaces {
							for ws in workspaces {
								state.workspace(*ws)?;
							}
						}
						let expires_at = now + Duration::days(expires_days);
						let ex = PolicyException::create(
							id,
							NewPolicyException {
								rule,
								scope,
								reason,
								expires_at,
							},
							Approver::Deployment {
								name: approver.clone(),
							},
							now,
						)?;
						TenantDependencyExceptions {
							id: ex.id,
							tenant_id: tenant.get(),
							rule: to_value(&ex.rule)?,
							scope: to_value(&ex.scope)?,
							reason: ex.reason.clone(),
							approved_by: to_value(&ex.approved_by)?,
							approved_at: ex.approved_at,
							expires_at: ex.expires_at,
							revoked_at: None,
							revoked_by: None,
						}
						.add(tx)
						.await?;
						let about_ws = ex
							.scope
							.workspaces
							.as_ref()
							.filter(|ws| ws.len() == 1)
							.and_then(|ws| ws.iter().next().copied());
						let event = AuditEvent::record(
							tenant,
							about_ws,
							AuditActor::Operator {
								name: Some(approver.clone()),
							},
							AuditAction::ExceptionGranted,
							json!({ "kind": "policy_exception", "id": ex.id, "subject": ex.scope.subject }),
							Map::from_iter([
								("rule".into(), json!(ex.rule.stable_id())),
								("reason".into(), json!(ex.reason)),
								("expires_at".into(), json!(ex.expires_at)),
							]),
							now,
						)?;
						write_audit_events(tx, tenant, &[event]).await?;
						Ok(ex)
					})
					.await?;
				let _ = store.settle_tenant(outside, tenant).await;
				Ok(format!(
					"Granted exception {} on Tenant {tenant} until {}.",
					ex.id, ex.expires_at
				))
			}
			Action::Revoke {
				tenant,
				id,
				approver,
			} => {
				store
					.in_tenant(outside, tenant, async |tx| {
						let now = clock(tx).await?;
						let mut row = TenantDependencyExceptions::objects()
							.filter(TenantDependencyExceptions::field_tenant_id().eq(tenant.get()))
							.filter(TenantDependencyExceptions::field_id().eq(id))
							.all_with_executor(tx)
							.await?
							.pop()
							.ok_or_else(|| Error::NotFound("Policy exception".into()))?;
						if row.revoked_at.is_none() {
							row.revoked_at = Some(now);
							row.revoked_by = Some(to_value(Approver::Deployment {
								name: approver.clone(),
							})?);
							row.put(tx).await?;
							let event = AuditEvent::record(
								tenant,
								None,
								AuditActor::Operator {
									name: Some(approver.clone()),
								},
								AuditAction::ExceptionRevoked,
								json!({ "kind": "policy_exception", "id": id }),
								Map::new(),
								now,
							)?;
							write_audit_events(tx, tenant, &[event]).await?;
						}
						Ok(())
					})
					.await?;
				let _ = store.settle_tenant(outside, tenant).await;
				Ok(format!("Revoked exception {id} on Tenant {tenant}."))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_cli_subcommands() {
		assert!(Command::parse(&["show".into()]).is_ok());
		assert!(Command::parse(&["set".into()]).is_ok());
		let tid = Uuid::new_v4().to_string();
		assert!(
			Command::parse(&[
				"revoke".into(),
				"--tenant".into(),
				tid,
				"--id".into(),
				Uuid::new_v4().to_string(),
			])
			.is_ok()
		);
	}
}
