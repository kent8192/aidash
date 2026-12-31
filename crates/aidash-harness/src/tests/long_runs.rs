//! What a Run sends when it goes on for many turns: the provider must find the last prompt again at
//! the start of the next one, and the conversation must not outgrow the Model.
use super::*;
use aidash_domain::projection::native::{Envelope, NativeContext, check_model_turns};
use std::collections::BTreeSet;

const SUMMARY_LIMIT: usize = 16 * 1024;

impl Transport {
	/// Ask for one tool, in a prompt of `tokens`.
	pub(super) fn ask(&self, call: ToolCall, tokens: Option<u64>) {
		self.replies.lock().unwrap().push_back(Ok(ModelResponse {
			tool_calls: vec![call],
			usage_complete: true,
			reported: ReportedUsage {
				input_tokens: tokens,
				..Default::default()
			},
			..Default::default()
		}));
	}

	fn overflow(&self) {
		self.replies
			.lock()
			.unwrap()
			.push_back(Err(Error::ContextOverflow));
	}

	pub(super) fn requests(&self) -> Vec<ModelRequest> {
		self.prompts.lock().unwrap().clone()
	}
}

pub(super) fn keys(current: u32, configured: impl IntoIterator<Item = u32>) -> Option<CacheKeys> {
	Some(CacheKeys {
		current,
		configured: configured.into_iter().collect::<BTreeSet<_>>(),
	})
}

fn native(request: &ModelRequest) -> &NativeContext {
	let ModelContext::Native(context) = &request.context else {
		unreachable!("a Run sends a Native request")
	};
	context
}

pub(super) fn summary(request: &ModelRequest) -> Option<&Envelope> {
	native(request)
		.attachments
		.iter()
		.find(|attached| attached.source == Source::ExecutionSummary)
}

fn messages(request: &ModelRequest) -> Vec<Value> {
	request.input_body()["messages"].as_array().unwrap().clone()
}

pub(super) fn bytes(request: &ModelRequest) -> usize {
	request.input_body().to_string().len()
}

pub(super) fn read(page: usize) -> ToolCall {
	call("file_read", json!({"path": format!("pages/{page}.md")}))
}

/// Read `pages` files one after the other, each `size` bytes long.
pub(super) fn read_pages(fx: &Fixture, pages: usize, size: usize) {
	*fx.runtime.read.lock().unwrap() = Some(json!({"content": "x".repeat(size), "version": 3}));
	for page in 0..pages {
		fx.runtime.model.ask(read(page), Some(1_000));
	}
}

pub(super) async fn finish(fx: &Fixture, outside: &mut OutsideTx) -> Vec<ModelRequest> {
	fx.runtime.model.ask(call("retire", json!({})), None);
	assert_eq!(
		fx.run(outside, fx.space).await.unwrap(),
		Some(RunPhase::Retired)
	);
	let requests = fx.runtime.model.requests();
	for request in &requests {
		check_model_turns(&native(request).history).unwrap();
	}
	requests
}

/// Regression: without the scope no call had a sticky-routing id or a salt, and 95 % of the input
/// was paid in full.
#[tokio::test]
async fn every_call_of_a_run_has_the_cache_scope_of_its_first_one() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(2);
		*fx.runtime.cache_keys.lock().unwrap() = keys(1, [1]);
		read_pages(&fx, 2, 10);
		fx.run(outside, fx.space).await.unwrap();
		// A rotation must not lose what is cached for a Run that is under way.
		*fx.runtime.cache_keys.lock().unwrap() = keys(2, [1, 2]);
		fx.run(outside, fx.space).await.unwrap();
		// A key that is gone cannot salt anything.
		*fx.runtime.cache_keys.lock().unwrap() = keys(2, [2]);
		let requests = finish(&fx, outside).await;
		let sent: Vec<_> = requests
			.iter()
			.map(|request| {
				assert_eq!(request.routing_run, Some(fx.space.run_id.get()));
				let scope = request.cache_scope.as_ref().expect("a Cache Scope");
				assert_eq!(scope.workspace_id, fx.space.workspace_id);
				scope.key_version
			})
			.collect();
		assert_eq!(sent, [1, 1, 2]);
	})
	.await
}

#[tokio::test]
async fn each_prompt_starts_with_the_whole_last_one() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		read_pages(&fx, 20, 5_000);
		let requests = finish(&fx, outside).await;
		assert_eq!(requests.len(), 21);
		for pair in requests.windows(2) {
			let (before, after) = (messages(&pair[0]), messages(&pair[1]));
			assert_eq!(after[..before.len()], before);
			assert_eq!(after.len(), before.len() + 2);
			assert_eq!(pair[0].tools.len(), pair[1].tools.len());
		}
		assert!(requests.iter().all(|request| summary(request).is_none()));
	})
	.await
}

