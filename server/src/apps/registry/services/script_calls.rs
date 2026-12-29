//! Script tool calls that get a Run of their own (#1657 d9, d10, d22, d31),
//! whoever makes them, and who may see what a call recorded.

use super::super::repositories::script_tools::{
	self, InvocationRecord, InvocationStatus, NewInvocation, StartInvocationOutcome,
};
use super::script_deps::{ValidatedDependencyLock, validate_dependencies};
use crate::apps::execution::capabilities::services::endpoints::run_of_task;
use crate::apps::execution::repositories::tools::script::completion::matches_schema;
use crate::apps::identity::repositories::execution::Grant;
use crate::apps::workspaces::models::DutyRecord;
use crate::authorization::{access::Access, catalog, execution::delegate_in};
use crate::domain::RunMetadata;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::capabilities::approvals::{
	INVOKE, ToolCallApproval, ToolCallRequest, ToolCallTarget, tool_call,
};
use aidash_application::registry::system::agents::{SCRIPT_RUNNER_ID, SCRIPT_RUNNER_VERSION};
use aidash_application::tenancy::TenancyScope;
use aidash_application::threads::mutations;
use aidash_domain::app_api::{AppCallerKind, AppCallerScope};
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::nodes::NodeName;
use aidash_domain::provider::ToolCall;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::script::ScriptToolConfig;
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as _;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use uuid::Uuid;

/// How often a waiting request looks at the call it waits for.
const POLL: Duration = Duration::from_millis(250);
const HISTORY_DEFAULT: u64 = 50;
const HISTORY_MAX: u64 = 200;

