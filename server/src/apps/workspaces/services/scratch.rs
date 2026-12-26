//! Transactional, Tenant-authorized Scratch Space operations.
use super::super::repositories::scratch::service_states;
use super::super::{
	repositories::scratch::{
		NativeScratchServices, ScratchAdapter, duty_titles, running_tasks_in_default,
		running_tasks_in_named,
	},
	serializers::scratch::{
		ScratchCardDuty, ScratchClear, ScratchClearResult, ScratchCreate, ScratchDeleteQuery,
		ScratchDuties, ScratchDutiesQuery, ScratchLimits, ScratchSettingsUpdate, ScratchThreadCard,
		ScratchThreads, ScratchThreadsQuery, ScratchView, SystemChangeRow, SystemChangeRun,
		SystemChangesPage,
	},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::scratch as app;
use aidash_application::scratch::ScratchScope;
use aidash_domain::{
	nodes::NodeName,
	scratch::{ScratchSettings, ScratchSpace, ScratchState},
};
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

/// Duties on one page of `GET /api/scratch-spaces/{id}/duties` (#1377).
const DUTY_PAGE: usize = 50;

pub(crate) enum Operation {
	Create(ScratchCreate),
	Layers(Uuid),
	SystemChanges(Uuid, Uuid),
	ClearLayer(Uuid, Uuid),
	DiscardLayer(Uuid, Uuid),
	SaveLayerAgain(Uuid, Uuid),
	List(NodeName),
	Limits(NodeName),
	Read(Uuid),
	Threads(Uuid, ScratchThreadsQuery),
	Duties(Uuid, ScratchDutiesQuery),
	Settings(Uuid, ScratchSettingsUpdate),
	AddMember(Uuid, String),
	RemoveMember(Uuid, String),
	Clear(Uuid, ScratchClear),
	ClearThread(Uuid),
	Delete(Uuid, ScratchDeleteQuery),
}

/// Whether the person administers the Scratch Space: its creator, or an
/// administrator of the node for the node's default one (#1402 decision 8).
async fn administers(scope: &mut dyn ScratchScope, space: &ScratchSpace) -> bool {
	if space.is_default {
		scope.require_node_admin(&space.node).await.is_ok()
	} else {
		space.creator == scope.person()
	}
}

/// One boxed future for every endpoint here, so that each handler does not
/// carry all operations in its own type (#2245).
pub(crate) fn execute(
	f: &Federation,
	actor: Actor,
	op: Operation,
) -> futures_util::future::BoxFuture<'_, Result<Value>> {
	Box::pin(execute_inner(f, actor, op))
}

