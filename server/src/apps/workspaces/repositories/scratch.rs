//! Scratch Space persistence on a caller-owned Tenant transaction.
use std::collections::{BTreeMap, BTreeSet};

use aidash_application::ports::capabilities::execution_pod::RunStopReason;
use aidash_domain::{
	Run,
	nodes::NodeName,
	policy::SubjectKind,
	scratch::{HostAllowlist, ScratchCeilings, ScratchSettings, ScratchSpace, ScratchState},
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use uuid::Uuid;

use crate::apps::workspaces::models::{
	ScratchSpace as SpaceRecord, ScratchSpaceHeartbeat, ScratchSpaceMember as MemberRecord,
	ScratchSpaceSettings as SettingsRecord,
};
use crate::{
	Error, Result,
	apps::{execution::repositories::egress, identity::services::access::Access},
	store::Store,
};

/// Resolve an operator-named Space before opening its Tenant transaction.
pub(crate) async fn tenant_by_id(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	id: Uuid,
) -> Result<String> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ScratchSpaceTenant);
	let tenant: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(pool.in_scope_with(outside, &scope))
	.await?;
	tenant.ok_or_else(|| Error::NotFound("Scratch Space".into()))
}

/// Locks the row before loading dependent settings and members. The Tenant is
/// always the caller's scoped Tenant, never supplied by an API request.
pub(crate) async fn load(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<ScratchSpace>> {
	load_with_lock(
		tx,
		tenant,
		id,
		Some(crate::database::lock_order::LockMode::NoKeyUpdate),
	)
	.await
}

/// Reads without a lock, for a check that decides nothing about the row's future.
pub(crate) async fn read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<ScratchSpace>> {
	load_with_lock(tx, tenant, id, None).await
}

/// Hold membership, state and settings stable until the caller commits.
pub(crate) async fn hold_for_use(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<ScratchSpace>> {
	load_with_lock(
		tx,
		tenant,
		id,
		Some(crate::database::lock_order::LockMode::Share),
	)
	.await
}

async fn load_with_lock(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	lock: Option<crate::database::lock_order::LockMode>,
) -> Result<Option<ScratchSpace>> {
	let mut query = Query::select();
	query
		.columns(
			[
				"id",
				"is_default",
				"node",
				"name",
				"creator",
				"state",
				"revision",
				"wipe_generation",
				"wipe_completed_generation",
				"created_at",
			]
			.map(Alias::new),
		)
		.expr_as(last_used_at(), Alias::new("last_used_at"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let row = if let Some(lock) = lock {
		let resource = crate::database::lock_order::LockResource::ScratchSpaces;
		let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
		let behavior = if crate::database::sweep::active() {
			Some(crate::database::lock_order::NonBlocking::Nowait)
		} else {
			// The Item Judge discovers Spaces from participant bindings after
			// authority checks. A late read must return 55P03 to the owner.
			crate::database::lock_order::late_in(tx, resource, &keys).await?
		};
		crate::database::lock_order::query_optional(tx, resource, keys, lock, behavior, query, None)
			.await?
			.map(crate::database::native::Row::into_inner)
	} else {
		let (sql, values) = query.build(PostgresQueryBuilder);
		tx.fetch_optional(&sql, convert_values(values)).await?
	};
	let Some(row) = row else {
		return Ok(None);
	};
	let err = reinhardt::core::exception::Error::from;
	let node: String = row.get("node").map_err(err)?;
	let state: String = row.get("state").map_err(err)?;
	let settings = crate::apps::workspaces::models::ScratchSpaceSettings::objects()
		.filter(crate::apps::workspaces::models::ScratchSpaceSettings::field_tenant().eq(tenant))
		.filter(crate::apps::workspaces::models::ScratchSpaceSettings::field_space_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(err)?
		.pop()
		.ok_or_else(|| Error::NotFound("Scratch Space settings".into()))?
		.settings
		.0;
	let members: BTreeSet<String> = MemberRecord::objects()
		.filter(MemberRecord::field_tenant().eq(tenant))
		.filter(MemberRecord::field_space_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(err)?
		.into_iter()
		.map(|row| row.subject)
		.collect();
	Ok(Some(ScratchSpace {
		is_default: row.get("is_default").map_err(err)?,
		id,
		node: node.parse()?,
		name: row.get("name").map_err(err)?,
		creator: row.get("creator").map_err(err)?,
		state: serde_json::from_value::<ScratchState>(Value::String(state))?,
		revision: row.get("revision").map_err(err)?,
		wipe_generation: row.get("wipe_generation").map_err(err)?,
		wipe_completed_generation: row.get("wipe_completed_generation").map_err(err)?,
		settings: serde_json::from_value::<ScratchSettings>(settings)?,
		members,
		created_at: row.get("created_at").map_err(err)?,
		last_used_at: row.get("last_used_at").map_err(err)?,
	}))
}

/// Insert a space and its settings/members in the same transaction.
pub(crate) async fn insert(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: &ScratchSpace,
) -> Result<()> {
	let err = reinhardt::core::exception::Error::from;
	let state = serde_json::to_value(space.state)?
		.as_str()
		.ok_or_else(|| Error::Invalid("invalid Scratch Space state".into()))?
		.to_owned();
	let row = SpaceRecord::build()
		.is_default(space.is_default)
		.id(space.id)
		.tenant(tenant.to_owned())
		.node(space.node.as_str().to_owned())
		.name(space.name.clone())
		.creator(space.creator.clone())
		.state(state)
		.revision(space.revision)
		.wipe_generation(space.wipe_generation)
		.wipe_completed_generation(space.wipe_completed_generation)
		.created_at(space.created_at)
		.last_used_at(space.last_used_at)
		.finish();
	SpaceRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(err)?;
	let settings = SettingsRecord::build()
		.space_id(space.id)
		.tenant(tenant.to_owned())
		.settings(reinhardt::db::orm::Json(serde_json::to_value(
			&space.settings,
		)?))
		.finish();
	SettingsRecord::objects()
		.insert_with_executor(tx, &settings)
		.await
		.map_err(err)?;
	write_members(tx, tenant, space).await
}

async fn write_members(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: &ScratchSpace,
) -> Result<()> {
	let err = reinhardt::core::exception::Error::from;
	let rows = MemberRecord::objects()
		.filter(MemberRecord::field_tenant().eq(tenant))
		.filter(MemberRecord::field_space_id().eq(space.id))
		.all_with_executor(tx)
		.await
		.map_err(err)?;
	let existing: BTreeSet<_> = rows.iter().map(|row| row.subject.clone()).collect();
	for row in rows {
		if !space.members.contains(&row.subject) {
			MemberRecord::objects()
				.delete_with_executor(tx, row.id)
				.await
				.map_err(err)?;
		}
	}
	for subject in space.members.difference(&existing) {
		let row = MemberRecord::build()
			.id(Uuid::new_v4())
			.tenant(tenant.to_owned())
			.space(space.id)
			.subject(subject.clone())
			.finish();
		MemberRecord::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(err)?;
	}
	Ok(())
}

/// Replace mutable fields while the caller holds the space row lock.
pub(crate) async fn save(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: &ScratchSpace,
) -> Result<()> {
	let err = reinhardt::core::exception::Error::from;
	let mut row = SpaceRecord::objects()
		.filter(SpaceRecord::field_tenant().eq(tenant))
		.filter(SpaceRecord::field_id().eq(space.id))
		.all_with_executor(tx)
		.await
		.map_err(err)?
		.pop()
		.ok_or_else(|| Error::NotFound("Scratch Space".into()))?;
	row.state = serde_json::to_value(space.state)?
		.as_str()
		.ok_or_else(|| Error::Invalid("invalid Scratch Space state".into()))?
		.to_owned();
	row.revision = space.revision;
	row.last_used_at = space.last_used_at;
	SpaceRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(err)?;
	let mut settings = SettingsRecord::objects()
		.filter(SettingsRecord::field_tenant().eq(tenant))
		.filter(SettingsRecord::field_space_id().eq(space.id))
		.all_with_executor(tx)
		.await
		.map_err(err)?
		.pop()
		.ok_or_else(|| Error::NotFound("Scratch Space settings".into()))?;
	let updated = serde_json::to_value(&space.settings)?;
	if settings.settings.0 != updated {
		settings.settings = reinhardt::db::orm::Json(updated);
		SettingsRecord::objects()
			.save_with_executor(tx, &settings)
			.await
			.map_err(err)?;
	}
	write_members(tx, tenant, space).await
}

#[cfg(test)]
async fn ids_on_node(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
) -> Result<Vec<Uuid>> {
	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("node").eq(Expr::value(node.to_owned())))
		.order_by(Alias::new("created_at"), reinhardt::query::Order::Asc)
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.build(PostgresQueryBuilder);
	let err = reinhardt::core::exception::Error::from;
	Ok(tx
		.fetch_all(&sql, convert_values(values))
		.await?
		.iter()
		.map(|row| row.get("id").map_err(err))
		.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Read only spaces visible to the caller, with bounded batch reads for their
/// settings and members. The SQL visibility filter precedes the limit.
async fn list_visible(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	person: &str,
) -> Result<Vec<ScratchSpace>> {
	let membership = Query::select()
		.column(Alias::new("space_id"))
		.from(Alias::new("scratch_space_members"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("subject").eq(person.to_owned()))
		.to_owned();
	let (sql, values) = Query::select()
		.columns(
			[
				"id",
				"is_default",
				"node",
				"name",
				"creator",
				"state",
				"revision",
				"wipe_generation",
				"wipe_completed_generation",
				"created_at",
			]
			.map(Alias::new),
		)
		.expr_as(last_used_at(), Alias::new("last_used_at"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("state").eq("active"))
		.and_where(
			Expr::col("is_default")
				.eq(true)
				.or(Expr::col("creator").eq(person.to_owned()))
				.or(Expr::col("id").in_subquery(membership)),
		)
		.order_by(Alias::new("is_default"), reinhardt::query::Order::Desc)
		.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.limit(500)
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;
	if rows.is_empty() {
		return Ok(Vec::new());
	}
	let err = reinhardt::core::exception::Error::from;
	let ids: Vec<Uuid> = rows
		.iter()
		.map(|row| row.get("id").map_err(err))
		.collect::<std::result::Result<_, _>>()?;
	let settings = SettingsRecord::objects()
		.filter(SettingsRecord::field_tenant().eq(tenant))
		.filter(SettingsRecord::field_space_id().is_in(ids.clone()))
		.all_with_executor(tx)
		.await
		.map_err(err)?;
	let mut settings: BTreeMap<_, _> = settings
		.into_iter()
		.map(|row| (row.space_id, row.settings.0))
		.collect();
	let member_rows = MemberRecord::objects()
		.filter(MemberRecord::field_tenant().eq(tenant))
		.filter(MemberRecord::field_space_id().is_in(ids))
		.all_with_executor(tx)
		.await
		.map_err(err)?;
	let mut members: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
	for row in member_rows {
		members.entry(row.space_id).or_default().insert(row.subject);
	}
	let mut spaces = Vec::with_capacity(rows.len());
	for row in rows {
		let id: Uuid = row.get("id").map_err(err)?;
		let node: String = row.get("node").map_err(err)?;
		let state: String = row.get("state").map_err(err)?;
		spaces.push(ScratchSpace {
			is_default: row.get("is_default").map_err(err)?,
			id,
			node: node.parse()?,
			name: row.get("name").map_err(err)?,
			creator: row.get("creator").map_err(err)?,
			state: serde_json::from_value(Value::String(state))?,
			revision: row.get("revision").map_err(err)?,
			wipe_generation: row.get("wipe_generation").map_err(err)?,
			wipe_completed_generation: row.get("wipe_completed_generation").map_err(err)?,
			settings: serde_json::from_value(
				settings
					.remove(&id)
					.ok_or_else(|| Error::NotFound("Scratch Space settings".into()))?,
			)?,
			members: members.remove(&id).unwrap_or_default(),
			created_at: row.get("created_at").map_err(err)?,
			last_used_at: row.get("last_used_at").map_err(err)?,
		});
	}
	Ok(spaces)
}

/// Record a use in the Space's heartbeat row, never the Space row, so a
/// Tool transaction that records a use does not hold the Space against Pod
/// cleanup (#1847, ADR 0222). At most one write a minute. A heartbeat
/// another use is still writing is skipped rather than waited for; the next
/// use retries. The caller has already checked access and state.
async fn touch(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
	let active = Query::select()
		.expr(Expr::val(1))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("state").eq("active"))
		.to_owned();
	let stale = Query::select()
		.column("space_id")
		.from(HEARTBEATS)
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("space_id").eq(Expr::value(id)))
		.and_where(Expr::col("last_used_at").lt(Expr::value(now - chrono::Duration::minutes(1))))
		.and_where(Expr::exists(active.clone()))
		.to_owned();
	if crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::ScratchSpaceHeartbeats,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		stale,
		None,
	)
	.await?
	.is_some()
	{
		let (sql, values) = Query::update()
			.table(Alias::new(HEARTBEATS))
			.value(Alias::new("last_used_at"), now)
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("space_id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			> 0
		{
			return Ok(());
		}
	}
	// A fresh or busy heartbeat needs no insert. A plain read sees the
	// committed row even when another Tool holds its update lock.
	if !ScratchSpaceHeartbeat::objects()
		.filter(ScratchSpaceHeartbeat::field_tenant().eq(tenant))
		.filter(ScratchSpaceHeartbeat::field_space_id().eq(id))
		.values(&["space_id"])
		.rows_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.is_empty()
	{
		return Ok(());
	}
	// Another Tool's first insert may still be invisible. Wait at most 1 ms.
	// The savepoint keeps the refusal from aborting the Tool's transaction,
	// and rolling back to it also restores `lock_timeout`.
	let existing = Query::select()
		.expr(Expr::val(1))
		.from(HEARTBEATS)
		.and_where(Expr::col("space_id").eq(Expr::value(id)))
		.to_owned();
	let source = Query::select()
		.column("id")
		.column("tenant")
		.expr(Expr::value(now))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("state").eq("active"))
		.and_where(Expr::exists(existing).not())
		.to_owned();
	let sql = Query::insert()
		.into_table(Alias::new(HEARTBEATS))
		.columns(["space_id", "tenant", "last_used_at"].map(Alias::new))
		.from_subquery(source)
		.on_conflict(
			reinhardt::query::OnConflict::column(Alias::new("space_id"))
				.do_nothing()
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	tx.savepoint(HEARTBEAT_SAVEPOINT).await?;
	let previous =
		crate::database::authority_change::current_setting(&mut *tx, "lock_timeout").await?;
	crate::database::authority_change::set_local(&mut *tx, "lock_timeout", "1ms".into()).await?;
	let inserted: Result<_> = tx.execute(&sql, Vec::new()).await.map_err(Into::into);
	match inserted {
		Ok(_) => {
			crate::database::authority_change::set_local(&mut *tx, "lock_timeout", previous)
				.await?;
			tx.release_savepoint(HEARTBEAT_SAVEPOINT).await?;
		}
		Err(error) if error.has_database_code("55P03") => {
			tx.rollback_to_savepoint(HEARTBEAT_SAVEPOINT).await?;
			tx.release_savepoint(HEARTBEAT_SAVEPOINT).await?;
		}
		Err(error) => return Err(error),
	}
	Ok(())
}

const HEARTBEAT_SAVEPOINT: &str = "scratch_heartbeat";

/// The table a Tool records a Space's use in (#1847).
const HEARTBEATS: &str = "scratch_space_heartbeats";

/// A Space's last use: the later of its own column and its heartbeat row.
/// Postgres `GREATEST` ignores the NULL of a Space with no heartbeat yet.
fn last_used_at() -> Expr {
	Expr::cust(
		"GREATEST(\"scratch_spaces\".\"last_used_at\", (SELECT \"h\".\"last_used_at\" FROM \"scratch_space_heartbeats\" AS \"h\" WHERE \"h\".\"space_id\" = \"scratch_spaces\".\"id\"))",
	)
}

pub(crate) async fn delete(tx: &mut dyn TransactionExecutor, tenant: &str, id: Uuid) -> Result<()> {
	let err = reinhardt::core::exception::Error::from;
	let found = crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::ScratchSpaces,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(SpaceRecord::table_name()))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
		None,
	)
	.await?;
	if found.is_none() {
		return Err(Error::NotFound("Scratch Space".into()));
	}
	SpaceRecord::objects()
		.delete_with_executor(tx, id)
		.await
		.map_err(err)?;
	Ok(())
}

/// The Home person a Run executing here for another Home acts for: the credential's subject, or
/// for a Node of the Run's own Tenant the root of the chain its admission recorded (#751). It
/// keys the Delegated Run Scratch Space and the receiving Working Area, so both belong to one
/// person. Only this Run's own admission can name it, and the person must be on the caller's
/// chain.
pub(crate) async fn remote_person(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
) -> aidash_application::Result<String> {
	// A receiver may only allocate for its own already-admitted Run.
	// A shared lock keeps the admission from changing meanwhile without
	// blocking activation, which shares it too; the Node lock below
	// serializes first allocation.
	let tenant = access.identity.tenant.clone();
	let admission_query = Query::select()
		.column(Alias::new("credential_id"))
		.expr_as(
			Expr::cust("COALESCE(subject_chain[1], '')"),
			Alias::new("root_subject"),
		)
		.from(Alias::new("authorization_remote_admissions"))
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.clone())))
		.and_where(Expr::col("node").eq(Expr::value(run.node.as_str().to_owned())))
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
		.and_where(Expr::col("source_node").eq(Expr::value(run.home_node.clone())))
		.and_where(
			Expr::col("id").in_subquery(
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.clone())))
					.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("home_node").eq(Expr::value(run.home_node.clone())))
					.to_owned(),
			),
		)
		.to_owned();
	// Discover credential_id unlocked first so AuthorizationCredentials (520)
	// is locked before AuthorizationRemoteAdmissions (1337) (ADR 0256).
	let (sql, values) = admission_query.build(PostgresQueryBuilder);
	let discovered: Uuid = access
		.tx
		.fetch_optional(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?
		.get("credential_id")
		.map_err(reinhardt::core::exception::Error::from)
		.map_err(crate::Error::from)?;
	let locked_person = if discovered.is_nil() {
		None
	} else {
		let row = crate::database::lock_order::query_optional(
			access.tx.as_mut(),
			crate::database::lock_order::LockResource::AuthorizationCredentials,
			vec![crate::database::lock_order::LockKey::Uuid(discovered)],
			crate::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("subject"))
				.from(Alias::new("authorization_credentials"))
				.and_where(Expr::col("id").eq(Expr::value(discovered)))
				.and_where(Expr::col("tenant").eq(tenant.clone()))
				.and_where(Expr::col("revoked_at").is_null())
				.and_where(Expr::col("expires_at").gt(Expr::value(chrono::Utc::now())))
				.to_owned(),
			None,
		)
		.await?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))?;
		Some(row.try_get::<String>("subject")?)
	};
	let admission = crate::database::lock_order::query_optional(
		access.tx.as_mut(),
		crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::Share,
		None,
		admission_query,
		None,
	)
	.await?
	.ok_or(aidash_application::Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let credential: Uuid = admission.try_get("credential_id")?;
	if credential != discovered {
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let person: String = match locked_person {
		Some(subject) => subject,
		None => {
			// A Node of the Run's own Tenant acts for a subject of that Tenant
			// without a credential (ADR 0064), so the person who started the
			// work is the root of the chain the admission recorded (#751).
			let root: String = admission.try_get("root_subject")?;
			if root.is_empty() {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			root
		}
	};
	if !access.subjects.contains(&person) {
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(person)
}

/// Look up the Node's default space even after a Run loses authorization.
pub(crate) async fn default_space_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
) -> Result<Uuid> {
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("is_default").eq(true))
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar(&sql)
		.scalar_optional(tx)
		.await?
		.ok_or_else(|| Error::NotFound("Node Scratch Space".into()))
}

/// The Scratch Space a Thread was opened in. Threads a Card's team or
/// Subnode works in share it, so their Runs bind to the Card's space.
pub(crate) async fn thread_space_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<Uuid> {
	let sql = Query::select()
		.column(Alias::new("scratch_space_id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar(&sql)
		.scalar_optional(tx)
		.await?
		.ok_or_else(|| Error::NotFound("Thread Scratch Space".into()))
}

pub(crate) async fn create_default(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &NodeName,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
	insert(
		tx,
		tenant,
		&ScratchSpace {
			id: Uuid::new_v4(),
			is_default: true,
			node: node.clone(),
			name: "Node Scratch Space".into(),
			creator: String::new(),
			members: BTreeSet::new(),
			state: ScratchState::Active,
			revision: 0,
			wipe_generation: 0,
			wipe_completed_generation: 0,
			settings: ScratchSettings::for_node(),
			created_at: now,
			last_used_at: now,
		},
	)
	.await
}

/// Tasks with active Runs affected by wiping this Node's default space.
/// Remote Runs always use the default. A local Run uses its Thread's binding.
pub(crate) async fn running_tasks_in_default(
	access: &mut Access,
	space: &ScratchSpace,
) -> Result<Vec<Uuid>> {
	let tenant = access.identity.tenant.clone();
	let bound_threads = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(tenant.clone()))
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space.id)))
		.to_owned();
	let sql = Query::select()
		.distinct()
		.column(Alias::new("task_id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("node").eq(space.node.as_str().to_owned()))
		.and_where(Expr::col("control").eq("ACTIVE"))
		.and_where(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL", "WAITING"]))
		.and_where(
			Expr::col("home_node")
				.ne(format!("{}/{}", access.node_id, space.node))
				.or(Expr::col("thread_id").in_subquery(bound_threads)),
		)
		.order_by(Alias::new("task_id"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar(&sql)
		.scalar_all(&mut **access.tx)
		.await
}

/// The running Tasks in Threads bound to a named space that the caller may
/// read. A Thread the caller may not read is invisible (#1271 decision 8), so
/// its Tasks are neither listed nor counted (#724).
pub(crate) async fn running_tasks_in_named(
	access: &mut Access,
	space: &ScratchSpace,
) -> Result<Vec<Uuid>> {
	let tenant = access.identity.tenant.clone();
	let bound_threads = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(tenant.clone()))
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space.id)))
		.to_owned();
	let sql = Query::select()
		.distinct()
		.columns([Alias::new("task_id"), Alias::new("thread_id")])
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("control").eq("ACTIVE"))
		.and_where(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL", "WAITING"]))
		.and_where(Expr::col("thread_id").in_subquery(bound_threads))
		.order_by(Alias::new("task_id"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	let mut tasks = Vec::new();
	for row in rows {
		let task: Uuid = row.try_get("task_id")?;
		let thread: Uuid = row.try_get("thread_id")?;
		if !tasks.contains(&task) && access.allowed(thread, "thread.read").await? {
			tasks.push(task);
		}
	}
	Ok(tasks)
}

/// The titles of the given Duties in the caller's Tenant.
pub(crate) async fn duty_titles(
	access: &mut Access,
	ids: &[Uuid],
) -> Result<BTreeMap<Uuid, String>> {
	if ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let sql = Query::select()
		.columns([Alias::new("id"), Alias::new("title")])
		.from(Alias::new("duties"))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.clone()))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	let mut titles = BTreeMap::new();
	for row in rows {
		titles.insert(row.try_get("id")?, row.try_get("title")?);
	}
	Ok(titles)
}

