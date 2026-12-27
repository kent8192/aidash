//! Router and Watcher scripts of a Duty (#1011, ADR 0142): their saved
//! versions, the Tasks a Duty starts to run them without a model, and the
//! Duties whose Watcher is due. Every table here is keyed on the Duty or the
//! Task and goes with the Duty.
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	TaskStatus,
	duties::{
		Definition, Duty,
		events::DutyEvent,
		scripts::{Invocation, Language, OpenTask, Program, Role, Script, TaskScript, Version},
	},
};
use chrono::{DateTime, Utc};
use reinhardt::db::{backends::TransactionExecutor, orm::Model};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, TableRef,
};
use serde_json::Value;
use uuid::Uuid;

use crate::apps::workspaces::models::{DutyScriptRunRecord, DutyScriptVersionRecord};
use crate::database::native::{self, Pool};
use crate::{Error, Result};

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// Task statuses of a Task still under way.
const OPEN: [&str; 4] = ["OPEN", "CLAIMED", "RUNNING", "BLOCKED"];

fn version_of(row: DutyScriptVersionRecord) -> Result<Version> {
	Ok(Version {
		id: row.id,
		duty_id: row.duty_id,
		role: Role::parse(&row.role)?,
		script: row
			.language
			.zip(row.source)
			.map(|(language, source)| {
				Ok::<_, Error>(Script {
					language: Language::parse(&language)?,
					source,
				})
			})
			.transpose()?,
		tool: row.tool,
		every_seconds: row.every_seconds,
		author: row.author,
		created_at: row.created_at,
	})
}

/// The code columns and the tool column of a row that records `program`.
fn columns(program: Program<'_>) -> (Option<String>, Option<String>, Option<String>) {
	match program {
		Program::Inline(script) => (
			Some(script.language.as_str().to_owned()),
			Some(script.source.clone()),
			None,
		),
		Program::Tool(tool) => (None, None, Some(tool.to_owned())),
	}
}

async fn insert_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	(role, program, every_seconds): (Role, Program<'_>, Option<i64>),
	(author, now): (&str, DateTime<Utc>),
) -> Result<()> {
	let (language, source, tool) = columns(program);
	let row = DutyScriptVersionRecord::build()
		.id(Uuid::now_v7())
		.tenant(tenant.to_owned())
		.duty(duty)
		.role(role.as_str().to_owned())
		.language(language)
		.source(source)
		.every_seconds(every_seconds)
		.author(author.to_owned())
		.created_at(now)
		.tool(tool)
		.finish();
	DutyScriptVersionRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Keeps every script `duty` now has that `before` did not, as a version saved
/// by `author` (#1011): a new Router, or a Watcher whose script or interval
/// changed, whether it is code or names a Script tool version (#1657). A removal
/// saves no version.
pub(crate) async fn save_versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	before: Option<&Definition>,
	duty: &Duty,
	(author, now): (&str, DateTime<Utc>),
) -> Result<()> {
	let definition = &duty.definition;
	if let Some(router) = definition.router_program()
		&& before.and_then(Definition::router_program) != Some(router)
	{
		insert_version(
			tx,
			tenant,
			duty.id,
			(Role::Router, router, None),
			(author, now),
		)
		.await?;
	}
	if let Some((program, watcher)) = definition.watcher_program()
		&& before
			.and_then(Definition::watcher_program)
			.map(|(program, watcher)| (program, watcher.every_seconds))
			!= Some((program, watcher.every_seconds))
	{
		insert_version(
			tx,
			tenant,
			duty.id,
			(Role::Watcher, program, Some(watcher.every_seconds)),
			(author, now),
		)
		.await?;
	}
	Ok(())
}

/// The latest saved script versions of a Duty, newest first.
pub(crate) async fn versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	limit: u32,
) -> Result<Vec<Version>> {
	DutyScriptVersionRecord::objects()
		.filter(DutyScriptVersionRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyScriptVersionRecord::field_duty_id().eq(duty))
		.order_by(&["-created_at", "-id"])
		.limit(limit as usize)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(version_of)
		.collect()
}

