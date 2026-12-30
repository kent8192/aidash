//! Creating Tenants. Every Tenant, including a Personal Tenant and one a
//! Deployment Administrator creates, gets a root record under a name Aidash
//! draws (ADR 0050) and an initial policy.
use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, AuthorizationBundle, AuthorizationCredential,
	DashboardMapping, Tenant, database_time,
};
use crate::{Error, Result};
use aidash_domain::identity::tenancy::{self, OWNER, TenantName};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{AtomicTransaction, Model};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, IntoValue, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;

/// Who creates a Tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Creator {
	/// A Tenant Creator: the External Identity receives the first Mapping.
	Identity(Uuid),
	/// A named Deployment Administrator using a Host Access token or browser session.
	/// Nobody is mapped into the new Tenant.
	DeploymentAdministrator(Uuid),
	/// Host Access bootstraps administration.
	HostAccess,
}

impl Creator {
	pub(crate) fn kind(self) -> &'static str {
		match self {
			Self::Identity(_) => "identity",
			Self::DeploymentAdministrator(_) => "deployment_administrator",
			Self::HostAccess => "host_access",
		}
	}
	pub(crate) fn identity(self) -> Option<Uuid> {
		match self {
			Self::Identity(identity) | Self::DeploymentAdministrator(identity) => Some(identity),
			Self::HostAccess => None,
		}
	}
	/// The first policy revision's actor.
	fn revision_actor(self) -> String {
		match self {
			Self::Identity(identity) => format!("oidc:{identity}"),
			Self::DeploymentAdministrator(identity) => {
				format!("deployment_administrator:oidc:{identity}")
			}
			Self::HostAccess => "host_access".into(),
		}
	}
}

/// A created Tenant and, for a Tenant Creator, its first Mapping.
#[derive(Debug, Clone)]
pub(crate) struct Created {
	pub name: String,
	pub label: String,
	pub created_at: DateTime<Utc>,
	pub mapping: Option<Uuid>,
}

/// Serializes one External Identity's creations so concurrent requests at a
/// limit cannot all pass the count.
pub(crate) async fn lock_creator(tx: &mut dyn TransactionExecutor, identity: Uuid) -> Result<()> {
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryTenantCreation,
		crate::database::lock_order::LockKey::Uuid(identity),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(identity.to_string()).into(),
				Expr::value(23_800_238_i64).into(),
			],
		)],
	)
	.await
}

/// The creation times within the last hour, and the number not purged, of the
/// Tenants `identity` created through the Tenant creation API. Personal
/// Tenants never count. Both are bounded queries: the total is counted in
/// the database and only the last hour's rows are read, so the work held
/// under the creator's lock does not grow with every Tenant it ever made.
pub(crate) async fn creations(
	tx: &mut AtomicTransaction,
	identity: Uuid,
	now: DateTime<Utc>,
) -> Result<(Vec<DateTime<Utc>>, u32)> {
	let created = || {
		Tenant::objects()
			.filter(Tenant::field_created_by_kind().eq("identity".to_owned()))
			.filter(Tenant::field_created_by_identity_id().eq(Some(identity)))
			.filter(Tenant::field_personal().eq(false))
	};
	// A Tenant still in its grace period counts; a purged one frees its slot.
	let tenants = Alias::new(Tenant::table_name());
	let deletions = Alias::new("d");
	let purged = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(
			Alias::new(crate::apps::identity::models::TenantDeletion::table_name()),
			deletions.clone(),
		)
		.and_where(
			Expr::col((deletions.clone(), Alias::new("tenant")))
				.equals((tenants.clone(), Alias::new("name"))),
		)
		.and_where(Expr::col((deletions, Alias::new("purged_at"))).is_not_null())
		.to_owned();
	let (sql, values) = Query::select()
		.expr_as(Expr::cust("count(*)"), Alias::new("total"))
		.from(tenants)
		.and_where(Expr::col("created_by_kind").eq(Expr::value("identity")))
		.and_where(Expr::col("created_by_identity").eq(Expr::value(identity)))
		.and_where(Expr::col("personal").eq(Expr::value(false)))
		.and_where(Expr::exists(purged).not())
		.build(PostgresQueryBuilder);
	let total: i64 = TransactionExecutor::fetch_one(tx, &sql, convert_values(values))
		.await?
		.get("total")
		.map_err(reinhardt::core::exception::Error::from)?;
	let recent = created()
		.filter(Tenant::field_created_at().gt(now - chrono::Duration::hours(1)))
		.all_with_db(tx)
		.await?
		.into_iter()
		.map(|tenant| tenant.created_at)
		.collect();
	Ok((recent, u32::try_from(total).unwrap_or(u32::MAX)))
}