async fn execute_inner(f: &Federation, actor: Actor, op: Operation) -> Result<Value> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	use crate::apps::execution::repositories::task_pods::inspection;
	enum Response {
		Ready(Value),
		Limits(ScratchLimits),
		Layers(Uuid, Vec<inspection::PreparedLayer>),
		SystemChanges(inspection::SystemChangesPlan),
	}
	let mutation = !matches!(
		&op,
		Operation::Layers(_)
			| Operation::SystemChanges(_, _)
			| Operation::List(_)
			| Operation::Read(_)
			| Operation::Threads(_, _)
			| Operation::Duties(_, _)
			| Operation::Limits(_)
	);
	let response = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			Access::scoped(outside, &f.store, &identity, async |access| {
				let mut services = NativeScratchServices {
					policy: &f.config.scratch_policy,
				};
				let mut scope = ScratchAdapter {
					access,
					services: &mut services,
					person_override: None,
				};
				let now = Utc::now();
				let value = match op {
					Operation::Create(input) => {
						let settings = if let Some(settings) = input.settings {
							settings
						} else {
							let (ceilings, tenant_hosts) = scope.limits(&input.node).await?;
							ScratchSettings::for_policy(&ceilings, &tenant_hosts)
						};
						let space = ScratchSpace {
							is_default: false,
							id: Uuid::new_v4(),
							node: input.node,
							name: input.name,
							creator: identity.subject.clone(),
							members: Default::default(),
							state: ScratchState::Active,
							revision: 0,
							wipe_generation: 0,
							wipe_completed_generation: 0,
							settings,
							created_at: now,
							last_used_at: now,
						};
						app::create(&mut scope, &space).await?;
						let states = service_states(&f.store, scope.access, &space).await?;
						serde_json::to_value(ScratchView::new(space, states))?
					}
					Operation::List(node) => {
						let mut views = Vec::new();
						for space in app::list(&mut scope, &node, now).await? {
							let states = service_states(&f.store, scope.access, &space).await?;
							views.push(ScratchView::new(space, states));
						}
						serde_json::to_value(views)?
					}
					Operation::Limits(node) => {
						let person = scope.person().to_owned();
						scope.require_node_use(&node, &person).await?;
						let (mut ceilings, tenant_hosts) = scope.limits(&node).await?;
						ceilings.all_hosts_allowed = ceilings.allows_all_hosts(&tenant_hosts);
						return Ok(Response::Limits(ScratchLimits {
							ceilings,
							tenant_hosts,
							cluster_free_bytes: None,
						}));
					}
					Operation::Read(id) => {
						let space = app::read(&mut scope, id, now).await?;
						let states = service_states(&f.store, scope.access, &space).await?;
						serde_json::to_value(ScratchView::new(space, states))?
					}
					Operation::Threads(id, query) => {
						let space = app::read(&mut scope, id, now).await?;
						let threads = if space.is_default {
							ScratchThreads {
								node_default: true,
								cards: Vec::new(),
								next_cursor: None,
								total: 0,
								running_tasks: Vec::new(),
							}
						} else {
							let (cards, next_cursor) =
								super::super::repositories::kanban::space_cards(
									scope.access,
									&space.node,
									space.id,
									query.before,
								)
								.await?;
							// The total and the running Tasks serve the confirmations,
							// which read them from the first page only; later pages skip
							// the whole-space scans.
							let first_page = query.before.is_none();
							let total = if first_page {
								super::super::repositories::kanban::space_card_total(
									scope.access,
									&space.node,
									space.id,
								)
								.await?
							} else {
								0
							};
							let running_tasks = if first_page {
								running_tasks_in_named(scope.access, &space).await?
							} else {
								Vec::new()
							};
							let duties: Vec<Uuid> =
								cards.iter().filter_map(|(_, duty)| *duty).collect();
							// Several Cards of one Duty share its title.
							let titles = duty_titles(scope.access, &duties).await?;
							ScratchThreads {
								node_default: false,
								cards: cards
									.into_iter()
									.map(|(card, duty)| ScratchThreadCard {
										card,
										duty: duty.and_then(|id| {
											titles.get(&id).map(|title| ScratchCardDuty {
												id,
												title: title.clone(),
											})
										}),
									})
									.collect(),
								next_cursor,
								total,
								running_tasks,
							}
						};
						serde_json::to_value(threads)?
					}
					Operation::Duties(id, query) => {
						let space = app::read(&mut scope, id, now).await?;
						let duties = if space.is_default {
							Vec::new()
						} else {
							super::duties::of_scratch_space(scope.access, f, id, now).await?
						};
						let total = i64::try_from(duties.len()).unwrap_or(i64::MAX);
						let start = match query.after {
							Some(after) => duties
								.iter()
								.position(|duty| duty.id == after)
								.map_or(duties.len(), |index| index + 1),
							None => 0,
						};
						let page: Vec<ScratchCardDuty> = duties
							.into_iter()
							.skip(start)
							.take(DUTY_PAGE + 1)
							.map(|duty| ScratchCardDuty {
								id: duty.id,
								title: duty.definition.title,
							})
							.collect();
						let (page, next_cursor) = if page.len() > DUTY_PAGE {
							let page: Vec<_> = page.into_iter().take(DUTY_PAGE).collect();
							let last = page.last().map(|duty| duty.id);
							(page, last)
						} else {
							(page, None)
						};
						serde_json::to_value(ScratchDuties {
							duties: page,
							next_cursor,
							total,
						})?
					}
					Operation::Settings(id, value) => {
						app::update_settings(&mut scope, id, now, value.revision, value.settings)
							.await?;
						json!({"sent":true})
					}
					Operation::AddMember(id, subject) => {
						app::add_member(&mut scope, id, now, &subject).await?;
						json!({"sent":true})
					}
					Operation::RemoveMember(id, subject) => {
						app::remove_member(&mut scope, id, now, &subject).await?;
						json!({"sent":true})
					}
					Operation::Clear(id, input) => {
						let space = app::require_clear(&mut scope, id).await?;
						let running_tasks = if space.is_default {
							running_tasks_in_default(scope.access, &space).await?
						} else {
							running_tasks_in_named(scope.access, &space).await?
						};
						let sent = if let Some(confirmed) = input.confirmed_tasks {
							if confirmed != running_tasks {
								return Err(Error::Conflict(
									"The running Tasks changed; confirm again".into(),
								));
							}
							app::clear(&mut scope, id, now).await?;
							true
						} else {
							false
						};
						serde_json::to_value(ScratchClearResult {
							sent,
							running_tasks,
						})?
					}
					Operation::Layers(id) => {
						let space = app::read(&mut scope, id, now).await?;
						let administrator = administers(&mut scope, &space).await;
						let layers =
							inspection::prepare_list(scope.access, id, administrator).await?;
						return Ok(Response::Layers(id, layers));
					}
					Operation::SystemChanges(id, task) => {
						app::read(&mut scope, id, now).await?;
						let plan = inspection::prepare_system_changes(
							scope.access.tx.native_mut(),
							id,
							task,
						)
						.await?;
						return Ok(Response::SystemChanges(plan));
					}
					Operation::ClearLayer(id, task) => {
						app::read(&mut scope, id, now).await?;
						crate::apps::execution::repositories::task_pods::inspection::clear(
							scope.access,
							id,
							task,
						)
						.await?;
						json!({"sent":true})
					}
					Operation::DiscardLayer(id, layer) => {
						let space = app::read(&mut scope, id, now).await?;
						let administrator = administers(&mut scope, &space).await;
						crate::apps::execution::repositories::task_pods::unsaved::discard(
							scope.access,
							id,
							layer,
							administrator,
						)
						.await?;
						json!({"sent":true})
					}
					Operation::SaveLayerAgain(id, layer) => {
						let space = app::read(&mut scope, id, now).await?;
						let administrator = administers(&mut scope, &space).await;
						crate::apps::execution::repositories::task_pods::unsaved::save_again(
							scope.access,
							id,
							layer,
							administrator,
						)
						.await?;
						json!({"sent":true})
					}
					Operation::ClearThread(thread) => {
						super::super::repositories::scratch::request_thread_wipe(
							scope.access,
							thread,
						)
						.await?;
						json!({"sent":true})
					}
					Operation::Delete(id, input) => {
						// Deleting stops every Thread in the space, so the person names
						// the running Tasks they can see, as clearing it does (#724).
						let space = app::read(&mut scope, id, now).await?;
						// Only the creator may delete; tell anyone else so before
						// asking them to confirm Tasks. `app::delete` checks again
						// under the row lock.
						if space.is_default || space.creator != scope.person() {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let running = running_tasks_in_named(scope.access, &space).await?;
						let confirmed = input
							.confirmed_tasks
							.as_deref()
							.unwrap_or_default()
							.split(',')
							.map(str::trim)
							.filter(|task| !task.is_empty())
							.map(|task| {
								Uuid::parse_str(task).map_err(|_| {
									Error::Invalid("confirmed_tasks: not a Task id".into())
								})
							})
							.collect::<Result<Vec<_>>>()?;
						if confirmed != running {
							return Err(Error::Conflict(
								"Tasks are running in this Scratch Space; confirm them again"
									.into(),
							));
						}
						app::delete(&mut scope, id, now).await?;
						json!({"sent":true})
					}
				};
				Ok(Response::Ready(value))
			})
			.await
		},
	))
	.await?;
	if mutation {
		f.notify.notify_waiters();
	}
	match response {
		Response::Ready(value) => Ok(value),
		Response::Limits(mut limits) => {
			limits.cluster_free_bytes = crate::database::provider_io::run_owner(
				crate::database::provider_io::run_root(async |outside| {
					crate::apps::execution::repositories::task_pods::cluster::largest_free_bytes(
						outside, &f.store,
					)
					.await
				}),
			)
			.await;
			Ok(serde_json::to_value(limits)?)
		}
		Response::Layers(id, layers) => Ok(serde_json::to_value(
			inspection::finish_list(&f.store, id, layers).await?,
		)?),
		Response::SystemChanges(plan) => Ok(serde_json::to_value(
			inspection::finish_system_changes(&f.store, plan).await?,
		)?),
	}
}

