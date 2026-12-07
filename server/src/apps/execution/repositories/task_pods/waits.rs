//! Why a Task waits for room for its Task Pod, and for how long (#1384
//! decisions 10 and 11).
use super::super::super::models::task_pods::TaskPod;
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
	let reason = match cluster {
		Some(reason) => reason,
		None => {
			let pods = TaskPod::objects()
				.filter(TaskPod::field_scratch_space_id().eq(space))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?;
			describe(&pods, task, settings)
		}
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

fn describe(pods: &[TaskPod], task: Uuid, settings: &ExecutionPodSettings) -> String {
	let budget = settings.capacity();
	let need = settings.task_capacity.unwrap_or_default();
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
					Some(id) => format!(
						"Task {id}: {} ({})",
						gib(pod.storage_bytes as u64),
						if running { "running" } else { "stopped" }
					),
					None => format!("spare Pod: {}", gib(pod.storage_bytes as u64)),
				},
			));
		}
	}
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
	holders.sort_by(|a, b| b.0.cmp(&a.0));
	let more = holders.len().saturating_sub(NAMED_HOLDERS);
	let mut named: Vec<String> = holders
		.into_iter()
		.take(NAMED_HOLDERS)
		.map(|(_, text)| text)
		.collect();
	if more > 0 {
		named.push(format!("{more} more"));
	}
	format!(
		"The Task's Pod does not fit in its Scratch Space: {}. Held by: {}.",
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
	#[test]
	fn gib_keeps_one_decimal() {
		assert_eq!(super::gib(20 << 30), "20.0 GiB");
		assert_eq!(super::gib((14 << 30) + (1 << 29)), "14.5 GiB");
	}
}
