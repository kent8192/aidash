use super::{contracts::*, management::*, service, sessions};
use crate::{
	Error, Result,
	apps::execution::repositories::{store::DutyTaskStart, stored_files::StoredBlob},
	authorization::{access::Access, execution, identity::Actor},
	domain::{NewTask, Run},
	federation::Federation,
	registry::EntityRef,
	store::Store,
};
use aidash_application::OutsideTx;
use aidash_domain::capabilities::approvals::ApprovalState as DomainApproval;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	capabilities::faults::{FaultKind, PodCause},
	tool::ReceiptRefusal,
};
use reinhardt::query::{Alias, Expr, Order, PostgresQueryBuilder};
use serde_json::{Value, json};
use uuid::Uuid;

async fn with_access<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	actor: Actor,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::Invalid(
			"core file operations require a tenant subject credential".into(),
		));
	};
	Access::scoped(outside, &f.store, &identity, work).await
}
fn typed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
	Ok(serde_json::from_value(value)?)
}
pub(crate) async fn configure_agent(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: String,
	input: super::configuration::Configure,
) -> Result<ConfiguredAgent> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::Invalid(
			"core file operations require a tenant subject credential".into(),
		));
	};
	let value = Access::scoped_change(
		outside,
		&f.store,
		&identity,
		&["agent.configure", "registry.create"],
		async |access| super::configuration::configure(&f.store, access, id, input).await,
	)
	.await?;
	typed(value)
}
async fn with_run_access<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	actor: Actor,
	id: Uuid,
	work: impl for<'a> AsyncFnOnce(&'a mut Access, Run) -> Result<T>,
) -> Result<T> {
	with_access(outside, f, actor, async |access| {
		// Bind the caller to the immutable execution grant before session constraints
		// inspect its subject chain; the visibility checks still run afterward.
		// Authority is checked before existence is disclosed: a missing run and a run
		// outside the caller's immutable grant both answer with the same 403.
		let unavailable = |error| match error {
			Error::NotFound(_) => {
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
			}
			error => error,
		};
		let run = crate::apps::execution::models::Run::read_in(&mut **access.tx, id, None)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		execution::inherit_run_authority(access, &run)
			.await
			.map_err(unavailable)?;
		let run = access.run_for_action(id).await?;
		let config = service::settings(access, &run).await?;
		if config.core_capabilities.enabled() {
			sessions::initialize(&f.store, access, &run, &config).await?;
		}
		work(access, run).await
	})
	.await
}

// Status and Stop belong to the viewer's Run authority. They do not execute
// tools or read the Run's Working Area under its original execution grant.
async fn with_viewer_run_access<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	actor: Actor,
	id: Uuid,
	work: impl for<'a> AsyncFnOnce(&'a mut Access, Run) -> Result<T>,
) -> Result<T> {
	if matches!(&actor, Actor::DeploymentAdministrator) {
		return Err(Error::NotFound("run unavailable".into()));
	}
	with_access(outside, f, actor, async |access| {
		let run = viewer_run(access, id).await?;
		work(access, run).await
	})
	.await
}

/// [`with_viewer_run_access`] for work that changes the Run's Live preview. The
/// check of the Run may lock its Memory participant, which the order of ADR 0256
/// puts after the preview's row, so the row is locked first.
async fn with_viewer_preview_access<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	actor: Actor,
	(id, preview): (Uuid, Uuid),
	work: impl for<'a> AsyncFnOnce(&'a mut Access, Run) -> Result<T>,
) -> Result<T> {
	with_access(outside, f, actor, async |access| {
		crate::apps::execution::repositories::live_previews::lock(access, preview).await?;
		let run = viewer_run(access, id).await?;
		work(access, run).await
	})
	.await
}

async fn viewer_run(access: &mut Access, id: Uuid) -> Result<Run> {
	access
		.run_for_interaction(id)
		.await
		.map_err(|error| match error {
			Error::ForbiddenBecause(_) | Error::NotFound(_) => {
				Error::NotFound("run unavailable".into())
			}
			error => error,
		})
}

pub(crate) async fn areas(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	QueryInput(page): QueryInput<AreaQuery>,
) -> Result<AreaPage> {
	with_access(outside, &f, actor, async |access| {
		let rows: Vec<Area> = {
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = &access.identity.subject;
			let query_bind_3 = page.cursor.unwrap_or(Uuid::nil());
			let query_bind_5 = page.thread_id;
			crate::database::native::query_as(
				&sessions::select("core_execution_scopes")
					.and_where(
						Expr::col(Alias::new("tenant")).eq(Expr::value(query_bind_1.to_owned())),
					)
					.and_where(
						Expr::col(Alias::new("owner")).eq(Expr::value(query_bind_2.to_owned())),
					)
					.and_where(Expr::col(Alias::new("id")).gt(Expr::value(query_bind_3.to_owned())))
					.and_where(SimpleExpr::CustomWithExpr(
						"(?::uuid IS NULL OR thread_id = ?)".into(),
						vec![
							Expr::value(query_bind_5.to_owned()).into(),
							Expr::value(query_bind_5.to_owned()).into(),
						],
					))
					.order_by(Alias::new("id"), Order::Asc)
					.limit(51)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?
		};
		let next_cursor = if rows.len() == 51 {
			Some(rows[49].id)
		} else {
			None
		};
		let mut items = vec![];
		for area in rows.into_iter().take(50) {
			match sessions::authorize(access, &area, "file.read").await {
				Ok(()) => items.push(area),
				Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {}
				Err(error) => return Err(error),
			}
		}
		Ok(AreaPage { items, next_cursor })
	})
	.await
}
pub(crate) async fn area_for_run(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<Area> {
	with_run_access(outside, &f, actor, id, async |access, run| {
		sessions::for_run(access, &run).await
	})
	.await
}
pub(crate) async fn file_read(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: ToolFileRead,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "file_read", json!(input)).await
}
pub(crate) async fn file_search(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: ToolFileSearch,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "file_search", json!(input)).await
}
/// The most rounds of outside work one file call runs: placing its Task Pod,
/// then drawing a page or reading a saved tree.
const OUTSIDE_ROUNDS: usize = 3;

/// One boxed future for every Tool endpoint here, so that each handler does
/// not carry the whole dispatch in its own type (#2245).
fn dispatch<'a>(
	outside: &'a mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	name: &'a str,
	input: Value,
) -> futures_util::future::BoxFuture<'a, Result<Envelope>> {
	Box::pin(dispatch_inner(outside, f, actor, id, name, input))
}