#[tokio::test]
async fn older_turns_are_folded_once_the_provider_counts_a_large_prompt() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(200);
		let model = fx.runtime.model.clone();
		read_pages(&fx, 14, 10_000);
		model.ask(
			call(
				"work_claim",
				json!({"scope": "chapter 1", "lease_seconds": 60}),
			),
			Some(90_000),
		);
		for page in 15..20 {
			model.ask(read(page), Some(9_000));
		}
		let requests = finish(&fx, outside).await;
		let (large, folded) = (&requests[14], &requests[15]);
		assert!(summary(large).is_none());
		assert!(bytes(folded) * 3 < bytes(large));

		let summary_of = |request| summary(request).expect("a summary").clone();
		let told = summary_of(folded);
		assert_eq!(told.revision, Some(1));
		assert!(told.text().contains("pages/3.md"));
		// The newest turns stay as they were.
		let kept = &native(folded).history;
		let whole = &native(large).history;
		assert!(kept.len() >= 4);
		let shared = kept.len() - 2;
		assert_eq!(kept[..shared], whole[whole.len() - shared..]);

		// From there on the prompt only grows again.
		for pair in requests[15..].windows(2) {
			let (before, after) = (messages(&pair[0]), messages(&pair[1]));
			assert_eq!(after[..before.len()], before);
		}
	})
	.await
}

#[tokio::test]
async fn a_run_of_hundreds_of_turns_stays_small_without_any_token_count() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(2_000);
		*fx.runtime.read.lock().unwrap() = Some(json!({"content": "語".repeat(5_000)}));
		for page in 0..300 {
			fx.runtime.model.ask(read(page), None);
		}
		let requests = finish(&fx, outside).await;
		assert!(requests.iter().map(bytes).max().unwrap() < 420_000);
		let sizes: Vec<_> = requests
			.iter()
			.filter_map(summary)
			.map(|told| told.text().len())
			.collect();
		assert!(sizes.iter().all(|size| *size <= SUMMARY_LIMIT));
		let compactions = summary(requests.last().unwrap()).unwrap().revision.unwrap();
		assert!((5..40).contains(&compactions), "{compactions}");
	})
	.await
}

/// Regression: a prompt that was too large ended the Run.
#[tokio::test]
async fn a_prompt_that_the_provider_finds_too_large_is_sent_again_smaller() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		read_pages(&fx, 6, 20_000);
		fx.runtime.model.overflow();
		fx.runtime.model.overflow();
		let requests = finish(&fx, outside).await;
		assert_eq!(requests.len(), 9);
		assert!(bytes(&requests[7]) < bytes(&requests[6]));
		assert!(bytes(&requests[8]) < bytes(&requests[7]));
		assert!(summary(&requests[8]).is_some());
	})
	.await
}

#[tokio::test]
async fn one_huge_result_is_cut_and_still_answers_its_call() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		read_pages(&fx, 1, 600_000);
		fx.runtime.model.overflow();
		let requests = finish(&fx, outside).await;
		assert!(bytes(&requests[2]) < 60_000);
		let Some(NativeMessage::Tool { envelope, .. }) = native(&requests[2]).history.last() else {
			panic!("the result is gone")
		};
		assert_eq!(envelope.content["status"], "done");
		assert!(envelope.content["data"]["cut_from_bytes"].as_u64().unwrap() > 600_000);
	})
	.await
}

#[rstest::rstest]
#[case::nothing_was_said_yet(0, 1)]
#[case::still_too_large_after_two_tries(6, 3)]
#[tokio::test]
async fn a_prompt_that_cannot_get_smaller_ends_the_run(
	#[case] pages: usize,
	#[case] refusals: usize,
) {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		read_pages(&fx, pages, 20_000);
		for _ in 0..refusals {
			fx.runtime.model.overflow();
		}
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Failed)
		);
		assert_eq!(fx.runtime.model.requests().len(), pages + refusals);
	})
	.await
}

/// A lookup is filled in at its place in the conversation, which moves when older turns go.
#[tokio::test]
async fn a_memory_lookup_is_answered_in_the_prompt_that_folds_older_turns() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		read_pages(&fx, 14, 10_000);
		let lookup = call("memory_lookup", json!({"query": "pages"}));
		fx.runtime.model.ask(lookup.clone(), Some(90_000));
		let requests = finish(&fx, outside).await;
		let folded = requests.last().unwrap();
		assert!(summary(folded).is_some());
		let Some(NativeMessage::Tool {
			tool_call_id,
			envelope,
			..
		}) = native(folded).history.last()
		else {
			panic!("the lookup has no answer")
		};
		assert_eq!(*tool_call_id, lookup.id);
		assert!(envelope.content["data"]["notes"].is_array());
	})
	.await
}