/// Whether `thread` is a Subnode Thread, whose admission admits only its declared
/// Topology members (never `aidash.script-runner` or script-called Agents).
pub(crate) async fn is_subnode_thread(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<bool> {
	use crate::apps::execution::models::subnodes::SubnodeRecord;
	let rows = SubnodeRecord::objects()
		.filter(SubnodeRecord::field_tenant().eq(tenant.to_owned()))
		.filter(SubnodeRecord::field_thread_id().eq(thread))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(!rows.is_empty())
}

/// The Scratch Space a Thread is bound to, so a child Thread opened outside a
/// Subnode inherits the caller's Space.
pub(crate) async fn thread_scratch_space(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<Option<Uuid>> {
	use crate::apps::workspaces::models::Thread as ThreadRecord;
	Ok(ThreadRecord::objects()
		.filter(ThreadRecord::field_tenant().eq(tenant.to_owned()))
		.filter(ThreadRecord::field_id().eq(thread))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.map(|row| row.scratch_space_id))
}

/// The Built-in agent that runs a call made outside an Agent's own Run.
pub(crate) fn script_runner() -> EntityRef {
	EntityRef {
		id: SCRIPT_RUNNER_ID.to_owned(),
		version: SCRIPT_RUNNER_VERSION.to_owned(),
	}
}

/// The Script tool a registered definition describes.
pub(crate) fn script_config(entry: &crate::registry::Entry) -> Result<ScriptToolConfig> {
	let other = || {
		Error::Invalid(format!(
			"{}@{} is not a Script tool",
			entry.id, entry.version
		))
	};
	if entry.kind != "tool" {
		return Err(other());
	}
	ScriptToolConfig::from_tool(&entry.config)?.ok_or_else(other)
}

/// `caller_kind` of a call a Duty makes because it names the tool as its Router
/// or Watcher.
pub(crate) const DUTY_CALLER: &str = "duty";

/// The Script tool `reference` names, if the person may call it on the access's
/// Node and it can run.
pub(crate) async fn callable(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<ScriptToolConfig> {
	let config = script_config(&catalog::entry(access, reference, "tool.invoke").await?)?;
	let tenant = access.identity.tenant.clone();
	runnable(&mut **access.tx, &tenant, reference, &config).await?;
	Ok(config)
}

pub(super) fn check_input(input: &Value, config: &ScriptToolConfig) -> Result<()> {
	matches_schema(input, &config.input_schema).map_err(|reason| {
		Error::Invalid(format!(
			"the input does not match the tool's input schema: {reason}"
		))
	})
}

/// Each lock of a version with the digest of its stored bundle. Refuses a
/// version without passing examples or without its dependencies (#1657 d1, d5).
/// A built-in app's tool was tested when its release was built (#1657 d30).
pub(crate) async fn runnable(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tool: &EntityRef,
	config: &ScriptToolConfig,
) -> Result<Vec<(ValidatedDependencyLock, String)>> {
	if !config.of_builtin_app()
		&& !script_tools::all_tests_passed(
			&script_tools::list_tests(tx, tenant, &tool.id, &tool.version).await?,
		) {
		return Err(Error::Invalid(format!(
			"{}@{} has no passing example tests on record",
			tool.id, tool.version
		)));
	}
	let stored = script_tools::list_dependencies(tx, tenant, &tool.id, &tool.version).await?;
	validate_dependencies(config.language, &config.dependencies)?
		.into_iter()
		.map(|lock| {
			let digest = stored
				.iter()
				.find(|bundle| {
					bundle.ecosystem == lock.ecosystem && bundle.lock_digest == lock.lock_digest
				})
				.map(|bundle| bundle.digest.clone())
				.ok_or_else(|| {
					Error::Invalid(format!(
						"{}@{} has no stored {} dependencies",
						tool.id, tool.version, lock.ecosystem
					))
				})?;
			Ok((lock, digest))
		})
		.collect()
}

/// A call that exists now.
#[derive(Clone)]
pub(crate) struct Call {
	pub record: InvocationRecord,
	/// The same caller had made it before.
	pub deduplicated: bool,
	pub thread: Option<Uuid>,
}

fn caller_kind(scope: &AppCallerScope) -> &'static str {
	match scope.caller_kind {
		AppCallerKind::BrowserSession => "browser_session",
		AppCallerKind::ViewerToken => "viewer_token",
		AppCallerKind::ScriptRun => "script_run",
		AppCallerKind::InlineScript => "inline_script",
	}
}

/// What a calling script's own declaration lets it call. A script that changes
/// nothing, or that may be repeated without asking, must not do through
/// another tool what it did not declare.
fn check_caller(
	scope: &AppCallerScope,
	caller: Option<&InvocationRecord>,
	target: &ScriptToolConfig,
) -> Result<()> {
	if scope.caller_kind == AppCallerKind::ScriptRun
		&& scope
			.declared_effects
			.as_ref()
			.is_some_and(|effects| effects.is_empty())
		&& !target.declared_effects.is_empty()
	{
		return Err(Error::Invalid(
			"a pure Script tool may call only pure Script tools".into(),
		));
	}
	if caller.is_some_and(|caller| caller.replay.is_read_only()) && !target.replay.is_read_only() {
		return Err(Error::Invalid(
			"a read_only Script tool may call only read_only Script tools".into(),
		));
	}
	Ok(())
}

/// Refuses a tool that already runs above this call (#1657 d22).
pub(crate) fn check_cycle(above: &[EntityRef], tool: &EntityRef) -> Result<()> {
	if above.contains(tool) {
		return Err(Error::Invalid(format!(
			"{}@{} already runs above this call, so calling it again is a cycle",
			tool.id, tool.version
		)));
	}
	Ok(())
}

/// A script's token names its person but no credential, and a Run cannot exist
/// without one. What a script starts acts under the credential its own Run has,
/// so whatever ends that credential ends both.
pub(crate) async fn act_under_run_credential(
	access: &mut Access,
	scope: &AppCallerScope,
) -> Result<()> {
	let Some(run) = scope.run_id else {
		return Ok(());
	};
	if !access.identity.credential_id.is_nil() {
		return Ok(());
	}
	let grant = Grant::lookup(&mut **access.tx, run)
		.await?
		.filter(|grant| {
			grant.tenant == access.identity.tenant && grant.root_subject == access.identity.subject
		})
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
	access.identity.credential_id = grant.credential_id;
	Ok(())
}

/// Starts `tool`, or finds the call `key` already names, in the caller's
/// transaction. The person behind the caller decides what it may do.
pub(crate) async fn start(
	f: &Federation,
	access: &mut Access,
	scope: &AppCallerScope,
	node: &NodeName,
	tool: &EntityRef,
	input: &Value,
	key: Option<&str>,
) -> Result<Call> {
	scope.require_node(node)?;
	act_under_run_credential(access, scope).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let resource = access.node_resource(node).await?;
	access.require(&resource, NODE_USE).await?;
	access.set_node(node.clone());
	if scope.caller_kind == AppCallerKind::InlineScript {
		let duty = scope.duty_id.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
		check_duty_list(&mut **access.tx, &tenant, duty, tool).await?;
	}
	let entry = catalog::entry(access, tool, "tool.invoke").await?;
	let config = script_config(&entry)?;
	if scope.caller_kind == AppCallerKind::ViewerToken {
		// An app's tool runs in its App Pod, never in a Task Pod (#1657 d8).
		return Err(Error::Invalid(
			"an app's screen calls its tools through `callScriptTool`".into(),
		));
	}
	check_input(input, &config)?;
	// Whatever ends the caller waits for this transaction, then stops this call.
	let caller = match scope.invocation_id {
		Some(id) => Some(script_tools::hold_running(&mut **access.tx, &tenant, id).await?),
		None => None,
	};
	check_caller(scope, caller.as_ref(), &config)?;
	check_cycle(
		&script_tools::calls_above(&mut **access.tx, &tenant, scope.invocation_id).await?,
		tool,
	)?;
	runnable(&mut **access.tx, &tenant, tool, &config).await?;
	let started = script_tools::start_invocation(
		&mut **access.tx,
		NewInvocation {
			id: Uuid::new_v4(),
			tenant: &tenant,
			node: node.as_str(),
			tool_id: &tool.id,
			tool_version: &tool.version,
			run_id: scope.run_id,
			task_id: None,
			duty_id: scope.duty_id,
			caller_kind: caller_kind(scope),
			caller_subject: &subject,
			parent_invocation_id: scope.invocation_id,
			input,
			idempotency_key: key,
			replay: config.replay,
			started_at: Utc::now(),
		},
	)
	.await?;
	let mut record = match started {
		StartInvocationOutcome::Started(record) => record,
		StartInvocationOutcome::Deduplicated(record) => {
			if !visible(access, &record).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
			return Ok(Call {
				record,
				deduplicated: true,
				thread: None,
			});
		}
		StartInvocationOutcome::UncertainConflict(record) => {
			return Err(Error::Conflict(format!(
				"what the earlier call {} with this idempotency_key changed is not known, so it is not repeated",
				record.id
			)));
		}
	};
	let calling_run = match scope.run_id {
		Some(run) => Some(
			run_metadata(access, run)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))?,
		),
		None => None,
	};
	if let Some(run) = &calling_run {
		require_approved(f, access, run, &record, &config, input).await?;
	}
	let title = format!("Script tool {}@{}", tool.id, tool.version);
	let in_subnode = match &calling_run {
		Some(run) => is_subnode_thread(&mut **access.tx, &tenant, run.thread_id).await?,
		None => false,
	};
	let inherited_scratch = match &calling_run {
		Some(run) if in_subnode => {
			thread_scratch_space(&mut **access.tx, &tenant, run.thread_id).await?
		}
		_ => None,
	};
	let mut threads = crate::bootstrap::thread_mutations(access, &f.store);
	threads.scratch_policy = Some(&f.config.scratch_policy);
	let (thread, parent_id) = match &calling_run {
		Some(run) if !in_subnode => (run.thread_id, scope.run_task_id),
		_ => {
			threads.requested_scratch = inherited_scratch;
			(
				mutations::create(&mut threads, record.id, &title, Some(node))
					.await?
					.id,
				None,
			)
		}
	};
	let task = mutations::create_task(
		&mut threads,
		thread,
		&aidash_domain::NewTask {
			task_model: None,
			title,
			description: format!("Runs {}@{} once.", tool.id, tool.version),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id,
		},
		None,
	)
	.await?;
	delegate_in(f, access, task.id, &script_runner()).await?;
	let run = run_of_task(access, task.id).await?;
	script_tools::bind_execution(&mut **access.tx, &tenant, record.id, run.id, task.id).await?;
	record.run_id = Some(run.id);
	record.task_id = Some(task.id);
	Ok(Call {
		record,
		deduplicated: false,
		thread: Some(thread),
	})
}

