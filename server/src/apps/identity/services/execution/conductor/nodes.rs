//! A Node seat prepares a source child Task under the checked Topology. Only its grant crosses the boundary.
use super::{Access, Error, Federation, Result, Saved};
use crate::{authorization::peer, database::native};
use aidash_domain::{
	NewTask, Run, Task, TaskModel,
	federation::execution::{
		Inspection,
		admission::InspectInput,
		node_handoff::{ConfirmedAttachment, ConfirmedInput, NodeHandoff},
	},
	nodes::NodeAddress,
	registry::EntityRef,
	tool::conductor,
	topology::Topology,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) fn executor() -> EntityRef {
	EntityRef {
		id: conductor::ID.into(),
		// Peer admission grants the receiving team Topology tools.
		version: conductor::TOPOLOGY_VERSION.into(),
	}
}

pub(super) async fn arrival(access: &mut Access, thread: Uuid) -> Result<Option<NodeHandoff>> {
	let description: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("description"))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("incoming_admission"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(thread)))
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	description
		.map(|v| serde_json::from_value(v["node_handoff"].clone()))
		.transpose()
		.map_err(Into::into)
}

pub(super) async fn inspect(
	access: &mut Access,
	f: &Federation,
	source: &Run,
	target: &NodeAddress,
) -> Result<TaskModel> {
	let dest = target.to_string();
	let resource = access.resource("node", &dest, json!({"remote_node":dest}));
	access.require(&resource, "federation.execute").await?;
	let reg = crate::apps::identity::repositories::node_registrations::get(
		access.tx.as_mut(),
		&access.identity.tenant,
		source.node.as_str(),
		target,
	)
	.await?
	.filter(|r| r.enabled)
	.ok_or(Error::Forbidden)?;
	let input = InspectInput {
		task_id: None,
		task_model: None,
		agent: executor(),
		requirements: Default::default(),
		tool_request: Some(reg.tool_request.tools),
	};
	let sender = aidash_domain::federation::route::Sender {
		node: Some(source.node.clone()),
		subject: Some(access.identity.subject.clone()),
		..peer::node_sender(&access.identity.tenant)?
	};
	let inspection: Inspection = peer::authority_request(
		f,
		&sender,
		&dest,
		"/scoped/execution/inspect",
		&serde_json::to_value(input)?,
	)
	.await?;
	if inspection.node_id != dest
		|| inspection.binding_snapshot.agent.local() != executor()
		|| !inspection.binding_snapshot.remote
	{
		return Err(Error::Forbidden);
	}
	inspection.task_model.ok_or(Error::Forbidden)
}

pub(super) async fn apply(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	previous: Option<&Saved>,
	input: &Value,
	document: Topology,
	key: &str,
) -> Result<Value> {
	if let Some(s) = previous
		&& s.key == key
		&& serde_json::to_value(&s.document)? == serde_json::to_value(&document)?
	{
		return Ok(json!({"revision":s.revision,"violations":[]}));
	}
	if previous.map_or(0, |s| s.revision)
		!= input.get("revision").and_then(Value::as_i64).unwrap_or(0)
	{
		return Err(Error::Conflict("The Topology revision changed.".into()));
	}
	let revision = previous.map_or(1, |s| s.revision + 1);
	let saved = Saved {
		document,
		revision,
		subnode: None,
		runtime: Default::default(),
		draft_member: None,
		key: key.into(),
	};
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("topology"), serde_json::to_value(&saved)?)
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	f.store
		.event(
			&mut access.tx,
			Some(run.thread_id),
			"topology.updated",
			json!({"run_id":run.id,"revision":revision,"document":saved.document,"request":input.get("request")}),
		)
		.await?;
	Ok(json!({"revision":revision,"violations":[]}))
}