async fn dispatch_inner(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	name: &str,
	input: Value,
) -> Result<Envelope> {
	use super::service::Invocation;
	use crate::apps::execution::repositories::{files::RequestPatchClaims, subnodes};

	let key = Uuid::new_v4().to_string();
	let writes = !matches!(name, "file_read" | "file_search");
	// Work the call runs outside its transaction (a page to draw, a Task Pod
	// to place, a saved tree to read) is run here with the authority
	// committed, then the call is made again under a fresh one, which must
	// have the policy the first one had.
	let mut admitted = None;
	let mut drawn = None;
	let mut rounds = 0;
	let (policy_revision, (tenant, principal), metadata, request) = loop {
		let (revision, caller, metadata, invocation) =
			with_run_access(outside, &f, actor.clone(), id, async |access, run| {
				let revision = access.snapshot.revision;
				if admitted.is_some_and(|admitted| admitted != revision) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				if writes {
					subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
				}
				let invocation = service::invoke(
					&f.store,
					access,
					&run,
					name,
					input.clone(),
					&key,
					drawn.take(),
				)
				.await?;
				// The principal whose request rows hold this call's patch claim.
				let caller = (
					access.identity.tenant.clone(),
					access.identity.subject.clone(),
				);
				Ok((revision, caller, run.metadata(), invocation))
			})
			.await?;
		admitted = Some(revision);
		match invocation {
			Invocation::Complete(output) => return Ok(*output),
			Invocation::Pod(request) => break (revision, caller, metadata, request),
			Invocation::Outside(work) if rounds < OUTSIDE_ROUNDS => {
				rounds += 1;
				drawn = Some(work.execute(&f.store, outside).await?);
			}
			Invocation::Outside(_) => return Err(Error::Conflict("FILE_CHANGED".into())),
		}
	};
	let claims = RequestPatchClaims {
		store: &f.store,
		tenant: &tenant,
		principal: &principal,
	};
	let ran = request.execute(outside, &metadata, &claims).await;
	with_run_access(outside, &f, actor, id, async |access, run| {
		if access.snapshot.revision != policy_revision {
			return Err(
				aidash_application::capabilities::files::scratch_policy_changed(run.id, name)
					.into(),
			);
		}
		if writes {
			subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
		}
		let mut scope = crate::bootstrap::file_scope(Some(&f.store), access, Some(&run));
		let output = ran?.settle(&mut scope, &run.metadata(), name, &key).await?;
		answer_person(&output)?;
		service::envelope(output)
	})
	.await
}

/// A person's client keeps its idempotency key only after an error. A call whose receipt
/// says it did not succeed is therefore answered with the status and sentence of that
/// receipt's `error`, so the same patch can be asked for again (#2188).
fn answer_person(output: &aidash_domain::capabilities::files::Envelope) -> Result<()> {
	let Ok(ReceiptRefusal::Pod(PodCause::Ended(end))) =
		serde_json::from_value(output.result["refusal"].clone())
	else {
		return Ok(());
	};
	Err(match end.kind() {
		FaultKind::Invalid => Error::Invalid(end.sentence()),
		FaultKind::Conflict => Error::Conflict(end.sentence()),
		FaultKind::NotFound => Error::NotFound(end.sentence()),
		// Only a withdrawn authority ends a command as forbidden.
		FaultKind::Forbidden => {
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
		}
	})
}