/// Makes `task`, which a Duty started for its Router or Watcher, run the Script
/// tool version the Duty names (#1657 d3). It acts for the access's person, the
/// Duty's Requester, in the Run of the Duty's own Agent like an inline script.
pub(crate) async fn start_for_duty(
	f: &Federation,
	access: &mut Access,
	node: &NodeName,
	(duty, task): (Uuid, Uuid),
	tool: &EntityRef,
	input: &Value,
) -> Result<()> {
	access.set_node(node.clone());
	let config = callable(access, tool).await?;
	check_input(input, &config)?;
	let run = run_of_task(access, task).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let started = script_tools::start_invocation(
		&mut **access.tx,
		NewInvocation {
			id: Uuid::new_v4(),
			tenant: &tenant,
			node: node.as_str(),
			tool_id: &tool.id,
			tool_version: &tool.version,
			run_id: Some(run.id),
			task_id: Some(task),
			duty_id: Some(duty),
			caller_kind: DUTY_CALLER,
			caller_subject: &subject,
			parent_invocation_id: None,
			input,
			idempotency_key: None,
			replay: config.replay,
			started_at: Utc::now(),
		},
	)
	.await?;
	// Without a key every call is a new one.
	let StartInvocationOutcome::Started(record) = started else {
		return Err(Error::Conflict("the Duty's call already exists".into()));
	};
	let run = run_metadata(access, run.id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
	require_approved(f, access, &run, &record, &config, input).await
}

/// A script cannot wait for a person, so a call that needs one is refused
/// (#1657 d16). The caller's transaction then takes the request back. A built-in
/// app's tool needs no approval, as Aidash's own tools do not (#1657 d30); the
/// Tenant's policy can still forbid it.
async fn require_approved(
	f: &Federation,
	access: &mut Access,
	run: &RunMetadata,
	record: &InvocationRecord,
	config: &ScriptToolConfig,
	input: &Value,
) -> Result<()> {
	let tool = format!("{}@{}", record.tool_id, record.tool_version);
	let approval = tool_call(
		&mut crate::bootstrap::approval_scope(Some(&f.store), access),
		run,
		ToolCallRequest {
			key: format!("script-call:{}", record.id),
			tool: ToolCallTarget::Registry(EntityRef {
				id: record.tool_id.clone(),
				version: record.tool_version.clone(),
			}),
			operation: INVOKE.into(),
			call: ToolCall {
				id: record.id.to_string(),
				name: record.tool_id.clone(),
				arguments: input.clone(),
			},
			area: None,
			read_only: record.replay.is_read_only() || config.of_builtin_app(),
			host: None,
			context_revision: None,
			ask_person: false,
		},
	)
	.await?;
	match approval {
		ToolCallApproval::Approved { .. } => Ok(()),
		ToolCallApproval::Pending { .. } => Err(Error::Refused(format!(
			"{tool} needs a person's approval, which a script cannot wait for"
		))),
		ToolCallApproval::Refused(_) => {
			Err(Error::Refused(format!("the call of {tool} was refused")))
		}
	}
}

/// An inline Router or Watcher calls only what its Duty lists (#1657 d10).
async fn check_duty_list(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	tool: &EntityRef,
) -> Result<()> {
	let duty = DutyRecord::objects()
		.filter(DutyRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyRecord::field_id().eq(duty))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		))?;
	let listed: Vec<String> = serde_json::from_value(duty.allowed_script_tools.0)?;
	let wanted = format!("{}@{}", tool.id, tool.version);
	if listed.contains(&wanted) {
		Ok(())
	} else {
		Err(Error::Invalid(format!(
			"{wanted} is not in this Duty's allowed_script_tools"
		)))
	}
}

