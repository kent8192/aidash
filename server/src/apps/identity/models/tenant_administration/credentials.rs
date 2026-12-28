//! Subject Credentials a member issues for its own subject, and those its
//! Tenant issues for service and agent subjects (#358, ADR 0063).
use super::{TenantAdministrator, rules};
use crate::apps::identity::models::{AuthorizationCredential, DashboardMapping};
use crate::apps::identity::serializers::identity::{Credential, IssuedCredential};
use crate::apps::identity::services::credential_cells::{Issuance, Routes};
use crate::authorization::Snapshot;
use crate::database::cells::CrossCellPrepared;
use crate::{Error, Result};
use aidash_domain::identity::credentials;
use aidash_domain::policy::SubjectKind;
use aidash_domain::tenancy::TenantName;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use uuid::Uuid;

impl AuthorizationCredential {
	/// Compare each active credential even if the Deployment already lowered
	/// the effective maximum since issuance (#876 decision 7).
	pub(crate) async fn shorten_lifetime(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		seconds: i64,
		owns: impl Fn(&str) -> Result<bool>,
	) -> Result<()> {
		let now = super::super::dashboard_administration::database_time(tx).await?;
		let active = Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.filter(Self::field_mapping_id().is_null())
			.filter(Self::field_issued_by().ne("dashboard-oidc"))
			.filter(Self::field_revoked_at().is_null())
			.filter(Self::field_expires_at().gt(now))
			.order_by(&["id"])
			.all_with_executor(tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		super::super::authority::authority_control(tx).await?;
		for candidate in active {
			let shortened = candidate.created_at + chrono::Duration::seconds(seconds);
			if shortened >= candidate.expires_at || !owns(&candidate.subject)? {
				continue;
			}
			// Only lock the live copy. Re-read after waiting on concurrent
			// credential holders so that revocation can never be overwritten.
			let Some(mut row) = Self::exportable(tx, tenant, candidate.id).await? else {
				continue;
			};
			if row.revoked_at.is_none() && shortened < row.expires_at {
				row.expires_at = shortened;
				row.end_reason = Some("lowered_maximum".into());
				Self::objects()
					.save_with_executor(tx, &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			}
		}
		Ok(())
	}
}

impl TenantAdministrator {
	pub(crate) async fn set_credential_maximum(
		&self,
		outside: &mut aidash_application::OutsideTx,
		routes: &Routes<'_>,
		seconds: i64,
		deployment: i64,
	) -> Result<()> {
		use reinhardt::db::orm::query::FieldAssignment;
		let action = aidash_domain::identity::tenancy::TENANT_UPDATE;
		let db = &routes.home.store.pool;
		let may_change = self.may_change(outside, db, action).await?;
		// Only a caller who may change it opens other Cells. A right that arrives
		// after this read finds them closed and has to ask again.
		let cells = if may_change {
			routes.open_maximum(self.tenant()).await?
		} else {
			CrossCellPrepared::empty()
		};
		cells
			.atomic_at_home(outside, db, &self.scope()?, async |cells, tx| {
				let waiting = if may_change {
					Some(crate::database::authority_change::raise(tx, self.tenant()).await?)
				} else {
					None
				};
				let held = async {
					let snapshot = self.lock_policy(tx, may_change).await?;
					// Locks the Tenant row against issuance under the maximum being
					// replaced. It ranks before this administrator's own rows (ADR 0256).
					if may_change {
						super::super::Tenant::credential_maximum(
							tx,
							self.tenant(),
							deployment,
							true,
						)
						.await?;
					}
					self.hold_change(tx, snapshot, may_change, action).await
				}
				.await;
				let snapshot = if let Some(waiting) = waiting {
					waiting.settle(tx, held).await?
				} else {
					held?
				};
				let (evaluation, decision) =
					self.authorize(&snapshot, action, self.tenant(), json!({}))?;
				routes
					.lock_maximum_placement(cells, tx, self.tenant())
					.await?;
				let assignments: Vec<FieldAssignment> = vec![
					(
						super::super::Tenant::field_credential_max_seconds(),
						Some(seconds),
					)
						.into(),
				];
				super::super::Tenant::objects()
					.filter(super::super::Tenant::field_name().eq(self.tenant().to_owned()))
					.update_fields_with_conn(tx, assignments)
					.await?;
				// Keep the home policy and maximum locked through all owner commits.
				// On interruption an already shortened expiry stays shorter. Retrying
				// the same PUT can finish the remaining Cells without extending it.
				routes
					.prepare_maximum(cells, tx, &snapshot, seconds)
					.await?;
				super::super::AuthorizationDecision::append(
					tx,
					self.tenant(),
					&evaluation,
					&decision,
				)
				.await?;
				std::mem::replace(cells, CrossCellPrepared::empty())
					.commit_all()
					.await
					.map_err(|failure| {
						tracing::warn!(
							committed = ?failure.committed,
							failed_cell = %failure.failed_cell,
							error = %failure.error,
							"Cross-Cell credential maximum commit interrupted; retry completes remaining Cells"
						);
						failure.error
					})?;
				Ok(())
			})
			.await
	}
	/// Requires that this subject could issue a credential for `subject` now:
	/// a service or agent subject that no Mapping ever named, under
	/// `credential.issue`. A credential for a person's subject would act as that
	/// person in every decision and audit.
	/// Like [`Self::authorize_issuable`], appending the decision immediately.
	pub(crate) async fn require_issuable(
		&self,
		tx: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		subject: &str,
	) -> Result<()> {
		let (evaluation, decision) = self.authorize_issuable(tx, snapshot, subject).await?;
		super::super::AuthorizationDecision::append(tx, self.tenant(), &evaluation, &decision).await
	}

	/// Checks that `subject` is issuable without acquiring the audit cursor yet.
	async fn authorize_issuable(
		&self,
		tx: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		subject: &str,
	) -> Result<(
		aidash_domain::policy::Evaluation,
		aidash_domain::policy::Decision,
	)> {
		let kind = snapshot
			.bundle
			.subjects
			.get(subject)
			.map(|entry| entry.kind.clone());
		let audit = self.authorize(
			snapshot,
			rules::CREDENTIAL_ISSUE,
			subject,
			json!({"kind": kind}),
		)?;
		if aidash_domain::identity::tenant_administration::is_builtin_agent_subject(subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if !matches!(kind, Some(SubjectKind::Service | SubjectKind::Agent)) {
			return Err(Error::Invalid(
				"credentials for another subject are issued only for service and agent subjects"
					.into(),
			));
		}
		let (sql, values) = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new(DashboardMapping::table_name()))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(self.tenant().to_owned())))
			.and_where(Expr::col(Alias::new("subject")).eq(Expr::value(subject.to_owned())))
			.limit(1)
			.build(PostgresQueryBuilder);
		if tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.is_some()
		{
			return Err(Error::Invalid(
				"a person was mapped to this subject, so only that person issues its credentials"
					.into(),
			));
		}
		Ok(audit)
	}