pub(crate) async fn shell(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: Shell,
) -> Result<OperationResult> {
	let value = dispatch(outside, f, actor, id, "shell", json!(input)).await?;
	Ok(serde_json::from_value(json!(value))?)
}
pub(crate) async fn apply_patch(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: Patch,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "apply_patch", json!(input)).await
}
pub(crate) async fn shell_poll(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: OperationInput,
) -> Result<OperationResult> {
	let value = dispatch(outside, f, actor, id, "shell_poll", json!(input)).await?;
	Ok(serde_json::from_value(json!(value))?)
}
pub(crate) async fn shell_cancel(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: OperationInput,
) -> Result<OperationResult> {
	let value = dispatch(outside, f, actor, id, "shell_cancel", json!(input)).await?;
	Ok(serde_json::from_value(json!(value))?)
}
pub(crate) async fn session(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<SessionStatus> {
	with_access(outside, &f, actor, async |access| {
		let area = sessions::load(access, id).await?;
		sessions::status(access, &area).await
	})
	.await
}
/// The Run just admitted for `task` in this transaction.
pub(crate) async fn run_of_task(access: &mut Access, task: Uuid) -> Result<Run> {
	aidash_server::database::query_as(
		&sessions::select("task_executions")
			.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **access.tx)
	.await
}

fn invalid_url_intent(error: aidash_domain::research::intent::InvalidUrlIntent) -> Error {
	Error::Invalid(format!("INVALID_URL_INTENT: {error}"))
}

/// Checks the pages one input asks the Run to read, before anything is
/// written. They are recorded beside the input, never in its text (ADR 0052).
fn check_url_intents(pages: &[String]) -> Result<()> {
	aidash_domain::research::intent::validate(pages).map_err(invalid_url_intent)
}

/// Records the pages `requested_by` asked `run` to read with one input:
/// its Task when `input_key` is `None`. A Run whose Agent binds no Page
/// reading operation cannot act on them, so they are refused instead.
async fn record_url_intents(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
	input_key: Option<&str>,
	pages: &[String],
	requested_by: &str,
) -> Result<()> {
	if pages.is_empty() {
		return Ok(());
	}
	let reads = run
		.context
		.binding_snapshot
		.as_deref()
		.is_some_and(aidash_domain::research::intent::reads_pages);
	if !reads {
		return Err(invalid_url_intent(
			aidash_domain::research::intent::InvalidUrlIntent::NoPageReading,
		));
	}
	crate::apps::execution::models::url_intents::UrlIntentRecord::record(
		tx,
		run.id,
		input_key,
		pages,
		requested_by,
	)
	.await
}

pub(crate) async fn steer(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: Steer,
) -> Result<Steered> {
	let (result, tenant) = with_access(outside, &f, actor, async |access| {
		crate::apps::workspaces::repositories::conducted::hold_of_run(
			&mut access.tx,
			input.expected_run_id,
		)
		.await?;
		let area = sessions::load(access, id).await?;
		let digest = crate::registry::digest(&json!(["steer", id, input]));
		let (result, tenant) = if let Some(result) =
			sessions::cached(access, input.idempotency_key, &digest).await?
		{
			(
				serde_json::from_value::<Steered>(result)?,
				access.identity.tenant.clone(),
			)
		} else {
			if sessions::status(access, &area).await?.active_run_id != Some(input.expected_run_id) {
				return Err(Error::Conflict(
					"ACTIVE_RUN_CHANGED: reload before steering".into(),
				));
			}
			let run = access.run_for_interaction(input.expected_run_id).await?;
			let run_resource = access.resource("run", run.id, json!({}));
			access.require(&run_resource, "run.message").await?;
			let thread_resource = access.resource("thread", area.thread_id, json!({}));
			access.require(&thread_resource, "message.create").await?;
			let limit = f.message_limit_in(access.tx.as_mut(), &run).await?;
			let sender = access.identity.subject.clone();
			check_url_intents(&input.read_pages)?;
			let tenant = access.identity.tenant.clone();
			let key = format!("steer:{}:{}", run.id, input.idempotency_key);
			f.store
				.accept_run_message_in(
					access.tx.as_mut(),
					run.id,
					&sender,
					&input.content,
					&key,
					limit,
				)
				.await?;
			record_url_intents(
				access.tx.as_mut(),
				&run,
				Some(&key),
				&input.read_pages,
				&sender,
			)
			.await?;
			let result = Steered {
				accepted_run_id: run.id,
			};
			crate::apps::execution::capabilities::models::CoreRequest::remember(
				access.tx.as_mut(),
				&tenant,
				&sender,
				input.idempotency_key,
				&digest,
				json!(result),
			)
			.await?;
			(result, tenant)
		};
		Ok((result, tenant))
	})
	.await?;
	let run = f
		.store
		.run(
			outside,
			&aidash_application::tenancy::TenancyScope::tenant(&tenant)?,
			result.accepted_run_id,
		)
		.await?;
	if let Err(error) = f.deliver_run_messages(outside, &run).await {
		tracing::warn!(run_id=%run.id, %error, "steer awaits durable delivery");
	}
	f.notify.notify_waiters();
	Ok(result)
}

pub(crate) async fn skill_import(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	input: crate::skill_import::ImportRequest,
) -> Result<super::skills::SkillAttachment> {
	with_access(outside, &f, actor, async |access| {
		let resource = access.resource("skill_attachment", "import", json!({}));
		access.require(&resource, "skill.import").await?;
		Ok(())
	})
	.await?;
	let result = crate::skill_import::import(input).await?;
	super::skills::imported(
		result
			.selected
			.ok_or_else(|| Error::Invalid(format!("SELECT_SKILL: {}", json!(result.skills))))?,
	)
}

/// Checks that `thread` is a live Thread the caller may read, holding
/// its row lock like Thread deletion does, so a deletion that already
/// passed its final area page cannot race the caller's write.
pub(crate) async fn readable_thread(access: &mut Access, thread: Uuid) -> Result<()> {
	crate::apps::workspaces::models::Thread::lock_existing(&mut *access.tx, thread)
		.await
		.map_err(|error| match error {
			Error::NotFound(_) => Error::NotFound("thread unavailable".into()),
			error => error,
		})?;
	super::thread_lifecycle::visible(&mut access.tx, thread).await?;
	let resource = access.thread(thread).await?;
	access.require(&resource, "thread.read").await?;
	Ok(())
}

/// Starts an Agent's Run in a Thread inside `access`'s transaction, as its
/// subject: a Root Task and its delegation. Duties start their Tasks through
/// it as their Requester (#557, #1011). The Task records its Duty before the
/// claim pins the Duty's mission and procedure. The Task ID is None when the
/// idempotency key returned an earlier start.
pub(crate) async fn start_in_thread(
	f: &Federation,
	access: &mut Access,
	(thread, agent): (Uuid, String),
	input: Enqueue,
	duty: Option<DutyTaskStart>,
) -> Result<(Area, Option<Uuid>)> {
	// Thread deletion takes this same row lock before writing its
	// tombstone, so a Run cannot commit behind a delete that already passed
	// its final area page.
	readable_thread(access, thread).await?;
	let digest = crate::registry::digest(&json!(["thread_run", thread, agent, input]));
	if let Some(previous) = sessions::cached(access, input.idempotency_key, &digest).await? {
		let id = serde_json::from_value(previous["area_id"].clone())?;
		return Ok((sessions::load(access, id).await?, None));
	}
	check_url_intents(&input.read_pages)?;
	let creator = access.identity.subject.clone();
	let run = start_root_execution(
		f,
		access,
		thread,
		&EntityRef {
			id: agent,
			version: input.agent_version,
		},
		&NewTask {
			task_model: input.task_model,
			title: input.title,
			description: input.description,
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		},
		duty,
	)
	.await?;
	record_url_intents(&mut *access.tx, &run, None, &input.read_pages, &creator).await?;
	let area = sessions::for_run(access, &run).await?;
	sessions::cache(
		access,
		input.idempotency_key,
		&digest,
		&json!({"area_id":area.id}),
	)
	.await?;
	Ok((area, Some(run.task_id)))
}

/// Admit a new Root Task for a caller holding the live Thread lock and
/// Thread read authority. Delegation checks Task and target authority.
pub(crate) async fn start_root_execution(
	f: &Federation,
	access: &mut Access,
	thread: Uuid,
	agent: &EntityRef,
	input: &NewTask,
	duty: Option<DutyTaskStart>,
) -> Result<Run> {
	let resource = access.thread(thread).await?;
	access.require(&resource, "task.create").await?;
	let creator = access.identity.subject.clone();
	let task = f
		.store
		.create_task_with_duty_in(&mut access.tx, thread, input, &creator, None, duty)
		.await?;
	execution::delegate_in(f, access, task.id, agent).await?;
	run_of_task(access, task.id).await
}

pub(crate) async fn thread_run(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	target: (Uuid, String),
	input: Enqueue,
) -> Result<Area> {
	let result = with_access(outside, &f, actor, async |access| {
		start_in_thread(&f, access, target, input, None)
			.await
			.map(|(area, _)| area)
	})
	.await?;
	f.notify.notify_waiters();
	Ok(result)
}

pub(crate) async fn outbound_get(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: super::approvals::Outbound,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "outbound_get", json!(input)).await
}