/// Refuses a person's message to a Thread whose Scratch Space is out of
/// service, before it reaches an Agent or the Conductor: the Thread cannot run
/// there any more (#724 decision 6).
pub(crate) async fn require_thread_space(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<()> {
	if thread_space_deleted(tx, thread).await? {
		return Err(Error::Conflict(
			"This Thread's Scratch Space was deleted, so it cannot continue. Start a new Thread that references it."
				.into(),
		));
	}
	Ok(())
}

/// Whether the Scratch Space a Thread works in is out of service. Deleting a
/// named space now keeps its row as a tombstone in the `deleted` state. Spaces
/// deleted before #724 kept `cleared`, as did the named spaces that
/// `workspaces/0071_node_scratch_spaces` wiped; no `cleared` space returns to
/// `active` and `ScratchSpace::may_use` refuses it, so it counts as deleted
/// too. A physical row deletion is not observable from a surviving Thread,
/// because the foreign key for its space is `ON DELETE NO ACTION`; Tenant purge
/// removes the Threads too.
pub(crate) async fn thread_space_deleted(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<bool> {
	let sql = Query::select()
		.column(Alias::new("state"))
		.from(Alias::new("scratch_spaces"))
		.and_where(
			Expr::col("id").in_subquery(
				Query::select()
					.column(Alias::new("scratch_space_id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.to_owned(),
			),
		)
		.to_string(PostgresQueryBuilder);
	let state: Option<String> = crate::database::native::query_scalar(&sql)
		.scalar_optional(tx)
		.await?;
	Ok(space_state_deleted(state.as_deref()))
}

/// Only an `active` space can still run a Thread. A Thread with no space row
/// (none recorded) is not refused here.
fn space_state_deleted(state: Option<&str>) -> bool {
	state.is_some_and(|state| state != "active")
}

/// Wipes that failed in this process, with their failed attempts and when each may be tried
/// again. A wipe that keeps failing waits out its own backoff, so the others behind it in the
/// queue still run. The backoff is kept in memory: a restart retries every wipe at once.
type WipeRetries = std::collections::HashMap<Uuid, (i64, chrono::DateTime<chrono::Utc>)>;
static WIPE_RETRIES: std::sync::LazyLock<std::sync::Mutex<WipeRetries>> =
	std::sync::LazyLock::new(Default::default);

/// Wipes still waiting out their backoff.
fn deferred_wipes() -> Vec<reinhardt::query::Expr> {
	let now = chrono::Utc::now();
	WIPE_RETRIES
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.iter()
		.filter(|(_, (_, retry_at))| *retry_at > now)
		.map(|(id, _)| Expr::value(*id))
		.collect()
}

fn wipe_failed(id: Uuid) {
	let mut retries = WIPE_RETRIES
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	let entry = retries.entry(id).or_insert((0, chrono::Utc::now()));
	entry.0 = entry.0.saturating_add(1);
	entry.1 = chrono::Utc::now() + crate::apps::drives::repository::retry_delay(entry.0);
}

fn wipe_done(id: Uuid) {
	WIPE_RETRIES
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.remove(&id);
}

struct PendingSpaceWipe {
	id: Uuid,
	tenant: String,
	generation: i64,
}

async fn claim_pending_space_wipe(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Option<PendingSpaceWipe>> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};

	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let query = Query::select()
				.columns(["id", "tenant", "wipe_generation"].map(Alias::new))
				.from(Alias::new("scratch_spaces"))
				.and_where(Expr::col("wipe_generation").gt(Expr::col("wipe_completed_generation")))
				.and_where(Expr::col("id").is_not_in(deferred_wipes()))
				.order_by_expr(last_used_at(), reinhardt::query::Order::Asc)
				.limit(1)
				.to_owned();
			let Some(row) = crate::database::lock_order::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::ScratchSpaces,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				query,
				None,
			)
			.await?
			else {
				return Ok(None);
			};
			let id: Uuid = row.try_get("id")?;
			let tenant: String = row.try_get("tenant")?;
			let generation: i64 = row.try_get("wipe_generation")?;
			crate::apps::execution::repositories::task_pods::purge_space(tx, &tenant, id).await?;
			Ok(Some(PendingSpaceWipe {
				id,
				tenant,
				generation,
			}))
		})
		.await
}

