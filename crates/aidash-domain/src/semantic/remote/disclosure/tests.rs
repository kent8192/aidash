use super::*;
use crate::semantic::{
	indexing::content_digest,
	remote::Binding,
	results::{Match, SearchResult},
};
use chrono::{TimeZone, Utc};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;
fn receipt(matches: usize) -> Receipt {
	Receipt {
		operation_id: Uuid::from_u128(1),
		operation_digest: "digest".into(),
		home_node: "aidash://home".into(),
		tenant: "tenant".into(),
		thread_id: Uuid::from_u128(2),
		grant_id: Uuid::from_u128(3),
		admission_id: Uuid::from_u128(4),
		executor: "aidash://receiver/agent@1".into(),
		binding: Binding::Disabled {},
		retrieved_at: Utc.timestamp_opt(0, 0).unwrap(),
		query_truncated: false,
		candidate_digest: "candidates".into(),
		sources: vec![],
		result: SearchResult {
			thread_id: Uuid::from_u128(2),
			index_revision: 7,
			model: "embedding".into(),
			model_version: "1".into(),
			matches: (0..matches)
				.map(|i| Match {
					entry_id: Uuid::from_u128(10 + i as u128),
					revision: i as i64 + 1,
					source: json!({"kind":"memory"}),
					agent: None,
					metadata: json!({}),
					text: format!("source {i} 日本語"),
					score: 0.75,
				})
				.collect(),
			estimated_tokens: 0,
			truncated: false,
			unconfirmed: vec![],
		},
		estimated_tokens: 0,
	}
}
#[rstest]
fn truncation_preserves_the_first_match_and_removes_trailing_source_provenance() {
	let mut minimum = receipt(1);
	minimum.result.truncated = true;
	minimum.fit_budget(32768).unwrap();
	let budget = minimum.estimated_tokens + 16;
	let mut value = receipt(3);
	value.fit_budget(budget).unwrap();
	assert_eq!(value.result.matches.len(), 1);
	assert_eq!(value.sources.len(), 1);
	assert_eq!(value.result.matches[0].entry_id, Uuid::from_u128(10));
	assert_eq!(value.sources[0].entry_id, Uuid::from_u128(10));
	assert!(value.result.truncated);
	assert!(value.estimated_tokens <= budget);
}
#[rstest]
#[case::original_match(1, false)]
#[case::previously_truncated(0, true)]
fn a_retrieval_with_candidates_cannot_become_an_empty_success(
	#[case] matches: usize,
	#[case] truncated: bool,
) {
	let mut value = receipt(matches);
	value.result.truncated = truncated;
	let mut empty = receipt(0);
	empty.fit_budget(32768).unwrap();
	// A genuine empty receipt establishes the wire budget without discarding candidates.
	let empty_budget = empty.estimated_tokens + 16;
	assert!(matches!(
		value.fit_budget(empty_budget),
		Err(ContractError::Semantic(Failure::ContextBudget))
	));
}
