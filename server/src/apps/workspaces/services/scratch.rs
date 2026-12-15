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

pub(crate) async fn execute(f: &Federation, actor: Actor, op: Operation) -> Result<Value> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::Forbidden);
	};
	use crate::apps::execution::repositories::task_pods::inspection;
	enum Response {
		Ready(Value),
		Layers(Uuid, Vec<inspection::PreparedLayer>),
		SystemChanges(inspection::SystemChangesPlan),
	}
	let mut access = Access::begin(&f.store, &identity).await?;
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
	let result: Result<Response> = async {
		let mut services = NativeScratchServices {
			policy: &f.config.scratch_policy,
		};
		let mut scope = ScratchAdapter {
			access: &mut access,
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
				serde_json::to_value(ScratchLimits {
					ceilings,
					tenant_hosts,
					cluster_free_bytes:
						crate::apps::execution::repositories::task_pods::cluster::largest_free_bytes(
							&f.store,
						)
						.await,
				})?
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
					let (cards, next_cursor) = super::super::repositories::kanban::space_cards(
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
					let duties: Vec<Uuid> = cards.iter().filter_map(|(_, duty)| *duty).collect();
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
				app::update_settings(&mut scope, id, now, value.revision, value.settings).await?;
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
					inspection::prepare_list(&f.store, scope.access, id, administrator).await?;
				return Ok(Response::Layers(id, layers));
			}
			Operation::SystemChanges(id, task) => {
				app::read(&mut scope, id, now).await?;
				let plan = inspection::prepare_system_changes(
					&f.store,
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
				super::super::repositories::scratch::request_thread_wipe(scope.access, thread)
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
					return Err(Error::Forbidden);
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
						Uuid::parse_str(task)
							.map_err(|_| Error::Invalid("confirmed_tasks: not a Task id".into()))
					})
					.collect::<Result<Vec<_>>>()?;
				if confirmed != running {
					return Err(Error::Conflict(
						"Tasks are running in this Scratch Space; confirm them again".into(),
					));
				}
				app::delete(&mut scope, id, now).await?;
				json!({"sent":true})
			}
		};
		Ok(Response::Ready(value))
	}
	.await;
	let response = access.finish(result).await?;
	if mutation {
		f.notify.notify_waiters();
	}
	match response {
		Response::Ready(value) => Ok(value),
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
		return Err(Error::Forbidden);
	};

	authorize_generation(f, &identity, id, page.generation).await?;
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
			Some(run) => runner.change_log_for_run(&id.to_string(), run, offset, chunk_limit).await,
			None => runner.change_log(&id.to_string(), offset, chunk_limit).await,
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
			let gap = changes.is_none() || record.get("gap").is_some_and(|gap| !gap.is_null());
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
				ambiguous: record.get("attribution").and_then(Value::as_str) == Some("ambiguous"),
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
	authorize_generation(f, &identity, id, page.generation).await?;
	// Resolve names after the page is fixed, so the cursor stays stable.
	let mut resolved = BTreeMap::new();
	if !names.is_empty() {
		let tenancy = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
		let mut access = Access::begin(&f.store, &identity).await?;
		for run in names {
			if let Ok(record) = f.store.run(&tenancy, run).await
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
		access.finish(Ok(())).await?;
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
}

async fn authorize_generation(
	f: &Federation,
	identity: &crate::apps::identity::services::identity::SubjectIdentity,
	id: Uuid,
	generation: i64,
) -> Result<()> {
	let mut access = Access::begin(&f.store, identity).await?;
	let mut services = NativeScratchServices {
		policy: &f.config.scratch_policy,
	};
	let mut scope = ScratchAdapter {
		access: &mut access,
		services: &mut services,
		person_override: None,
	};
	let result = app::read(&mut scope, id, Utc::now())
		.await
		.map_err(Error::from);
	let space = access.finish(result).await?;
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
		return Err(Error::Forbidden);
	};
	authorize_generation(f, &identity, id, generation).await?;
	let runner = crate::bootstrap::operation_runner(&f.store)?;
	let value = runner
		.request(
			"POST",
			"/v2/pods/health",
			Some(&json!({"scratch_space_id": id})),
		)
		.await;
	authorize_generation(f, &identity, id, generation).await?;
	Ok(serde_json::from_value(value?)?)
}

/// Queue consent for one failed Pod, under the same manager lock as a clear.
/// The Runner journals the request immediately; the next admission rebuilds the system tree.
pub(crate) async fn reset_system(
	f: &Federation,
	actor: Actor,
	id: Uuid,
	input: super::super::serializers::scratch::SystemReset,
) -> Result<Value> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	let Actor::Subject(identity) = actor else {
		return Err(Error::Forbidden);
	};
	let mut access = Access::begin(&f.store, &identity).await?;
	let mut services = NativeScratchServices {
		policy: &f.config.scratch_policy,
	};
	let result = async {
		let mut scope = ScratchAdapter {
			access: &mut access,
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
		let runner = crate::bootstrap::operation_runner(&f.store)?;
		let receipt = runner
			.request(
				"POST",
				"/v2/pods/request-system-reset",
				Some(&json!({"scratch_space_id": id, "pod_uid": input.pod_uid})),
			)
			.await?;
		if receipt["sent"] != true {
			return Err(Error::Conflict("System reset was not acknowledged".into()));
		}
		Ok(json!({"sent":true}))
	}
	.await;
	access.finish(result).await
}
