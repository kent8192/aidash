//! Why a Task waits for room for its Task Pod, and for how long (#1384
//! decisions 10 and 11).
use super::super::super::models::task_pods::{TaskLayer, TaskPod};
use crate::{Result, database::native::Transaction};
use aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings;
use aidash_domain::scratch::execution_pod::PodCapacity;
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as DbError,
	db::orm::Model,
	query::{
		Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	},
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Holders named in a reason; the rest are counted.
const NAMED_HOLDERS: usize = 10;

/// A Task that is waiting for room for its Task Pod.
pub(crate) struct CapacityWait {
	pub since: DateTime<Utc>,
	pub reason: String,
}

pub(super) fn gib(bytes: u64) -> String {
	let tenths = bytes.saturating_mul(10) / (1 << 30);
	format!("{}.{} GiB", tenths / 10, tenths % 10)
}

/// Say what keeps `task` from being placed, naming what holds the room, and
/// record when it began to wait. The first wait sets `since`; later ones keep
/// it and refresh the reason. Run in the transaction whose placement failed,
/// which holds the Space lock.
pub(crate) async fn record(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
	cluster: Option<String>,
) -> Result<CapacityWait> {
	record_with_live(tx, tenant, space, task, settings, cluster, &HashSet::new()).await
}

pub(crate) async fn record_with_live(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
	cluster: Option<String>,
	live_blocked: &HashSet<Uuid>,
) -> Result<CapacityWait> {
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let named = named_holders(&pods, task);
	let details = details(tx, &named).await?;
	let unsaved = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_unsaved_at().is_not_null())
		.filter(TaskLayer::field_discarded_at().is_null())
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.map(|layer| layer.id)
		.collect();
	let reason = match cluster {
		Some(reason) => {
			let (_, held, _, hint) =
				summarize_holders(&pods, task, &details, &unsaved, live_blocked);
			if held.is_empty() {
				reason
			} else {
				format!(
					"{} Held by: {}.{}",
					reason.trim_end(),
					held.join(", "),
					hint
				)
			}
		}
		None => describe_with_live(&pods, task, settings, &details, &unsaved, live_blocked),
	};
	let now = Utc::now();
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("execution_task_capacity_waits"))
			.columns(["task_id", "tenant", "since", "reason"].map(Alias::new))
			.values_panic([
				Expr::value(task),
				Expr::value(tenant.to_owned()),
				Expr::value(now),
				Expr::value(reason.clone()),
			])
			.on_conflict(
				OnConflict::columns(["task_id"])
					.update_columns(["reason"])
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	let since = crate::database::native::query_scalar::<DateTime<Utc>>(
		&Query::select()
			.column("since")
			.from("execution_task_capacity_waits")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	Ok(CapacityWait { since, reason })
}

/// The wait ends once the Task is placed.
pub(crate) async fn clear(tx: &mut Transaction, task: Uuid) -> Result<()> {
	crate::database::native::query(
		&Query::delete()
			.from_table(Alias::new("execution_task_capacity_waits"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// What a Task holding room is doing, for the reason a waiting Task reads.
pub(super) struct Detail {
	status: String,
	/// The Task's Card, which the reason links.
	thread: Uuid,
	/// The Run's control or phase and when it last changed.
	run: Option<(String, DateTime<Utc>)>,
}

/// The Tasks whose holders a reason names, largest first.
fn named_holders(pods: &[TaskPod], task: Uuid) -> Vec<Uuid> {
	let mut holders: Vec<&TaskPod> = pods
		.iter()
		.filter(|pod| pod.storage_bytes > 0 && pod.task_id.is_some_and(|id| id != task))
		.collect();
	holders.sort_by_key(|pod| std::cmp::Reverse(pod.storage_bytes));
	holders
		.into_iter()
		.filter_map(|pod| pod.task_id)
		.take(NAMED_HOLDERS)
		.collect()
}

async fn details(tx: &mut Transaction, tasks: &[Uuid]) -> Result<HashMap<Uuid, Detail>> {
	let mut found = HashMap::new();
	for &id in tasks {
		let Some(task) = crate::database::native::query(
			&Query::select()
				.columns(["status", "thread_id"])
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		else {
			continue;
		};
		let status: String = task.try_get("status")?;
		let thread: Uuid = task.try_get("thread_id")?;
		let run = crate::database::native::query(
			&Query::select()
				.columns(["phase", "control", "updated_at"])
				.from("task_executions")
				.and_where(Expr::col("task_id").eq(Expr::value(id)))
				.order_by("created_at", reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		.map(|row| {
			let phase: String = row.try_get("phase")?;
			let control: String = row.try_get("control")?;
			let since: DateTime<Utc> = row.try_get("updated_at")?;
			Ok::<_, crate::Error>((if control == "ACTIVE" { phase } else { control }, since))
		})
		.transpose()?;
		found.insert(
			id,
			Detail {
				status,
				thread,
				run,
			},
		);
	}
	Ok(found)
}

fn lower(state: &str) -> String {
	state.to_lowercase().replace('_', " ")
}

fn summarize_holders(
	pods: &[TaskPod],
	task: Uuid,
	details: &HashMap<Uuid, Detail>,
	unsaved: &HashSet<Uuid>,
	live_blocked: &HashSet<Uuid>,
) -> (PodCapacity, Vec<String>, bool, &'static str) {
	let mut used = PodCapacity {
		cpu_millis: 0,
		memory_bytes: 0,
		storage_bytes: 0,
	};
	let mut holders = Vec::new();
	for pod in pods {
		used.storage_bytes = used.storage_bytes.saturating_add(pod.storage_bytes as u64);
		let running = !matches!(pod.state.as_str(), "stopped" | "lost");
		if running {
			used.cpu_millis = used.cpu_millis.saturating_add(pod.cpu_millis as u32);
			used.memory_bytes = used.memory_bytes.saturating_add(pod.memory_bytes as u64);
		}
		if pod.storage_bytes > 0 && pod.task_id != Some(task) {
			holders.push((
				pod.storage_bytes as u64,
				match pod.task_id {
					Some(id) => {
						let size = gib(pod.storage_bytes as u64);
						let short_id = id.to_string()[..8].to_owned();
						// The product's Card link: the collaboration page of the Task's Thread.
						let card = details.get(&id).map_or_else(String::new, |detail| {
							format!(" (Card /collaboration?channel={})", detail.thread)
						});
						if pod.layer_id.is_some_and(|layer| unsaved.contains(&layer)) {
							format!(
								"Task {short_id}…{card}: {size} (could not be saved — discarding frees {size})"
							)
						} else {
							let what = details.get(&id).map_or_else(String::new, |detail| {
								let run = match &detail.run {
									Some((state, since)) => format!(
										"Run {} since {}",
										lower(state),
										since.format("%H:%M UTC")
									),
									None => "no Run".into(),
								};
								format!("Task {}, ", lower(&detail.status)) + &run + ", "
							});
							let live = if live_blocked.contains(&id) {
								", live process prevents release"
							} else {
								""
							};
							format!(
								"Task {short_id}…{card}: {size} ({what}Pod {}{live})",
								pod.state
							)
						}
					}
					None => format!("spare Pod: {}", gib(pod.storage_bytes as u64)),
				},
			));
		}
	}
	holders.sort_by_key(|holder| std::cmp::Reverse(holder.0));
	let more = holders.len().saturating_sub(NAMED_HOLDERS);
	let mut named: Vec<String> = holders
		.into_iter()
		.take(NAMED_HOLDERS)
		.map(|(_, text)| text)
		.collect();
	if more > 0 {
		named.push(format!("{more} more"));
	}
	let hint = if unsaved.is_empty() {
		""
	} else {
		" A Task Layer that could not be saved is listed on the Scratch Space page, where a person can discard it."
	};
	(used, named, !unsaved.is_empty(), hint)
}

#[cfg_attr(not(test), allow(dead_code))]
fn describe(
	pods: &[TaskPod],
	task: Uuid,
	settings: &ExecutionPodSettings,
	details: &HashMap<Uuid, Detail>,
	unsaved: &HashSet<Uuid>,
) -> String {
	describe_with_live(pods, task, settings, details, unsaved, &HashSet::new())
}

fn describe_with_live(
	pods: &[TaskPod],
	task: Uuid,
	settings: &ExecutionPodSettings,
	details: &HashMap<Uuid, Detail>,
	unsaved: &HashSet<Uuid>,
	live_blocked: &HashSet<Uuid>,
) -> String {
	let budget = settings.capacity();
	let need = settings.task_capacity.unwrap_or_default();
	let (used, named, _, hint) = summarize_holders(pods, task, details, unsaved, live_blocked);
	let mut short = Vec::new();
	let free = budget.storage_bytes.saturating_sub(used.storage_bytes);
	if free < need.storage_bytes {
		short.push(format!(
			"storage {} free of {}, {} needed",
			gib(free),
			gib(budget.storage_bytes),
			gib(need.storage_bytes)
		));
	}
	let cpu = budget.cpu_millis.saturating_sub(used.cpu_millis);
	if cpu < need.cpu_millis {
		short.push(format!(
			"CPU {cpu} mCPU free of {}, {} needed",
			budget.cpu_millis, need.cpu_millis
		));
	}
	let memory = budget.memory_bytes.saturating_sub(used.memory_bytes);
	if memory < need.memory_bytes {
		short.push(format!(
			"memory {} free of {}, {} needed",
			gib(memory),
			gib(budget.memory_bytes),
			gib(need.memory_bytes)
		));
	}
	if short.is_empty() {
		return "The Task's Pod cannot be placed until its Task Layer checkpoint is saved.".into();
	}
	format!(
		"The Task's Pod does not fit in its Scratch Space: {}. Held by: {}.{hint}",
		short.join("; "),
		if named.is_empty() {
			"nothing".into()
		} else {
			named.join(", ")
		}
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn pod(task: Uuid, layer: Uuid, state: &str) -> TaskPod {
		TaskPod::build()
			.id(Uuid::new_v4())
			.tenant("acme".to_owned())
			.scratch_space_id(Uuid::nil())
			.layer_id(Some(layer))
			.task_id(Some(task))
			.generation(1)
			.state(state.to_owned())
			.image("image".to_owned())
			.cpu_millis(1000)
			.memory_bytes(2 << 30)
			.storage_bytes(20 << 30)
			.lease_expires_at(None)
			.last_active_at(Utc::now())
			.finish()
	}

	#[test]
	fn the_reason_says_what_each_holder_is_doing_and_which_layers_were_not_saved() {
		let (paused, lost) = (Uuid::new_v4(), Uuid::new_v4());
		let card = Uuid::new_v4();
		let (paused_layer, lost_layer) = (Uuid::new_v4(), Uuid::new_v4());
		let pods = [
			pod(paused, paused_layer, "stopped"),
			pod(lost, lost_layer, "lost"),
		];
		let since = DateTime::parse_from_rfc3339("2026-12-08T08:21:00Z")
			.unwrap()
			.with_timezone(&Utc);
		let details = HashMap::from([(
			paused,
			Detail {
				status: "RUNNING".into(),
				thread: card,
				run: Some(("PAUSED".into(), since)),
			},
		)]);
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: Uuid::nil().to_string(),
			image: "image".into(),
			cpu: 8,
			cpu_millis: None,
			task_capacity: Some(PodCapacity {
				cpu_millis: 1000,
				memory_bytes: 2 << 30,
				storage_bytes: 20 << 30,
			}),
			memory_bytes: 16 << 30,
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: None,
		};
		let reason = describe(
			&pods,
			Uuid::new_v4(),
			&settings,
			&details,
			&HashSet::from([lost_layer]),
		);
		assert!(
			reason.contains(&format!(
				"Task {}… (Card /collaboration?channel={card}): 20.0 GiB (Task running, Run paused since 08:21 UTC, Pod stopped)",
				&paused.to_string()[..8]
			)),
			"{reason}"
		);
		assert!(
			reason.contains(&format!(
				"Task {}…: 20.0 GiB (could not be saved — discarding frees 20.0 GiB)",
				&lost.to_string()[..8]
			)),
			"{reason}"
		);
		assert!(reason.contains("Scratch Space page"), "{reason}");
	}

	#[test]
	fn gib_keeps_one_decimal() {
		assert_eq!(super::gib(20 << 30), "20.0 GiB");
		assert_eq!(super::gib((14 << 30) + (1 << 29)), "14.5 GiB");
	}
}
