//! Durable background extraction adapter for compaction's offloaded ranges.
use super::{super::external_memory, *};
use aidash_application::ports::memory::offloads::{BackgroundExtraction, JournalRange};
use aidash_domain::{
	Run,
	context::ContextEvent,
	memory::journal_coverage::{CompletedPart, Coverage},
	semantic::indexing::content_digest,
};
use async_trait::async_trait;
use reinhardt::query::{BinOper, types::PgBinOper};
use std::{ops::RangeInclusive, sync::Arc};

/// Queue a persisted batch outside the foreground Run step.
pub(crate) fn schedule(
	slot: Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
	queue: Arc<dyn BackgroundExtraction>,
	run: Uuid,
	ranges: Vec<aidash_application::context::offload::JournalRange>,
) -> std::result::Result<tokio::task::JoinHandle<()>, aidash_application::task_group::DrainError> {
	crate::database::provider_io::spawn_detached_under(slot, async move {
		for range in ranges {
			let proof = JournalRange {
				run,
				from: range.from_seq,
				through: range.through_seq,
			};
			if let Err(error) = queue.enqueue(proof).await {
				tracing::warn!(run_id = %run, from_seq = range.from_seq, through_seq = range.through_seq, %error, "background memory extraction enqueue failed");
			}
		}
	})
}

/// Pins the source payload and partition for each part of a queued range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OffloadVersion {
	digest: String,
	max_part_bytes: usize,
	part_count: usize,
}

impl OffloadVersion {
	pub(super) fn from_text(text: &str, max_part_bytes: usize) -> Option<Self> {
		let part_count = super::super::learning::offload_parts(text, max_part_bytes).len();
		(part_count != 0).then(|| Self {
			digest: content_digest(text),
			max_part_bytes,
			part_count,
		})
	}

	pub(super) fn part_count(&self) -> usize {
		self.part_count
	}

	pub(super) fn parts<'a>(&self, text: &'a str) -> Result<Vec<&'a str>> {
		if content_digest(text) != self.digest {
			return Err(Error::Conflict("offloaded Journal source changed".into()));
		}
		let parts = super::super::learning::offload_parts(text, self.max_part_bytes);
		if parts.len() != self.part_count {
			return Err(Error::Conflict(
				"offloaded Journal partition changed".into(),
			));
		}
		Ok(parts)
	}
}