async fn legacy_purge_space(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	space: Uuid,
) -> Result<()> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;

	let transport = crate::bootstrap::operation_runner(store)?;
	let reply = transport
		.request(
			outside,
			"POST",
			"/v3/legacy-spaces/purge",
			Some(&aidash_application::ports::capabilities::runner::legacy_purge(space)),
		)
		.await?;
	if reply["deleted"] != true {
		return Err(Error::Conflict(
			"legacy Scratch Space retirement unconfirmed".into(),
		));
	}
	Ok(())
}

async fn complete_space_wipe(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	wipe: &PendingSpaceWipe,
) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};

	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let (sql, values) = Query::update()
				.table(Alias::new("scratch_spaces"))
				.value(Alias::new("wipe_completed_generation"), wipe.generation)
				.and_where(Expr::col("wipe_generation").eq(wipe.generation))
				.and_where(Expr::col("tenant").eq(wipe.tenant.clone()))
				.and_where(Expr::col("id").eq(Expr::value(wipe.id)))
				.and_where(Expr::col("wipe_completed_generation").lt(wipe.generation))
				.build(PostgresQueryBuilder);
			if tx
				.execute(&sql, convert_values(values))
				.await?
				.rows_affected
				!= 1
			{
				return Err(Error::TransactionPending);
			}
			Ok(())
		})
		.await
}