/// What a script Task records when the Duty starts it.
pub(crate) struct NewRun<'a> {
	pub task: Uuid,
	pub duty: Uuid,
	pub role: Role,
	/// The event a Router decides about.
	pub event: Option<Uuid>,
	pub program: Program<'a>,
	/// What an inline script reads. A Script tool's invocation holds its input.
	pub stdin: Option<String>,
	pub now: DateTime<Utc>,
}

pub(crate) async fn insert_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: NewRun<'_>,
) -> Result<()> {
	// The Task keeps that it runs a script after the row goes with its Duty,
	// so its Run fails instead of asking a model (see workspaces 0062). A
	// Script tool's invocation outlives the Duty and says so itself, and its
	// commands must not get an inline script's App API credential.
	if matches!(run.program, Program::Inline(_)) {
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(run.task)],
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("duty_script"), true)
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("id").eq(Expr::value(run.task)));
			},
		)
		.await?;
	}
	let (language, source, tool) = columns(run.program);
	let row = DutyScriptRunRecord::build()
		.task_id(run.task)
		.tenant(tenant.to_owned())
		.duty(run.duty)
		.role(run.role.as_str().to_owned())
		.event_id(run.event)
		.language(language)
		.source(source)
		.stdin(run.stdin)
		.created_at(run.now)
		.settled_at(None)
		.tool(tool)
		.finish();
	DutyScriptRunRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// A Task's script marker beside its script row, if the row is still there:
/// language, source and stdin.
type TaskScriptRow = (bool, Option<String>, Option<String>, Option<String>);

