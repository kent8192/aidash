//! A rolling upgrade: Workers of the version before this one take over the same Runs in between, and
//! give them back.
use super::{long_runs::*, *};
use crate::brief;
use aidash_application::coordination::CONVERSATION;
use aidash_domain::{
	ids::AttemptId,
	memory::{SourceItem, lookup::Lookup},
	projection::native::{Envelope, check_model_turns},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The `Progress` of 18d2af1c9ab, word for word. It reads nothing else.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FormerProgress {
	pub steps: u64,
	history: Vec<NativeMessage>,
	bound: BTreeSet<String>,
	calls: VecDeque<ToolCall>,
	invocation: Option<(Uuid, DateTime<Utc>)>,
	inference: Option<AttemptId>,
	answer: Option<String>,
	supplied: Vec<SourceItem>,
	gap: Option<Value>,
	question: Option<Envelope>,
	responses: Vec<NativeMessage>,
	lookups: Vec<(usize, Lookup)>,
}

impl FormerProgress {
	/// Take in the answer to the open call.
	fn answered(&mut self, content: Value) {
		let call = self.calls.pop_front().expect("an open call");
		self.invocation = None;
		self.history.push(NativeMessage::Tool {
			tool_call_id: call.id,
			envelope: brief::envelope(Source::Tool, json!({"tool": call.name}), content),
			media: Vec::new(),
		});
		self.steps += 1;
	}

	/// Take in a reply of the model that asks for one tool.
	fn asked(&mut self, call: ToolCall) {
		check_model_turns(&self.history).unwrap();
		self.calls = [call.clone()].into();
		self.history.push(NativeMessage::Assistant {
			text: None,
			tool_calls: vec![call],
			reasoning: None,
		});
		self.steps += 1;
	}
}

/// Take the Run over as a Worker of the former version that ends in the middle of a step.
async fn former_worker(
	fx: &Fixture,
	outside: &mut OutsideTx,
	work: impl FnOnce(&mut FormerProgress, DateTime<Utc>) + Send,
) {
	let ScratchSpace {
		workspace_id,
		task_id,
		run_id,
	} = fx.space;
	fx.repo
		.transact(outside, workspace_id, |state, now| {
			state.acquire(
				task_id,
				run_id,
				"former",
				chrono::Duration::seconds(30),
				now,
			)?;
			let task = state.task_mut(task_id)?;
			let mut progress: FormerProgress = task.kept(run_id, CONVERSATION)?.unwrap();
			work(&mut progress, now);
			task.keep(run_id, CONVERSATION, &progress)
		})
		.await
		.expect("the former version reads what this one wrote");
}

/// Every lease before has run out by then.
fn after_takeovers(fx: &Fixture, takeovers: i64) {
	fx.repo
		.set_time(Utc::now() + chrono::Duration::minutes(takeovers));
}

/// Regression: the conversation had fields that the former version refuses, so a Run failed there
/// for good once a Worker of this version had taken a step of it.
#[tokio::test]
async fn a_run_goes_to_a_former_worker_and_back() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(100);
		let model = fx.runtime.model.clone();
		*fx.runtime.cache_keys.lock().unwrap() = keys(1, [1]);
		read_pages(&fx, 14, 10_000);
		model.ask(read(14), Some(90_000));
		model.ask(call("notify", json!({"item": "receipt"})), Some(90_000));
		assert!(fx.run(outside, fx.space).await.is_err());
		let folded = summary(model.requests().last().unwrap())
			.expect("a summary")
			.clone();

		after_takeovers(&fx, 1);
		let opened = Uuid::new_v4();
		former_worker(&fx, outside, |progress, now| {
			let first = fx.runtime.invoked.lock().unwrap().last().unwrap().id;
			assert_eq!(progress.invocation.map(|(id, _)| id), Some(first));
			assert_eq!(progress.steps, 31);
			progress.answered(json!({"status": "done"}));
			for page in 20..30 {
				progress.asked(read(page));
				progress.answered(json!({"content": "x".repeat(10_000)}));
			}
			progress.asked(call("notify", json!({"item": "second receipt"})));
			progress.invocation = Some((opened, now));
		})
		.await;

		after_takeovers(&fx, 2);
		*fx.runtime.cache_keys.lock().unwrap() = keys(2, [1, 2]);
		let requests = finish(&fx, outside).await;
		{
			let reconciled = fx.runtime.reconciled.lock().unwrap();
			assert_eq!(reconciled.len(), 1);
			assert_eq!(reconciled[0].id, opened);
			assert_eq!(reconciled[0].started_in, None);
			let invoked = fx.runtime.invoked.lock().unwrap();
			assert!(invoked.iter().all(|call| call.id != opened));
		}
		let last = requests.last().unwrap();
		assert_eq!(last.cache_scope.as_ref().unwrap().key_version, 1);
		// The provider counted 90,000 tokens before all that the former version did. That says
		// nothing about this prompt, so it folds nothing.
		assert_eq!(summary(last), Some(&folded));
		assert!(bytes(last) > 120_000);
	})
	.await
}

/// A Worker of the former version sends a command without a note. So its takeover in between has to
/// show, also if it left the call as it was. A missing note would read as if nothing had been sent.
#[rstest::rstest]
#[case::of_this_version(false)]
#[case::of_the_former_version(true)]
#[tokio::test]
async fn a_call_that_two_workers_left_open_tells_if_one_of_them_kept_no_note(
	#[case] is_former: bool,
) {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(5);
		*fx.runtime.read.lock().unwrap() = Some(json!({"sent": true}));
		fx.runtime
			.model
			.reply(vec![call("notify", json!({"item": "receipt"}))], "");
		assert!(fx.run(outside, fx.space).await.is_err());

		after_takeovers(&fx, 1);
		if is_former {
			former_worker(&fx, outside, |_, _| ()).await;
		} else {
			fx.runtime.is_cut_off.store(true, Ordering::SeqCst);
			assert!(fx.run(outside, fx.space).await.is_err());
		}

		after_takeovers(&fx, 2);
		finish(&fx, outside).await;
		let first = &fx.runtime.invoked.lock().unwrap()[0];
		let reconciled = fx.runtime.reconciled.lock().unwrap();
		let last = reconciled.last().unwrap();
		assert_eq!(last.id, first.id);
		let expected = (!is_former).then_some(first.authority.generation);
		assert_eq!(last.started_in, expected);
	})
	.await
}
