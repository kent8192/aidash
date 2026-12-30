//! Subject pins survive enrollment, Agent and Node changes. Only explicit
//! policy updates replace them. Usage is committed before each provider call.
use super::*;
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource},
	native,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	identity::tenant_administration::{NODE_ADMINISTER, configurator_administrator},
	memory::{
		documents::{MemoryScope, PersonalOwner},
		dreaming::{DEFAULT_DAILY_CALLS, deferral},
		reconciliation::{ReconciliationMode, reconciliation_call_budget},
	},
};
use chrono::DateTime;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};

const ROUTES: &str = "memory_dreaming_routes";
const USAGE: &str = "memory_dreaming_usage";
/// How often one scope is compared.
const RECONCILIATION_INTERVAL: chrono::Duration = chrono::Duration::minutes(5);
/// Refuses a call that the daily allowance of its route no longer covers.
pub(crate) const ALLOWANCE_EXHAUSTED: &str = "Dreaming daily allowance exhausted";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
	scope: Target,
	expected_revision: i64,
	enabled: bool,
	daily_calls: Option<i64>,
	selection: Option<Selection>,
	#[serde(default)]
	reconciliation_mode: Option<ReconciliationMode>,
}
#[derive(Debug, Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Target {
	Personal,
	Node,
	Tenant,
	TenantDefault,
}

#[derive(Debug, Serialize, JsonSchema, Default)]
pub(crate) struct View {
	enabled: bool,
	revision: i64,
	route: Option<Route>,
	daily_calls: i64,
	remaining: i64,
	deferred: Option<String>,
	node_revision: i64,
	tenant_revision: i64,
	tenant_default_revision: i64,
	reconciliation_mode: String,
}

#[derive(Clone)]
pub(crate) struct Allowance {
	pub owner: String,
	pub limit: i64,
}
fn personal(access: &Access) -> String {
	format!("subject:{}", access.identity.subject)
}
fn day() -> i64 {
	Utc::now().timestamp().div_euclid(86400)
}

async fn load(access: &mut Access, owner: &str, lock: LockMode) -> Result<Option<native::Row>> {
	let query = Query::select()
		.column(ColumnRef::Asterisk)
		.from(ROUTES)
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("owner").eq(owner))
		.to_owned();
	let key = LockKey::Text(format!("{}\0{owner}", access.identity.tenant));
	lock_order::late::query_optional(
		access.tx.as_mut(),
		LockResource::MemoryDreamingRoutes,
		vec![key],
		lock,
		query,
	)
	.await
}

async fn remaining(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	owner: &str,
	limit: i64,
) -> Result<i64> {
	use crate::apps::knowledge::models::memory_documents::MemoryDreamingUsage as Usage;
	use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
	let used = Usage::objects()
		.filter(Usage::field_tenant().eq(tenant.to_owned()))
		.filter(Usage::field_owner().eq(owner.to_owned()))
		.filter(Usage::field_day_number().eq(day()))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.first()
		.map_or(0, |usage| usage.calls);
	Ok((limit - used).max(0))
}

/// When the allowance of `owner` renews, unless it covers another call already.
///
/// A person can raise the limit while a refused job is being settled. The route
/// stays locked until the caller commits, so either this sees the new limit or
/// that person's transaction finds the waiting job and wakes it.
pub(crate) async fn renewal(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	owner: &str,
) -> Result<Option<DateTime<Utc>>> {
	let renews = DateTime::from_timestamp((day() + 1) * 86400, 0);
	let limit: Option<i64> = lock_order::late::scalar_optional(
		&mut *tx,
		LockResource::MemoryDreamingRoutes,
		vec![LockKey::Text(format!("{tenant}\0{owner}"))],
		LockMode::Share,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column("daily_calls")
			.from(ROUTES)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("owner").eq(owner))
			.to_owned(),
	)
	.await?;
	let Some(limit) = limit else {
		return Ok(None);
	};
	let left = remaining(tx, tenant, owner, limit).await?;
	Ok(if left == 0 { renews } else { None })
}