/// Inserts a root record under a freshly drawn name. A collision draws again;
/// a name taken once is never reused, because root records are never deleted.
async fn insert_root(
	tx: &mut dyn TransactionExecutor,
	label: &str,
	personal: bool,
	creator: Creator,
) -> Result<(String, DateTime<Utc>)> {
	let now = database_time(tx).await?;
	// A new Tenant starts in its creator's zone, when one is known (#1867).
	let default_time_zone = match creator.identity() {
		Some(identity) => super::time_zones::person(tx, identity).await?,
		None => None,
	};
	for _ in 0..8 {
		let name = TenantName::from_entropy(*Uuid::new_v4().as_bytes()).into_string();
		// The drawn name is new, so nobody else can hold this row, and reading
		// it again in this transaction follows no lock order (ADR 0256).
		let inserted = crate::database::lock_order::execute_fresh_row(
			&mut *tx,
			crate::database::lock_order::LockResource::Tenants,
			crate::database::lock_order::LockKey::Text(name.clone()),
			None,
			|insert| {
				insert
					.columns(
						[
							"name",
							"label",
							"personal",
							"created_at",
							"created_by_kind",
							"created_by_identity",
							"default_time_zone",
						]
						.map(Alias::new),
					)
					.values_panic([
						IntoValue::into_value(name.clone()),
						IntoValue::into_value(label.to_owned()),
						IntoValue::into_value(personal),
						IntoValue::into_value(now),
						IntoValue::into_value(creator.kind()),
						IntoValue::into_value(creator.identity()),
						IntoValue::into_value(default_time_zone.clone()),
					])
					.on_conflict(
						OnConflict::column(Alias::new("name"))
							.do_nothing()
							.to_owned(),
					);
			},
		)
		.await?;
		if inserted == 1 {
			return Ok((name, now));
		}
	}
	Err(Error::Conflict("no free Tenant name was drawn".into()))
}

/// Creates a Tenant with the initial policy. A Tenant Creator is mapped to the
/// subject `owner` in `administrators` through a non-exported browser
/// credential, as an approved Registration Request would be.
pub(crate) async fn create(
	tx: &mut AtomicTransaction,
	node: &str,
	label: &str,
	personal: bool,
	creator: Creator,
) -> Result<Created> {
	let label = tenancy::label(label)?;
	let (name, created_at) = insert_root(tx, &label, personal, creator).await?;
	let default_node = super::nodes::create_default(tx, &name, creator).await?;
	let mut bundle = if personal {
		tenancy::personal_initial_policy(&name)?
	} else {
		tenancy::initial_policy(
			&name,
			matches!(creator, Creator::Identity(_) | Creator::HostAccess),
		)?
	};
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&aidash_domain::nodes::DeploymentId::parse(node)?.node(default_node.name),
	);
	AuthorizationBundle::replace(
		tx,
		&name,
		0,
		serde_json::to_value(&bundle)?,
		&creator.revision_actor(),
		None,
	)
	.await?;
	let tenant_name = aidash_domain::tenancy::TenantName::new(name.clone())?;
	crate::apps::registry::repositories::seed_tenant(tx, node, &tenant_name).await?;
	crate::apps::registry::repositories::preinstall_office_skills(tx, &tenant_name).await?;
	crate::apps::tenant_apps::builtin_placements::ensure(&mut *tx, &name).await?;
	let mapping = match creator {
		Creator::Identity(identity) => Some(map_owner(tx, &name, identity).await?),
		Creator::DeploymentAdministrator(_) | Creator::HostAccess => None,
	};
	let actor = match creator {
		Creator::HostAccess => AdministrationActor::HostAccess,
		Creator::Identity(identity) => AdministrationActor::Identity {
			identity,
			mapping: None,
		},
		Creator::DeploymentAdministrator(identity) => {
			AdministrationActor::DeploymentAdministrator { identity }
		}
	};
	actor
		.record(
			tx,
			AdministrationEvent {
				action: "tenant.create",
				// Only a Tenant Creator is the identity the creation concerns;
				// a Deployment Administrator's identity is the actor alone.
				identity: match creator {
					Creator::Identity(identity) => Some(identity),
					Creator::DeploymentAdministrator(_) | Creator::HostAccess => None,
				},
				registration: None,
				mapping,
				tenant: Some(&name),
				subject: mapping.map(|_| OWNER),
				invitation: None,
			},
		)
		.await?;
	Ok(Created {
		name,
		label,
		created_at,
		mapping,
	})
}

