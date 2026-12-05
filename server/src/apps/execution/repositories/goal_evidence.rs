//! Read durable Goal evidence under the executing Run's authority.

use crate::{
	Error, Result,
	apps::{drives, identity::models::AuthorizationRunRead},
	authorization::{access::Access, execution::access_for_run},
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	Run, RunMetadata,
	goal::evidence::{self, CommandResult, Evidence},
};
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr, types::PgBinOper,
};
use std::collections::BTreeMap;
use uuid::Uuid;

use super::operations::Operation;

pub(super) async fn collect(
	store: &Store,
	scope: &TenancyScope,
	run: &Run,
	goal: Option<&str>,
	attachments: &[String],
) -> aidash_application::Result<Evidence> {
	let mut evidence = Evidence {
		publishes: run.context.publish_failures.clone(),
		..Default::default()
	};
	if run.is_local(store.deployment.as_str()) {
		let tenant = scope.tenant_name().ok_or(Error::Forbidden)?;
		let mut tx = store.pool.begin(scope).await?;
		evidence.publishes.extend(
			drives::jobs::publication_attempts(&mut *tx, tenant.as_str(), run.task_id).await?,
		);
		if goal.is_some() {
			evidence.files =
				drives::repository::published_files(&mut *tx, tenant.as_str(), run.task_id).await?;
		}
		tx.commit().await?;
	}
	evidence
		.publishes
		.sort_by_key(|attempt| std::cmp::Reverse(attempt.at));
	let Some(goal) = goal else {
		return Ok(evidence);
	};
	evidence.outside_versions = store.outside_versions(scope, run.task_id).await?;
	evidence.outside_versions.reverse();
	let named = evidence::named_commands(goal);
	if !named.is_empty() || !attachments.is_empty() {
		let mut access = access_for_run(store, &run.metadata(), false)
			.await?
			.ok_or(Error::Forbidden)?;
		let result = async {
			let evidence_runs = if named.is_empty() {
				BTreeMap::new()
			} else {
				command_runs(store, &mut access, run).await?
			};
			for (index, span) in named.into_iter().enumerate() {
				let result =
					shell_result(store, &mut access, run, &evidence_runs, &span, index < 8).await?;
				evidence.commands.push((span, result));
			}
			if !attachments.is_empty() && evidence.veto().is_none() {
				let pod =
					super::operations::pods::tool_context(store, &mut access, &run.metadata())
						.await?
						.ok_or_else(|| {
							Error::Conflict("Scratch Space Execution Pod is unavailable".into())
						})?;
				for path in attachments.iter().rev() {
					let file = super::deliverables::attachment_file(&pod, path).await?;
					evidence.attachments.push(evidence::Attachment {
						name: path.rsplit('/').next().unwrap_or(path).to_owned(),
						bytes: file.size,
					});
				}
			}
			Ok(evidence)
		}
		.await;
		return access.finish(result).await.map_err(Into::into);
	}
	Ok(evidence)
}

async fn command_runs(
	store: &Store,
	access: &mut Access,
	run: &Run,
) -> Result<BTreeMap<Uuid, Uuid>> {
	let mut runs = BTreeMap::from([(run.id, run.thread_id)]);
	if run.agent_id != aidash_domain::tool::conductor::ID
		|| !run.is_local(store.deployment.as_str())
	{
		return Ok(runs);
	}

	// Subnode Tasks live on their own Threads. The durable Task origin ties
	// them to the specific Conductor Run that delegated the work.
	let tasks = Query::select()
		.column("task_id")
		.from("authorization_task_origins")
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("source_run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("federated").eq(false))
		.to_owned();
	let delegated: Vec<RunMetadata> = crate::database::query_as(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from("task_executions")
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("task_id").in_subquery(tasks))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for child in delegated {
		if child.is_local(store.deployment.as_str()) && access.run_visible(&child).await? {
			runs.insert(child.id, child.thread_id);
		}
	}
	Ok(runs)
}

async fn shell_result(
	store: &Store,
	access: &mut Access,
	run: &Run,
	evidence_runs: &BTreeMap<Uuid, Uuid>,
	span: &str,
	include_output: bool,
) -> Result<Option<CommandResult>> {
	let command_text = Expr::col("input").binary(
		BinOper::PgOperator(PgBinOper::JsonGetAsText),
		Expr::value("command"),
	);
	// A shell call stores one exit status for its entire command string.
	// Only use that status for a Goal that names the whole command.
	let matches_command = SimpleExpr::FunctionCall(
		"btrim".into_iden(),
		vec![command_text, Expr::value(" \t\r\n").into()],
	)
	.eq(span.trim_matches([' ', '\t', '\r', '\n']));
	let operation: Option<Operation> = crate::database::native::query_as(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("run_id").is_in(evidence_runs.keys().copied().map(Expr::value)))
			.and_where(Expr::col("kind").eq(aidash_application::capabilities::pod::SHELL))
			.and_where(matches_command)
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(operation) = operation else {
		return Ok(None);
	};
	if operation.run_id != run.id {
		AuthorizationRunRead::record_sources(
			&mut **access.tx,
			run.id,
			evidence_runs[&operation.run_id],
			&[("run".into(), operation.run_id)],
		)
		.await?;
	}
	let command = operation.input["command"]
		.as_str()
		.unwrap_or_default()
		.to_owned();
	let exit_code = operation.result["exit_code"].as_i64();
	if !include_output {
		return Ok(Some(CommandResult::new(command, exit_code, "")));
	}
	if let Some(output_file) = operation.result.get("output_file") {
		use crate::apps::execution::capabilities::serializers::contracts::FileEntry;
		let file: FileEntry = serde_json::from_value(output_file.clone())?;
		let edge = evidence::OUTPUT_EDGE_BYTES as u64;
		if file.size > 2 * edge {
			let head = store
				.capabilities
				.read_range(access, &file, 0, edge + 3)
				.await?;
			let tail = store
				.capabilities
				.read_range(access, &file, file.size - edge - 3, edge + 3)
				.await?;
			return Ok(Some(CommandResult::with_cut(
				command,
				exit_code,
				&String::from_utf8_lossy(&head),
				&String::from_utf8_lossy(&tail),
			)));
		}
	}
	let mut scope = super::files::Scope {
		store: Some(store),
		access,
		run: Some(run),
	};
	let (bytes, offset) =
		aidash_application::capabilities::projection::output_bytes(&mut scope, &operation.view())
			.await?;
	let output = String::from_utf8_lossy(&bytes);
	let mut result = CommandResult::new(command, exit_code, &output);
	result.runner_output_incomplete = offset != 0 || operation.result["truncated"] == true;
	Ok(Some(result))
}
