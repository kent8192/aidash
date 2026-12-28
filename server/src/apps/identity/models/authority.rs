//! Policy and credential leases held on the protected native transaction.
use super::{
	AuthorizationBundle, AuthorizationCredential, AuthorizationRevision, DashboardIdentity,
	DashboardMapping,
};
use crate::apps::identity::serializers::contracts::Snapshot;
use crate::apps::identity::serializers::identity::Credential;
use crate::database::authority_change;
use crate::database::lock_order::LockMode;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::OnConflict;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

impl AuthorizationBundle {
	pub(crate) async fn replace(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		expected_revision: i64,
		document: Value,
		actor: &str,
		actor_mapping: Option<Uuid>,
	) -> Result<i64> {
		authority_control(tx).await?;
		// Only the Tenant creation API makes Tenants (ADR 0050); a first policy
		// needs the root record it already wrote.
		if expected_revision == 0 && !super::Tenant::exists(tx, tenant).await? {
			return Err(Error::NotFound("tenant".into()));
		}
		let (sql, values) = if expected_revision == 0 {
			Query::insert()
				.into_table(Alias::new(Self::table_name()))
				.columns(["tenant", "revision", "document"].map(Alias::new))
				.values_panic([
					IntoValue::into_value(tenant),
					IntoValue::into_value(1_i64),
					IntoValue::into_value(document.clone()),
				])
				.on_conflict(
					OnConflict::column(Alias::new("tenant"))
						.do_nothing()
						.to_owned(),
				)
				.returning([Alias::new("revision")])
				.build(PostgresQueryBuilder)
		} else {
			Query::update()
				.table(Alias::new(Self::table_name()))
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.value_expr(Alias::new("document"), Expr::value(document.clone()))
				.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("revision").eq(Expr::value(expected_revision)))
				.returning([Alias::new("revision")])
				.build(PostgresQueryBuilder)
		};
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or_else(|| Error::Conflict("authorization revision changed".into()))?;
		let revision: i64 = row.get("revision").map_err(FrameworkError::from)?;
		// Checked once the row is held, so a deletion that committed first is
		// seen: a deleted Tenant's policy stays as it was deleted (ADR 0060).
		if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await? {
			return Err(Error::TenantDeleted);
		}
		let (sql, values) = Query::insert()
			.into_table(Alias::new(AuthorizationRevision::table_name()))
			.columns(
				[
					"tenant",
					"revision",
					"document",
					"actor",
					"actor_mapping_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(tenant),
				IntoValue::into_value(revision),
				IntoValue::into_value(document),
				IntoValue::into_value(actor),
				IntoValue::into_value(actor_mapping),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(revision)
	}

	/// Locks the Tenant's policy for an authenticated boundary. A deleted
	/// Tenant refuses every boundary once its policy is held, so a deletion
	/// committing meanwhile waits for this transaction or is seen here.
	pub(crate) async fn lock_snapshot(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		exclusive: bool,
	) -> Result<Snapshot> {
		let snapshot = Self::lock_frozen(tx, tenant, exclusive).await?;
		if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await? {
			return Err(Error::TenantDeleted);
		}
		Ok(snapshot)
	}

	/// Locks the Tenant's policy whether or not the Tenant is deleted. Deletion,
	/// restoration and startup reconciliation leave a deleted Tenant's policy
	/// as it was when the Tenant was deleted.
	pub(crate) async fn lock_frozen(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		exclusive: bool,
	) -> Result<Snapshot> {
		if exclusive {
			let waiting = authority_change::raise(tx, tenant).await?;
			let held = Self::read_locked(tx, tenant, LockMode::Update).await;
			waiting.settle(tx, held).await
		} else {
			Self::read_locked(tx, tenant, LockMode::Share).await
		}
	}

	/// Locks the Tenant's policy for a one-shot maintenance command, which has
	/// nobody to answer and nothing to retry, so it waits with no limit.
	pub(crate) async fn lock_for_maintenance(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<Snapshot> {
		let snapshot = Self::read_locked(tx, tenant, LockMode::Update).await?;
		if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, tenant).await? {
			return Err(Error::TenantDeleted);
		}
		Ok(snapshot)
	}

	/// Startup seeding holds the frozen policy while distinguishing deleted
	/// Tenants from live ones; it never changes a deleted Tenant's policy.
	pub(crate) async fn lock_frozen_for_maintenance(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<Snapshot> {
		Self::read_locked(tx, tenant, LockMode::Update).await
	}

	async fn read_locked(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		lock: LockMode,
	) -> Result<Snapshot> {
		let mut query = Query::select();
		query
			.columns(["revision", "document"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)));
		let row = if matches!(lock, LockMode::Share)
			&& !crate::database::gateway_locks::in_deployment_scope(tx).await?
		{
			if !crate::database::lock_order::gateway_found_late(
				tx,
				crate::database::lock_order::GatewayLock::Policy(tenant.to_owned()),
			)
			.await?
			{
				return Err(Error::NotFound("authorization policy".into()));
			}
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values)).await?
		} else {
			use crate::database::lock_order::{LockKey, LockResource, late_in};
			let keys = vec![LockKey::Text(tenant.to_owned())];
			// A reader may come late, as through the gateway above: a participant
			// holds the visibility gate already. A change never does.
			let behavior = if matches!(lock, LockMode::Share) {
				late_in(&mut *tx, LockResource::AuthorizationBundles, &keys).await?
			} else {
				None
			};
			crate::database::lock_order::query_optional(
				tx,
				LockResource::AuthorizationBundles,
				keys,
				lock,
				behavior,
				query,
				None,
			)
			.await?
			.map(crate::database::native::Row::into_inner)
		}
		.ok_or_else(|| Error::NotFound("authorization policy".into()))?;
		let row = QueryRow::from_backend_row(row).data;
		let mut bundle = serde_json::from_value(row["document"].clone())?;
		crate::apps::identity::services::configurator::constrain(&mut bundle)?;
		Ok(Snapshot {
			revision: serde_json::from_value(row["revision"].clone())?,
			bundle,
		})
	}
}