async fn map_owner(tx: &mut AtomicTransaction, tenant: &str, identity: Uuid) -> Result<Uuid> {
	// This non-exported credential uses the existing dashboard marker so
	// credential listing and revocation continue to exclude browser secrets.
	let credential = AuthorizationCredential::issue(
		tx,
		tenant,
		OWNER,
		crate::apps::identity::services::oidc::digest(
			&crate::apps::identity::services::oidc::random_secret(),
		),
		3650 * 24 * 60 * 60,
		"dashboard-oidc",
		None,
	)
	.await?;
	let mapping = DashboardMapping::build()
		.id(Uuid::new_v4())
		.identity(identity)
		.tenant(tenant.to_owned())
		.subject(OWNER.to_owned())
		.credential(credential.id)
		.enabled(true)
		.revision(1)
		.finish();
	DashboardMapping::objects()
		.create_with_conn(tx, &mapping)
		.await?;
	Ok(mapping.id)
}

/// Root records listed per page.
const PAGE: usize = 200;

/// One page of root records, newest first, for Deployment Administrators.
/// Both keys descend, so `tenants_created` serves the order backwards.
pub(crate) async fn list(tx: &mut AtomicTransaction, offset: u64) -> Result<Vec<Tenant>> {
	Ok(Tenant::objects()
		.order_by(&["-created_at", "-name"])
		.limit(PAGE)
		.offset(usize::try_from(offset).unwrap_or(usize::MAX))
		.all_with_db(tx)
		.await?)
}

pub(crate) async fn label(tx: &mut AtomicTransaction, tenant: &str) -> Result<Option<String>> {
	Ok(labels(tx, vec![tenant.to_owned()])
		.await?
		.remove(tenant)
		.flatten())
}

/// The labels of `names`, for showing Tenants to people mapped into them.
pub(crate) async fn labels(
	tx: &mut AtomicTransaction,
	names: Vec<String>,
) -> Result<std::collections::BTreeMap<String, Option<String>>> {
	if names.is_empty() {
		return Ok(Default::default());
	}
	// orm-query-exception: full Tenant reads include server-only home_cell.
	let sql = Query::select()
		.columns(["name", "label"].map(Alias::new))
		.from(Alias::new(Tenant::table_name()))
		.and_where(Expr::col("name").is_in(names))
		.to_string(PostgresQueryBuilder);
	crate::database::native::query(&sql)
		.fetch_all(tx)
		.await?
		.into_iter()
		.map(|row| Ok((row.try_get("name")?, row.try_get("label")?)))
		.collect()
}

/// The Tenants among `names` that have a root record and no Tenant Deletion in
/// force, for writing rows a purge would otherwise leave behind.
pub(crate) async fn undeleted(
	tx: &mut AtomicTransaction,
	names: Vec<String>,
) -> Result<std::collections::BTreeSet<String>> {
	let existing = labels(tx, names).await?.into_keys().collect::<Vec<_>>();
	let deleted = super::tenant_deletions::current_of(tx, existing.clone()).await?;
	Ok(existing
		.into_iter()
		.filter(|name| !deleted.contains_key(name))
		.collect())
}

/// Changes a Tenant label. The caller has checked `tenant.update`.
pub(crate) async fn relabel(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	label: &str,
) -> Result<String> {
	let label = tenancy::label(label)?;
	let (sql, values) = Query::update()
		.table(Alias::new(Tenant::table_name()))
		.value_expr(Alias::new("label"), Expr::value(label.clone()))
		.and_where(Expr::col("name").eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(Error::NotFound("tenant".into()));
	}
	Ok(label)
}