/// Check membership on both sides of the Runner read, closing each transaction before network I/O.
pub(crate) async fn changes(
	f: &Federation,
	actor: Actor,
	id: Uuid,
	page: super::super::serializers::scratch::ChangePage,
) -> Result<SystemChangesPage> {
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime;
	use base64::Engine as _;
	use std::collections::{BTreeMap, BTreeSet};
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};

	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			authorize_generation(outside, f, &identity, id, page.generation).await?;
			let runner = crate::bootstrap::operation_runner(&f.store)?;
			let limit = page.limit.unwrap_or(25).clamp(1, 100) as usize;
			let mut offset = page.offset;
			let mut rows = Vec::new();
			let mut names = BTreeSet::new();
			let mut eof = false;
			let mut chunk_limit = 65536u32;
			let strings = |value: Option<&Value>| -> BTreeSet<String> {
				value
					.and_then(Value::as_array)
					.map(|items| {
						items
							.iter()
							.filter_map(Value::as_str)
							.map(str::to_owned)
							.collect()
					})
					.unwrap_or_default()
			};
			for _ in 0..8 {
				let chunk = match page.run {
					Some(run) => {
						runner
							.change_log_for_run(outside, &id.to_string(), run, offset, chunk_limit)
							.await
					}
					None => {
						runner
							.change_log(outside, &id.to_string(), offset, chunk_limit)
							.await
					}
				}
				.map_err(|_| {
					Error::Conflict(
						"System Changes require an active Task Pod. Filter by Run if the Space has several Tasks".into(),
					)
				})?;
				let bytes = base64::engine::general_purpose::STANDARD
					.decode(chunk.data.as_bytes())
					.map_err(|_| Error::Invalid("invalid System Change log".into()))?;
				let start = chunk
					.next_offset
					.checked_sub(bytes.len() as u64)
					.filter(|start| *start >= offset)
					.ok_or_else(|| Error::Invalid("invalid System Change offset".into()))?;
				let skipped = start > offset;
				if skipped && page.run.is_none() {
					rows.push(SystemChangeRow {
						time: chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
						runs: Vec::new(),
						operations: Vec::new(),
						ambiguous: false,
						gap: true,
						added: Vec::new(),
						modified: Vec::new(),
						removed: Vec::new(),
					});
					if rows.len() >= limit {
						offset = start;
						break;
					}
				}
				let mut consumed = 0usize;
				for line in bytes.split_inclusive(|byte| *byte == b'\n') {
					if !line.ends_with(b"\n") {
						break;
					}
					consumed += line.len();
					let Ok(record) = serde_json::from_slice::<Value>(line) else {
						continue;
					};
					let runs: BTreeSet<Uuid> = record
						.get("run_ids")
						.and_then(Value::as_array)
						.map(|items| {
							items
								.iter()
								.filter_map(Value::as_str)
								.filter_map(|raw| Uuid::parse_str(raw).ok())
								.collect()
						})
						.unwrap_or_else(|| {
							record
								.get("run_id")
								.and_then(Value::as_str)
								.and_then(|raw| Uuid::parse_str(raw).ok())
								.into_iter()
								.collect()
						});
					let changes = record.get("changes");
					let gap = changes.is_none()
						|| record.get("gap").is_some_and(|gap| !gap.is_null());
					if page.run.is_some_and(|run| !runs.contains(&run)) {
						continue;
					}
					if gap && page.run.is_some() {
						continue;
					}
					names.extend(runs.iter().copied());
					let mut operations = strings(record.get("operation_ids"));
					if operations.is_empty()
						&& let Some(operation) = record.get("operation_id").and_then(Value::as_str)
					{
						operations.insert(operation.to_owned());
					}
					rows.push(SystemChangeRow {
						time: record
							.get("recorded_at")
							.and_then(Value::as_f64)
							.unwrap_or(0.0),
						runs: runs
							.into_iter()
							.map(|id| SystemChangeRun { id, name: None })
							.collect(),
						operations: operations.into_iter().collect(),
						ambiguous: record.get("attribution").and_then(Value::as_str)
							== Some("ambiguous"),
						gap,
						added: changes
							.map(|changes| strings(changes.get("added")))
							.unwrap_or_default()
							.into_iter()
							.collect(),
						modified: changes
							.map(|changes| strings(changes.get("modified")))
							.unwrap_or_default()
							.into_iter()
							.collect(),
						removed: changes
							.map(|changes| strings(changes.get("removed")))
							.unwrap_or_default()
							.into_iter()
							.collect(),
					});
					if rows.len() >= limit {
						break;
					}
				}
				offset = start + consumed as u64;
				eof = chunk.eof && consumed == bytes.len();
				if rows.len() >= limit || eof {
					break;
				}
				if skipped && bytes.is_empty() {
					continue;
				}
				if consumed == 0 {
					if chunk_limit < 262144 {
						chunk_limit = 262144;
						continue;
					}
					eof = chunk.eof;
					break;
				}
			}
			authorize_generation(outside, f, &identity, id, page.generation).await?;
			// Resolve names after the page is fixed, so the cursor stays stable.
			let mut resolved = BTreeMap::new();
			if !names.is_empty() {
				use crate::apps::execution::models::RunInput;
				Access::scoped(outside, &f.store, &identity, async |access| {
					for run in names {
						if let Ok(record) = RunInput::read_run(access.tx.as_mut(), run).await
							&& let Ok(task) = access.task_read(record.task_id).await
						{
							let name = if task.title.trim().is_empty() {
								format!("{}@{}", record.agent_id, record.agent_version)
							} else {
								task.title
							};
							resolved.insert(run, name);
						}
					}
					Ok(())
				})
				.await?;
			}
			for row in &mut rows {
				for run in &mut row.runs {
					run.name = resolved.get(&run.id).cloned();
				}
			}
			Ok(SystemChangesPage {
				rows,
				next_offset: offset,
				eof,
			})
		},
	))
	.await
}