pub(crate) async fn reserve(
	tx: &mut reinhardt::db::orm::AtomicTransaction,
	tenant: &str,
	allowance: &Allowance,
) -> Result<()> {
	let owner = &allowance.owner;
	let today = day();
	native::query(
		&Query::insert()
			.into_table(USAGE)
			.columns(["id", "tenant", "owner", "day_number", "calls"])
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(tenant))
					.expr(Expr::value(owner))
					.expr(Expr::value(today))
					.expr(Expr::value(0i64))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::columns(["tenant", "owner"])
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	let row = lock_order::late::query_one(
		&mut *tx,
		lock_order::LockResource::MemoryDreamingUsage,
		vec![lock_order::LockKey::Text(format!("{tenant}\0{owner}"))],
		lock_order::LockMode::Update,
		Query::select()
			.columns(["id", "day_number", "calls"])
			.from(USAGE)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("owner").eq(owner.as_str()))
			.to_owned(),
	)
	.await?;
	let used = if row.try_get::<i64>("day_number")? == today {
		row.try_get::<i64>("calls")?
	} else {
		0
	};
	if used >= allowance.limit {
		return Err(Error::BudgetExhausted {
			stop: false,
			message: ALLOWANCE_EXHAUSTED.into(),
		});
	}
	native::query(
		&Query::update()
			.table(USAGE)
			.value("calls", used + 1)
			.value("day_number", today)
			.and_where(Expr::col("id").eq(Expr::value(row.try_get::<Uuid>("id")?)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn save(
	access: &mut Access,
	node: &NodeName,
	owner: &str,
	expected: i64,
	enabled: bool,
	limit: i64,
	choice: Option<(&Selection, &Payer)>,
	reconciliation_mode: Option<ReconciliationMode>,
) -> Result<()> {
	let mut insert = Query::insert();
	insert
		.into_table(ROUTES)
		.columns([
			"id",
			"tenant",
			"owner",
			"revision",
			"enabled",
			"daily_calls",
			"configured_by",
			"configured_node",
			"reconciliation_mode",
		])
		.from_subquery(
			Query::select()
				.expr(Expr::value(Uuid::new_v4()))
				.expr(Expr::value(&access.identity.tenant))
				.expr(Expr::value(owner))
				.expr(Expr::value(0i64))
				.expr(Expr::value(true))
				.expr(Expr::value(DEFAULT_DAILY_CALLS))
				.expr(Expr::value(access.identity.subject.as_str()))
				.expr(Expr::value(node.as_str()))
				.expr(Expr::value("enforce"))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns(["tenant", "owner"])
				.do_nothing()
				.to_owned(),
		);
	native::query(&insert.to_string(PostgresQueryBuilder))
		.execute(&mut *access.tx)
		.await?;
	// orm-query-exception: the row count of the condition on `revision` reports a lost update.
	let mut update = Query::update();
	update
		.table(ROUTES)
		.value(
			"revision",
			expected
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("Dreaming route revision exhausted".into()))?,
		)
		.value("enabled", enabled)
		.value("daily_calls", limit)
		.value("deferral", None::<String>)
		.value("configured_by", access.identity.subject.as_str())
		.value("next_reconciliation", Utc::now())
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("owner").eq(owner))
		.and_where(Expr::col("revision").eq(expected));
	if let Some(mode) = reconciliation_mode {
		update.value("reconciliation_mode", mode.as_str());
	}
	if let Some((selection, payer)) = choice {
		// The Agents were approved for this Node.
		update
			.value("configured_node", node.as_str())
			.value("selection", serde_json::to_value(selection)?)
			.value("payer", serde_json::to_value(payer)?);
	}
	if native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut *access.tx)
		.await?
		.rows_affected()
		!= 1
	{
		return Err(Error::Conflict("Dreaming policy changed".into()));
	}
	Ok(())
}