/// Pin only records from the confirmed messages, without journaling a read for
/// the sending Conductor. The receiving grant's own lease records these pins.
pub(super) async fn confirmed_inputs(
	access: &mut Access,
	messages: &[aidash_domain::Message],
) -> Result<Vec<ConfirmedInput>> {
	let identity = access.identity.clone();
	let subjects = access.subjects.clone();
	let context = access.context.clone();
	let mut reader = access.publisher_view(identity, subjects).await?;
	reader.context = context;
	let mut seen = std::collections::BTreeSet::new();
	let mut inputs = Vec::new();
	for message in messages.iter().filter(|message| seen.insert(message.id)) {
		reader.context["subnode_read_threads"] = json!([message.thread_id]);
		let record = reader
			.thread_record(message.thread_id, "message", message.id)
			.await?;
		let files: Vec<aidash_domain::media::ThreadAttachment> =
			serde_json::from_value(record["attachments"].clone())?;
		let mut attachments = Vec::with_capacity(files.len());
		for file in files {
			let record = reader
				.thread_record(message.thread_id, "attachment", file.id)
				.await?;
			if record["message_id"] != json!(message.id) {
				return Err(Error::Forbidden);
			}
			attachments.push(ConfirmedAttachment {
				id: file.id,
				sha256: serde_json::from_value(record["sha256"].clone())?,
			});
		}
		inputs.push(ConfirmedInput {
			thread: message.thread_id,
			message: message.id,
			attachments,
		});
	}
	Ok(inputs)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handoff(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	root: &Task,
	target: &NodeAddress,
	key: &str,
	instruction: &str,
	role: &str,
	seat: &str,
	revision: i64,
	inputs: &[ConfirmedInput],
) -> Result<(Task, TaskModel)> {
	let model = inspect(access, f, run, target).await?;
	let plan_root;
	let goal_task = if root.goal.is_some() {
		root
	} else {
		let planner = super::teams::parent_card(access, root.thread_id)
			.await?
			.ok_or(Error::Forbidden)?;
		plan_root = crate::apps::workspaces::repositories::conducted::latest_root(access, planner)
			.await?
			.ok_or(Error::Forbidden)?;
		&plan_root
	};
	let prior = arrival(access, goal_task.thread_id).await?;
	let goal = goal_task.goal.as_deref().ok_or(Error::Forbidden)?;
	let source = f.config.deployment.node(run.node.clone());
	let mut route =
		NodeHandoff::to_node(prior.as_ref(), source.clone(), target.clone(), run.id, goal)?;
	route.inputs = inputs.to_vec();
	route.validate(&source, target, Some(goal))?;
	let input = NewTask {
		task_model: Some(model.clone()),
		title: root.title.clone(),
		description: format!("{role}\n\n{instruction}"),
		goal: Some(goal.into()),
		requirements: json!({}),
		dependencies: vec![],
		parent_id: Some(run.task_id),
	};
	let task = aidash_application::authorization::worker_tasks::create_task(
		&mut crate::bootstrap::worker_task_scope(f, access),
		&run.metadata(),
		key,
		&input,
	)
	.await?;
	let value = serde_json::to_value(route)?;
	let changed = native::query(
		&Query::update()
			.table(Alias::new("tasks"))
			.value(Alias::new("node_handoff"), value.clone())
			.value(Alias::new("node_handoff_card_id"), root.thread_id)
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.and_where(
				Expr::col("node_handoff_card_id")
					.is_null()
					.or(Expr::col("node_handoff_card_id").eq(Expr::value(root.thread_id))),
			)
			.and_where(
				Expr::col("node_handoff")
					.is_null()
					.or(Expr::col("node_handoff").eq(Expr::value(value))),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	if changed.rows_affected() != 1
		|| task.description != input.description
		|| task.goal != input.goal
		|| task.task_model != input.task_model
	{
		return Err(Error::Conflict("A retried Node handoff changed.".into()));
	}
	f.store
		.event(
			&mut access.tx,
			Some(run.thread_id),
			"topology.node_handoff",
			json!({"run_id":run.id,"task_id":task.id,"seat":seat,"revision":revision}),
		)
		.await?;
	Ok((task, model))
}

pub(super) async fn require_idle_on_change(
	access: &mut Access,
	root: &Task,
	previous: Option<&Saved>,
	next: &Topology,
) -> Result<()> {
	let Some(previous) = previous.filter(|s| s.subnode.is_none() && !s.is_team()) else {
		return Ok(());
	};
	if serde_json::to_value(&previous.document.participants)?
		== serde_json::to_value(&next.participants)?
	{
		return Ok(());
	}
	let active: bool = native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("parent_id").eq(Expr::value(root.id)))
					.and_where(Expr::col("node_handoff").is_not_null())
					.and_where(Expr::col("status").is_not_in([
						"COMPLETED",
						"ABANDONED",
						"CANCELLED",
						"FAILED",
					]))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	if active {
		return Err(Error::Conflict(
			"A Node with unfinished work cannot be removed.".into(),
		));
	}
	Ok(())
}

pub(super) async fn reply(
	access: &mut Access,
	run: &Run,
	question: &Value,
	answer: &str,
) -> Result<Value> {
	use crate::apps::identity::repositories::{home_execution, remote_commands::humans};
	let id = |field: &str| {
		question[field]
			.as_str()
			.and_then(|value| Uuid::parse_str(value).ok())
			.filter(|uuid| !uuid.is_nil())
			.ok_or_else(|| Error::Invalid(format!(
				"question.{field} must be a nonzero UUID from an open Node question. For ordinary handoff, omit question or use null."
			)))
	};
	let task = id("task")?;
	let grant = id("grant")?;
	let request = id("request")?;
	let binding = home_execution::binding(access, grant)
		.await?
		.ok_or(Error::Forbidden)?;
	if binding.task_id != task || humans::asking_run(&mut **access.tx, task).await? != Some(run.id)
	{
		return Err(Error::Forbidden);
	}
	let child = access.task_read(task).await?;
	if child.thread_id != run.thread_id
		|| child.parent_id != Some(run.task_id)
		|| child.status.is_terminal()
	{
		return Err(Error::Forbidden);
	}
	let resource = access.task_resource(&child).await?;
	access
		.require(
			&access.resource("human_request", request, resource.attributes),
			"human.answer",
		)
		.await?;
	if !humans::read_in(&mut **access.tx, grant, true)
		.await?
		.iter()
		.any(|r| {
			r.id == request
				&& matches!(
					r.kind.as_str(),
					"QUESTION" | "CONFIRMATION" | "INFORMATION_REQUEST"
				)
		}) {
		return Err(Error::Forbidden);
	}
	humans::answer_in(
		&mut **access.tx,
		grant,
		binding.admission_id,
		request,
		json!({"answer":answer}),
		&run.executor_subject(&access.node_id),
	)
	.await?;
	Ok(json!({"task_id":task,"wait_seconds":3600}))
}