/// Record pending layer discards and warm-pod retirements under the locks,
/// commit, wake the outbox, and then send the legacy Runner purge outside any
/// lock or open transaction. A lost acknowledgment leaves `wipe_completed_generation`
/// behind so the next pass retries before this Space can start a Pod.
pub(crate) async fn wipe_pending_space(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	if store.capabilities.0.runner.is_none() {
		return Ok(());
	}
	let Some(wipe) = claim_pending_space_wipe(outside, store).await? else {
		return Ok(());
	};
	crate::apps::execution::repositories::task_pods::outbox::wake();
	if let Err(error) = legacy_purge_space(outside, store, wipe.id).await {
		wipe_failed(wipe.id);
		return Err(Error::upstream(
			aidash_application::upstream::Service::Runner,
			"purge Scratch Space",
			error.to_string(),
		));
	}
	complete_space_wipe(outside, store, &wipe).await?;
	wipe_done(wipe.id);
	Ok(())
}

pub(crate) async fn request_thread_wipe(access: &mut Access, thread: Uuid) -> Result<()> {
	super::conducted::hold(&mut access.tx, thread).await?;
	access.require_thread(thread, "thread.read").await?;
	access.require_thread(thread, "message.create").await?;
	super::conducted::require_open(&mut access.tx, thread).await?;
	let tenant = access.identity.tenant.clone();
	let affected = crate::database::lock_order::execute_update_for_mode(
		access.tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("scratch_wipe_requested"), true)
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.and_where(Expr::col("deleted_at").is_null());
		},
	)
	.await?;
	if affected != 1 {
		return Err(Error::NotFound("Thread".into()));
	}
	Ok(())
}