impl AuthorizationCredential {
	/// Diagnose an already identified credential after a boundary finds it unusable.
	pub(crate) async fn explain_ended(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		tenant: &str,
		subject: &str,
	) -> Result<()> {
		let (sql, values) = Query::select()
			.columns(["revoked_at", "expires_at", "end_reason"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("subject").eq(subject.to_owned()))
			.build(PostgresQueryBuilder);
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or(Error::Unauthorized)?;
		Self::lock_parent(tx, id, tenant, subject).await?;
		// Nullable columns read through `QueryRow`, which answers `None` for NULL.
		let row = QueryRow::from_backend_row(row);
		let revoked: Option<DateTime<Utc>> = row.get("revoked_at");
		let expires: DateTime<Utc> = row.get("expires_at").ok_or(Error::Unauthorized)?;
		let reason: Option<String> = row.get("end_reason");
		if revoked.is_some() {
			return Err(if reason.as_deref() == Some("mapping_disabled") {
				Error::CredentialForbidden(crate::error::CredentialReason::MappingDisabled)
			} else {
				Error::CredentialUnauthorized(crate::error::CredentialReason::Revoked)
			});
		}
		if expires <= super::dashboard_administration::database_time(tx).await? {
			return Err(Error::CredentialUnauthorized(
				crate::error::CredentialReason::Expired,
			));
		}
		Ok(())
	}
	pub(crate) async fn issue_child(
		tx: &mut dyn TransactionExecutor,
		parent: Uuid,
		tenant: &str,
		subject: &str,
		token_hash: Vec<u8>,
		lifetime: i64,
	) -> Result<Credential> {
		use aidash_domain::identity::credentials::{
			MAX_TENANT_LIFETIME_SECONDS, validate_tenant_lifetime,
		};
		validate_tenant_lifetime(lifetime, MAX_TENANT_LIFETIME_SECONDS)?;
		let parent_row = Self::objects()
			.filter(Self::field_id().eq(parent))
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or(Error::Unauthorized)?;
		if parent_row.parent_id.is_some()
			|| parent_row.issued_by == "dashboard-oidc"
			|| parent_row.subject != subject
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let now = super::dashboard_administration::database_time(tx).await?;
		if parent_row.revoked_at.is_some() || parent_row.expires_at <= now {
			return Err(Error::Unauthorized);
		}
		if now + Duration::seconds(lifetime) > parent_row.expires_at {
			return Err(Error::Invalid(
				"child credential expires after its parent".into(),
			));
		}
		let mut child = Self::issue(
			tx,
			tenant,
			subject,
			token_hash,
			lifetime,
			&format!("subject:{subject}"),
			parent_row.mapping_id,
		)
		.await?;
		if child.expires_at > parent_row.expires_at {
			return Err(Error::Invalid(
				"child credential expires after its parent".into(),
			));
		}
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value(Alias::new("parent_id"), Expr::value(parent))
			.and_where(Expr::col("id").eq(Expr::value(child.id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		child.parent_id = Some(parent);
		Ok(child)
	}
	/// Retain the parent lease through the protected effect. Missing, ended or
	/// mismatched parents make a child unusable.
	pub(crate) async fn lock_parent(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		tenant: &str,
		subject: &str,
	) -> Result<()> {
		let (sql, values) = Query::select()
			.column(Alias::new("parent_id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or(Error::Unauthorized)?;
		let parent: Option<Uuid> = QueryRow::from_backend_row(row).get("parent_id");
		if let Some(parent) = parent {
			if !crate::database::lock_order::gateway_found_late(
				tx,
				crate::database::lock_order::GatewayLock::Credential {
					id: parent,
					subject: subject.to_owned(),
					parent: true,
				},
			)
			.await?
			{
				return Err(Error::CredentialUnauthorized(
					crate::error::CredentialReason::ParentEnded,
				));
			}
			let (sql, values) = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(parent)))
				.and_where(Expr::col("tenant").eq(tenant))
				.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values))
				.await?
				.ok_or(Error::CredentialUnauthorized(
					crate::error::CredentialReason::ParentEnded,
				))?;
		}
		Ok(())
	}
	pub(crate) async fn issue(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		subject: &str,
		token_hash: Vec<u8>,
		lifetime: i64,
		actor: &str,
		mapping: Option<Uuid>,
	) -> Result<Credential> {
		if aidash_domain::identity::tenant_administration::is_builtin_agent_subject(subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		authority_control(tx).await?;
		let (sql, values) = Query::select()
			.expr_as(
				SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
				Alias::new("now"),
			)
			.build(PostgresQueryBuilder);
		let now: DateTime<Utc> = tx
			.fetch_one(&sql, convert_values(values))
			.await?
			.get("now")
			.map_err(FrameworkError::from)?;
		let record = Credential {
			id: Uuid::new_v4(),
			tenant: tenant.into(),
			subject: subject.into(),
			created_at: now,
			expires_at: now + Duration::seconds(lifetime),
			revoked_at: None,
			issued_by: actor.into(),
			mapping_id: mapping,
			end_reason: None,
			parent_id: None,
		};
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"token_hash",
					"created_at",
					"expires_at",
					"issued_by",
					"mapping_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(record.id),
				IntoValue::into_value(tenant),
				IntoValue::into_value(subject),
				IntoValue::into_value(token_hash),
				IntoValue::into_value(record.created_at),
				IntoValue::into_value(record.expires_at),
				IntoValue::into_value(actor),
				IntoValue::into_value(mapping),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(record)
	}

	pub(crate) async fn authenticate(
		tx: &mut dyn TransactionExecutor,
		token_hash: Vec<u8>,
	) -> Result<(Uuid, String, String)> {
		let (sql, values) = Query::select()
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"revoked_at",
					"expires_at",
					"end_reason",
				]
				.map(Alias::new),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("token_hash").eq(Expr::value(token_hash)))
			.build(PostgresQueryBuilder);
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or(Error::Unauthorized)?;
		// Nullable columns read through `QueryRow`, which answers `None` for NULL.
		let row = QueryRow::from_backend_row(row);
		let id: Uuid = row.get("id").ok_or(Error::Unauthorized)?;
		let tenant: String = row.get("tenant").ok_or(Error::Unauthorized)?;
		let subject: String = row.get("subject").ok_or(Error::Unauthorized)?;
		Self::lock_parent(tx, id, &tenant, &subject).await?;
		let revoked: Option<DateTime<Utc>> = row.get("revoked_at");
		let expires: DateTime<Utc> = row.get("expires_at").ok_or(Error::Unauthorized)?;
		let reason: Option<String> = row.get("end_reason");
		if revoked.is_some() {
			return Err(if reason.as_deref() == Some("mapping_disabled") {
				Error::CredentialForbidden(crate::error::CredentialReason::MappingDisabled)
			} else {
				Error::CredentialUnauthorized(crate::error::CredentialReason::Revoked)
			});
		}
		if expires <= super::dashboard_administration::database_time(tx).await? {
			return Err(Error::CredentialUnauthorized(
				crate::error::CredentialReason::Expired,
			));
		}
		Ok((id, tenant, subject))
	}

	pub(crate) async fn lock_valid(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		tenant: &str,
		subject: &str,
		policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Result<Option<(Uuid, Uuid, i64)>> {
		// Discover parent and mapped identity unlocked first so locks follow
		// canonical order: DashboardIdentities (510) -> AuthorizationCredentials
		// (520, ascending UUID) -> DashboardMappings (530) (ADR 0256).
		let (sql, values) = Query::select()
			.columns(["parent_id", "mapping_id"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let preview = tx.fetch_optional(&sql, convert_values(values)).await?;
		let (preview_parent, preview_mapping): (Option<Uuid>, Option<Uuid>) = match preview {
			Some(row) => {
				let data = QueryRow::from_backend_row(row);
				(data.get("parent_id"), data.get("mapping_id"))
			}
			None => {
				Self::explain_ended(tx, id, tenant, subject).await?;
				return Err(Error::Unauthorized);
			}
		};
		let (sql, values) = Query::select()
			.column(Alias::new("identity_id"))
			.from(Alias::new(DashboardMapping::table_name()))
			.and_where(match preview_mapping {
				Some(mapping) => Expr::col("id").eq(Expr::value(mapping)),
				None => Expr::col("credential_id").eq(Expr::value(id)),
			})
			.build(PostgresQueryBuilder);
		let preview_identity: Option<Uuid> = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.and_then(|row| QueryRow::from_backend_row(row).get("identity_id"));
		let locked_identity = match preview_identity {
			Some(identity) => {
				use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
				let keys = vec![LockKey::Uuid(identity)];
				let behavior =
					lock_order::late_in(tx, LockResource::DashboardIdentities, &keys).await?;
				lock_order::query_optional(
					tx,
					LockResource::DashboardIdentities,
					keys,
					LockMode::KeyShare,
					behavior,
					Query::select()
						.columns(["issuer", "last_valid_at", "disabled_at"].map(Alias::new))
						.from(Alias::new(DashboardIdentity::table_name()))
						.and_where(Expr::col("id").eq(Expr::value(identity)))
						.to_owned(),
					None,
				)
				.await?
				.map(crate::database::native::Row::into_inner)
			}
			None => None,
		};
		let lock_child = async |tx: &mut dyn TransactionExecutor| -> Result<bool> {
			crate::database::lock_order::gateway_found_late(
				tx,
				crate::database::lock_order::GatewayLock::Credential {
					id,
					subject: subject.to_owned(),
					parent: false,
				},
			)
			.await
		};
		let lock_parent_row =
			async |tx: &mut dyn TransactionExecutor, parent: Uuid| -> Result<bool> {
				crate::database::lock_order::gateway_found_late(
					tx,
					crate::database::lock_order::GatewayLock::Credential {
						id: parent,
						subject: subject.to_owned(),
						parent: true,
					},
				)
				.await
			};
		if let Some(parent) = preview_parent
			&& parent < id
		{
			let parent_ok = lock_parent_row(tx, parent).await?;
			if !lock_child(tx).await? {
				Self::explain_ended(tx, id, tenant, subject).await?;
				return Err(Error::Unauthorized);
			}
			if !parent_ok {
				return Err(Error::CredentialUnauthorized(
					crate::error::CredentialReason::ParentEnded,
				));
			}
		} else if !lock_child(tx).await? {
			Self::explain_ended(tx, id, tenant, subject).await?;
			return Err(Error::Unauthorized);
		}
		let (sql, values) = Query::select()
			.columns(["id", "parent_id", "mapping_id"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("subject").eq(Expr::value(subject)))
			.and_where(Expr::col("revoked_at").is_null())
			.and_where(Expr::col("expires_at").gt(SimpleExpr::FunctionCall(
				"clock_timestamp".into_iden(),
				vec![],
			)))
			.build(PostgresQueryBuilder);
		let Some(credential) = tx.fetch_optional(&sql, convert_values(values)).await? else {
			Self::explain_ended(tx, id, tenant, subject).await?;
			return Err(Error::Unauthorized);
		};
		let credential = QueryRow::from_backend_row(credential).data;
		let issued_through: Option<Uuid> =
			serde_json::from_value(credential["mapping_id"].clone())?;
		let actual_parent: Option<Uuid> = serde_json::from_value(credential["parent_id"].clone())?;
		if actual_parent != preview_parent || issued_through != preview_mapping {
			return Err(Error::Unauthorized);
		}
		if let Some(parent) = actual_parent {
			if !lock_parent_row(tx, parent).await? {
				return Err(Error::CredentialUnauthorized(
					crate::error::CredentialReason::ParentEnded,
				));
			}
			let (sql, values) = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(parent)))
				.and_where(Expr::col("tenant").eq(tenant))
				.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values))
				.await?
				.ok_or(Error::CredentialUnauthorized(
					crate::error::CredentialReason::ParentEnded,
				))?;
		}
		let mapping_lock = match issued_through {
			Some(mapping) => crate::database::lock_order::GatewayLock::Mapping(mapping),
			None => crate::database::lock_order::GatewayLock::CredentialMapping(id),
		};
		if !crate::database::lock_order::gateway_found_late(tx, mapping_lock).await? {
			return if issued_through.is_some() || preview_identity.is_some() {
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))
			} else {
				Ok(None)
			};
		}
		// orm-query-exception: read the gateway-locked projection through the transaction executor.
		let (sql, values) = Query::select()
			.columns(["id", "revision", "identity_id", "enabled", "tenant"].map(Alias::new))
			.from(Alias::new(DashboardMapping::table_name()))
			.and_where(match issued_through {
				Some(mapping) => Expr::col("id").eq(Expr::value(mapping)),
				None => Expr::col("credential_id").eq(Expr::value(id)),
			})
			.build(PostgresQueryBuilder);
		if let Some(mapping) = tx.fetch_optional(&sql, convert_values(values)).await? {
			if !mapping
				.get::<bool>("enabled")
				.map_err(FrameworkError::from)?
			{
				return Err(Error::CredentialForbidden(
					crate::error::CredentialReason::MappingDisabled,
				));
			}
			let mapping_tenant: String = mapping.get("tenant").map_err(FrameworkError::from)?;
			if mapping_tenant != tenant {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let identity: Uuid = mapping.get("identity_id").map_err(FrameworkError::from)?;
			let locked = if preview_identity == Some(identity) {
				locked_identity.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))?
			} else {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			};
			let identity_row = QueryRow::from_backend_row(locked).data;
			let disabled: Option<DateTime<Utc>> =
				serde_json::from_value(identity_row["disabled_at"].clone())?;
			let valid: Option<DateTime<Utc>> =
				serde_json::from_value(identity_row["last_valid_at"].clone())?;
			let issuer: String = serde_json::from_value(identity_row["issuer"].clone())?;
			crate::authorization::identity::require_dashboard_mapping(
				policy,
				&issuer,
				&mapping_tenant,
			)?;
			crate::authorization::identity::validate_local_status(
				policy,
				Some((issuer, valid, disabled)),
			)?;
			return Ok(Some((
				identity,
				mapping.get("id").map_err(FrameworkError::from)?,
				mapping.get("revision").map_err(FrameworkError::from)?,
			)));
		}
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
	}
}

pub(crate) async fn authority_control(tx: &mut dyn TransactionExecutor) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value("aidash.transaction_control").into(),
				Expr::value("authority").into(),
				Expr::value(true).into(),
			],
		))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

use reinhardt::query::IntoValue;