async fn authorize_generation(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &crate::apps::identity::services::identity::SubjectIdentity,
	id: Uuid,
	generation: i64,
) -> Result<()> {
	let space = Access::scoped(outside, &f.store, identity, async |access| {
		let mut services = NativeScratchServices {
			policy: &f.config.scratch_policy,
		};
		let mut scope = ScratchAdapter {
			access,
			services: &mut services,
			person_override: None,
		};
		app::read(&mut scope, id, Utc::now())
			.await
			.map_err(Error::from)
	})
	.await?;
	if space.wipe_pending() || space.wipe_generation != generation {
		return Err(Error::Conflict(
			"Scratch Space contents changed; refresh the list".into(),
		));
	}
	Ok(())
}

pub(crate) async fn allocation(
	f: &Federation,
	actor: Actor,
	id: Uuid,
	generation: i64,
) -> Result<crate::apps::execution::capabilities::serializers::capacity::AllocationHealth> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			authorize_generation(outside, f, &identity, id, generation).await?;
			let runner = crate::bootstrap::operation_runner(&f.store)?;
			let value = runner
				.request(
					outside,
					"POST",
					"/v2/pods/health",
					Some(&json!({"scratch_space_id": id})),
				)
				.await;
			// The Space may have been wiped, or the person's access withdrawn,
			// while the Runner answered.
			authorize_generation(outside, f, &identity, id, generation).await?;
			Ok::<_, Error>(value?)
		},
	))
	.await?;
	Ok(serde_json::from_value(value)?)
}