struct PendingThreadWipe {
	generation: i64,
	thread: Uuid,
	tenant: String,
	space_id: Uuid,
	ticket: String,
	deleted: bool,
	settings: aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings,
	runs: Vec<Uuid>,
}

struct InactiveThreadWipe {
	tenant: String,
	thread: Uuid,
	space_id: Uuid,
	ticket: String,
	deleted: bool,
	generation: i64,
}

#[allow(clippy::large_enum_variant)]
enum ClaimedThreadWipe {
	None,
	Inactive(InactiveThreadWipe),
	Ready(PendingThreadWipe),
}

async fn claim_pending_thread_wipe_state(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	default_image: &str,
	policy: &crate::config::ScratchOperatorPolicy,
) -> Result<ClaimedThreadWipe> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};

	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let query = Query::select()
				.columns(["id", "tenant", "scratch_space_id"].map(Alias::new))
				.expr_as(Expr::col("xmin").cast_as("text"), Alias::new("wipe_ticket"))
				.expr_as(Expr::col("deleted_at").is_not_null(), Alias::new("deleted"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("scratch_wipe_requested").eq(true))
				.and_where(Expr::col("id").is_not_in(deferred_wipes()))
				// A Thread whose Scratch Space wipe is still pending waits for it without
				// holding back the Threads queued behind it.
				.and_where(
					Expr::col("scratch_space_id").not_in_subquery(
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("scratch_spaces"))
							.and_where(
								Expr::col("wipe_generation")
									.gt(Expr::col("wipe_completed_generation")),
							)
							.to_owned(),
					),
				)
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.limit(1)
				.to_owned();
			let Some(row) = crate::database::lock_order::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Threads,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				query,
				None,
			)
			.await?
			else {
				return Ok(ClaimedThreadWipe::None);
			};
			let thread: Uuid = row.try_get("id")?;
			let tenant: String = row.try_get("tenant")?;
			let space_id: Uuid = row.try_get("scratch_space_id")?;
			let ticket: String = row.try_get("wipe_ticket")?;
			let deleted: bool = row.try_get("deleted")?;
			let space = read(&mut **tx, &tenant, space_id)
				.await?
				.ok_or_else(|| Error::NotFound("Thread Scratch Space".into()))?;
			if space.wipe_pending() {
				return Ok(ClaimedThreadWipe::None);
			}
			if space.state != ScratchState::Active {
				return Ok(ClaimedThreadWipe::Inactive(InactiveThreadWipe {
					tenant,
					thread,
					space_id,
					ticket,
					deleted,
					generation: space.wipe_generation,
				}));
			}
			let settings =
				match crate::apps::execution::services::execution_pod_command::pod_settings(
					&space,
					&tenant,
					policy,
					default_image,
				) {
					Ok(settings) => settings,
					Err(error) => {
						wipe_failed(thread);
						return Err(error);
					}
				};
			let runs = if deleted {
				let sql = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("node").eq(space.node.as_str().to_owned()))
					.to_string(PostgresQueryBuilder);
				crate::database::native::query_scalar(&sql)
					.scalar_all(&mut **tx)
					.await?
			} else {
				Vec::new()
			};
			Ok(ClaimedThreadWipe::Ready(PendingThreadWipe {
				generation: space.wipe_generation,
				thread,
				tenant,
				space_id,
				ticket,
				deleted,
				settings,
				runs,
			}))
		})
		.await
}

#[cfg(test)]
async fn claim_pending_thread_wipe(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	default_image: &str,
	policy: &crate::config::ScratchOperatorPolicy,
) -> Result<Option<PendingThreadWipe>> {
	match claim_pending_thread_wipe_state(outside, store, default_image, policy).await? {
		ClaimedThreadWipe::Ready(wipe) => Ok(Some(wipe)),
		ClaimedThreadWipe::None | ClaimedThreadWipe::Inactive(_) => Ok(None),
	}
}

async fn execute_thread_wipe(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	wipe: &PendingThreadWipe,
) -> Result<()> {
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime;

	if wipe.deleted {
		// Deleting the Thread cancels its Runs in PostgreSQL. Fence commands
		// already on their way to this Pod before removing the directory, so
		// they cannot recreate it after the wipe.
		let runner = crate::bootstrap::operation_runner(store)?;
		async {
			for run in &wipe.runs {
				runner
					.stop_run(
						outside,
						&wipe.space_id.to_string(),
						&run.to_string(),
						RunStopReason::RunCancelled,
					)
					.await
					.map_err(|error| {
						Error::upstream(
							aidash_application::upstream::Service::Runner,
							"stop Run",
							error.to_string(),
						)
					})?;
			}
			Ok::<(), Error>(())
		}
		.await?;
	}
	let request = crate::apps::execution::repositories::task_pods::ThreadWipe {
		tenant: &wipe.tenant,
		thread: wipe.thread,
		space: wipe.space_id,
		ticket: &wipe.ticket,
		deleted: wipe.deleted,
		generation: wipe.generation,
	};
	crate::apps::execution::repositories::task_pods::wipe_thread(
		outside,
		store,
		&request,
		Some(&wipe.settings),
	)
	.await
}