/// Only clean, fully processed versions cover a range. This includes a
/// successful empty extraction. Legacy receipts cannot prove the final part.
pub(super) async fn completed(
	lease: &mut Lease<'_>,
	bank: Uuid,
	provider: &EntityRef,
	run: Uuid,
) -> Result<Coverage> {
	let inputs: Vec<serde_json::Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("input"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.and_where(Expr::col("provider_id").eq(provider.id.as_str()))
			.and_where(Expr::col("provider_version").eq(provider.version.as_str()))
			.and_where(Expr::col("kind").eq("learn"))
			.and_where(Expr::col("state").eq("complete"))
			.and_where(Expr::col("dropped_facts").eq(0))
			.and_where(
				Expr::col("input")
					.binary(
						BinOper::PgOperator(PgBinOper::JsonGetAsText),
						Expr::value("run"),
					)
					.eq(run.to_string()),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **lease.tx())
	.await?;
	let inputs = inputs
		.into_iter()
		.map(serde_json::from_value::<Input>)
		.collect::<std::result::Result<Vec<_>, _>>()?;
	Ok(Coverage::from_parts(inputs.iter().filter_map(|input| {
		let Input::OffloadedRange {
			from,
			through,
			part,
			version: Some(version),
			..
		} = input
		else {
			return None;
		};
		Some(CompletedPart {
			from: *from,
			through: *through,
			digest: &version.digest,
			max_part_bytes: version.max_part_bytes,
			part_count: version.part_count,
			part: *part,
		})
	})))
}

pub(crate) struct OffloadQueue {
	pub(crate) store: Store,
}

/// An earlier external result can also be quoted by later assistant turns.
/// Preserve every independent offload range and leave external results to
/// their Connection-scoped intake.
pub(super) async fn eligible(
	lease: &mut Lease<'_>,
	run: &Run,
	from: u64,
	through: u64,
) -> Result<Vec<RangeInclusive<u64>>> {
	let rows = native::query(
		&Query::select()
			.columns(["seq", "event"].map(Alias::new))
			.from(Alias::new(
				crate::apps::execution::repositories::context_journal::EVENTS,
			))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("seq").lte(through as i64))
			.and_where(
				Expr::col("event")
					.binary(
						BinOper::PgOperator(PgBinOper::JsonGetAsText),
						Expr::value("kind"),
					)
					.is_in(["tool", "assistant"]),
			)
			.order_by(Alias::new("seq"), Order::Asc)
			.limit(10_001)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if rows.len() > 10_000 {
		return Err(Error::Invalid(
			"offload Journal exceeds its event bound".into(),
		));
	}
	let sources = external_memory::RunSources::load(lease, run).await?;
	// A Model Turn depends on an excluded result only when its calls name one
	// (#1205 decision 7). The final answer therefore stays eligible unless it
	// cites a result offload-time extraction must not learn from.
	let mut external_calls = std::collections::BTreeSet::new();
	for row in &rows {
		let event: ContextEvent = row.try_get("event")?;
		if let ContextEvent::Tool { call, .. } = &event
			&& sources.is_external(&event)
		{
			external_calls.insert(call.id.clone());
		}
	}
	let mut eligible = Vec::new();
	let mut start = from;
	for row in rows {
		let seq = row.try_get::<i64>("seq")? as u64;
		let event: ContextEvent = row.try_get("event")?;
		let connected_tool = sources.is_external(&event);
		let cites_excluded = matches!(
			&event,
			ContextEvent::Assistant { calls, .. }
				if calls.iter().any(|id| external_calls.contains(id))
		);
		if seq >= from && (connected_tool || cites_excluded) {
			if start < seq {
				eligible.push(start..=seq - 1);
			}
			start = seq + 1;
		}
	}
	if start <= through {
		eligible.push(start..=through);
	}
	Ok(eligible)
}

#[async_trait]
impl BackgroundExtraction for OffloadQueue {
	async fn enqueue(&self, range: JournalRange) -> aidash_application::Result<()> {
		range.evidence()?;
		let store = self.store.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let run: aidash_domain::Run = crate::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").eq(Expr::value(range.run)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(store.pool.in_scope(&store.run_tenancy(range.run).await?))
				.await?;
				if run.agent_id == aidash_domain::tool::conductor::ID {
					return Ok(());
				}
				if !run.is_local(store.deployment.as_str()) {
					return Err(Error::Forbidden);
				}
				let work = async |lease: &mut Lease<'_>| -> Result<()> {
					repository::lock_thread(lease, run.thread_id, true).await?;
					let binding = super::super::bindings::for_run(&store, lease, &run)
						.await?
						.ok_or(Error::Forbidden)?;
					if binding.provider.id
						!= aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
						|| binding.provider.version
							!= aidash_domain::registry::bindings::memory_defaults::VERSION
					{
						return Err(Error::Forbidden);
					}
					let policy = crate::semantic::native_memory::policy(
						lease,
						&binding.bank.tenant,
						&binding.provider,
					)
					.await?;
					let bank = repository::bank_id(lease, &binding.bank, false)
						.await?
						.ok_or(Error::Forbidden)?;
					let covered = completed(lease, bank, &binding.provider, range.run).await?;
					for eligible in eligible(lease, &run, range.from, range.through).await? {
						for uncovered in covered.uncovered(eligible) {
							enqueue_range(
								lease,
								&binding.bank,
								&binding.provider,
								&policy,
								JournalRange {
									run: range.run,
									from: *uncovered.start(),
									through: *uncovered.end(),
								},
							)
							.await?;
						}
					}
					Ok(())
				};
				let metadata = run.metadata();
				let opened = crate::authorization::access::Access::scoped_with_setup(
					outside,
					async || {
						crate::authorization::execution::access_for_run(&store, &metadata, true)
							.await
					},
					async |access| {
						let mut lease = Lease::Inherited(access);
						work(&mut lease).await
					},
				)
				.await?;
				if opened.is_none() {
					let scope = store.thread_tenancy(run.thread_id).await?;
					Lease::scoped_within(outside, &store, &scope, async |lease| work(lease).await)
						.await?;
				}
				Ok(())
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
}

async fn enqueue_range(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	policy: &Policy,
	range: JournalRange,
) -> Result<()> {
	let text =
		super::super::learning::offloaded_range(lease, bank, &range.evidence()?, &policy.bounds)
			.await?;
	let Some(version) = OffloadVersion::from_text(&text, policy.bounds.max_input_bytes) else {
		return Ok(());
	};
	for part in 0..version.part_count() {
		let key = if part == 0 {
			format!("offloaded:{}:{}", range.from, range.through)
		} else {
			format!("offloaded:{}:{}:{part}", range.from, range.through)
		};
		super::enqueue(
			lease,
			bank,
			provider,
			policy,
			crate::semantic::native_memory::request_id(range.run, &key)?,
			Input::OffloadedRange {
				run: range.run,
				from: range.from,
				through: range.through,
				part,
				version: Some(version.clone()),
			},
			"pending",
			None,
		)
		.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Mutex;

	#[derive(Default)]
	struct Queue(Mutex<Vec<JournalRange>>);
	#[async_trait]
	impl BackgroundExtraction for Queue {
		async fn enqueue(&self, range: JournalRange) -> aidash_application::Result<()> {
			self.0.lock().unwrap().push(range);
			if range.from == 1 {
				Err(aidash_application::Error::Forbidden)
			} else {
				Ok(())
			}
		}
	}

	#[tokio::test]
	async fn persisted_offload_batch_is_enqueued_and_failures_do_not_stop_later_ranges() {
		let queue = Arc::new(Queue::default());
		let run = Uuid::now_v7();
		let ranges = vec![
			aidash_application::context::offload::JournalRange {
				from_seq: 1,
				through_seq: 2,
			},
			aidash_application::context::offload::JournalRange {
				from_seq: 5,
				through_seq: 7,
			},
		];
		let drains = aidash_application::task_group::RunDrains::new();
		schedule(
			drains.service_slot("offload_test"),
			queue.clone(),
			run,
			ranges,
		)
		.unwrap()
		.await
		.unwrap();
		assert_eq!(
			*queue.0.lock().unwrap(),
			vec![
				JournalRange {
					run,
					from: 1,
					through: 2
				},
				JournalRange {
					run,
					from: 5,
					through: 7
				}
			]
		);
	}
}