pub(super) async fn configure(
	access: &mut Access,
	store: &Store,
	node: &NodeName,
	update: &Update,
	probed: &[(RouteProbe, bool)],
	needed: &mut Option<RouteProbe>,
) -> Result<()> {
	let owner = match update.scope {
		Target::Personal => personal(access),
		Target::Node => {
			let resource = access.node_resource(node).await?;
			access.require(&resource, NODE_ADMINISTER).await?;
			format!("node:{node}")
		}
		target => {
			if !configurator_administrator(
				&access.snapshot.bundle,
				&access.identity.subject,
				store.deployment.as_str(),
			) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			if matches!(target, Target::Tenant) {
				"tenant".into()
			} else {
				"default".into()
			}
		}
	};
	let limit = update.daily_calls.unwrap_or(DEFAULT_DAILY_CALLS);
	let subject = matches!(update.scope, Target::Personal);
	if limit <= 0
		|| (subject && limit > DEFAULT_DAILY_CALLS)
		|| (!subject
			&& update.enabled
			&& (update.daily_calls.is_none() || update.selection.is_none()))
	{
		return Err(Error::Invalid(
			"Dreaming requires a bounded daily allowance and an explicit shared route".into(),
		));
	}
	let choice = if let Some(selection) = &update.selection {
		if !subject && selection.route == Route::ChatGptPlan {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let model = approved_model(access, node, &selection.extraction_agent)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let payer = probed_payer(access, store, selection, &[model], probed, needed)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		Some((selection, payer))
	} else {
		None
	};
	save(
		access,
		node,
		&owner,
		update.expected_revision,
		update.enabled,
		limit,
		choice.as_ref().map(|(s, p)| (*s, p)),
		update.reconciliation_mode,
	)
	.await?;
	if matches!(update.scope, Target::Tenant) && update.enabled {
		// Queue existing active Node topics for Tenant distillation so enabling
		// Tenant Dreaming backfills already-synthesized shareable topics (#2020).
		let query = Query::update()
			.table("memory_documents")
			.value_expr(
				Alias::new("metadata"),
				Expr::cust("jsonb_set(metadata, '{rebuild}', 'true'::jsonb, true)"),
			)
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("scope_kind").eq("node"))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(Expr::col("doc_kind").eq("topic"))
			.to_string(PostgresQueryBuilder);
		native::query(&query).execute(&mut **access.tx).await?;
	}
	Ok(())
}

pub(crate) async fn sharing(access: &mut Access, node: &NodeName) -> Result<(bool, bool)> {
	let mut flags = [false; 2];
	for (i, owner) in [format!("node:{node}"), "tenant".to_owned()]
		.into_iter()
		.enumerate()
	{
		if let Some(row) = load(access, &owner, LockMode::Share).await? {
			flags[i] = row.try_get("enabled")?;
		}
	}
	Ok((flags[0], flags[1]))
}

pub(super) async fn view(access: &mut Access, node: &NodeName, store: &Store) -> Result<View> {
	let owner = personal(access);
	let mut view = View {
		enabled: true,
		daily_calls: DEFAULT_DAILY_CALLS,
		deferred: Some("route_unavailable".into()),
		reconciliation_mode: "enforce".into(),
		..Default::default()
	};
	if let Some(row) = load(access, &owner, LockMode::Share).await? {
		view.revision = row.try_get("revision")?;
		view.enabled = row.try_get("enabled")?;
		view.route = row.try_get::<Option<Payer>>("payer")?.map(|p| p.route());
		view.daily_calls = row.try_get("daily_calls")?;
		view.deferred = row.try_get("deferral")?;
		view.reconciliation_mode = row
			.try_get::<Option<String>>("reconciliation_mode")?
			.unwrap_or_else(|| "enforce".into());
		if let Some(s) = row.try_get::<Option<Selection>>("selection")? {
			let live = if let Some(m) = approved_model(access, node, &s.extraction_agent).await? {
				current_payer(access, store, &s, &[m]).await?
			} else {
				None
			};
			let pin = row.try_get::<Option<Payer>>("payer")?;
			view.deferred = deferral(view.enabled, pin.as_ref(), live.as_ref(), view.daily_calls)
				.map(str::to_owned)
				.or_else(|| view.deferred.filter(|s| s == "budget_exhausted"));
		}
	}
	view.remaining = remaining(
		access.tx.as_mut(),
		&access.identity.tenant,
		&owner,
		view.daily_calls,
	)
	.await?;
	if !view.enabled {
		view.deferred = Some("disabled".into())
	} else if view.remaining == 0 {
		view.deferred = Some("allowance_exhausted".into())
	} else if view.route.is_none() {
		view.deferred = Some("route_unavailable".into())
	}
	for (key, revision) in [
		(format!("node:{node}"), &mut view.node_revision),
		("tenant".into(), &mut view.tenant_revision),
		("default".into(), &mut view.tenant_default_revision),
	] {
		if let Some(row) = load(access, &key, LockMode::Share).await? {
			*revision = row.try_get("revision")?;
		}
	}
	Ok(view)
}