pub(crate) async fn wipe_pending_thread(store: &Store) -> Result<()> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let Some(profile) = store.capabilities.0.runner.as_ref() else {
			return Ok(());
		};
		let Some(bound) = store.in_process.get() else {
			return Ok(());
		};
		let claimed = claim_pending_thread_wipe_state(
			outside,
			store,
			&profile.image,
			&bound.config.scratch_policy,
		)
		.await?;
		let wipe = match claimed {
			ClaimedThreadWipe::None => return Ok(()),
			ClaimedThreadWipe::Inactive(inactive) => {
				let wipe = crate::apps::execution::repositories::task_pods::ThreadWipe {
					tenant: &inactive.tenant,
					thread: inactive.thread,
					space: inactive.space_id,
					ticket: &inactive.ticket,
					deleted: inactive.deleted,
					generation: inactive.generation,
				};
				crate::apps::execution::repositories::task_pods::wipe_thread(
					outside, store, &wipe, None,
				)
				.await?;
				wipe_done(inactive.thread);
				return Ok(());
			}
			ClaimedThreadWipe::Ready(wipe) => wipe,
		};
		if let Err(error) = execute_thread_wipe(outside, store, &wipe).await {
			wipe_failed(wipe.thread);
			return Err(error);
		}
		wipe_done(wipe.thread);
		Ok(())
	}))
	.await
}

