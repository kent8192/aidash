//! Partition the retained Journal without changing sequence identities.
use aidash_domain::{context::HistoryEntry, memory::dreaming::Episode};
use futures_util::{StreamExt, stream};
use std::ops::RangeInclusive;

#[derive(Default, Debug)]
pub struct Slice {
	pub events: Vec<(u64, String)>,
	pub ranges: Vec<RangeInclusive<u64>>,
	bytes: usize,
}

/// Split even a single oversized result on UTF-8 boundaries. Budget for the
/// escaped fragment as it will appear in the provider's JSON context.
pub fn slices(entries: impl IntoIterator<Item = HistoryEntry>, limit: usize) -> Vec<Slice> {
	let mut result = vec![];
	let mut current = Slice::default();
	for entry in entries {
		let data = serde_json::to_string(&entry.event.without_reasoning())
			.expect("serializable Journal event");
		let mut tail = data.as_str();
		while !tail.is_empty() {
			let mut end = tail.floor_char_boundary(limit.saturating_sub(64).max(4).min(tail.len()));
			while end > 4 && serde_json::to_string(&tail[..end]).unwrap().len() + 48 > limit {
				end = tail.floor_char_boundary((end / 2).max(4));
			}
			let (fragment, rest) = tail.split_at(end);
			let bytes = serde_json::to_string(fragment).unwrap().len() + 48;
			if !current.events.is_empty() && current.bytes + bytes > limit {
				result.push(std::mem::take(&mut current));
			}
			current.bytes += bytes;
			match current.ranges.last_mut() {
				Some(last) if last.end().checked_add(1) == Some(entry.seq) => {
					*last = *last.start()..=entry.seq
				}
				_ => current.ranges.push(entry.seq..=entry.seq),
			}
			current.events.push((entry.seq, fragment.to_owned()));
			tail = rest;
		}
	}
	if !current.events.is_empty() {
		result.push(current);
	}
	result
}

pub const PARALLELISM: usize = 3;

/// Keep provider execution parallel but merge in Journal order. Drain admitted
/// calls on error so that retries can reuse their durable receipts.
pub async fn merge_parallel<E, F: Future<Output = Result<Episode, E>>>(
	work: Vec<F>,
) -> Result<Episode, E> {
	let mut stream = stream::iter(work).buffered(PARALLELISM);
	let mut merged = Episode::default();
	let mut error = None;
	while let Some(part) = stream.next().await {
		match part {
			Ok(part) => merged.merge(part.facts, part.incomplete),
			Err(e) => error = Some(e),
		}
	}
	error.map_or(Ok(merged), Err)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		context::ContextEvent,
		memory::{Content, Evidence, Kind, Learning, Verification},
		provider::ToolCall,
	};
	use serde_json::json;
	use std::sync::atomic::{AtomicUsize, Ordering};
	use uuid::Uuid;
	#[tokio::test]
	async fn early_offloaded_evidence_survives_parallel_slicing_and_merge() {
		let event = ContextEvent::tool(
			ToolCall {
				id: "early".into(),
				name: "file_read".into(),
				arguments: json!({}),
			},
			json!({"fact":"early fact","data":"日本語".repeat(4000)}),
		);
		let expected = serde_json::to_string(&event.clone().without_reasoning()).unwrap();
		let parts = slices([HistoryEntry::new(5, event)], 512);
		assert!(parts.len() > PARALLELISM);
		assert!(
			parts
				.iter()
				.all(|part| part.bytes <= 512 && part.ranges == [5..=5])
		);
		assert_eq!(
			parts
				.iter()
				.flat_map(|p| p.events.iter().map(|(_, s)| s.as_str()))
				.collect::<String>(),
			expected
		);
		let active = AtomicUsize::new(0);
		let peak = AtomicUsize::new(0);
		let run_id = Uuid::new_v4();
		let work = parts
			.iter()
			.map(|part| async {
				peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
				tokio::task::yield_now().await;
				active.fetch_sub(1, Ordering::SeqCst);
				let mut episode = Episode::default();
				if part.events[0].1.contains("early fact") {
					let fact = Content {
						mental_model: None,
						text: "early fact".into(),
						kind: Kind::World,
						learning: Learning::Fact,
						verification: Verification::Recorded,
						occurred: None,
						entities: vec![],
						evidence: vec![Evidence::JournalRange {
							run_id,
							from_seq: 5,
							through_seq: 5,
						}],
						links: vec![],
					};
					episode.merge(vec![fact.clone(), fact], false);
				}
				Ok::<_, ()>(episode)
			})
			.collect();
		let result = merge_parallel(work).await.unwrap();
		assert_eq!(peak.load(Ordering::SeqCst), PARALLELISM);
		assert_eq!(result.status(), "complete");
		assert_eq!(result.facts.len(), 1);
		assert_eq!(result.facts[0].text, "early fact");
	}
}
