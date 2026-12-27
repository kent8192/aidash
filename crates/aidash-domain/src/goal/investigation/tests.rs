use super::*;

fn restart(state: &Investigation) -> Investigation {
	serde_json::from_slice(&serde_json::to_vec(state).unwrap()).unwrap()
}
fn dispatch(s: &mut Investigation) -> Uuid {
	let id = Uuid::new_v4();
	s.reserve(
		id,
		EntityRef {
			id: "fixture".into(),
			version: "1".into(),
		},
	)
	.unwrap();
	id
}
#[test]
fn restart_and_explicit_extension_do_not_refill_consumption() {
	let mut state = Investigation::new(Uuid::new_v4(), "work".into(), Limits::default());
	for _ in 0..39 {
		let id = dispatch(&mut state);
		state
			.settle(id, Outcome::Failed, 100, Some(3), vec![])
			.unwrap();
	}
	let mut state = restart(&state);
	assert_eq!(state.remaining(), (1, 896100));
	let id = dispatch(&mut state);
	let mut uncertain = restart(&state);
	assert!(
		uncertain
			.reserve(Uuid::new_v4(), state.attempts[0].model.clone())
			.is_err()
	);
	assert!(
		uncertain
			.extension(Limits {
				dispatches: 45,
				active_seconds: 900
			})
			.is_none()
	);
	let mut last = state.clone();
	last.settle(id, Outcome::Verdict, 50, Some(4), vec![])
		.unwrap();
	assert_eq!(last.attempts.last().unwrap().outcome, Outcome::Verdict);
	state.settle(id, Outcome::Failed, 50, None, vec![]).unwrap();
	let ceiling = Limits {
		dispatches: 45,
		active_seconds: 900,
	};
	let request = Uuid::new_v4();
	state.pending = Some(Extension {
		request,
		increment: state.extension(ceiling).unwrap(),
	});
	let mut lowered = restart(&state);
	assert!(lowered.answer(
		request,
		true,
		Limits {
			dispatches: 44,
			..ceiling
		}
	));
	assert!(lowered.incomplete);
	let mut raised = restart(&state);
	assert!(raised.answer(
		request,
		true,
		Limits {
			dispatches: 50,
			..ceiling
		}
	));
	assert_eq!(raised.remaining().0, 5);
	assert!(last.extension(ceiling).is_none());
	let mut denied = restart(&state);
	assert!(denied.answer(request, false, ceiling));
	assert!(denied.incomplete);
	assert!(!state.answer(Uuid::new_v4(), true, ceiling));
	assert!(state.answer(request, true, ceiling));
	assert!(!state.answer(request, true, ceiling));
	assert_eq!(state.remaining(), (5, 896050));
	for _ in 0..5 {
		let id = dispatch(&mut state);
		state.settle(id, Outcome::Failed, 5, None, vec![]).unwrap();
	}
	assert!(state.exhausted());
	assert!(state.extension(ceiling).is_none());
}

#[test]
fn durable_results_advance_one_turn_and_never_enter_activity_reports() {
	let mut state = Investigation::new(Uuid::new_v4(), "work".into(), Limits::default());
	let id = dispatch(&mut state);
	state
		.settle(id, Outcome::NotSent, 10000, None, vec![])
		.unwrap();
	assert_eq!(state.remaining(), (40, 900000));
	let id = dispatch(&mut state);
	state
		.settle(
			id,
			Outcome::Tools,
			300,
			Some(37),
			(0..2)
				.map(|i| ToolCall {
					id: i.to_string(),
					name: "file_read".into(),
					arguments: json!({}),
				})
				.collect(),
		)
		.unwrap();
	let result = |ordinal| Observation {
		turn: 0,
		ordinal,
		source_run: None,
		target: None,
		operation: "file_read".into(),
		result: json!({"value":"synthetic-secret"}),
	};
	state.observe(result(0), 0).unwrap();
	let mut restored = restart(&state);
	assert_eq!(restored.next().unwrap().1.id, "1");
	assert!(restored.observe(result(0), 0).is_err());
	restored.observe(result(1), 0).unwrap();
	assert!(restored.observe(result(1), 0).is_err());
	assert_eq!(restored.turn, 1);
	assert_eq!(restored.remaining(), (39, 899700));
	assert!(!restored.report().to_string().contains("synthetic-secret"));
}