async fn record_system_reset_in(
	access: &mut Access,
	id: Uuid,
	input: &super::super::serializers::scratch::SystemReset,
	policy: &crate::config::ScratchOperatorPolicy,
) -> Result<Uuid> {
	use crate::apps::execution::repositories::{core_records, sessions};
	use reinhardt::query::{Alias, Expr, ExprTrait as _, types::PgBinOper};

	let mut services = NativeScratchServices { policy };
	let mut scope = ScratchAdapter {
		access,
		services: &mut services,
		person_override: None,
	};
	let space = app::require_clear(&mut scope, id).await?;
	if space.wipe_pending()
		|| space.wipe_generation != input.generation
		|| space.state != ScratchState::Active
	{
		return Err(Error::Conflict(
			"Scratch Space changed; refresh its status".into(),
		));
	}
	let payload = json!({
		"scratch_space_id": id,
		"pod_uid": input.pod_uid,
		"generation": input.generation,
	});
	let tenant = access.identity.tenant.clone();
	let existing: Option<Uuid> = crate::database::lock_order::scalar_optional(
		&mut **access.tx,
		crate::database::lock_order::LockResource::CoreRecords,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		sessions::select("core_records")
			.clear_selects()
			.column(Alias::new("id"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("kind")).eq(Expr::value("system_reset")))
			.and_where(Expr::col(Alias::new("state")).eq(Expr::value("requested")))
			.and_where(Expr::col(Alias::new("data")).binary(
				reinhardt::query::BinOper::PgOperator(PgBinOper::Contains),
				Expr::value(payload.clone()),
			))
			.limit(1)
			.to_owned(),
	)
	.await?;
	if let Some(record_id) = existing {
		return Ok(record_id);
	}
	let record = core_records::insert(
		access,
		Uuid::new_v4(),
		None,
		"system_reset",
		"requested",
		payload,
		None,
	)
	.await?;
	Ok(record.id)
}

