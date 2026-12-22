//! Offloaded Results: on arrival and in one batch toward ~70% of the window (ADR 0125).
use super::*;

const MARKER: &str = "aidash.context.offloaded-result/1";

fn tool_names(body: &Value) -> Vec<String> {
	body["tools"]
		.as_array()
		.map(|tools| {
			tools
				.iter()
				.filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
				.collect()
		})
		.unwrap_or_default()
}

#[rstest::rstest]
#[tokio::test]
async fn a_result_larger_than_its_window_share_is_offloaded_on_arrival(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: one result far above a quarter of the window, then a final answer.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.call("call-big", "plugin_0", json!({}), None);
	l.tool_result(large("arrival", 18_000));
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act: persist the result while the provider has only seen the first turn.
	let received = l
		.step_until(run.id, 16, |run| {
			tool_results(run).iter().any(|(id, _)| id == "call-big")
		})
		.await;
	assert_eq!(l.inferences().len(), 1);

	// The projection already holds the marker before fitting the next request.
	let (_, marker) = tool_results(&received)
		.into_iter()
		.find(|(id, _)| id == "call-big")
		.unwrap();
	assert_eq!(marker["contract"], MARKER, "{marker}");
	l.complete(run.id).await;

	// Assert: the provider saw the marker in the newest turn, never the bytes.
	assert_eq!(l.effects(), 1);
	let inferences = l.inferences();
	assert_eq!(inferences.len(), 2, "{inferences:?}");
	let after = wire_tool_results(&inferences[1]);
	let (_, delivered) = after.iter().find(|(id, _)| id == "call-big").unwrap();
	assert!(delivered.contains(MARKER), "{delivered}");
	assert!(delivered.len() < 1_000, "{delivered}");
	// The model receives the Journal fallback tools once material is offloaded.
	assert!(!tool_names(&inferences[0]).contains(&"journal_read".to_owned()));
	let offered = tool_names(&inferences[1]);
	assert!(
		offered.contains(&"journal_read".to_owned())
			&& offered.contains(&"journal_search".to_owned()),
		"{offered:?}"
	);
	// The projection keeps a marker naming the Journal entry that holds the original.
	let seq = marker["journal"]["from_seq"].as_i64().unwrap();
	assert_eq!(marker["journal"]["through_seq"].as_i64(), Some(seq));
	let journal = l.journal(run.id).await;
	let (_, original) = journal.iter().find(|(s, _)| *s == seq).unwrap();
	let original = original.to_string();
	assert!(
		original.contains(&"arrival ".repeat(1_000)),
		"the Journal keeps the full result"
	);
	assert!(!original.contains(MARKER));
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn results_that_together_overflow_are_offloaded_oldest_first_in_one_batch(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: each result fits its own share, but six of them exceed the window.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	for n in 0..6 {
		l.reply(json!({"role":"assistant","tool_calls":[{"id":format!("call-{n}"),"type":"function","function":{"name":"plugin_0","arguments":json!({"n":n}).to_string()}}]}), if n==4 {48000}else{1000});
		l.tool_result(large(&format!("result{n}"), 9_000));
	}
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act
	let done = l.complete(run.id).await;

	// Assert: no single result was offloaded on arrival; the first batch came only
	// once the request stopped fitting, and replaced the oldest results.
	assert_eq!(l.effects(), 6);
	let inferences = l.inferences();
	let offloaded = |body: &Value| -> Vec<String> {
		wire_tool_results(body)
			.into_iter()
			.filter(|(_, content)| content.contains(MARKER))
			.map(|(id, _)| id)
			.collect()
	};
	let first = inferences
		.iter()
		.position(|body| !offloaded(body).is_empty())
		.expect("a batch offloaded results before an inference");
	assert!(
		first >= 2,
		"small results were offloaded before the window filled"
	);
	let before = wire_tool_results(&inferences[first - 1]);
	assert!(before.iter().all(|(_, content)| !content.contains(MARKER)));
	let batch = offloaded(&inferences[first]);
	let expected: Vec<String> = (0..batch.len()).map(|n| format!("call-{n}")).collect();
	assert_eq!(batch, expected, "the batch takes the oldest results first");
	// The newest Model Turn's result is never offloaded.
	let results = wire_tool_results(&inferences[first]);
	let (newest, content) = results.last().unwrap();
	assert!(!batch.contains(newest));
	assert!(!content.contains(MARKER));
	// Check the actual reduction on the wire.
	assert!(inferences[first].to_string().len() < inferences[first - 1].to_string().len());
	assert!(
		l.usage(run.id)
			.await
			.iter()
			.all(|row| row.estimated_tokens.is_none())
	);
	// One batch event per offloading step, and every original stays in the Journal.
	let events = l.events(run.id).await;
	assert!(events.iter().any(|kind| kind == "context.offloaded"));
	let journal = l.journal(run.id).await;
	for n in 0..6 {
		let label = format!("result{n} ").repeat(100);
		assert!(
			journal
				.iter()
				.any(|(_, event)| event.to_string().contains(&label)),
			"result{n} is missing from the Journal"
		);
	}
	assert!(
		tool_results(&done)
			.iter()
			.any(|(_, result)| result["contract"] == MARKER)
	);
	l.close().await;
}