pub(crate) async fn outbound_history(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	QueryInput(page): QueryInput<Page>,
) -> Result<OutboundPage> {
	with_run_access(outside, &f, actor, id, async |access, run| {
		sessions::context_authority(access, &run).await?;
		let records: Vec<super::records::Record> = {
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = &access.identity.subject;
			let query_bind_3 = id.to_string();
			let query_bind_4 = page.cursor.unwrap_or(Uuid::nil());
			crate::database::native::query_as(
				&sessions::select("core_records")
					.and_where(
						Expr::col(Alias::new("tenant")).eq(Expr::value(query_bind_1.to_owned())),
					)
					.and_where(
						Expr::col(Alias::new("owner")).eq(Expr::value(query_bind_2.to_owned())),
					)
					.and_where(
						Expr::col(Alias::new("kind")).eq(reinhardt::query::Expr::value("outbound")),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(data->>'run_id' = ?)".into(),
						vec![Expr::value(query_bind_3.to_owned()).into()],
					))
					.and_where(Expr::col(Alias::new("id")).gt(Expr::value(query_bind_4.to_owned())))
					.order_by(Alias::new("id"), Order::Asc)
					.limit(51)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?
		};
		let next_cursor = (records.len() == 51).then(|| records[49].id);
		let mut items = vec![];
		for record in records.into_iter().take(50) {
			let mut item = super::approvals::view(&f.store, access, &run, &record).await?;
			item["url"] = record.data["url"].clone();
			item["final_url"] = record.data["final_url"].clone();
			items.push(serde_json::from_value(item)?);
		}
		Ok(OutboundPage { items, next_cursor })
	})
	.await
}
/// Approval records that end with their Run, so a pending one whose Run has
/// ended is closed rather than left to be decided.
fn ends_with_run(row: &super::records::Record) -> bool {
	matches!(row.kind.as_str(), "tool_call" | "sampling")
		&& row.state == DomainApproval::Pending.as_str()
}
/// The most cards one page of approvals holds.
const APPROVAL_PAGE: usize = 50;
/// The most rows one request reads before it returns a short page and a cursor.
/// Who may decide an approval is judged per row (ADR 0135), so rows the reader
/// cannot see are skipped after the query; this bounds the work a page of
/// mostly invisible rows costs.
const APPROVAL_SCAN: usize = 10 * APPROVAL_PAGE;
pub(crate) async fn approval_list(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	QueryInput(query): QueryInput<ApprovalQuery>,
) -> Result<ApprovalPage> {
	let value = with_access(outside, &f, actor, async |access| {
		let subject = access.identity.subject.clone();
		// Only a requester or a `capability_approver` can be an Eligible
		// approver of anything (ADR 0135), so anyone else is shown only their
		// own requests. Who may see each row is judged below, as policy stands.
		let may_approve_others =
			access
				.snapshot
				.bundle
				.subjects
				.get(&subject)
				.is_some_and(|person| {
					person.enabled
						&& person.kind == aidash_domain::policy::SubjectKind::User
						&& person.attributes["capability_approver"] == true
				});
		let (kinds, state): (&[&str], _) = match query.state {
			Some(ApprovalState::Pending) => (
				&["outbound", "tool_call", "sampling"],
				Some(DomainApproval::Pending.as_str()),
			),
			Some(ApprovalState::Active) => (&["grant"], Some(DomainApproval::Active.as_str())),
			None => (&["outbound", "grant", "tool_call", "sampling"], None),
		};
		let mut cursor = query.cursor.unwrap_or(Uuid::nil());
		let mut scanned = 0;
		let mut next_cursor = None;
		let mut items = vec![];
		'pages: loop {
			let mut select = sessions::select("core_records")
				.and_where(
					Expr::col(Alias::new("tenant"))
						.eq(Expr::value(access.identity.tenant.to_owned())),
				)
				.and_where(Expr::col(Alias::new("id")).gt(Expr::value(cursor)))
				.and_where(Expr::col(Alias::new("kind")).is_in(kinds.iter().copied()))
				.order_by(Alias::new("id"), Order::Asc)
				.limit(APPROVAL_PAGE as u64 + 1)
				.to_owned();
			if !may_approve_others {
				select.and_where(Expr::col(Alias::new("owner")).eq(Expr::value(subject.clone())));
			}
			if let Some(state) = state {
				select
					.and_where(Expr::col(Alias::new("state")).eq(Expr::value(state)))
					.and_where(
						Expr::col(Alias::new("expires_at")).gt(Expr::value(chrono::Utc::now())),
					);
			}
			if query.state == Some(ApprovalState::Pending) {
				// A tool call approval ends with its Run: an inbox never
				// offers one whose Run has ended, since no decision on it could take
				// effect.
				select.and_where(Expr::cust(
					"(kind NOT IN ('tool_call', 'sampling') OR NOT EXISTS (SELECT 1 FROM task_executions r \
					 WHERE r.id::text = core_records.data->>'run_id' \
					 AND (r.phase IN ('COMPLETED', 'FAILED', 'CANCELLED') OR r.control = 'CANCELLED')))",
				));
			}
			let mut rows: Vec<super::records::Record> =
				crate::database::native::query_as(&select.to_string(PostgresQueryBuilder))
					.fetch_all(&mut **access.tx)
					.await?;
			let more = rows.len() > APPROVAL_PAGE;
			rows.truncate(APPROVAL_PAGE);
			// Every view, not only the inbox, shows a pending tool call
			// approval whose Run has ended as closed, as a decision on it would close
			// it, so no reader is offered it.
			let waiting: Vec<Uuid> = rows
				.iter()
				.filter(|row| ends_with_run(row))
				.filter_map(|row| serde_json::from_value(row.data["run_id"].clone()).ok())
				.collect();
			let ended: std::collections::HashSet<Uuid> = if waiting.is_empty() {
				Default::default()
			} else {
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("task_executions"))
						.and_where(
							Expr::col(Alias::new("id")).is_in(waiting.into_iter().map(Expr::value)),
						)
						.and_where(
							Expr::col(Alias::new("phase"))
								.is_in(["COMPLETED", "FAILED", "CANCELLED"])
								.or(Expr::col(Alias::new("control")).eq(Expr::value("CANCELLED"))),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **access.tx)
				.await?
				.into_iter()
				.collect()
			};
			let count = rows.len();
			for (index, row) in rows.into_iter().enumerate() {
				cursor = row.id;
				scanned += 1;
				let reader = super::approvals::reader(access, &row).await?;
				// An inbox lists only what the reader may decide, or revoke as an
				// approver; otherwise their own requests are listed too.
				let listed = match query.role {
					Some(ApprovalRole::Approver) => reader.approver,
					None => reader.visible,
				};
				if listed {
					items.push(approval_card(&f, access, &subject, &row, reader, &ended).await?);
				}
				let rest = more || index + 1 < count;
				if items.len() == APPROVAL_PAGE || (scanned >= APPROVAL_SCAN && rest) {
					next_cursor = rest.then_some(cursor);
					break 'pages;
				}
			}
			if !more {
				break;
			}
		}
		Ok(json!({"items": items, "next_cursor": next_cursor}))
	})
	.await?;
	typed(value)
}
/// One approval card as `subject` may see it.
async fn approval_card(
	f: &Federation,
	access: &mut Access,
	subject: &str,
	row: &super::records::Record,
	reader: aidash_application::capabilities::approvals::Reader,
	ended: &std::collections::HashSet<Uuid>,
) -> Result<Value> {
	let run: Uuid = serde_json::from_value(row.data["run_id"].clone())?;
	let run_ended = ends_with_run(row) && ended.contains(&run);
	// A Run grant past its `expires_at` no longer admits anything, so
	// it reads as expired rather than active and revocable.
	let expired = matches!(
		row.state.parse::<DomainApproval>()?,
		DomainApproval::Pending | DomainApproval::Active
	) && row.expires_at.is_some_and(|t| t < chrono::Utc::now());
	let data = &row.data;
	let state = if run_ended {
		DomainApproval::Closed
	} else if expired {
		DomainApproval::Expired
	} else {
		row.state.parse()?
	};
	// A rule can name an outbound read or a tool call, and
	// only the person the Run's delegation chain starts at may make one. Only
	// someone who may decide it can, which also skips a record whose Thread
	// is no longer live, as its Run's context no longer loads.
	let allow_always = state == DomainApproval::Pending
		&& reader.approver
		&& matches!(row.kind.as_str(), "outbound" | "tool_call" | "sampling")
		&& data["subjects"][0] == json!(subject)
		&& super::approvals::can_allow_always(&f.store, access, row).await?;
	// The Thread offers a pending card inline only when the reader decides it
	// as the requester at the root of the Run's delegation chain (#896).
	let decide_inline = state == DomainApproval::Pending
		&& matches!(row.kind.as_str(), "outbound" | "tool_call")
		&& reader.approver
		&& row.owner == subject
		&& data["subjects"][0] == json!(subject);
	// Eligible approvers see only the scoped card, never Run output.
	Ok(json!({
		"id": row.id,
		"kind": row.kind,
		"run_id": run,
		"area_id": row.area_id,
		"state": state,
		"revision": row.revision,
		"requester": row.owner,
		"targets": data["targets"],
		"action": data["action"].as_str().or_else(|| data["actions"][0].as_str()).unwrap_or("network.get"),
		"expires_at": row.expires_at,
		"grant_id": data["grant_id"],
		"viewer_is_approver": reader.approver,
		"viewer_can_decide_inline": decide_inline,
		"agent_id": data["agent_id"],
		"agent_version": data["agent_version"],
		"tool": data["tool"],
		"version": if data["tool"].is_string() { data["version"].clone() } else { Value::Null },
		"plugin_tool": data["plugin_tool"],
		"operation": data["operation"],
		"call": if row.kind == "tool_call" { data["call"].clone() } else { Value::Null },
		"sampling_target": data["sampling_target"],
		"sampling": data["sampling"],
		// A Run grant names who gave it; an approval, who decided it.
		"decided_by": if row.kind == "grant" { data["approver"].clone() } else { data["decided_by"].clone() },
		"decided_at": data["decided_at"],
		"given_by": data["given_by"],
		"refused_by": data["refused_by"],
		"allow_always": allow_always,
		"closed_reason": if run_ended { json!("run_ended") } else { data["closed_reason"].clone() },
	}))
}
pub(crate) async fn approval_decide(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: super::approvals::ApprovalDecision,
) -> Result<ApprovalDecided> {
	let (value, external_agent_wait) = with_access(outside, &f, actor, async |access| {
		super::approvals::decide(&f.store, access, id, input).await
	})
	.await?;
	if let Some(wait) = external_agent_wait {
		wait.record();
	}
	f.notify.notify_waiters();
	typed(value)
}
pub(crate) async fn approval_revoke(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: super::approvals::Revoke,
) -> Result<Revoked> {
	let value = with_access(outside, &f, actor, async |access| {
		let kind = super::approvals::revocable_kind(access, id).await?;
		super::approvals::revoke(access, id, kind, input).await
	})
	.await?;
	typed(value)
}
pub(crate) async fn grant_revoke(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: super::approvals::Revoke,
) -> Result<Revoked> {
	let value = with_access(outside, &f, actor, async |access| {
		super::approvals::revoke(access, id, "grant", input).await
	})
	.await?;
	typed(value)
}