async fn record_system_reset(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &crate::apps::identity::services::identity::SubjectIdentity,
	id: Uuid,
	input: &super::super::serializers::scratch::SystemReset,
) -> Result<Uuid> {
	Access::scoped(outside, &f.store, identity, async |access| {
		record_system_reset_in(access, id, input, &f.config.scratch_policy).await
	})
	.await
}

async fn send_system_reset(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	id: Uuid,
	pod_uid: Uuid,
) -> Result<()> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;

	let runner = crate::bootstrap::operation_runner(store)?;
	let receipt = runner
		.request(
			outside,
			"POST",
			"/v2/pods/request-system-reset",
			Some(&json!({"scratch_space_id": id, "pod_uid": pod_uid})),
		)
		.await?;
	if receipt["sent"] != true {
		return Err(Error::Conflict("System reset was not acknowledged".into()));
	}
	Ok(())
}

async fn mark_system_reset_sent(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	tenant: &str,
	record_id: Uuid,
) -> Result<()> {
	use aidash_application::tenancy::TenancyScope;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("core_records"))
					.value_expr(Alias::new("state"), Expr::value("sent"))
					.value_expr(
						Alias::new("revision"),
						Expr::col(Alias::new("revision")).add(Expr::value(1)),
					)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(record_id)))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.to_owned())))
					.and_where(Expr::col(Alias::new("kind")).eq(Expr::value("system_reset")))
					.and_where(Expr::col(Alias::new("state")).eq(Expr::value("requested")))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			Ok(())
		})
		.await
}