	/// Issues a credential for this member's own subject, bound to its
	/// Mapping, or one the Tenant holds for a service or agent subject that no
	/// person was ever mapped to. A credential never issues another, because
	/// only a browser Mapping acts here.
	pub(crate) async fn issue_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		routes: &Routes<'_>,
		subject: &str,
		lifetime: i64,
		deployment_maximum: i64,
	) -> Result<IssuedCredential> {
		aidash_domain::policy::identifier(subject)?;
		let token = credentials::subject_token(&TenantName::new(self.tenant())?);
		let own = subject == self.identity.subject;
		let cells = routes.open_issue(outside, self.tenant(), subject).await?;
		let home = &routes.home.store.pool;
		let credential = cells
			.atomic_at_home(outside, home, &self.scope()?, async |cells, tx| {
				let snapshot = self.lock_policy(tx, false).await?;
				// The Tenant row ranks before this administrator's own rows (ADR 0256).
				let maximum = if own {
					None
				} else {
					Some(
						super::super::Tenant::credential_maximum(
							tx,
							self.tenant(),
							deployment_maximum,
							false,
						)
						.await?,
					)
				};
				let snapshot = self.hold(tx, snapshot).await?;
				let (evaluation, decision) = if own {
					credentials::validate_lifetime(lifetime)?;
					self.authorize(&snapshot, rules::CREDENTIAL_CREATE, subject, json!({}))?
				} else {
					let audit = self.authorize_issuable(tx, &snapshot, subject).await?;
					if let Some(maximum) = maximum {
						credentials::validate_tenant_lifetime(lifetime, maximum)?;
					}
					audit
				};
				if !crate::authorization::identity::enabled(&snapshot, subject) {
					return Err(Error::Invalid(
						"credential subject must exist and be enabled, including its delegators"
							.into(),
					));
				}
				let issued = routes
					.issue(
						cells,
						tx,
						&snapshot,
						Issuance {
							tenant: self.tenant(),
							subject,
							token_hash: crate::authorization::identity::digest(&token),
							lifetime,
							actor: &self.revision_actor(),
							mapping: own.then_some(self.mapping_id),
						},
					)
					.await?;
				super::super::AuthorizationDecision::append(
					tx,
					self.tenant(),
					&evaluation,
					&decision,
				)
				.await?;
				Ok(issued)
			})
			.await?;
		Ok(IssuedCredential { credential, token })
	}

	/// One page of the Tenant's credentials under `credential.read`, or only
	/// those this member issued through its Mapping.
	pub(crate) async fn credentials(
		&self,
		outside: &mut aidash_application::OutsideTx,
		routes: &Routes<'_>,
		offset: u64,
		mine: bool,
		active: bool,
	) -> Result<Vec<Credential>> {
		// One Mapping's credentials are all at home, and only a reader of all of
		// them opens other Cells.
		let everywhere = !mine
			&& self
				.may_change(outside, &routes.home.store.pool, rules::CREDENTIAL_READ)
				.await?;
		let cells = if everywhere {
			routes.open_page(self.tenant()).await?
		} else {
			CrossCellPrepared::empty()
		};
		let home = &routes.home.store.pool;
		cells
			.atomic_at_home(outside, home, &self.scope()?, async |cells, tx| {
				let snapshot = self.lock(tx, false).await?;
				if !mine {
					self.require(
						tx,
						&snapshot,
						rules::CREDENTIAL_READ,
						rules::COLLECTION,
						json!({}),
					)
					.await?;
				}
				routes
					.page(
						cells,
						tx,
						&snapshot,
						mine.then_some(self.mapping_id),
						offset,
						active,
					)
					.await
			})
			.await
	}

	/// Revokes a credential this member issued through its Mapping, or any of
	/// the Tenant's under `credential.revoke`.
	pub(crate) async fn revoke_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		routes: &Routes<'_>,
		id: Uuid,
	) -> Result<Credential> {
		let db = &routes.home.store.control_pool;
		let may_revoke = self
			.may_change(outside, db, rules::CREDENTIAL_REVOKE)
			.await?;
		let (cells, located) = routes
			.open_revocation(outside, self.tenant(), id, may_revoke)
			.await?;
		cells
			.atomic_at_home(outside, db, &self.scope()?, async |cells, tx| {
				// Revoking waits for the work holding the credential, so it is an
				// Authority Change, except for someone this is about to refuse.
				if !may_revoke
					&& !AuthorizationCredential::issued_through(
						tx,
						self.tenant(),
						id,
						self.mapping_id,
					)
					.await?
				{
					let snapshot = self.lock(tx, false).await?;
					self.require(
						tx,
						&snapshot,
						rules::CREDENTIAL_REVOKE,
						&id.to_string(),
						json!({}),
					)
					.await?;
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::PolicyDenied,
					));
				}
				let waiting = crate::database::authority_change::raise(tx, self.tenant()).await?;
				let held = async {
					let snapshot = self.lock_policy(tx, false).await?;
					let remote = routes
						.remote_credential(tx, &snapshot, id, located.as_ref())
						.await?;
					// The credential to revoke ranks after this administrator's
					// identity and before its Mapping and session, and the two
					// credentials are taken in ID order (ADR 0256).
					super::super::DashboardIdentity::lock_each(
						tx,
						[(
							self.identity_id,
							crate::database::lock_order::LockMode::KeyShare,
						)],
					)
					.await?;
					if remote.is_none() && self.identity.credential_id < id {
						// [`Self::hold`] decides whether it still acts.
						crate::database::lock_order::gateway_found_late(
							tx,
							crate::database::lock_order::GatewayLock::Credential {
								id: self.identity.credential_id,
								subject: self.identity.subject.clone(),
								parent: false,
							},
						)
						.await?;
					}
					let found = if remote.is_none() {
						AuthorizationCredential::exportable(tx, self.tenant(), id).await?
					} else {
						None
					};
					let snapshot = self.hold(tx, snapshot).await?;
					Ok((snapshot, remote, found))
				}
				.await;
				let (snapshot, remote, found) = waiting.settle(tx, held).await?;
				if let Some((node, owner)) = remote {
					// Only a service or agent can own a credential away from home.
					// Authorize before waiting on the remote lock. Append the audit
					// afterwards, keeping the Mapping and policy until owner commit.
					let (input, decision) = self.authorize(
						&snapshot,
						rules::CREDENTIAL_REVOKE,
						&id.to_string(),
						json!({}),
					)?;
					let local = cells.tx(&owner.cell)?;
					let revoked = async {
						let waiting =
							crate::database::authority_change::raise(&mut *local, self.tenant())
								.await?;
						let held = async {
							owner.lock_serving(&mut *local, self.tenant(), node).await?;
							AuthorizationCredential::exportable(&mut *local, self.tenant(), id)
								.await?
								.ok_or_else(|| Error::NotFound("credential".into()))
						}
						.await;
						let row = waiting.settle(&mut *local, held).await?;
						if row.mapping_id.is_some()
							|| !routes.on_node(&snapshot, &row.subject, node)?
						{
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						super::super::AuthorizationDecision::append(
							tx,
							self.tenant(),
							&input,
							&decision,
						)
						.await?;
						AuthorizationCredential::revoke_in(&mut *local, self.tenant(), id).await
					}
					.await;
					return cells.finish(&owner.cell, revoked).await;
				}
				let audit = if found
					.as_ref()
					.is_none_or(|credential| credential.mapping_id != Some(self.mapping_id))
				{
					Some(self.authorize(
						&snapshot,
						rules::CREDENTIAL_REVOKE,
						&id.to_string(),
						json!({}),
					)?)
				} else {
					None
				};
				if found.is_none() {
					return Err(Error::NotFound("credential".into()));
				}
				let revoked = AuthorizationCredential::revoke_in(tx, self.tenant(), id).await?;
				if let Some((evaluation, decision)) = audit {
					super::super::AuthorizationDecision::append(
						tx,
						self.tenant(),
						&evaluation,
						&decision,
					)
					.await?;
				}
				Ok(revoked)
			})
			.await
	}
}