async fn initial(
	access: &mut Access,
	store: &Store,
	node: &NodeName,
	enrollment: &Enrollment,
) -> Result<Option<(Selection, Payer, i64)>> {
	if let (Some(s), Some(p)) = (&enrollment.selection, &enrollment.payer) {
		return Ok(Some((s.clone(), p.clone(), DEFAULT_DAILY_CALLS)));
	}
	if identity::plan_connections::held(
		&mut *access.tx,
		&access.identity.tenant,
		&access.identity.subject,
		Provider::Chatgpt,
	)
	.await?
	.is_some()
	{
		let rows = native::query(
			&Query::select()
				.columns(["entry_id", "entry_version"])
				.from("authorization_catalog")
				.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
				.and_where(Expr::col("node").eq(node.as_str()))
				.and_where(Expr::col("enabled").eq(true))
				.and_where(
					Expr::col("entry_id").in_subquery(
						Query::select()
							.column("id")
							.from("registry")
							.and_where(Expr::col("kind").eq("agent"))
							.to_owned(),
					),
				)
				.order_by("entry_id", Order::Asc)
				.order_by("entry_version", Order::Desc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *access.tx)
		.await?;
		for row in rows {
			let root = EntityRef {
				id: row.try_get("entry_id")?,
				version: row.try_get("entry_version")?,
			};
			let model = match approved_model(access, node, &root).await {
				Ok(Some(model)) => model,
				Ok(None) | Err(Error::Invalid(_)) => continue,
				Err(e) => return Err(e),
			};
			let s = Selection {
				extraction_agent: root.clone(),
				consolidation_agent: root,
				route: Route::ChatGptPlan,
				external_scopes: vec![],
				historical_drive_versions: vec![],
			};
			if let Some(p) = current_payer(access, store, &s, &[model]).await? {
				return Ok(Some((s, p, DEFAULT_DAILY_CALLS)));
			}
		}
	}
	if let Some(row) = load(access, "default", LockMode::Share).await?
		&& row.try_get::<bool>("enabled")?
	{
		return Ok(Some((
			row.try_get("selection")?,
			row.try_get("payer")?,
			DEFAULT_DAILY_CALLS.min(row.try_get("daily_calls")?),
		)));
	}
	Ok(None)
}

/// Called from discovery even without an enrolled Duty. No fallback is ever
/// considered once a concrete payer has been persisted.
pub(crate) async fn ensure(
	access: &mut Access,
	store: &Store,
	node: &NodeName,
	current: &Enrollment,
) -> Result<()> {
	let owner = personal(access);
	let row = load(access, &owner, LockMode::Update).await?;
	let mut revision = 0;
	if let Some(row) = row {
		if !row.try_get::<bool>("enabled")? || row.try_get::<Option<Payer>>("payer")?.is_some() {
			return Ok(());
		}
		revision = row.try_get("revision")?;
	}
	if let Some((s, p, limit)) = initial(access, store, node, current).await? {
		save(
			access,
			node,
			&owner,
			revision,
			true,
			limit,
			Some((&s, &p)),
			None,
		)
		.await?;
	} else if revision == 0 {
		save(
			access,
			node,
			&owner,
			0,
			true,
			DEFAULT_DAILY_CALLS,
			None,
			None,
		)
		.await?;
	}
	Ok(())
}

struct LiveRoute {
	payer: Payer,
	model: aidash_domain::registry::Entry,
	limit: i64,
}

/// The pinned route of an owner, if its Agent, its payer and its allowance still
/// permit a call.
async fn live_route(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	owner: &str,
	stage: LearningStage,
) -> Result<LiveRoute> {
	let unavailable = || Error::Conflict("dreaming_route_unavailable".into());
	let row = load(access, owner, LockMode::Share)
		.await?
		.ok_or_else(unavailable)?;
	let selection = row
		.try_get::<Option<Selection>>("selection")?
		.ok_or_else(unavailable)?;
	let payer = row
		.try_get::<Option<Payer>>("payer")?
		.ok_or_else(unavailable)?;
	let root = match stage {
		LearningStage::Extraction => &selection.extraction_agent,
		LearningStage::Consolidation => &selection.consolidation_agent,
	};
	let model = approved_model(access, node, root)
		.await?
		.ok_or_else(unavailable)?;
	let live = match current_payer(access, store, &selection, std::slice::from_ref(&model)).await {
		Ok(payer) => payer,
		Err(Error::ForbiddenBecause(_) | Error::Plan(_) | Error::CredentialForbidden(_)) => {
			return Err(unavailable());
		}
		Err(error) => return Err(error),
	};
	let limit = row.try_get("daily_calls")?;
	if deferral(row.try_get("enabled")?, Some(&payer), live.as_ref(), limit).is_some() {
		return Err(unavailable());
	}
	Ok(LiveRoute {
		payer,
		model,
		limit,
	})
}

/// A route whose Memory Scope is to be reconciled now (ADR 0262).
#[derive(Debug, Clone)]
pub(crate) struct ReconciliationRoute {
	pub tenant: String,
	pub scope: MemoryScope,
	/// The person in whose name the scope is compared.
	pub principal: String,
	/// The Node that approved the route, if it is known.
	pub node: Option<NodeName>,
	pub mode: ReconciliationMode,
}

fn route_scope(owner: &str) -> Option<MemoryScope> {
	if owner == "tenant" {
		return Some(MemoryScope::Tenant);
	}
	if let Some(subject) = owner.strip_prefix("subject:") {
		return Some(MemoryScope::Personal(PersonalOwner::Subject(
			subject.into(),
		)));
	}
	Some(MemoryScope::Node(
		NodeName::parse(owner.strip_prefix("node:")?).ok()?,
	))
}

/// Take up to `limit` routes whose turn it is. Each one comes back after
/// [`RECONCILIATION_INTERVAL`], so no scope can keep the others waiting and two
/// workers do not pay for the same comparison.
pub(crate) async fn claim_reconciliations(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	limit: u64,
) -> Result<Vec<ReconciliationRoute>> {
	use crate::apps::knowledge::models::memory_documents::MemoryDreamingRoutes as RouteRow;
	use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model, query::Condition};
	let now = Utc::now();
	let mut due = Query::select();
	due.column("id")
		.from(ROUTES)
		.and_where(Expr::col("enabled").eq(true))
		.and_where(Expr::col("selection").is_not_null())
		.and_where(Expr::col("payer").is_not_null())
		.and_where(Expr::col("owner").ne("default"))
		.cond_where(
			Condition::any()
				.add(Expr::col("next_reconciliation").is_null())
				.add(Expr::col("next_reconciliation").lte(Expr::value(now))),
		)
		.order_by("next_reconciliation", Order::Asc)
		.order_by("id", Order::Asc)
		.limit(limit);
	let maintenance = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let rows: Vec<RouteRow> = store
		.pool
		.scoped_with(outside, &maintenance, async |tx| {
			let held = lock_order::query_all(
				tx.as_mut(),
				LockResource::MemoryDreamingRoutes,
				vec![LockKey::All],
				LockMode::Update,
				Some(lock_order::NonBlocking::SkipLocked),
				due,
				None,
				Some("id"),
			)
			.await?;
			let ids = held
				.iter()
				.map(|row| row.try_get::<Uuid>("id"))
				.collect::<Result<Vec<_>>>()?;
			if ids.is_empty() {
				return Ok(vec![]);
			}
			let mut rows = RouteRow::objects()
				.filter(RouteRow::field_id().is_in(ids))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?;
			for row in &mut rows {
				row.next_reconciliation = Some(now + RECONCILIATION_INTERVAL);
				RouteRow::objects()
					.save_with_executor(&mut **tx, row)
					.await
					.map_err(FrameworkError::from)?;
			}
			Ok(rows)
		})
		.await?;
	let mut routes = vec![];
	for row in rows {
		let Some(scope) = route_scope(&row.owner) else {
			continue;
		};
		let principal = match &scope {
			MemoryScope::Personal(PersonalOwner::Subject(subject)) => Some(subject.clone()),
			_ => row.configured_by,
		};
		let node = match &scope {
			MemoryScope::Node(node) => Some(node.clone()),
			_ => row
				.configured_node
				.as_deref()
				.and_then(|node| NodeName::parse(node).ok()),
		};
		let Some(principal) = principal else {
			continue;
		};
		routes.push(ReconciliationRoute {
			tenant: row.tenant,
			scope,
			principal,
			node,
			mode: ReconciliationMode::parse(&row.reconciliation_mode)?,
		});
	}
	Ok(routes)
}

