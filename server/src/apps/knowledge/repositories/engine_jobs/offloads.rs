//! Legacy offload receipts and partitions for queued jobs during shadow rollout.
use super::{super::external_memory, *};

use aidash_domain::{Run, context::ContextEvent, semantic::indexing::content_digest};

use reinhardt::query::{BinOper, types::PgBinOper};
use std::ops::RangeInclusive;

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