/// What the Run of `task` executes instead of a model: the script a Duty
/// started that Task to run, or `Gone` when the script went with its Duty
/// (#1011). Read by the harness on each step of a Run, in the Run's own scope.
pub(crate) async fn invocation(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<TaskScript> {
	let (tasks, runs) = (Alias::new("tasks"), Alias::new("duty_script_runs"));
	let row: Option<TaskScriptRow> = native::query_as(
		&Query::select()
			.column((tasks.clone(), Alias::new("duty_script")))
			.column((runs.clone(), Alias::new("language")))
			.column((runs.clone(), Alias::new("source")))
			.column((runs.clone(), Alias::new("stdin")))
			.from(tasks.clone())
			.join(
				JoinType::LeftJoin,
				runs.clone(),
				Condition::all()
					.add(
						Expr::col((runs.clone(), Alias::new("task_id")))
							.equals((tasks.clone(), Alias::new("id"))),
					)
					.add(
						Expr::col((runs, Alias::new("tenant")))
							.equals((tasks.clone(), Alias::new("tenant"))),
					),
			)
			.and_where(Expr::col((tasks, Alias::new("id"))).eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["duty_script", "language", "source", "stdin"])
	.fetch_optional(&mut *tx)
	.await?;
	Ok(match row {
		Some((_, Some(language), Some(source), Some(stdin))) => TaskScript::Script(Invocation {
			language: Language::parse(&language)?,
			source,
			stdin,
		}),
		Some((true, ..)) => TaskScript::Gone,
		_ => TaskScript::Model,
	})
}

/// Cancels the Runs of the Duty's script Tasks that have not settled, before
/// the Duty and its script rows go (#1011): a Router or Watcher Task never
/// becomes a model's Run on its stub description.
pub(crate) async fn cancel_open(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<()> {
	crate::apps::execution::repositories::run_stops::stop_runs(
		tx,
		tenant,
		Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new("duty_script_runs"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("settled_at").is_null())
			.to_owned(),
	)
	.await
}

/// Whether the Duty's previous Watcher run is still under way.
pub(crate) async fn watching(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<bool> {
	let runs = Alias::new("duty_script_runs");
	let open: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column((runs.clone(), Alias::new("task_id")))
			.from(runs.clone())
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
				Condition::all()
					.add(
						Expr::col((Alias::new("t"), Alias::new("id")))
							.equals((runs.clone(), Alias::new("task_id"))),
					)
					.add(Expr::col((Alias::new("t"), Alias::new("status"))).is_in(OPEN)),
			)
			.and_where(Expr::col((runs.clone(), Alias::new("tenant"))).eq(tenant.to_owned()))
			.and_where(Expr::col((runs.clone(), Alias::new("duty_id"))).eq(Expr::value(duty)))
			.and_where(Expr::col((runs.clone(), Alias::new("role"))).eq(Role::Watcher.as_str()))
			.and_where(Expr::col((runs, Alias::new("settled_at"))).is_null())
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(open.is_some())
}

/// A script Task whose Task ended and whose outcome the Duty has not applied.
#[derive(Debug, Clone)]
pub(crate) struct Ended {
	pub tenant: String,
	pub task: Uuid,
	pub duty: Uuid,
	pub role: Role,
	pub event: Option<Uuid>,
	pub status: TaskStatus,
}

/// Script Tasks that ended and are not yet settled, across Tenants, oldest first.
pub(crate) async fn ended(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	limit: u64,
) -> Result<Vec<Ended>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let runs = Alias::new("duty_script_runs");
	let rows: Vec<(String, Uuid, Uuid, String, Option<Uuid>, String)> = native::query_as(
		&Query::select()
			.column((runs.clone(), Alias::new("tenant")))
			.column((runs.clone(), Alias::new("task_id")))
			.column((runs.clone(), Alias::new("duty_id")))
			.column((runs.clone(), Alias::new("role")))
			.column((runs.clone(), Alias::new("event_id")))
			.column((Alias::new("t"), Alias::new("status")))
			.from(runs.clone())
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
				Condition::all()
					.add(
						Expr::col((Alias::new("t"), Alias::new("tenant")))
							.equals((runs.clone(), Alias::new("tenant"))),
					)
					.add(
						Expr::col((Alias::new("t"), Alias::new("id")))
							.equals((runs.clone(), Alias::new("task_id"))),
					),
			)
			.and_where(Expr::col((runs.clone(), Alias::new("settled_at"))).is_null())
			.and_where(Expr::col((Alias::new("t"), Alias::new("status"))).is_not_in(OPEN))
			.order_by((runs, Alias::new("created_at")), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "task_id", "duty_id", "role", "event_id", "status"])
	.fetch_all(pool.in_scope_with(outside, &scope))
	.await?;
	rows.into_iter()
		.map(|(tenant, task, duty, role, event, status)| {
			Ok(Ended {
				tenant,
				task,
				duty,
				role: Role::parse(&role)?,
				event,
				status: serde_json::from_value(Value::String(status))?,
			})
		})
		.collect()
}

/// Marks a script Task settled. Whether it was still unsettled: another
/// replica may have settled it first, and the row lock makes the second wait.
pub(crate) async fn settle(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyScriptRunRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.to_owned();
	let Some(mut row) =
		crate::database::lock_order::queries::query_optional_model::<DutyScriptRunRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyScriptRuns,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(false);
	};
	if row.settled_at.is_some() {
		return Ok(false);
	}
	row.settled_at = Some(now);
	DutyScriptRunRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(true)
}