/// Return a conservative set of the subjects who may see the destination.
/// None means a remote reader cannot be checked against a Tenant-local source.
pub(crate) async fn copy_audience(
	access: &mut Access,
	space: &ScratchSpace,
) -> Result<Option<BTreeSet<String>>> {
	if !space.is_default {
		let mut readers = space.members.clone();
		readers.insert(space.creator.clone());
		return Ok(Some(readers));
	}
	let tenant = access.identity.tenant.clone();
	let node = space.node.as_str().to_owned();
	let remote_mappings = Query::select()
		.expr(Expr::val(1))
		.from(Alias::new("authorization_peer_mappings"))
		.and_where(Expr::col("tenant").eq(tenant.clone()))
		.and_where(Expr::col("node").eq(node.clone()))
		.and_where(Expr::col("enabled").eq(true))
		.to_owned();
	let remote_admissions = Query::select()
		.expr(Expr::val(1))
		.from(Alias::new("authorization_remote_admissions"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("node").eq(node))
		.and_where(Expr::col("credential_id").ne(Expr::value(Uuid::nil())))
		.and_where(Expr::col("cancelled").eq(false))
		.to_owned();
	let has_remote_reader = Query::select()
		.expr(Expr::exists(remote_mappings).or(Expr::exists(remote_admissions)))
		.to_string(PostgresQueryBuilder);
	if crate::database::native::query_scalar::<bool>(&has_remote_reader)
		.scalar_one(&mut **access.tx)
		.await?
	{
		return Ok(None);
	}
	let resource = access.node_resource(&space.node).await?;
	// A condition that fails in this request may allow another request on
	// this Node. Overestimate the allowed audience before reading sources.
	let mut potential = access.snapshot.bundle.clone();
	potential
		.policies
		.retain(|p| p.effect == aidash_domain::policy::Effect::Allow);
	for policy in &mut potential.policies {
		policy.condition = None;
	}
	use aidash_domain::identity::tenant_administration::{NODE_ADMINISTER, NODE_USE};
	Ok(Some(
		potential
			.subjects
			.keys()
			.filter(|subject| {
				[NODE_USE, NODE_ADMINISTER].iter().any(|action| {
					potential
						.evaluate(&access.evaluation(subject, &resource, action))
						.allowed
				})
			})
			.cloned()
			.collect(),
	))
}

/// Inputs that depend on Deployment configuration, the Registry, and the
/// Execution Pod lifecycle. Implementations retain the caller's Access transaction.
#[async_trait::async_trait]
pub(crate) trait ScratchServices: Send {
	async fn limits(
		&mut self,
		access: &mut Access,
		node: &NodeName,
	) -> aidash_application::Result<(ScratchCeilings, HostAllowlist)>;
	async fn validate_references(
		&mut self,
		access: &mut Access,
		node: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()>;
	async fn validate_runtime(
		&mut self,
		access: &mut Access,
		node: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()>;
	async fn clear_contents(
		&mut self,
		access: &mut Access,
		id: Uuid,
	) -> aidash_application::Result<()>;
	async fn run_binding(
		&mut self,
		access: &mut Access,
		run: &Run,
	) -> aidash_application::Result<(Uuid, String)>;
}

pub(crate) fn effective_policy(
	policy: &crate::config::ScratchOperatorPolicy,
	tenant: &str,
) -> (ScratchCeilings, HostAllowlist) {
	let mut ceilings = policy.ceilings.clone();
	ceilings.docker_allowed |= policy.docker_tenants.contains(tenant);
	let allowed = match policy.tenant_hosts.get(tenant).map(Vec::as_slice) {
		None => HostAllowlist::All,
		Some([host]) if host == "*" => HostAllowlist::All,
		Some(hosts) => HostAllowlist::Hosts(hosts.iter().cloned().collect()),
	};
	(ceilings, allowed)
}

/// Uses the same Access transaction for policy checks, audit and persistence.
pub(crate) struct ScratchAdapter<'a> {
	pub access: &'a mut Access,
	pub services: &'a mut dyn ScratchServices,
	pub person_override: Option<String>,
}

impl ScratchAdapter<'_> {
	/// Users and services may own spaces. An Agent may own only the space
	/// allocated for its delegated Peer Mapping credential.
	fn may_own(&self, person: &str) -> bool {
		let delegated = self.person_override.is_some();
		self.access
			.snapshot
			.bundle
			.subjects
			.get(person)
			.is_some_and(|subject| {
				subject.enabled
					&& match subject.kind {
						SubjectKind::User | SubjectKind::Service => true,
						SubjectKind::Agent => delegated,
					}
			})
	}
}

#[async_trait::async_trait]
impl aidash_application::scratch::ScratchScope for ScratchAdapter<'_> {
	fn person(&self) -> &str {
		self.person_override
			.as_deref()
			.unwrap_or(&self.access.identity.subject)
	}
	async fn default_space(&mut self, node: &NodeName) -> aidash_application::Result<Uuid> {
		let tenant = self.access.identity.tenant.clone();
		default_space_id(&mut **self.access.tx, &tenant, node.as_str())
			.await
			.map_err(Into::into)
	}
	async fn require_node_admin(&mut self, node: &NodeName) -> aidash_application::Result<()> {
		let resource = self.access.node_resource(node).await?;
		self.access
			.require(
				&resource,
				aidash_domain::identity::tenant_administration::NODE_ADMINISTER,
			)
			.await
			.map_err(Into::into)
	}

	async fn require_create(&mut self, node: &NodeName) -> aidash_application::Result<()> {
		let resource = self.access.node_resource(node).await?;
		let person = self
			.person_override
			.clone()
			.unwrap_or_else(|| self.access.identity.subject.clone());
		let evaluation = self.access.evaluation(
			&person,
			&resource,
			aidash_domain::identity::tenant_administration::SCRATCH_CREATE,
		);
		let mut decision = self.access.snapshot.bundle.evaluate(&evaluation);
		decision.revision = self.access.snapshot.revision;
		self.access
			.record(&[(evaluation, decision.clone())])
			.await?;
		if !decision.allowed {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(())
	}
	async fn require_node_use(
		&mut self,
		node: &NodeName,
		person: &str,
	) -> aidash_application::Result<()> {
		let resource = self.access.node_resource(node).await?;
		use aidash_domain::identity::tenant_administration::{NODE_ADMINISTER, NODE_USE};
		if !self.may_own(person) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if !self.access.decide(&resource, NODE_USE).await?
			&& !self.access.decide(&resource, NODE_ADMINISTER).await?
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		for action in [NODE_USE, NODE_ADMINISTER] {
			let evaluation = self.access.evaluation(person, &resource, action);
			let mut decision = self.access.snapshot.bundle.evaluate(&evaluation);
			decision.revision = self.access.snapshot.revision;
			let allowed = decision.allowed;
			self.access.record(&[(evaluation, decision)]).await?;
			if allowed {
				self.access.set_node(node.clone());
				return Ok(());
			}
		}
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}

	async fn limits(
		&mut self,
		node: &NodeName,
	) -> aidash_application::Result<(ScratchCeilings, HostAllowlist)> {
		self.services.limits(self.access, node).await
	}
	async fn validate_references(
		&mut self,
		node: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()> {
		self.services
			.validate_references(self.access, node, settings)
			.await
	}
	async fn validate_runtime(
		&mut self,
		node: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()> {
		self.services
			.validate_runtime(self.access, node, settings)
			.await
	}
	async fn validate_owner(&mut self, person: &str) -> aidash_application::Result<()> {
		if !self.may_own(person) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		Ok(())
	}
	async fn validate_members(
		&mut self,
		members: &BTreeSet<String>,
	) -> aidash_application::Result<()> {
		use aidash_domain::policy::SubjectKind;
		if members.iter().any(|member| {
			!self
				.access
				.snapshot
				.bundle
				.subjects
				.get(member)
				.is_some_and(|subject| subject.kind == SubjectKind::User && subject.enabled)
		}) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(())
	}
	async fn insert(&mut self, space: &ScratchSpace) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		insert(&mut **self.access.tx, &tenant, space)
			.await
			.map_err(Into::into)
	}
	async fn load_for_update(&mut self, id: Uuid) -> aidash_application::Result<ScratchSpace> {
		let tenant = self.access.identity.tenant.clone();
		load(&mut **self.access.tx, &tenant, id)
			.await
			.map_err(aidash_application::Error::from)?
			.ok_or_else(|| aidash_application::Error::NotFound("Scratch Space".into()))
	}
	async fn load(&mut self, id: Uuid) -> aidash_application::Result<ScratchSpace> {
		let tenant = self.access.identity.tenant.clone();
		load_with_lock(&mut **self.access.tx, &tenant, id, None)
			.await
			.map_err(aidash_application::Error::from)?
			.ok_or_else(|| aidash_application::Error::NotFound("Scratch Space".into()))
	}
	async fn list(&mut self, node: &NodeName) -> aidash_application::Result<Vec<ScratchSpace>> {
		let tenant = self.access.identity.tenant.clone();
		let person = self.person().to_owned();
		list_visible(&mut **self.access.tx, &tenant, node.as_str(), &person)
			.await
			.map_err(Into::into)
	}
	async fn save(&mut self, space: &ScratchSpace) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		save(&mut **self.access.tx, &tenant, space)
			.await
			.map_err(Into::into)
	}
	async fn touch(
		&mut self,
		id: Uuid,
		now: chrono::DateTime<chrono::Utc>,
	) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		touch(&mut **self.access.tx, &tenant, id, now)
			.await
			.map_err(Into::into)
	}
	async fn delete(&mut self, id: Uuid) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		delete(&mut **self.access.tx, &tenant, id)
			.await
			.map_err(Into::into)
	}
	async fn stop_duties(&mut self, space: &ScratchSpace) -> aidash_application::Result<()> {
		let tenant = self.access.identity.tenant.clone();
		crate::apps::workspaces::services::duties::stop_for_scratch_space(
			&mut **self.access.tx,
			&tenant,
			space,
		)
		.await?;
		Ok(())
	}
	async fn clear_contents(&mut self, id: Uuid) -> aidash_application::Result<()> {
		self.services.clear_contents(self.access, id).await
	}
	async fn run_binding(&mut self, run: &Run) -> aidash_application::Result<(Uuid, String)> {
		self.services.run_binding(self.access, run).await
	}
}

/// Deployment inputs for Scratch Space admission.
pub(crate) struct NativeScratchServices<'a> {
	pub policy: &'a crate::config::ScratchOperatorPolicy,
}