pub(crate) async fn run_metadata(access: &mut Access, run: Uuid) -> Result<Option<RunMetadata>> {
	let tenant = access.identity.tenant.clone();
	crate::database::query_as(
		&Query::select()
			.columns(
				crate::database::RUN_METADATA_COLUMNS
					.iter()
					.copied()
					.map(Alias::new),
			)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await
}

/// Whether the reader may see what a Run recorded now, its own reads included.
async fn run_readable(access: &mut Access, run: Uuid) -> Result<bool> {
	let Some(run) = run_metadata(access, run).await? else {
		return Ok(false);
	};
	Ok(access.allowed(run.thread_id, "thread.read").await?
		&& access.run_visible(&run).await?
		&& access.run_reads_visible(run.id).await?)
}

/// Whether the reader may see a call: as they may its Run, or, for a call that
/// never got one, when they made it.
pub(crate) async fn visible(access: &mut Access, record: &InvocationRecord) -> Result<bool> {
	match record.run_id {
		Some(run) => run_readable(access, run).await,
		None => Ok(record.caller_subject == access.identity.subject),
	}
}

/// The call `id` of a version, if the reader may see it now.
pub(crate) async fn visible_invocation(
	access: &mut Access,
	tool: &EntityRef,
	id: Uuid,
) -> Result<Option<InvocationRecord>> {
	let tenant = access.identity.tenant.clone();
	let Some(record) = script_tools::get_invocation(&mut **access.tx, &tenant, id)
		.await?
		.filter(|record| record.tool_id == tool.id && record.tool_version == tool.version)
	else {
		return Ok(None);
	};
	Ok(visible(access, &record).await?.then_some(record))
}

/// The calls of a version the reader may see now, newest first. The page is cut
/// after the check, so a hidden call neither shows nor leaves a gap.
pub(crate) async fn visible_invocations(
	access: &mut Access,
	tool: &EntityRef,
	offset: u64,
	limit: Option<u64>,
) -> Result<Vec<InvocationRecord>> {
	let tenant = access.identity.tenant.clone();
	let limit = limit.unwrap_or(HISTORY_DEFAULT).clamp(1, HISTORY_MAX);
	let (mut skip, mut page, mut before) = (offset, vec![], None);
	let mut runs: BTreeMap<Uuid, bool> = BTreeMap::new();
	loop {
		let rows = script_tools::invocations_before(
			&mut **access.tx,
			&tenant,
			(&tool.id, &tool.version),
			before,
			HISTORY_MAX,
		)
		.await?;
		let Some(last) = rows.last() else {
			return Ok(page);
		};
		before = Some((last.started_at, last.id));
		for record in rows {
			let seen = match record.run_id.and_then(|run| runs.get(&run).copied()) {
				Some(seen) => seen,
				None => {
					let seen = visible(access, &record).await?;
					if let Some(run) = record.run_id {
						runs.insert(run, seen);
					}
					seen
				}
			};
			if !seen {
				continue;
			}
			if skip > 0 {
				skip -= 1;
				continue;
			}
			page.push(record);
			if page.len() as u64 == limit {
				return Ok(page);
			}
		}
	}
}

/// Waits until a call has ended, or `limit` has passed, and returns it as it is
/// then. No transaction is open while it waits.
pub(crate) async fn wait(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	limit: Duration,
) -> Result<InvocationRecord> {
	let scope = TenancyScope::tenant(tenant)?;
	let deadline = tokio::time::Instant::now() + limit;
	loop {
		let record = f
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				script_tools::get_invocation(&mut **tx, tenant, id).await
			})
			.await?
			.ok_or_else(|| Error::NotFound(format!("script tool invocation {id}")))?;
		if record.status != InvocationStatus::Running || tokio::time::Instant::now() >= deadline {
			return Ok(record);
		}
		tokio::time::sleep(POLL).await;
	}
}

#[cfg(test)]
mod tests;
