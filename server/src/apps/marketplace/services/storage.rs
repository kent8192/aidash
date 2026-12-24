use super::*;
use crate::{Error, Result, authorization::access::Access};
use reinhardt::query::{Alias, Expr, JoinType, PostgresQueryBuilder, Query, TableRef};

pub(super) async fn with_deployment_administrator<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	browser: Option<&crate::dashboard_auth::BrowserOrigin>,
	work: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> Result<T>,
) -> Result<T> {
	let browser = crate::dashboard_auth::required_origin(browser)?;
	let scope = crate::authorization::identity::Actor::DeploymentAdministrator.tenancy()?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			browser
				.require_deployment_administrator(tx.as_mut(), true)
				.await?;
			let value = work(tx).await?;
			browser
				.require_deployment_administrator(tx.as_mut(), false)
				.await?;
			Ok(value)
		})
		.await
}

/// One distribution lock orders audience/consent changes, absent-row creation,
/// publication and installation mappings. Credential/policy locks precede it;
/// catalog locks follow it. No network/provider work occurs inside this lease
/// except the in-process Read dependency checks of other Nodes of this Deployment
/// (#751), which share the lock of the reader they serve and request none.
/// This deliberately favors a simple verifiable lock order over write throughput.
pub(crate) async fn lock(
	tx: &mut crate::database::native::Transaction,
	exclusive: bool,
) -> Result<()> {
	// A peer serving a caller that holds this lock is covered by it. Its own shared
	// request would queue behind a writer that waits for that caller, and the caller
	// waits for the peer until the check's limit (#751).
	if !exclusive && crate::database::native::distribution::caller_holds() {
		return Ok(());
	}
	let key = crate::database::lock_order::LockKey::Int(74_003_201);
	let args = vec![Expr::value(74_003_201_i64).into()];
	if exclusive {
		crate::database::lock_order::advisory_xact(
			&mut **tx,
			crate::database::lock_order::LockResource::AdvisoryDistribution,
			key,
			args,
		)
		.await?;
	} else {
		// A reader often learns the entry it needs from a Thread or Task whose lock
		// ranks after this one. It then asks without waiting (ADR 0256 section 1.8).
		crate::database::lock_order::queries::advisory_xact_shared_late(
			&mut **tx,
			crate::database::lock_order::LockResource::AdvisoryDistribution,
			key,
			args,
		)
		.await?;
	}
	tx.distribution().take();
	Ok(())
}
pub(crate) async fn writer(tx: &mut crate::database::native::Transaction) -> Result<()> {
	crate::database::native::query(
		&Query::select()
			.expr(Expr::cust(
				"set_config('aidash.marketplace_writer','1',true)",
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}
async fn prepare_marketplace_access(
	access: &mut Access,
	identity: &crate::authorization::identity::SubjectIdentity,
	write: bool,
) -> Result<()> {
	access.marketplace_audit = Some(
		serde_json::json!({"request_id":Uuid::new_v4(),"tenant":identity.tenant,"actor":identity.subject,"credential_id":identity.credential_id,"policy_revision":access.snapshot.revision,"authority":{}}),
	);
	lock(&mut access.tx, write).await?;
	if write {
		writer(&mut access.tx).await?;
	}
	Ok(())
}

pub(super) async fn with_access<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	write: bool,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	Access::scoped(outside, store, identity, async |access| {
		prepare_marketplace_access(access, identity, write).await?;
		work(access).await
	})
	.await
}

/// Installing a version can also carry an approval and change Agent subjects.
pub(super) async fn with_install_access<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	Access::scoped_change(
		outside,
		store,
		identity,
		&["marketplace.install"],
		async |access| {
			prepare_marketplace_access(access, identity, true).await?;
			work(access).await
		},
	)
	.await
}

/// Locks already protect revocation. Time-based expiry is checked again at the
/// actual handoff without reacquiring locks behind a waiting exclusive revoker.
pub(super) async fn credential_current(access: &mut Access) -> Result<()> {
	let valid: bool = {
		let query_bind_1 = access.identity.credential_id;
		crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust(
					"expires_at>clock_timestamp() AND revoked_at IS NULL",
				))
				.from(Alias::new("authorization_credentials"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **access.tx)
		.await?
	};
	if !valid {
		return Err(Error::Unauthorized);
	}
	access
		.identity
		.session_current(&mut access.tx, false)
		.await?;
	// Mapping/identity rows are already locked by Access. Only the clock can
	// advance an Account Status deadline while those locks are held.
	let current: Option<(String, bool, bool)> = {
		let query_bind_1 = access.identity.credential_id;
		crate::database::native::query_as(
			&Query::select()
				.column((Alias::new("i"), Alias::new("issuer")))
				.expr_as(Expr::cust("i.disabled_at IS NULL"), Alias::new("enabled"))
				.expr_as(
					Expr::cust(
						"coalesce(i.last_valid_at>clock_timestamp()-interval '15 minutes', false)",
					),
					Alias::new("fresh"),
				)
				.from_as(Alias::new("dashboard_mappings"), Alias::new("m"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("dashboard_identities"), Alias::new("i")),
					Expr::cust("m.identity_id=i.id"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(m.credential_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["issuer", "enabled", "fresh"])
		.fetch_optional(&mut **access.tx)
		.await?
	};
	let common = access
		.tx
		.pool()
		.dashboard_policy()
		.is_some_and(|policy| policy.authority.is_some());
	if current.is_some_and(|(issuer, enabled, fresh)| {
		!enabled || (!common && crate::authorization::identity::reports_status(&issuer) && !fresh)
	}) {
		return Err(Error::IdentityStatusUnavailable);
	}
	Ok(())
}

/// Separate Deployment Administrator-only audit metadata; never policy input or a subject event.
pub(crate) fn operation(access: &mut Access, name: &str, resource: Value, request: Option<Uuid>) {
	if let Some(audit) = &mut access.marketplace_audit
		&& audit.get("operation").is_none()
	{
		audit["operation"] = Value::String(name.into());
		audit["resource"] = resource;
		audit["idempotency_key"] = serde_json::json!(request);
	}
}
pub(crate) fn authority(access: &mut Access, name: String, revision: i64) {
	if let Some(audit) = &mut access.marketplace_audit {
		audit["authority"][name] = serde_json::json!(revision);
	}
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;