#[test]
fn duplicate_or_invalid_reads_cannot_bridge_a_gap() {
	let mut reads = retrieval::Retrieval::default();
	let mut call = ToolCall {
		id: "1".into(),
		name: "file_read".into(),
		arguments: json!({"drive":{"node":"fixture","path":"a","version":7},"expected_digest":"abc"}),
	};
	let read = |offset: u64, content: &str| json!({"file":{"path":"a","size":12,"added_in_version":5,"digest":"abc"},"version":7,"encoding":"utf8","content":content,"offset":offset,"bytes":content.len(),"next_offset":(offset+(content.len() as u64)<12).then_some(offset+content.len() as u64)});
	for r in [
		read(0, "界a"),
		read(0, "界a"),
		read(3, "abc"),
		read(9, "xyz"),
	] {
		call.arguments["offset"] = r["offset"].clone();
		reads.record(&call, &r)
	}
	// The request for the last three bytes cannot account for a gap before it.
	reads.record(&call, &read(6, "界"));
	call.arguments["offset"] = json!(6);
	for (k, v) in [
		("version", json!(8)),
		("bytes", json!(1)),
		("next_offset", json!(10)),
	] {
		let mut bad = read(6, "界");
		bad[k] = v;
		reads.record(&call, &bad);
	}
	let mut wrong = read(6, "界");
	wrong["file"]["digest"] = json!("changed");
	reads.record(&call, &wrong);
	for (k, v) in [
		("offset", json!("6")),
		("max_bytes", json!(-1)),
		("expected_digest", json!(false)),
	] {
		let mut invalid = call.clone();
		invalid.arguments[k] = v;
		reads.record(&invalid, &read(6, "界"));
	}
	let mut invalid = call.clone();
	invalid.arguments["drive"]["version"] = json!("7");
	reads.record(&invalid, &read(6, "界"));
	let ranges = reads.ranges();
	assert_eq!(ranges.len(), 1);
	assert_eq!(ranges[0]["retrieved_half_open"], json!([[0, 6], [9, 12]]));
	assert!(!ranges[0].to_string().contains("界"));
}

#[test]
fn scoped_limits_and_active_time_survive_an_interrupted_tool_turn() {
	let task = Uuid::new_v4();
	let root = Uuid::new_v4();
	let mut policy = Settings::default();
	let scoped = Limits {
		dispatches: 4,
		active_seconds: 2,
	};
	policy
		.queues
		.entry(root)
		.or_default()
		.insert("pages".into(), scoped);
	policy.validate().unwrap();
	assert_eq!(
		policy.limits(task, Some((root, "other"))),
		Limits::default()
	);
	assert_eq!(policy.limits(task, Some((root, "pages"))), scoped);
	let own = Limits {
		dispatches: 2,
		active_seconds: 1,
	};
	policy.tasks.insert(task, own);
	assert_eq!(policy.limits(task, Some((root, "pages"))), own);
	let mut s = Investigation::new(Uuid::new_v4(), "fixture".into(), own);
	let attempt = dispatch(&mut s);
	s.settle(
		attempt,
		Outcome::Tools,
		750,
		None,
		(0..2)
			.map(|i| ToolCall {
				id: i.to_string(),
				name: "rerun_tests".into(),
				arguments: json!({}),
			})
			.collect(),
	)
	.unwrap();
	let mut s = restart(&s);
	s.observe(
		Observation {
			turn: 0,
			ordinal: 0,
			source_run: Some(Uuid::new_v4()),
			operation: "rerun_tests".into(),
			target: None,
			result: json!({"exit_code":1}),
		},
		250,
	)
	.unwrap();
	assert_eq!(s.remaining(), (1, 0));
	assert!(s.next().is_none());
	assert_eq!(s.turn, 0);
	assert_eq!(s.calls.len(), 2);
	assert!(
		s.extension(Limits {
			dispatches: 2,
			..own
		})
		.is_none()
	);
	let increment = s.extension(scoped).unwrap();
	assert_eq!(
		increment,
		Limits {
			dispatches: 0,
			active_seconds: 1
		}
	);
	let request = Uuid::new_v4();
	s.pending = Some(Extension { request, increment });
	let mut denied = restart(&s);
	assert!(denied.answer(request, false, scoped));
	assert!(denied.incomplete && denied.next().is_none());
	let mut s = restart(&s);
	assert!(s.answer(request, true, scoped));
	assert_eq!(s.remaining(), (1, 1000));
	assert_eq!(s.observations.len(), 1);
	assert_eq!(s.next().unwrap().0, 1);
	let mut second = s.observations[0].clone();
	assert!(s.observe(second.clone(), 1).is_err());
	second.ordinal = 1;
	s.observe(second, 100).unwrap();
	assert_eq!(s.remaining(), (1, 900));
	assert_eq!(s.observations.len(), 2);
	assert!(s.calls.is_empty());
	assert_eq!(s.turn, 1);
	assert!(!s.answer(request, true, scoped));
}