/// Queue consent for one failed Pod, under the same manager lock as a clear.
/// Records the request and commits before sending the Runner call idempotently.
pub(crate) async fn reset_system(
	f: &Federation,
	actor: Actor,
	id: Uuid,
	input: super::super::serializers::scratch::SystemReset,
) -> Result<Value> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let record_id = record_system_reset(outside, f, &identity, id, &input).await?;
			send_system_reset(outside, &f.store, id, input.pod_uid).await?;
			mark_system_reset_sent(outside, &f.store, &identity.tenant, record_id).await?;
			Ok(json!({"sent":true}))
		},
	))
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::apps::identity::services::identity::SubjectIdentity;
	use crate::database::provider_io::{run_owner, run_root};
	use crate::store::Store;
	use aidash_domain::nodes::DeploymentId;
	use reinhardt::query::ExprTrait as _;
	use rstest::rstest;
	use std::sync::Arc;
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

	#[rstest]
	#[tokio::test]
	async fn reset_system_commits_request_before_calling_runner_and_marks_sent(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let entered = Arc::new(tokio::sync::Notify::new());
		let release = Arc::new(tokio::sync::Notify::new());
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}", listener.local_addr().unwrap());
		let (entered_srv, release_srv) = (entered.clone(), release.clone());
		tokio::spawn(async move {
			loop {
				let Ok((mut stream, _)) = listener.accept().await else {
					break;
				};
				let (entered_srv, release_srv) = (entered_srv.clone(), release_srv.clone());
				tokio::spawn(async move {
					let mut raw = Vec::new();
					loop {
						let mut chunk = [0; 4096];
						let read = stream.read(&mut chunk).await.unwrap_or(0);
						if read == 0 {
							return;
						}
						raw.extend_from_slice(&chunk[..read]);
						if raw.windows(4).any(|w| w == b"\r\n\r\n") {
							break;
						}
					}
					let head = String::from_utf8_lossy(&raw);
					let body = if head.contains("/v2/pods/request-system-reset") {
						entered_srv.notify_one();
						release_srv.notified().await;
						json!({"sent": true}).to_string()
					} else {
						json!({"code": "not_found"}).to_string()
					};
					let status = if head.contains("/v2/pods/request-system-reset") {
						"200 OK"
					} else {
						"404 Not Found"
					};
					let response = format!(
						"HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
				});
			}
		});

		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://reset-system-test").unwrap(),
		)
		.await
		.unwrap();
		let fixture = aidash_integrations::runner::fixture::Fixture::new(&endpoint).await;
		let mut profile = (*store.capabilities.0).clone();
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint": fixture.endpoint,
				"image": format!("sandbox@sha256:{}", "a".repeat(64)),
				"runtime_class": "fixture",
				"namespace": "fixture"
			}))
			.unwrap(),
		);
		store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_runner_tls(fixture.tls());

		let pool = db.pool().await;
		let space_id: Uuid = sqlx::query_scalar(
			"SELECT id FROM scratch_spaces WHERE tenant = 'acme' AND is_default = true",
		)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
		let bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
			"tenant": "acme",
			"subjects": {"alice": {"kind": "user"}},
			"policies": [{"id": "all", "effect": "allow", "subjects": {"any": true}, "actions": ["*"], "resources": {"kinds": ["*"]}}]
		}))
		.unwrap();
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: Uuid::new_v4(),
			tenant: "acme".into(),
			subject: "alice".into(),
		};
		let snapshot = aidash_application::authorization::Snapshot {
			revision: 1,
			bundle,
		};
		let mut access = Access::from_transaction(
			db.begin_in(&scope).await,
			&pool,
			"aidash://reset-system-test",
			None,
			&identity,
			snapshot,
		);
		access.subjects = vec!["alice".into()];
		access.audit = false;
		let input = super::super::super::serializers::scratch::SystemReset {
			generation: 0,
			pod_uid: Uuid::new_v4(),
		};
		let policy = crate::config::ScratchOperatorPolicy::default();
		let record_id = record_system_reset_in(&mut access, space_id, &input, &policy)
			.await
			.unwrap();
		access.finish(Ok(())).await.unwrap();

		let store_call = store.clone();
		let pod_uid = input.pod_uid;
		let call = tokio::spawn(run_owner(run_root(async move |outside| {
			send_system_reset(outside, &store_call, space_id, pod_uid).await
		})));
		entered.notified().await;

		// While the Runner call is in flight, the request is already committed as
		// `requested` and the scratch_spaces row lock is not held.
		let state: String = sqlx::query_scalar("SELECT state FROM core_records WHERE id = $1")
			.bind(record_id)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(state, "requested");
		let mut check_tx = db.begin_in(&scope).await;
		let locked = crate::database::lock_order::query_optional(
			check_tx.as_mut(),
			crate::database::lock_order::LockResource::ScratchSpaces,
			vec![crate::database::lock_order::LockKey::Uuid(space_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			reinhardt::query::Query::select()
				.column(reinhardt::query::Alias::new("id"))
				.from(reinhardt::query::Alias::new("scratch_spaces"))
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(space_id)),
				)
				.to_owned(),
			None,
		)
		.await
		.map(|row| row.is_some());
		assert!(
			matches!(locked, Ok(true)),
			"scratch_spaces lock must not be held during Runner call: {locked:?}"
		);
		check_tx.rollback().await.unwrap();

		release.notify_one();
		call.await.unwrap().unwrap();
		run_owner(run_root(async |outside| {
			mark_system_reset_sent(outside, &store, "acme", record_id).await
		}))
		.await
		.unwrap();

		let state: String = sqlx::query_scalar("SELECT state FROM core_records WHERE id = $1")
			.bind(record_id)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(state, "sent");
	}
}