#[async_trait::async_trait]
impl ScratchServices for NativeScratchServices<'_> {
	async fn limits(
		&mut self,
		access: &mut Access,
		_: &NodeName,
	) -> aidash_application::Result<(ScratchCeilings, HostAllowlist)> {
		let tenant = access.identity.tenant.clone();
		let (mut ceilings, hosts) = effective_policy(self.policy, &tenant);
		// A Deployment Administrator's override for the Tenant, then the
		// Deployment's row, then `[deployment]`; unset is no ceiling (#1168).
		let file = aidash_domain::capacity::DeploymentCapacity {
			scratch_capacity_bytes: ceilings.capacity_bytes,
			..Default::default()
		};
		ceilings.capacity_bytes = crate::apps::execution::repositories::capacity_limits::effective(
			&mut **access.tx.native_mut(),
			&tenant,
			&file,
		)
		.await
		.map_err(aidash_application::Error::from)?
		.scratch_capacity_bytes;
		Ok((ceilings, hosts))
	}

	async fn validate_runtime(
		&mut self,
		access: &mut Access,
		_: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()> {
		if let Some(image) = &settings.execution_image
			&& !self
				.policy
				.tenant_images
				.get(&access.identity.tenant)
				.is_some_and(|images| images.contains(image))
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		Ok(())
	}

	async fn validate_references(
		&mut self,
		access: &mut Access,
		node: &NodeName,
		settings: &ScratchSettings,
	) -> aidash_application::Result<()> {
		self.validate_runtime(access, node, settings).await?;
		// A service is added only when a Catalog Approval for this Node, not limited
		// to certain subjects or Agents, covers it (#738). Services already on the
		// Space are not passed here, so a later withdrawal never blocks a save.
		let tenant = access.identity.tenant.clone();
		let usable = egress::usable_services(
			&mut access.tx,
			&tenant,
			node.as_str(),
			&settings.external_services,
		)
		.await
		.map_err(aidash_application::Error::from)?;
		for (id, result) in usable {
			match result {
				Ok(entry) => {
					// Whoever adds it must still be able to read the definition. The
					// approval was checked on the Space's Node above, so this asks
					// policy alone rather than the caller's own Node.
					let resource = crate::authorization::catalog::resource(access, &entry);
					if !access
						.decide(&resource, "registry.read")
						.await
						.map_err(aidash_application::Error::from)?
					{
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					aidash_domain::egress::definition(&entry)?;
				}
				Err(reason) => return Err(refusal(&id, reason)),
			}
		}
		Ok(())
	}

	async fn clear_contents(
		&mut self,
		access: &mut Access,
		id: Uuid,
	) -> aidash_application::Result<()> {
		// Each request has a distinct durable generation so a worker cannot
		// acknowledge a later wipe while processing an earlier one.
		let tenant = access.identity.tenant.clone();
		let (sql, values) = Query::update()
			.table(Alias::new("scratch_spaces"))
			.value_expr(
				Alias::new("wipe_generation"),
				Expr::col("wipe_generation").add(1),
			)
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let result = access
			.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		if result.rows_affected != 1 {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(())
	}

	async fn run_binding(
		&mut self,
		access: &mut Access,
		run: &Run,
	) -> aidash_application::Result<(Uuid, String)> {
		self.run_binding_metadata(access, &run.metadata()).await
	}
}

impl NativeScratchServices<'_> {
	pub(crate) async fn run_binding_metadata(
		&mut self,
		access: &mut Access,
		run: &aidash_domain::RunMetadata,
	) -> aidash_application::Result<(Uuid, String)> {
		run_binding(access, run).await
	}
}

/// The Scratch Space bound to `run` and the person whose authority over it the
/// Run uses, while that person is still a subject of the Tenant.
pub(crate) async fn run_binding(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
) -> aidash_application::Result<(Uuid, String)> {
	if !run.is_local(&access.node_id) {
		let person = remote_person(access, run).await?;
		let id = default_space_id(&mut **access.tx, &access.identity.tenant, run.node.as_str())
			.await
			.map_err(aidash_application::Error::from)?;
		return Ok((id, person));
	}

	let (sql, values) = Query::select()
		.columns([Alias::new("scratch_space_id"), Alias::new("created_by")])
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
		.and_where(Expr::col("tenant").eq(Expr::value(access.identity.tenant.clone())))
		.and_where(Expr::col("node").eq(Expr::value(run.node.as_str().to_owned())))
		.build(PostgresQueryBuilder);
	let row = access
		.tx
		.fetch_optional(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let err = reinhardt::core::exception::Error::from;
	let id = row
		.get("scratch_space_id")
		.map_err(err)
		.map_err(crate::Error::from)?;
	let starter: String = row
		.get("created_by")
		.map_err(err)
		.map_err(crate::Error::from)?;
	if !access
		.snapshot
		.bundle
		.subjects
		.get(&starter)
		.is_some_and(|subject| subject.enabled)
	{
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok((id, starter))
}

#[cfg(test)]
mod tests;

/// The refusal for adding an External service that is not usable now.
fn refusal(id: &str, reason: &str) -> aidash_application::Error {
	use aidash_domain::egress::SERVICE_APPROVAL_LIMITED;
	aidash_application::Error::Invalid(if reason == SERVICE_APPROVAL_LIMITED {
		format!(
			"External service {id} is approved only for certain users or Agents; a Scratch Space needs a Catalog Approval for everyone on this Node"
		)
	} else {
		format!(
			"External service {id} has no Catalog Approval for everyone on this Node, or it is not registered"
		)
	})
}

/// Whether an External service is registered for the Tenant at any version.
async fn registered_service(access: &mut Access, id: &str) -> Result<bool> {
	let (sql, values) = Query::select()
		.column(Alias::new("version"))
		.from(Alias::new("registry"))
		.and_where(Expr::col("tenant").eq(Expr::value(access.identity.tenant.clone())))
		.and_where(Expr::col("id").eq(Expr::value(id.to_owned())))
		.and_where(Expr::col("kind").eq(Expr::value("external_service")))
		.build(PostgresQueryBuilder);
	Ok(!access
		.tx
		.fetch_all(&sql, convert_values(values))
		.await
		.map_err(crate::Error::from)?
		.is_empty())
}

/// Whether one External service on a Scratch Space is usable now.
pub(crate) struct ServiceState {
	pub id: String,
	pub usable: bool,
	pub reason: Option<&'static str>,
}

/// The state of every External service on `space`, for its settings display.
pub(crate) async fn service_states(
	store: &Store,
	access: &mut Access,
	space: &ScratchSpace,
) -> Result<Vec<ServiceState>> {
	let tenant = access.identity.tenant.clone();
	let usable = egress::usable_services(
		&mut access.tx,
		&tenant,
		space.node.as_str(),
		&space.settings.external_services,
	)
	.await?;
	let mut states = Vec::new();
	for (id, result) in usable {
		let reason = match result {
			Ok(entry) => {
				let exceeds_limits =
					aidash_domain::egress::definition(&entry).is_ok_and(|definition| {
						egress::check_service_limits(store, &definition).is_err()
					});
				exceeds_limits.then_some("limits_exceeded")
			}
			Err(reason) if reason == aidash_domain::egress::SERVICE_APPROVAL_LIMITED => {
				Some("approval_limited")
			}
			Err(_) if !registered_service(access, &id).await? => Some("not_found"),
			Err(_) => Some("not_approved"),
		};
		states.push(ServiceState {
			id,
			usable: reason.is_none(),
			reason,
		});
	}
	Ok(states)
}

/// The External services of a Run's Scratch Space that are usable now, as its
/// starting instructions list them. Empty when the Space is gone or not Active.
pub(crate) async fn usable_lines(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
) -> Result<Vec<aidash_application::ports::execution::ExternalServiceLine>> {
	let Some(space) = read(&mut **tx, tenant, space).await? else {
		return Ok(Vec::new());
	};
	if space.state != aidash_domain::scratch::ScratchState::Active {
		return Ok(Vec::new());
	}
	let usable = egress::usable_services(
		tx,
		tenant,
		space.node.as_str(),
		&space.settings.external_services,
	)
	.await?;
	let mut lines = Vec::new();
	for (id, result) in usable {
		let Ok(entry) = result else { continue };
		let Ok(definition) = aidash_domain::egress::definition(&entry) else {
			continue;
		};
		if egress::check_service_limits(store, &definition).is_err() {
			continue;
		}
		let description = entry
			.description
			.get("en")
			.or_else(|| entry.description.values().next())
			.cloned()
			.unwrap_or_default();
		lines.push(aidash_application::ports::execution::ExternalServiceLine {
			url: format!("http://{}/{id}/", aidash_domain::egress::SERVICES_HOST),
			id,
			methods: definition.methods,
			description,
		});
	}
	Ok(lines)
}