pub(crate) async fn python(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: super::python::Python,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "code_interpreter", json!(input)).await
}
pub(crate) async fn python_poll(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: OperationInput,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "python_poll", json!(input)).await
}
pub(crate) async fn python_cancel(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: OperationInput,
) -> Result<Envelope> {
	dispatch(outside, f, actor, id, "python_cancel", json!(input)).await
}

/// Make a finished upload a Reference file (ADR 0168). An upload whose last
/// PATCH could not assemble it is assembled here first.
pub(crate) async fn reference_create(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	input: super::references::FromUpload,
) -> Result<super::references::Added> {
	crate::apps::uploads::views::ensure_assembled(outside, &f, actor.clone(), input.upload_id)
		.await?;
	let planned = with_access(outside, &f, actor.clone(), async |access| {
		let file = super::references::to_examine(&f.store, access, input.upload_id).await?;
		Ok(file.map(|file| (access.identity.tenant.clone(), file)))
	})
	.await?;
	let examined = match planned {
		Some((tenant, file)) => {
			Some(super::references::examine(&f.store, outside, &tenant, &file).await?)
		}
		None => None,
	};
	with_access(outside, &f, actor, async |access| {
		super::references::from_upload(&f.store, access, input, examined).await
	})
	.await
}
pub(crate) async fn reference_inspect(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<super::references::Reference> {
	with_access(outside, &f, actor, async |access| {
		super::references::inspect(access, id).await
	})
	.await
}

pub(crate) async fn reference_revocation(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<ReferenceRevocation> {
	with_access(outside, &f, actor, async |access| {
		super::references::revocation(access, id).await
	})
	.await
}

pub(crate) async fn reference_revoke(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	input: ExpectedRevision,
) -> Result<ReferenceRevoked> {
	with_access(outside, &f, actor, async |access| {
		super::references::revoke(access, id, input.expected_revision).await
	})
	.await?;
	typed(json!({"reference_id":id,"status":"revoked"}))
}

/// A file one download chunk is read from, authorized by a transaction that has
/// ended.
struct Download {
	tenant: String,
	file: FileEntry,
}

impl Download {
	async fn of(store: &Store, access: &mut Access, file: FileEntry) -> Result<Self> {
		store.capabilities.validate_object(access, &file).await?;
		Ok(Self {
			tenant: access.identity.tenant.clone(),
			file,
		})
	}
}

async fn download(
	store: &Store,
	outside: &mut OutsideTx,
	Download { tenant, file }: Download,
	offset: u64,
) -> Result<DownloadChunk> {
	use base64::Engine;
	let bytes = StoredBlob::object(&tenant, file.file_id, &file.digest, file.size)
		.read_from(store, outside, offset, 4 << 20)
		.await?
		.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
	let end = offset + bytes.len() as u64;
	Ok(DownloadChunk {
		next_offset: (end < file.size).then_some(end),
		file,
		offset,
		data: base64::engine::general_purpose::STANDARD.encode(bytes),
	})
}
pub(crate) async fn reference_download(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	QueryInput(input): QueryInput<Offset>,
) -> Result<DownloadChunk> {
	let file = with_access(outside, &f, actor, async |access| {
		let reference = super::references::get(access, id, "reference.read").await?;
		let file = serde_json::from_value(reference.data["original"].clone())
			.map_err(|_| Error::Conflict("REFERENCE_NOT_READY".into()))?;
		Download::of(&f.store, access, file).await
	})
	.await?;
	download(&f.store, outside, file, input.offset.unwrap_or(0)).await
}
pub(crate) async fn command_output_download(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	(run_id, operation_id, file_id): (Uuid, Uuid, Uuid),
	QueryInput(input): QueryInput<Offset>,
) -> Result<DownloadChunk> {
	let file = with_run_access(outside, &f, actor, run_id, async |access, run| {
		let operation =
			crate::apps::execution::repositories::operations::get(access, operation_id).await?;
		if operation.run_id != run.id
			|| operation.principal != access.identity.subject
			|| !matches!(
				operation.kind.as_str(),
				"shell" | "code_interpreter" | "document"
			) {
			return Err(Error::NotFound("command output unavailable".into()));
		}
		let mut files = serde_json::from_value::<Vec<FileEntry>>(
			operation
				.result
				.get("displays")
				.cloned()
				.unwrap_or_else(|| json!([])),
		)?;
		if let Some(output) = operation
			.result
			.get("output_file")
			.filter(|value| !value.is_null())
		{
			files.push(serde_json::from_value(output.clone())?);
		}
		let entry = files
			.into_iter()
			.find(|entry| entry.file_id == file_id)
			.ok_or_else(|| Error::NotFound("command output unavailable".into()))?;
		Download::of(&f.store, access, entry).await
	})
	.await?;
	download(&f.store, outside, file, input.offset.unwrap_or(0)).await
}

pub(crate) async fn operation_history(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
	QueryInput(page): QueryInput<Page>,
) -> Result<OperationPage> {
	let value = with_run_access(outside, &f, actor, id, async |access, run| {
		let area = sessions::for_run(access, &run).await?;
		// orm-query-exception: three-column projection executes on raw `TransactionExecutor`
		let rows: Vec<(Uuid, String, OperationState)> = crate::database::native::query_as(
			&reinhardt::query::Query::select()
				.columns(["id", "kind", "state"].map(Alias::new))
				.from(Alias::new("core_operations"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("area_id").eq(Expr::value(area.id)))
				.and_where(Expr::col("id").gt(Expr::value(page.cursor.unwrap_or(Uuid::nil()))))
				.order_by(Alias::new("id"), Order::Asc)
				.limit(33)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "kind", "state"])
		.fetch_all(&mut **access.tx)
		.await?;
		let cursor = (rows.len() == 33).then(|| rows[31].0);
		let items = rows
			.into_iter()
			.take(32)
			.map(|(id, kind, status)| json!({"operation_id":id,"kind":kind,"status":status}))
			.collect::<Vec<_>>();
		Ok(json!({"items":items,"next_cursor":cursor}))
	})
	.await?;
	typed(value)
}

pub(crate) async fn reference_list(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	QueryInput(page): QueryInput<Page>,
) -> Result<ReferencePage> {
	with_access(outside, &f, actor, async |access| {
		let ids: Vec<Uuid> = {
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = &access.identity.subject;
			let query_bind_3 = page.cursor.unwrap_or(Uuid::nil());
			crate::database::native::query_scalar(
				&reinhardt::query::Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_records"))
					.and_where(
						Expr::col(Alias::new("kind"))
							.eq(reinhardt::query::Expr::value("reference")),
					)
					.and_where(
						Expr::col(Alias::new("tenant")).eq(Expr::value(query_bind_1.to_owned())),
					)
					.and_where(
						Expr::col(Alias::new("owner")).eq(Expr::value(query_bind_2.to_owned())),
					)
					.and_where(Expr::col(Alias::new("state")).is_not_in(["revoked", "expired"]))
					.and_where(Expr::col(Alias::new("id")).gt(Expr::value(query_bind_3.to_owned())))
					.order_by(Alias::new("id"), Order::Asc)
					.limit(51)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **access.tx)
			.await?
		};
		let next_cursor = if ids.len() == 51 { Some(ids[49]) } else { None };
		let mut items = vec![];
		for id in ids.into_iter().take(50) {
			match super::references::inspect(access, id).await {
				Ok(v) => items.push(v),
				Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {}
				Err(e) => return Err(e),
			}
		}
		Ok(ReferencePage { items, next_cursor })
	})
	.await
}

pub(crate) async fn thread_delete(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	thread: Uuid,
	input: super::thread_lifecycle::DeleteThread,
) -> Result<DeletedThread> {
	let result = with_access(outside, &f, actor, async |access| {
		super::thread_lifecycle::delete(&f.store, access, thread, input).await
	})
	.await?;
	f.notify.notify_waiters();
	typed(result)
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::Query as QueryInput;

#[derive(Clone)]
pub struct CapabilitiesManagement {
	pub(crate) runtime: Federation,
}
// Preserve a statement before the value until reinhardt-web#6441 is fixed.
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> CapabilitiesManagement {
	tracing::trace!(
		service = "CapabilitiesManagement",
		"creating injectable service"
	);
	CapabilitiesManagement { runtime }
}

use reinhardt::injectable;

pub(crate) use crate::apps::execution::capabilities::serializers::endpoints::{
	ApprovalQuery, ApprovalRole, ApprovalState, AreaQuery, DownloadChunk, ExpectedRevision, Offset,
	OutboundPage, Page, ReferencePage,
};

use reinhardt::query::SimpleExpr;

/// Whether this Deployment offers Previews and where.
pub(crate) fn preview_availability(f: &Federation) -> aidash_application::preview::Availability {
	aidash_application::preview::Availability::of(
		f.config
			.preview
			.as_ref()
			.map(|preview| preview.domain.as_str()),
	)
}

/// The Run's Live preview, or `None` when it has never started one.
pub(crate) async fn live_preview(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus> {
	use crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus;
	let domain = f.config.preview.as_ref().map(|p| p.domain.clone());
	let (status, run) =
		with_viewer_run_access(outside, &f, actor.clone(), id, async |access, run| {
			let status = crate::apps::execution::repositories::live_previews::status(
				&f.store, access, &run, domain,
			)
			.await?;
			Ok((status, run))
		})
		.await?;
	let may_stop = may_stop(outside, &f, &actor, &run, id).await?;
	Ok(LivePreviewStatus::of(status, may_stop))
}

/// The viewer may stop a Live preview when they requested the Run or may
/// cancel it; viewing alone does not allow it (ADR 0070).
async fn may_stop(
	outside: &mut OutsideTx,
	f: &Federation,
	actor: &Actor,
	run: &crate::domain::Run,
	id: Uuid,
) -> Result<bool> {
	let identity = match actor {
		Actor::DeploymentAdministrator => return Ok(false),
		Actor::Subject(identity) => identity.clone(),
	};
	let requester = aidash_application::authorization::execution::grant(
		outside,
		&crate::bootstrap::execution_grants(&f.store),
		&run.metadata(),
	)
	.await?
	.is_some_and(|grant| grant.root_subject == identity.subject);
	if requester {
		return Ok(true);
	}
	match aidash_application::authorization::runs::authorize_run(
		&crate::bootstrap::run_control_repository(f, &identity),
		outside,
		id,
	)
	.await
	{
		Ok(_) => Ok(true),
		Err(
			aidash_application::Error::ForbiddenBecause(_) | aidash_application::Error::NotFound(_),
		) => Ok(false),
		Err(error) => Err(error.into()),
	}
}

/// Stop the Run's Live preview. Its requester and whoever may cancel the Run
/// may stop it; viewing alone does not allow it (ADR 0070).
pub(crate) async fn live_preview_stop(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	id: Uuid,
) -> Result<crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus> {
	use crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus;
	use crate::apps::execution::repositories::live_previews as previews;
	use aidash_domain::preview::live::StopReason;
	let domain = f.config.preview.as_ref().map(|p| p.domain.clone());
	let (identity, run) =
		with_viewer_run_access(outside, &f, actor.clone(), id, async |access, run| {
			Ok((access.identity.clone(), run))
		})
		.await?;
	let requester = aidash_application::authorization::execution::grant(
		outside,
		&crate::bootstrap::execution_grants(&f.store),
		&run.metadata(),
	)
	.await?
	.is_some_and(|grant| grant.root_subject == identity.subject);
	if !requester {
		aidash_application::authorization::runs::authorize_run(
			&crate::bootstrap::run_control_repository(&f, &identity),
			outside,
			id,
		)
		.await?;
	}
	let status = with_viewer_run_access(outside, &f, actor.clone(), id, async |access, run| {
		previews::status(&f.store, access, &run, domain.clone()).await
	})
	.await?;
	let Some(status) = status else {
		return Ok(LivePreviewStatus::of(None, false));
	};
	if status.state.is_stopped() {
		return Ok(LivePreviewStatus::of(Some(status), false));
	}
	let held = (id, status.id);
	let stopped =
		with_viewer_preview_access(outside, &f, actor.clone(), held, async |access, run| {
			previews::request_stop(
				&f.store,
				access,
				&run,
				domain.clone(),
				status.id,
				StopReason::Stopped,
			)
			.await
		})
		.await?;
	if previews::terminate(outside, &f.store, &stopped)
		.await
		.unwrap_or(false)
	{
		with_viewer_preview_access(outside, &f, actor, held, async |access, run| {
			previews::settle(&f.store, access, &run, domain, stopped.id).await
		})
		.await?;
	}
	with_viewer_run_access(
		outside,
		&f,
		Actor::Subject(identity),
		id,
		async |access, run| previews::status(&f.store, access, &run, None).await,
	)
	.await
	.map(|status| LivePreviewStatus::of(status, false))
}

/// Issue a one-time ticket for a Run's Live preview under the same authority as
/// downloading that Working Area's files.
pub(crate) async fn preview_live_ticket(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	input: crate::apps::execution::capabilities::serializers::previews::LivePreviewTicketInput,
	origin: String,
) -> Result<aidash_application::preview::Issued> {
	let preview = f.config.preview.as_ref();
	with_access(outside, &f, actor, async |access| {
		let mut scope = crate::apps::execution::repositories::previews::Scope {
			access,
			domain: preview.map(|preview| preview.domain.as_str()),
			public_port: preview.and_then(|preview| preview.public_port),
			origin: &origin,
			peer: None,
		};
		aidash_application::preview::issue_live(&mut scope, input.live_preview_id)
			.await
			.map_err(Into::into)
	})
	.await
}

/// Issue a one-time ticket for the Agent Browser's screen of one open Browser
/// Handover. Only the person at the root of the Run's chain gets one, while the
/// request is unanswered and before its deadline (ADR 0163).
pub(crate) async fn handover_ticket(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	request: Uuid,
	origin: String,
) -> Result<aidash_application::preview::Issued> {
	use crate::apps::execution::repositories::previews::{Scope, usable_pod_address};
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime as _;
	let preview = f.config.preview.as_ref();
	let port = preview
		.map(|preview| preview.handover_port)
		.unwrap_or(aidash_domain::browser::DEFAULT_HANDOVER_POD_PORT);
	// First decide who may open the screen, then ask the Runner for the Pod's
	// current address outside any transaction, then record the screen.
	let screen = with_access(outside, &f, actor.clone(), async |access| {
		let mut scope = Scope {
			access,
			domain: preview.map(|preview| preview.domain.as_str()),
			public_port: preview.and_then(|preview| preview.public_port),
			origin: &origin,
			peer: None,
		};
		scope.check_handover(request).await
	})
	.await?;
	let runner = crate::bootstrap::operation_runner(&f.store)?;
	let address = runner
		.browser_address(
			outside,
			&screen.scratch_space_id.to_string(),
			&screen.run_id,
		)
		.await
		.map_err(|_| Error::Conflict("BROWSER_UNAVAILABLE".into()))?;
	let pod_host = usable_pod_address(&address)
		.ok_or_else(|| Error::Conflict("BROWSER_UNAVAILABLE".into()))?
		.to_string();
	with_access(outside, &f, actor, async |access| {
		let mut scope = Scope {
			access,
			domain: preview.map(|preview| preview.domain.as_str()),
			public_port: preview.and_then(|preview| preview.public_port),
			origin: &origin,
			peer: None,
		};
		aidash_application::preview::issue_handover(&mut scope, request, port, &pod_host)
			.await
			.map_err(Into::into)
	})
	.await
}

/// A Tenant's stored Live preview limits and the Deployment's ceilings.
pub(crate) async fn preview_limits(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	tenant: String,
) -> Result<crate::apps::execution::capabilities::serializers::previews::TenantPreviewLimits> {
	use crate::apps::execution::capabilities::{
		models::CorePreviewLimits, serializers::previews::TenantPreviewLimits,
	};
	use aidash_domain::identity::tenant_administration::{COLLECTION, TEST_LIMITS_UPDATE};
	use reinhardt::db::orm::Model;
	let actions = crate::apps::registry::workbench::repositories::authority::TenantActions::new(
		actor,
		f.config.deployment.to_string(),
	);
	let expected = actions.check_binding(outside, &f.store.pool).await?;
	let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
	let policy = f.store.pool.dashboard_policy();
	let result = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			actions
				.require(
					&mut **tx,
					expected,
					policy.as_ref(),
					&tenant,
					TEST_LIMITS_UPDATE,
					COLLECTION,
				)
				.await?;
			let stored = CorePreviewLimits::objects()
				.filter(CorePreviewLimits::field_tenant().eq(&tenant))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop();
			Ok(stored)
		})
		.await;
	actions.record_denial(&f.store.pool).await?;
	let stored = result?;
	let ceilings = f.store.preview_limits.clone();
	let ceiling_background_maximum_seconds = f.store.capabilities.0.background_maximum_seconds;
	let background_maximum_seconds = stored
		.as_ref()
		.and_then(|row| row.background_maximum_seconds)
		.and_then(|seconds| u64::try_from(seconds).ok())
		.map_or(ceiling_background_maximum_seconds, |seconds| {
			seconds.min(ceiling_background_maximum_seconds)
		});
	let (idle_seconds, absolute_seconds, revision) = stored
		.map(|row| (row.idle_seconds, row.absolute_seconds, row.revision))
		.unwrap_or((ceilings.idle_seconds, ceilings.absolute_seconds, 0));
	Ok(TenantPreviewLimits {
		background_maximum_seconds,
		ceiling_background_maximum_seconds,
		tenant,
		idle_seconds,
		absolute_seconds,
		revision,
		ceiling_idle_seconds: ceilings.idle_seconds,
		ceiling_absolute_seconds: ceilings.absolute_seconds,
	})
}

/// Lower a Tenant's Live preview limits within the Deployment's ceilings.
pub(crate) async fn set_preview_limits(
	outside: &mut OutsideTx,
	f: Federation,
	actor: Actor,
	input: crate::apps::execution::capabilities::serializers::previews::PreviewLimitInput,
) -> Result<crate::apps::execution::capabilities::serializers::previews::TenantPreviewLimits> {
	use crate::apps::execution::capabilities::{
		models::CorePreviewLimits, serializers::previews::TenantPreviewLimits,
	};
	use aidash_domain::identity::tenant_administration::{COLLECTION, TEST_LIMITS_UPDATE};
	use aidash_domain::preview::live::Limits;
	use reinhardt::db::orm::Model;
	if input.tenant.is_empty() {
		return Err(Error::Invalid("tenant is required".into()));
	}
	let ceiling_background_maximum_seconds = f.store.capabilities.0.background_maximum_seconds;
	if input
		.background_maximum_seconds
		.is_some_and(|limit| !(1..=ceiling_background_maximum_seconds).contains(&limit))
	{
		return Err(Error::Invalid(format!(
			"{}{}",
			aidash_domain::capabilities::errors::BACKGROUND_LIMIT_PREFIX,
			ceiling_background_maximum_seconds,
		)));
	}
	let requested = Limits::new(input.idle_seconds, input.absolute_seconds)?;
	let ceilings = f.store.preview_limits.clone();
	let limits = requested.lower_than(&ceilings)?;
	let actions = crate::apps::registry::workbench::repositories::authority::TenantActions::new(
		actor,
		f.config.deployment.to_string(),
	);
	let expected = actions.check_binding(outside, &f.store.pool).await?;
	let scope = aidash_application::tenancy::TenancyScope::tenant(&input.tenant)?;
	let policy = f.store.pool.dashboard_policy();
	let result = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			actions
				.require(
					&mut **tx,
					expected,
					policy.as_ref(),
					&input.tenant,
					TEST_LIMITS_UPDATE,
					COLLECTION,
				)
				.await?;
			use reinhardt::query::{ColumnRef, ExprTrait as _, Query};
			let mut query = Query::select();
			query
				.column(ColumnRef::Asterisk)
				.from(Alias::new(CorePreviewLimits::table_name()))
				.and_where(Expr::col("tenant").eq(Expr::value(input.tenant.clone())));
			// The decision above has written its audit record, which ranks last.
			let stored = crate::database::lock_order::late::query_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::CorePreviewLimits,
				vec![crate::database::lock_order::LockKey::Text(
					input.tenant.clone(),
				)],
				crate::database::lock_order::LockMode::Update,
				query,
			)
			.await?
			.map(|row| {
				serde_json::from_value::<CorePreviewLimits>(
					reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
				)
				.map_err(Error::from)
			})
			.transpose()?;
			if stored
				.as_ref()
				.is_some_and(|row| row.revision != input.expected_revision)
			{
				return Err(Error::Conflict("PREVIEW_LIMITS_REVISION_CHANGED".into()));
			}
			let background_override = input
				.background_maximum_seconds
				.map(|seconds| seconds as i64)
				.or_else(|| {
					stored
						.as_ref()
						.and_then(|row| row.background_maximum_seconds)
				});
			let revision = stored.as_ref().map_or(1, |row| row.revision + 1);
			let row = CorePreviewLimits::build()
				.tenant(input.tenant.clone())
				.background_maximum_seconds(background_override)
				.idle_seconds(limits.idle_seconds)
				.absolute_seconds(limits.absolute_seconds)
				.revision(revision)
				.updated_at(chrono::Utc::now())
				.finish();
			if stored.is_some() {
				CorePreviewLimits::objects()
					.save_with_executor(&mut **tx, &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			} else {
				CorePreviewLimits::objects()
					.insert_with_executor(&mut **tx, &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
			}
			Ok((background_override, revision))
		})
		.await;
	actions.record_denial(&f.store.pool).await?;
	let (background_override, revision) = result?;
	Ok(TenantPreviewLimits {
		background_maximum_seconds: background_override
			.and_then(|seconds| u64::try_from(seconds).ok())
			.map_or(ceiling_background_maximum_seconds, |seconds| {
				seconds.min(ceiling_background_maximum_seconds)
			}),
		ceiling_background_maximum_seconds,
		tenant: input.tenant,
		idle_seconds: limits.idle_seconds,
		absolute_seconds: limits.absolute_seconds,
		revision,
		ceiling_idle_seconds: ceilings.idle_seconds,
		ceiling_absolute_seconds: ceilings.absolute_seconds,
	})
}