/// Check directly before a comparison that the person may still have this scope
/// compared, and with which model. A comparison takes one call from the
/// allowance of the route and one from its own smaller share of it.
pub(crate) async fn authorize_reconciliation(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	scope: &MemoryScope,
) -> Result<(AuthorizedDuty, [Allowance; 2])> {
	if !is_person(&access.snapshot.bundle, &access.identity.subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	access.use_node(node.clone()).await?;
	let owner = match scope {
		MemoryScope::Personal(PersonalOwner::Subject(subject))
			if *subject == access.identity.subject =>
		{
			personal(access)
		}
		MemoryScope::Node(scoped) if scoped == node => {
			let resource = access.node_resource(node).await?;
			access.require(&resource, NODE_ADMINISTER).await?;
			format!("node:{node}")
		}
		MemoryScope::Tenant
			if configurator_administrator(
				&access.snapshot.bundle,
				&access.identity.subject,
				store.deployment.as_str(),
			) =>
		{
			"tenant".into()
		}
		_ => {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
	};
	let route = live_route(store, access, node, &owner, LearningStage::Consolidation).await?;
	let share = reconciliation_call_budget(route.limit);
	if share <= 0 {
		return Err(Error::Conflict("dreaming_route_unavailable".into()));
	}
	let allowances = [
		Allowance {
			owner: owner.clone(),
			limit: route.limit,
		},
		Allowance {
			owner: format!("{owner}:reconciliation"),
			limit: share,
		},
	];
	let duty = AuthorizedDuty {
		external_scopes: vec![],
		payer: route.payer,
		model: route.model,
		charge: identity::budgets::Charge {
			tenant: access.identity.tenant.clone(),
			node: node.as_str().to_owned(),
			root_subject: access.identity.subject.clone(),
			duty: Uuid::nil(),
		},
		allowance: Some(allowances[0].clone()),
	};
	Ok((duty, allowances))
}

pub(crate) async fn authorize(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	pin: &DutyPin,
	scope: &str,
) -> Result<AuthorizedDuty> {
	if !is_person(&access.snapshot.bundle, &access.identity.subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	access.use_node(node.clone()).await?;
	let current = memory_enrollment::read_for_dispatch(access, node).await?;
	if current.revision != pin.revision || current.duty.unwrap_or_default() != pin.duty {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let owner = match scope {
		"personal" => personal(access),
		"node" => format!("node:{node}"),
		"tenant" => "tenant".into(),
		_ => return Err(Error::Internal("unknown Dreaming scope".into())),
	};
	let LiveRoute {
		payer,
		model,
		limit,
	} = live_route(store, access, node, &owner, pin.stage).await?;
	let tenant = access.identity.tenant.clone();
	let root_subject = access.identity.subject.clone();
	if !pin.duty.is_nil() {
		let duty = duties_repo::load(&mut *access.tx, &tenant, pin.duty, false)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if duty.halt.is_some()
			|| duty.requester != root_subject
			|| duty.credential_id != access.identity.credential_id
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
	}
	Ok(AuthorizedDuty {
		external_scopes: current
			.selection
			.map(|s| s.external_scopes)
			.unwrap_or_default(),
		payer,
		model,
		charge: identity::budgets::Charge {
			tenant,
			node: node.as_str().to_owned(),
			root_subject,
			duty: pin.duty,
		},
		allowance: Some(Allowance { owner, limit }),
	})
}

#[cfg(test)]
mod tests;