/// What a script Task left behind: the text of its result, or why its Run
/// failed. A Script tool's is the output its invocation recorded (#1657).
pub(crate) async fn outcome(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<(Option<String>, Option<String>)> {
	if let Some(call) =
		crate::apps::registry::repositories::script_tools::invocation_of_task(tx, tenant, task)
			.await?
	{
		return Ok((call.output.map(|output| output.to_string()), call.error));
	}
	let content: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("content"))
			.from(Alias::new("messages"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("completion").is_not_null())
			.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
				"completion @> ?".into(),
				vec![Expr::value(serde_json::json!({"task_id": task})).into()],
			))
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let causes: Option<serde_json::Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("causes"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.order_by(Alias::new("updated_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let error = causes
		.map(serde_json::from_value::<aidash_domain::run_state::RunCauses>)
		.transpose()?
		.and_then(|causes| causes.explanation().map(str::to_owned));
	Ok((content, error))
}

/// The open model Tasks of a Duty, as its Router sees them: Tasks its ticks
/// and events started that have not ended. Script Tasks are never among them.
/// With `requester`, only the Tasks that act for that person: a Task started for
/// somebody else, such as a Requester the Duty was taken over from, gets none of
/// its events.
pub(crate) async fn open_tasks(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	requester: Option<&str>,
) -> Result<Vec<OpenTask>> {
	let ticks = Alias::new("duty_ticks");
	let mut open = Query::select();
	open.column((Alias::new("t"), Alias::new("id")))
		.column((Alias::new("t"), Alias::new("title")))
		.from(ticks.clone())
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(
					Expr::col((Alias::new("t"), Alias::new("tenant")))
						.equals((ticks.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((Alias::new("t"), Alias::new("id")))
						.equals((ticks.clone(), Alias::new("task_id"))),
				),
		)
		.and_where(Expr::col((ticks.clone(), Alias::new("tenant"))).eq(tenant.to_owned()))
		.and_where(Expr::col((ticks.clone(), Alias::new("duty_id"))).eq(Expr::value(duty)))
		.and_where(Expr::col((ticks.clone(), Alias::new("status"))).eq("started"))
		.and_where(Expr::col((Alias::new("t"), Alias::new("status"))).is_in(OPEN))
		.order_by((ticks, Alias::new("recorded_at")), Order::Asc);
	if let Some(requester) = requester {
		open.and_where(
			Expr::col((Alias::new("t"), Alias::new("created_by"))).eq(requester.to_owned()),
		);
	}
	let rows: Vec<(Uuid, String)> = native::query_as(&open.to_string(PostgresQueryBuilder))
		.columns(&["id", "title"])
		.fetch_all(&mut *tx)
		.await?;
	Ok(rows
		.into_iter()
		.map(|(task_id, title)| OpenTask { task_id, title })
		.collect())
}

/// An open Task a Router started under a key, and what its Run last read.
pub(crate) struct OpenWork {
	pub task: Uuid,
	/// The payload of the event that started it or was last delivered to it.
	pub payload: Value,
}

/// The open Task of the Duty its Router started under `key`, if there is one
/// (#1659) and it acts for the Duty's Requester. The caller holds the Duty's row,
/// so no second one starts beside it.
pub(crate) async fn open_work(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(duty, requester): (Uuid, &str),
	key: &str,
) -> Result<Option<OpenWork>> {
	let open: Vec<Uuid> = open_tasks(&mut *tx, tenant, duty, Some(requester))
		.await?
		.into_iter()
		.map(|task| task.task_id)
		.collect();
	if open.is_empty() {
		return Ok(None);
	}
	let events = |column: &str| {
		// orm-query-exception: filters on a key inside the router JSON document
		Query::select()
			.column(Alias::new(column))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("outcome").is_in(["started", "delivered"]))
			// Results are routed before older events, so `seq` is not the order in
			// which they reached the Task.
			.and_where(Expr::col("delivered_at").is_not_null())
			.order_by(Alias::new("delivered_at"), Order::Desc)
			.order_by(Alias::new("seq"), Order::Desc)
			.limit(1)
			.to_owned()
	};
	let task: Option<Uuid> = native::query_scalar(
		&events("task_id")
			.and_where(
				Expr::col("task_id").is_in(open.into_iter().map(Expr::value).collect::<Vec<_>>()),
			)
			.and_where(router_key().eq(key.to_owned()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(task) = task else {
		return Ok(None);
	};
	// Whatever reached the Task last, under this key or not.
	let payload: Option<Value> = native::query_scalar(
		&events("payload")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(Some(OpenWork {
		task,
		payload: payload.unwrap_or_default(),
	}))
}

/// Whether work of the Duty under `key` ended without its Router having seen the
/// end: its tick is not settled, or its result is not routed. Work the Router
/// starts before that would miss what the result says, such as the last of a
/// number of tries (#1659). The caller knows no Task under the key is open, and
/// is deciding about `event`.
pub(crate) async fn unsettled_work(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	key: &str,
	event: &DutyEvent,
) -> Result<bool> {
	let open: Vec<Uuid> = open_tasks(&mut *tx, tenant, duty, None)
		.await?
		.into_iter()
		.map(|task| task.task_id)
		.collect();
	// orm-query-exception: filters on a key inside the router JSON document
	let keyed = Query::select()
		.column(Alias::new("task_id"))
		.from(Alias::new("duty_events"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("task_id").is_not_null())
		.and_where(router_key().eq(key.to_owned()))
		.to_owned();
	// orm-query-exception: joins the keyed events as a subquery
	let mut ticks = Query::select()
		.column(Alias::new("task_id"))
		.from(Alias::new("duty_ticks"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("status").eq("started"))
		.and_where(Expr::col("task_id").in_subquery(keyed))
		.limit(1)
		.to_owned();
	if !open.is_empty() {
		ticks.and_where(
			Expr::col("task_id").is_not_in(open.into_iter().map(Expr::value).collect::<Vec<_>>()),
		);
	}
	let unsettled: Option<Uuid> = native::query_scalar(&ticks.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut *tx)
		.await?;
	if unsettled.is_some() {
		return Ok(true);
	}
	// orm-query-exception: filters on a key inside the payload JSON document
	let mut results = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("duty_events"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("source").eq("conductor_result"))
		.and_where(Expr::col("outcome").is_in(["pending", "routing"]))
		.and_where(Expr::col("id").ne(Expr::value(event.id)))
		.and_where(Expr::cust("payload->>'key'").eq(key.to_owned()))
		.limit(1)
		.to_owned();
	if event.source.is_work_result() {
		// Results are routed in order, so this one never waits for a later one:
		// each would hold the other back.
		results.and_where(Expr::col("seq").lt(event.seq));
	}
	let result: Option<Uuid> = native::query_scalar(&results.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut *tx)
		.await?;
	Ok(result.is_some())
}

/// The key the Router started `task` under, if it gave one.
pub(crate) async fn work_key(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<String>> {
	native::query_scalar(
		// orm-query-exception: selects a key inside the router JSON document
		&Query::select()
			.expr_as(router_key(), Alias::new("work_key"))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(router_key().is_not_null())
			.order_by(Alias::new("seq"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

/// The key in the decision a Router's event records.
fn router_key() -> Expr {
	Expr::cust("router->>'key'")
}

/// The Run working on `task` now, if it has not ended.
pub(crate) async fn active_run(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.order_by(Alias::new("updated_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

/// Duties whose Watcher is due, across Tenants, oldest first.
pub(crate) async fn due_watchers(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	now: DateTime<Utc>,
	limit: u64,
) -> Result<Vec<(String, Uuid)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	native::query_as(
		// orm-query-exception: filters by a correlated subquery
		&Query::select()
			.columns([Alias::new("tenant"), Alias::new("id")])
			.from(Alias::new("duties"))
			.and_where(Expr::col("halt").is_null())
			.and_where(Expr::col("watcher").is_not_null())
			.and_where(Expr::col("watcher_next_at").lte(Expr::value(now)))
			.and_where(super::duty_seats::over().not())
			.order_by(Alias::new("watcher_next_at"), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "id"])
	.fetch_all(pool.in_scope_with(outside, &scope))
	.await
}

/// Locks a Duty whose Watcher is due, unless another replica holds it.
pub(crate) async fn claim_watcher(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<Duty>> {
	let ids: Vec<Uuid> = crate::database::lock_order::locked_ids(
		&mut *tx,
		crate::database::lock_order::LockResource::Duties,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		// orm-query-exception: filters by a correlated subquery
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("halt").is_null())
			.and_where(Expr::col("watcher").is_not_null())
			.and_where(Expr::col("watcher_next_at").lte(Expr::value(now)))
			.and_where(super::duty_seats::over().not())
			.to_owned(),
		"id",
	)
	.await?;
	if ids.is_empty() {
		return Ok(None);
	}
	super::duties::load(tx, tenant, id, false).await
}

/// Moves a locked Duty's Watcher to its next run. Only the Watcher's clock
/// changes, so the Duty's revision stays: every writer of a Duty locks and
/// reloads it first.
pub(crate) async fn advance_watcher(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	next: Option<DateTime<Utc>>,
) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("duties"))
			.value(Alias::new("watcher_next_at"), next)
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(duty)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}
