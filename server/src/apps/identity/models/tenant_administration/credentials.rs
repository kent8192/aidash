//! Subject Credentials a member issues for its own subject, and those its
//! Tenant issues for service and agent subjects (#358, ADR 0063).
use super::{TenantAdministrator, rules};
use crate::apps::identity::models::{AuthorizationCredential, DashboardMapping};
use crate::apps::identity::serializers::identity::{Credential, IssuedCredential};
use crate::apps::identity::services::credential_cells::Routes;
use crate::authorization::Snapshot;
use crate::database::native::Pool;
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

impl TenantAdministrator {
	pub(crate) async fn set_credential_maximum(
		&self,
		db: &Pool,
		seconds: i64,
		deployment: i64,
	) -> Result<()> {
		use reinhardt::db::orm::query::FieldAssignment;
		let action = aidash_domain::identity::tenancy::TENANT_UPDATE;
		let may_change = self.may_change(db, action).await?;
		db.atomic(&self.scope()?, async |tx| {
			let waiting = if may_change {
				Some(crate::database::authority_change::raise(tx, self.tenant()).await?)
			} else {
				None
			};
			let held = self.lock_change(tx, may_change, action).await;
			let snapshot = if let Some(waiting) = waiting {
				waiting.settle(tx, held).await?
			} else {
				held?
			};
			self.require(tx, &snapshot, action, self.tenant(), json!({}))
				.await?;
			// Locks the Tenant row against issuance under the maximum being replaced.
			super::super::Tenant::credential_maximum(tx, self.tenant(), deployment, true).await?;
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
			// Compare each credential, not the old maximum: that reads already clamped
			// to the Deployment's, which may have been lowered since a credential was
			// issued under it (#876 decision 7).
			{
				let now = super::super::dashboard_administration::database_time(tx).await?;
				super::super::authority::authority_control(tx).await?;
				let rows = AuthorizationCredential::objects()
					.filter(AuthorizationCredential::field_tenant().eq(self.tenant().to_owned()))
					.filter(AuthorizationCredential::field_mapping_id().is_null())
					.filter(AuthorizationCredential::field_issued_by().ne("dashboard-oidc"))
					.filter(AuthorizationCredential::field_revoked_at().is_null())
					.filter(AuthorizationCredential::field_expires_at().gt(now))
					.select_for_update()
					.all_with_executor(tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				for mut row in rows {
					let shortened = row.created_at + chrono::Duration::seconds(seconds);
					if shortened < row.expires_at {
						row.expires_at = shortened;
						row.end_reason = Some("lowered_maximum".into());
						AuthorizationCredential::objects()
							.update_with_conn(tx, &row)
							.await?;
					}
				}
			}
			Ok(())
		})
		.await
	}
	/// Requires that this subject could issue a credential for `subject` now:
	/// a service or agent subject that no Mapping ever named, under
	/// `credential.issue`. A credential for a person's subject would act as that
	/// person in every decision and audit.
	pub(crate) async fn require_issuable(
		&self,
		tx: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		subject: &str,
	) -> Result<()> {
		let kind = snapshot
			.bundle
			.subjects
			.get(subject)
			.map(|entry| entry.kind.clone());
		self.require(
			tx,
			snapshot,
			rules::CREDENTIAL_ISSUE,
			subject,
			json!({"kind": kind}),
		)
		.await?;
		if aidash_domain::identity::tenant_administration::is_builtin_agent_subject(subject) {
			return Err(Error::Forbidden);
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
		Ok(())
	}

	/// Issues a credential for this member's own subject, bound to its
	/// Mapping, or one the Tenant holds for a service or agent subject that no
	/// person was ever mapped to. A credential never issues another, because
	/// only a browser Mapping acts here.
	pub(crate) async fn issue_credential(
		&self,
		routes: &Routes<'_>,
		subject: &str,
		lifetime: i64,
		deployment_maximum: i64,
	) -> Result<IssuedCredential> {
		aidash_domain::policy::identifier(subject)?;
		let token = credentials::subject_token(&TenantName::new(self.tenant())?);
		let own = subject == self.identity.subject;
		let credential = routes
			.home
			.store
			.pool
			.atomic(&self.scope()?, async |tx| {
				let snapshot = self.lock(tx, false).await?;
				if own {
					credentials::validate_lifetime(lifetime)?;
					self.require(tx, &snapshot, rules::CREDENTIAL_CREATE, subject, json!({}))
						.await?;
				} else {
					self.require_issuable(tx, &snapshot, subject).await?;
					let maximum = super::super::Tenant::credential_maximum(
						tx,
						self.tenant(),
						deployment_maximum,
						false,
					)
					.await?;
					credentials::validate_tenant_lifetime(lifetime, maximum)?;
				}
				if !crate::authorization::identity::enabled(&snapshot, subject) {
					return Err(Error::Invalid(
						"credential subject must exist and be enabled, including its delegators"
							.into(),
					));
				}
				routes
					.issue(tx, &snapshot, subject, async |owner| {
						AuthorizationCredential::issue(
							owner,
							self.tenant(),
							subject,
							crate::authorization::identity::digest(&token),
							lifetime,
							&self.revision_actor(),
							own.then_some(self.mapping_id),
						)
						.await
					})
					.await
			})
			.await?;
		Ok(IssuedCredential { credential, token })
	}

	/// One page of the Tenant's credentials under `credential.read`, or only
	/// those this member issued through its Mapping.
	pub(crate) async fn credentials(
		&self,
		routes: &Routes<'_>,
		offset: u64,
		mine: bool,
		active: bool,
	) -> Result<Vec<Credential>> {
		routes
			.home
			.store
			.pool
			.atomic(&self.scope()?, async |tx| {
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
		routes: &Routes<'_>,
		id: Uuid,
	) -> Result<Credential> {
		let db = &routes.home.store.control_pool;
		let may_revoke = self.may_change(db, rules::CREDENTIAL_REVOKE).await?;
		db.atomic(&self.scope()?, async |tx| {
			// Revoking waits for the work holding the credential, so it is an
			// Authority Change, except for someone this is about to refuse.
			if !may_revoke
				&& !AuthorizationCredential::issued_through(tx, self.tenant(), id, self.mapping_id)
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
				return Err(Error::Forbidden);
			}
			let waiting = crate::database::authority_change::raise(tx, self.tenant()).await?;
			let held = async {
				let snapshot = self.lock(tx, false).await?;
				let remote = routes.remote_credential(tx, &snapshot, id).await?;
				let found = if remote.is_none() {
					AuthorizationCredential::exportable(tx, self.tenant(), id).await?
				} else {
					None
				};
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
				let db = routes.control(owner).await?;
				return db
					.atomic(&self.scope()?, async |local| {
						let waiting =
							crate::database::authority_change::raise(local, self.tenant()).await?;
						let held = async {
							owner.lock_serving(local, self.tenant(), node).await?;
							AuthorizationCredential::exportable(local, self.tenant(), id)
								.await?
								.ok_or_else(|| Error::NotFound("credential".into()))
						}
						.await;
						let row = waiting.settle(local, held).await?;
						if row.mapping_id.is_some()
							|| !routes.on_node(&snapshot, &row.subject, node)?
						{
							return Err(Error::Forbidden);
						}
						super::super::AuthorizationDecision::append(
							tx,
							self.tenant(),
							&input,
							&decision,
						)
						.await?;
						AuthorizationCredential::revoke_in(local, self.tenant(), id).await
					})
					.await;
			}
			if found
				.as_ref()
				.is_none_or(|credential| credential.mapping_id != Some(self.mapping_id))
			{
				self.require(
					tx,
					&snapshot,
					rules::CREDENTIAL_REVOKE,
					&id.to_string(),
					json!({}),
				)
				.await?;
			}
			AuthorizationCredential::revoke_in(tx, self.tenant(), id).await
		})
		.await
	}
}
