use super::*;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::topology::journal::{AppliedTopology, Change};
use serde_json::json;
use std::{
	sync::Arc,
	time::{Duration, Instant},
};

tokio::task_local! {
	pub(super) static LONGEST_INSERT: std::cell::Cell<Duration>;
}

/// Each attempt owns exactly the transaction it commits. A caller can redeliver
/// the same command after the five-attempt budget has been exhausted.
async fn submit(
	pool: &crate::database::native::Pool,
	scope: &TenancyScope,
	stream: &Stream,
	key: &str,
	change: &Change,
) -> Result<(Append, Duration)> {
	let mut longest = Duration::ZERO;
	for attempt in 1..=5 {
		let mut tx = pool.begin(scope).await?;
		let head: Option<i64> = crate::database::native::query_scalar(
			&Query::select()
				.column("sequence")
				.from("subnode_journal_events")
				.and_where(Expr::col("subnode").eq(Expr::value(stream.subnode)))
				.order_by(Alias::new("sequence"), reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let command = Command {
			expected_sequence: head.unwrap_or(0) as u64,
			sender_task: None,
			trace_id: stream.card,
			cause: None,
			at: chrono::Utc::now(),
			dedup_key: key.to_owned(),
			change: change.clone(),
		};
		let start = Instant::now();
		match stream.append(&mut *tx, command, None).await {
			Ok(result) => {
				tx.commit().await?;
				return Ok((result, longest.max(start.elapsed())));
			}
			Err(error) if batch::conflicted(&error) && attempt < 5 => {
				tx.rollback().await?;
				longest = longest.max(start.elapsed());
			}
			Err(error) => {
				tx.rollback().await?;
				return Err(error);
			}
		}
	}
	unreachable!()
}

fn queue_topology() -> Change {
	let doc = serde_json::from_value(json!({
		"participants":[
			{"id":"feeder","agent":"worker@1.0.0","why":"Supply items"},
			{"id":"worker","agent":"worker@1.0.0","why":"Process items"},
			{"id":"collector","agent":"worker@1.0.0","why":"Collect results"}
		],
		"load_balancing":[{
			"queue":"items","members":["worker"],
			"source":{"items":[{"item_id":"first","instruction":"Process"}]},
			"completion_criteria":"Processed","why":"Process items concurrently"
		}],
		"threads":[
			{"id":"input","participants":["feeder","worker"],"writers":["feeder"],
			 "ask":[],"pass":[["feeder","worker"]],"why":"Submit items"},
			{"id":"output","participants":["worker","collector"],"writers":["worker"],
			 "ask":[],"pass":[["worker","collector"]],"why":"Return results"}
		],
		"entry_points":["feeder","worker"],"exit_points":["collector"],
		"why_entry_exit":"Process supplied and initial items, then collect the results"
	}))
	.unwrap();
	Change::TopologyApplied(Box::new(AppliedTopology {
		document: doc,
		conductor: Uuid::new_v4(),
		links: Default::default(),
		bindings: Default::default(),
		limits: Default::default(),
	}))
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_subnode_appends_rebuild_search_rows(#[future] database: DatabaseFixture) {
	let database = database.await;
	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Journal")
		.await
		.unwrap();
	let pool = crate::database::native::Pool::from(
		crate::database::runtime::connect(&database.url, 16)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	let stream = Stream {
		tenant: "acme".into(),
		node: aidash_domain::nodes::NodeName::derived("acme").to_string(),
		subnode: thread.id,
		card: thread.id,
	};
	let topology = queue_topology();
	let (Append::Written(applied, _, _), _) = submit(&pool, &scope, &stream, "apply", &topology)
		.await
		.unwrap()
	else {
		panic!("unexpected topology replay");
	};
	assert!(
		matches!(applied.change, Change::TopologyApplied(_)),
		"{:?}",
		applied.change
	);
	let barrier = Arc::new(tokio::sync::Barrier::new(16));
	let mut writers = tokio::task::JoinSet::new();
	for writer in 0..16 {
		let (pool, scope, stream, barrier) =
			(pool.clone(), scope.clone(), stream.clone(), barrier.clone());
		writers.spawn(
			LONGEST_INSERT.scope(std::cell::Cell::default(), async move {
				barrier.wait().await;
				let mut max = Duration::ZERO;
				for n in 0..50 {
					let key = format!("item-{writer}-{n}");
					let change = Change::Enqueued {
						queue: "items".into(),
						wave: Some(key.clone()),
						waiter: None,
						items: vec![
							serde_json::from_value(
								json!({"item_id":key,"instruction":"Process item"}),
							)
							.unwrap(),
						],
					};
					loop {
						match submit(&pool, &scope, &stream, &key, &change).await {
							Ok((Append::Written(event, _, _), elapsed)) => {
								assert!(
									matches!(event.change, Change::Enqueued { .. }),
									"{key}: {:?}",
									event.change
								);
								max = max.max(elapsed);
								break;
							}
							Err(e) if batch::conflicted(&e) => tokio::task::yield_now().await,
							_ => panic!("append {key} failed or replayed unexpectedly"),
						}
					}
				}
				(max, LONGEST_INSERT.with(|v| v.get()))
			}),
		);
	}
	let mut longest = Duration::ZERO;
	let mut longest_insert = Duration::ZERO;
	while let Some(done) = writers.join_next().await {
		let (append, insert) = done.unwrap();
		longest = longest.max(append);
		longest_insert = longest_insert.max(insert);
	}
	println!(
		"16 writers x 50 appends: longest single INSERT wait {longest_insert:?} (client elapsed), longest observed append through commit (includes folding and lock wait) {longest:?}"
	);
	assert!(
		matches!(submit(&pool,&scope,&stream,"apply",&topology).await.unwrap().0,Append::Replay(e) if e.sequence==1)
	);
	let mut tx = pool.begin(&scope).await.unwrap();
	let events = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
	let state = journal::fold(&events).unwrap();
	assert_eq!(
		(events.len(), state.sequence, state.seen.len()),
		(801, 801, 801)
	);
	let items = JournalItem::objects()
		.filter(JournalItem::field_subnode().eq(stream.subnode))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(items.len(), 800);
	for row in items {
		assert_eq!(
			row.record.0,
			serde_json::to_value(&state.queues[&row.queue].state.items[&row.item]).unwrap()
		);
		assert_eq!(row.status, "pending");
	}
	compare_projections(&mut *tx, &stream).await;
	tx.commit().await.unwrap();
	let stop = Change::Stopped {
		scope: journal::Stop::Item {
			queue: "items".into(),
			item: "item-0-0".into(),
		},
		reason: "Withdrawn".into(),
	};
	assert!(
		matches!(submit(&pool,&scope,&stream,"stop-item",&stop).await.unwrap().0,Append::Written(e,_,_) if matches!(e.change,Change::Stopped{..}))
	);
	let mut tx = pool.begin(&scope).await.unwrap();
	compare_projections(&mut *tx, &stream).await;
	tx.commit().await.unwrap();
}

async fn compare_projections(tx: &mut dyn TransactionExecutor, stream: &Stream) {
	let events = stream.decode(stream.rows(tx).await.unwrap()).unwrap();
	let state = journal::fold(&events).unwrap();
	let applied = state.topology.as_ref().unwrap();
	let rows = JournalParticipant::objects()
		.filter(JournalParticipant::field_subnode().eq(stream.subnode))
		.all_with_executor(tx)
		.await
		.unwrap();
	assert_eq!(rows.len(), applied.document.participants.len());
	for p in &applied.document.participants {
		let id = p.id();
		let row = rows.iter().find(|row| row.participant == id).unwrap();
		assert_eq!(
			(&row.tenant, &row.node, row.card),
			(&stream.tenant, &stream.node, stream.card)
		);
		assert_eq!(row.member_task, state.members.get(id).map(|m| m.task));
		assert_eq!(
			row.record.0,
			json!({"participant":p, "member":state.members.get(id), "binding":applied.bindings.get(id), "inactive":state.inactive_participants.contains(id)})
		);
	}
	let rows = JournalItem::objects()
		.filter(JournalItem::field_subnode().eq(stream.subnode))
		.all_with_executor(tx)
		.await
		.unwrap();
	assert_eq!(
		rows.len(),
		state
			.queues
			.values()
			.map(|q| q.state.items.len())
			.sum::<usize>()
			+ state.pending_nodes.len()
	);
	for row in rows {
		if row.queue.is_empty() {
			assert_eq!(row.status, "pending");
			assert_eq!(row.record.0, json!(state.pending_nodes[&row.item]));
			assert_eq!((row.participant, row.child_task), (None, None));
			continue;
		}
		let item = &state.queues[&row.queue].state.items[&row.item];
		assert_eq!(
			(&row.tenant, &row.node, row.card),
			(&stream.tenant, &stream.node, stream.card)
		);
		assert_eq!(row.child_task, item.child_task_id);
		assert_eq!(row.participant.as_ref(), Some(&item.entry));
		assert_eq!(row.record.0, json!(item));
		assert_eq!(json!(row.status), json!(item.status));
	}
}

#[rstest::rstest]
#[tokio::test]
async fn scripted_subnode_appends_rebuild_each_projection(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::topology::journal::{HoldReason, LiftBy, Refusal, Route, Stop};
	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let pool = database.pool().await;
	let card = Uuid::new_v4();
	let names = ["lead", "worker", "reviewer"];
	for stop in [Stop::Parent, Stop::Subnode] {
		let thread = store
			.create_thread(&scope, "alice", "Scripted journal")
			.await
			.unwrap();
		let stream = Stream {
			tenant: "acme".into(),
			node: aidash_domain::nodes::NodeName::derived("acme").to_string(),
			subnode: thread.id,
			card,
		};
		let tasks: BTreeMap<_, _> = names.into_iter().map(|id| (id, Uuid::new_v4())).collect();
		let topology = |star: bool| {
			let links:Vec<_>=(1..3).map(|i|{
				let a=if star {names[0]} else {names[i-1]}; let b=names[i];
				let mut link=json!({"id":format!("to-{b}"),"participants":[a,b],"writers":[a,b],"ask":[],"pass":[],"why":"Review"});
				link[if star {"ask"} else {"pass"}]=json!([[a,b]]); link
			}).collect();
			let document=serde_json::from_value(json!({"participants":names.map(|id|json!({"id":id,"agent":"worker@1.0.0","why":"Review"})), "threads":links,"entry_points":["lead"],"exit_points":[if star {"lead"} else {"reviewer"}],"why_entry_exit":"Review"})).unwrap();
			Change::TopologyApplied(Box::new(AppliedTopology {
				document,
				conductor: card,
				links: Default::default(),
				limits: Default::default(),
				bindings: Default::default(),
			}))
		};
		let mut script = vec![(None, topology(true))];
		script.extend(names.map(|id| {
			(
				None,
				Change::ParticipantJoined {
					participant: id.into(),
					task: tasks[id],
				},
			)
		}));
		let cost = |participant: &str, nanocredits| {
			(
				None,
				Change::CostRecorded {
					participant: participant.into(),
					nanocredits,
				},
			)
		};
		script.extend([
			cost("lead", 100),
			cost("worker", 10),
			cost("lead", 1),
			cost("reviewer", 10),
			cost("lead", 2),
			(
				Some("lead"),
				Change::SendHoldLifted {
					hold: 8,
					by: LiftBy::Agent,
				},
			),
			(
				None,
				Change::SendHoldLifted {
					hold: 8,
					by: LiftBy::Person {
						subject: "alice".into(),
					},
				},
			),
		]);
		let repeated = || {
			Change::Routed(Route::PlanProposed {
				from: "lead".into(),
				proposal: Uuid::new_v4(),
				reason: "Review the same proposal".into(),
				request_id: None,
			})
		};
		let repeated_hold = script.len() as u64 + 3;
		script.extend((0..4).map(|_| (Some("lead"), repeated())));
		script.push((
			None,
			Change::SendHoldLifted {
				hold: repeated_hold,
				by: LiftBy::Person {
					subject: "alice".into(),
				},
			},
		));
		script.push((Some("lead"), repeated()));
		let handoff = || {
			Change::Routed(Route::HandedOff {
				text: "Review".into(),
			})
		};
		let ask = |thread: &str| {
			Change::Routed(Route::Asked {
				request_id: None,
				from: "lead".into(),
				thread: thread.into(),
				to: "worker".into(),
				text: "Check".into(),
			})
		};
		let answer = |id: &str| {
			Change::Routed(Route::Answered {
				request_id: None,
				from: id.into(),
				node_task: None,
				text: "Done".into(),
			})
		};
		let pass = |id: &str| {
			Change::Routed(Route::Passed {
				choice: None,
				max_rounds: 5,
				from: id.into(),
				text: "Review".into(),
			})
		};
		script.extend([
			(
				None,
				Change::Routed(Route::PersonNote {
					from: None,
					message: Uuid::new_v4(),
					thread: "to-worker".into(),
					named: vec![],
					text: "Update the review".into(),
				}),
			),
			(
				Some("lead"),
				Change::Routed(Route::PlanProposed {
					from: "lead".into(),
					proposal: Uuid::new_v4(),
					reason: "Review the plan".into(),
					request_id: None,
				}),
			),
			(None, handoff()),
			(Some("lead"), ask("absent")),
			(Some("lead"), ask("to-worker")),
			(
				None,
				Change::Woken {
					participant: "worker".into(),
					pending: None,
					receives_node_inputs: false,
				},
			),
			(Some("worker"), answer("worker")),
			(Some("lead"), answer("lead")),
			(None, topology(false)),
			(None, handoff()),
			(Some("lead"), pass("lead")),
			(Some("worker"), pass("worker")),
			(Some("reviewer"), answer("reviewer")),
			(
				None,
				Change::Stopped {
					scope: Stop::Participant("worker".into()),
					reason: "Stop".into(),
				},
			),
			(
				None,
				Change::Stopped {
					scope: stop,
					reason: "Stop".into(),
				},
			),
		]);
		for (i, (actor, change)) in script.into_iter().enumerate() {
			let sequence = i as u64 + 1;
			let refused = match &change {
				Change::Routed(Route::Asked { thread, .. }) if thread == "absent" => {
					Some(Refusal::Unlinked)
				}
				Change::SendHoldLifted {
					by: LiftBy::Agent, ..
				} => Some(Refusal::PersonRequired),
				_ if sequence == repeated_hold + 1 => Some(Refusal::SendHeld),
				_ => None,
			};
			let mut tx = pool.begin(&scope).await.unwrap();
			batch::scope(async {
				batch::begin(&mut *tx).await.unwrap();
				let command = |key: String| Command {
					sender_task: actor.map(|id| tasks[id]),
					expected_sequence: i as u64,
					cause: (i > 0).then_some(i as u64),
					dedup_key: key,
					trace_id: card,
					at: chrono::Utc::now(),
					change: change.clone(),
				};
				if i == 0 {
					tx.savepoint("discard_proposal").await.unwrap();
					stream
						.append(&mut *tx, command("discard".into()), None)
						.await
						.unwrap();
					assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), 1);
					let ids = BTreeSet::from([stream.subnode, Uuid::new_v4()]);
					let batch = Stream::rows_for(&mut *tx, &stream.tenant, &ids)
						.await
						.unwrap();
					assert_eq!(batch.len(), 1);
					assert_eq!(batch[&stream.subnode][0].dedup_key, "discard");
					tx.rollback_to_savepoint("discard_proposal").await.unwrap();
					assert!(
						Stream::rows_for(&mut *tx, &stream.tenant, &ids)
							.await
							.unwrap()
							.is_empty()
					);
					tx.release_savepoint("discard_proposal").await.unwrap();
					assert!(stream.rows(&mut *tx).await.unwrap().is_empty());
				}
				let Append::Written(event, notices, _) = stream
					.append(&mut *tx, command(format!("step-{i}")), None)
					.await
					.unwrap()
				else {
					panic!("unexpected replay")
				};
				if let Change::CostRecorded { nanocredits, .. } = &event.change {
					if sequence == 8 {
						assert_eq!(*nanocredits, 10);
						let hold = event
							.send_hold
							.as_ref()
							.expect("third spending Participant enables Hold");
						assert_eq!(
							hold.reason,
							HoldReason::BudgetBurn {
								spend: 101,
								median_low: 10,
								median_high: 10,
								spending_participants: 3,
							}
						);
						assert_eq!(notices.len(), 1);
						assert!(notices[0].recipient.is_none());
					} else {
						assert!(event.send_hold.is_none());
						assert!(notices.is_empty());
					}
				}
				if sequence == repeated_hold {
					assert!(matches!(
						event.send_hold.as_ref().map(|hold| &hold.reason),
						Some(HoldReason::IdenticalSends { count: 3, .. })
					));
					assert_eq!(notices.len(), 2, "the third send and the Conductor notice");
				}
				if sequence == repeated_hold + 3 {
					assert!(event.send_hold.is_none(), "the lift resets the count");
				}
				if let Some(refusal) = refused {
					assert!(matches!(event.change, Change::Refused(reason) if reason == refusal));
					assert!(notices.is_empty());
				} else {
					assert!(
						!matches!(event.change, Change::Refused(_)),
						"step {i}: {:?}",
						event.change
					);
				}
				assert_eq!(stream.committed(&mut *tx).await.unwrap().len(), i);
				if i == 0 {
					// Rolling the projection back must recover the proposal that
					// was already pending at the savepoint, even after a flush.
					tx.savepoint("before_flush").await.unwrap();
					batch::flush(&mut *tx).await.unwrap();
					assert_eq!(stream.committed(&mut *tx).await.unwrap().len(), 1);
					tx.rollback_to_savepoint("before_flush").await.unwrap();
					assert!(stream.committed(&mut *tx).await.unwrap().is_empty());
					assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), 1);
					tx.release_savepoint("before_flush").await.unwrap();
				}
				batch::flush(&mut *tx).await.unwrap();
				tx.commit().await.unwrap();
			})
			.await;
			let mut tx = pool.begin(&scope).await.unwrap();
			compare_projections(&mut *tx, &stream).await;
			tx.commit().await.unwrap();
		}
	}

	// A Node notice must remain discoverable after its wave has left
	// the pending/running scan. Closing the queues must retire the row.
	let stream = Stream {
		tenant: "acme".into(),
		node: aidash_domain::nodes::NodeName::derived("acme").to_string(),
		subnode: store
			.create_thread(&scope, "alice", "Dispatch journal")
			.await
			.unwrap()
			.id,
		card,
	};
	let target =
		aidash_domain::nodes::NodeAddress::parse("aidash://peer/brave-otter-k3m9q2xa").unwrap();
	let document = serde_json::from_value(json!({
		"participants":[{"id":"remote","node":target,"why":"Review"}],
		"threads":[],"entry_points":["remote"],"exit_points":["remote"],"why_entry_exit":"Review"
	}))
	.unwrap();
	for (i, change) in [
		Change::TopologyApplied(Box::new(AppliedTopology {
			document,
			conductor: card,
			links: Default::default(),
			limits: Default::default(),
			bindings: Default::default(),
		})),
		Change::Routed(Route::HandedOff {
			text: "Review".into(),
		}),
		Change::NodeDelivery {
			key: "review".into(),
			delivery: Some(Box::new(journal::PendingNode::Notice {
				seat: "remote".into(),
				target,
				content: "Review".into(),
			})),
		},
		Change::QueuesClosed {
			reason: "Closed".into(),
		},
	]
	.into_iter()
	.enumerate()
	{
		let (append, _) = submit(&pool, &scope, &stream, &format!("delivery-{i}"), &change)
			.await
			.unwrap();
		assert!(
			matches!(append, Append::Written(event, _, _) if !matches!(event.change, Change::Refused(_)))
		);
		let mut tx = pool.begin(&scope).await.unwrap();
		compare_projections(&mut *tx, &stream).await;
		tx.commit().await.unwrap();
	}
}

/// Insert exported rows without going through a command writer. The saved
/// envelope, including its trace and deduplication key, goes through JSONB.
async fn import_changes(
	tx: &mut dyn TransactionExecutor,
	stream: &Stream,
	changes: impl IntoIterator<Item = Value>,
) {
	let mut sequence = stream.committed(tx).await.unwrap().last().unwrap().sequence;
	for change in changes {
		sequence += 1;
		let dedup_key = format!("import-{sequence}");
		let event = json!({
			"sequence":sequence,"cause":sequence-1,"trace_id":stream.card,
			"dedup_key":dedup_key,"at":"2026-12-15T00:00:00Z","change":change
		});
		JournalEvent::objects()
			.insert_with_executor(
				tx,
				&JournalEvent {
					tenant: stream.tenant.clone(),
					node: stream.node.clone(),
					card: stream.card,
					subnode: stream.subnode,
					management_subnode: None,
					sequence,
					dedup_key,
					event: Json(event),
				},
			)
			.await
			.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn stopping_a_queue_increments_revisions_of_active_item_tasks(
	#[future(awt)] database: DatabaseFixture,
) {
	use crate::apps::identity::services::execution::conductor::journal::read;
	use crate::apps::workspaces::repositories::goals;
	use aidash_domain::TaskStatus;

	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let pool = database.pool().await;
	let new_task = |title: &str| crate::domain::NewTask {
		task_model: None,
		title: title.into(),
		description: title.into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	for status in [TaskStatus::Open, TaskStatus::Claimed, TaskStatus::Running] {
		let thread = store
			.create_thread(&scope, "alice", "Stop queue")
			.await
			.unwrap();
		let item = store
			.create_task(&scope, thread.id, &new_task("item"), "alice", None)
			.await
			.unwrap();
		let unrelated = store
			.create_task(&scope, thread.id, &new_task("unrelated"), "alice", None)
			.await
			.unwrap();
		let stream = Stream {
			tenant: "acme".into(),
			node: thread.node.to_string(),
			card: thread.id,
			subnode: thread.id,
		};
		let (receipt, _) = submit(&pool, &scope, &stream, "apply", &queue_topology())
			.await
			.unwrap();
		assert!(
			matches!(receipt, Append::Written(event, _, _) if matches!(event.change, Change::TopologyApplied(_)))
		);
		let mut tx = pool.begin(&scope).await.unwrap();
		// Seed each active state without starting an unrelated worker Run.
		if status != TaskStatus::Open {
			crate::database::native::query(
				&Query::update()
					.table("tasks")
					.value("status", status.as_str())
					.value("owner", "alice")
					.and_where(Expr::col("id").eq(Expr::value(item.id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
		let before = goals::task(&mut *tx, item.id, false).await.unwrap();
		assert_eq!(before.status, status);
		let mut saved = read(&mut *tx, thread.id).await.unwrap().unwrap();
		let stop = Change::QueuesClosed {
			reason: "stop".into(),
		};
		for (key, change) in [
			(
				"enqueue",
				Change::Enqueued {
					queue: "items".into(),
					waiter: None,
					wave: None,
					items: vec![
						serde_json::from_value(json!({"item_id":"p1","instruction":"Read"}))
							.unwrap(),
					],
				},
			),
			(
				"dispatch",
				Change::ItemDispatched {
					queue: "items".into(),
					item: "p1".into(),
					task: item.id,
					budget_refused: false,
				},
			),
			("stop", stop.clone()),
			("stop", stop),
		] {
			saved
				.change_in(&store, &mut *tx, change, key.into())
				.await
				.unwrap();
		}
		compare_projections(&mut *tx, &stream).await;
		assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), 4);
		tx.commit().await.unwrap();
		let cancelled = store.task(&scope, item.id).await.unwrap();
		assert_eq!(cancelled.status, TaskStatus::Cancelled, "{status:?}");
		assert_eq!(cancelled.revision, before.revision + 1, "{status:?}");
		let other = store.task(&scope, unrelated.id).await.unwrap();
		assert_eq!(
			(other.status, other.revision),
			(unrelated.status, unrelated.revision)
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn conductor_replays_mixed_journal_read_only_and_fences_legacy_writes(
	#[future(awt)] database: DatabaseFixture,
) {
	use crate::apps::identity::services::execution::conductor::journal::read;
	use aidash_application::tenancy::DeploymentScopeReason;

	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let pool = database.pool().await;
	let thread = store
		.create_thread(&scope, "alice", "Journal upgrade")
		.await
		.unwrap();
	let stream = Stream {
		tenant: "acme".into(),
		node: aidash_domain::nodes::NodeName::derived("acme").to_string(),
		card: thread.id,
		subnode: thread.id,
	};
	let first = Uuid::new_v4();
	let second = Uuid::new_v4();
	let enqueue = Change::Enqueued {
		queue: "items".into(),
		waiter: None,
		wave: Some("pages".into()),
		items: ["p1", "p2"]
			.into_iter()
			.map(|id| serde_json::from_value(json!({"item_id":id,"instruction":"Read"})).unwrap())
			.collect(),
	};
	let batch = Change::Taken {
		queue: "items".into(),
		budget_refused: false,
		tasks: BTreeMap::from([("p1".into(), first), ("p2".into(), second)]),
	};
	for (key, change) in [
		("apply", queue_topology()),
		("enqueue", enqueue),
		("take", batch.clone()),
	] {
		let (Append::Written(event, _, _), _) =
			submit(&pool, &scope, &stream, key, &change).await.unwrap()
		else {
			panic!("expected a new receipt for {key}");
		};
		assert!(!matches!(event.change, Change::Refused(_)));
	}

	// Capture a legacy item delta with a complete execution. The later
	// progress-only record must not replace its phase or erase its binding.
	let mut tx = pool.begin(&scope).await.unwrap();
	let original = read(&mut *tx, thread.id).await.unwrap().unwrap();
	let queue = &original.runtime.queues["items"];
	let mut state = json!(queue.state);
	state["items"] = json!({});
	let original_summary = queue.summary();
	assert_eq!(original_summary.running, 2);
	let worker = Uuid::new_v4();
	let run = Uuid::new_v4();
	let legacy = json!({"items_advanced":{
		"revision":1,"work":null,"draining":null,"queues":{"items":{
			"state":state,"capacity_waiting":false,"settled_trees":[],
			"wave_waiters":queue.wave_waiters,"last_evaluated_at":queue.last_evaluated_at,
			"executions":{"p1":{
				"item_id":"p1","revision":1,"phase":"running","entries":["worker"],
				"participants":{"worker":{
					"name":"worker","kind":"agent","task":worker,"run":run,"status":"working","attempts":1
				}}
			}}
		}}
	}});
	let stale: Change = serde_json::from_value(legacy.clone()).unwrap();
	import_changes(&mut *tx, &stream, [legacy]).await;
	tx.commit().await.unwrap();

	// A full snapshot belongs only in history, even before this stream's
	// first lifecycle event. The original receipt must still be readable.
	assert!(matches!(
		submit(&pool, &scope, &stream, "import-4", &stale).await.unwrap().0,
		Append::Replay(event) if event.sequence == 4
	));
	assert!(matches!(
		submit(&pool, &scope, &stream, "legacy-before-upgrade", &stale).await,
		Err(Error::Conflict(reason)) if reason.contains("replay-only")
	));
	let read_scope = TenancyScope::Deployment(DeploymentScopeReason::WorkQueueEvaluation);
	assert!(read_scope.read_only());
	let mut tx = pool.begin(&read_scope).await.unwrap();
	assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), 4);
	let before = read(&mut *tx, thread.id).await.unwrap().unwrap();
	let mut expected = before.runtime.queues["items"].summary();
	assert_eq!(expected.items[0].participants[0].task_id, Some(worker));
	assert_eq!(expected.items[0].wait_reason, None);
	expected.items[0].wait_reason = Some("Waiting to deliver result to recipient".into());
	tx.commit().await.unwrap();

	let mut tx = pool.begin(&scope).await.unwrap();
	import_changes(&mut *tx, &stream, [
		json!({"item_phase_changed":{"queue":"items","item":"p1","attempt":1,"phase":"waiting_for_correction"}}),
		json!({"items_advanced":{
			"revision":1,"work":null,"draining":null,"queues":{"items":{
				"wave_waiters":queue.wave_waiters,"last_evaluated_at":queue.last_evaluated_at,"settled_trees":[],
				"executions":{"p1":{
					"item_id":"p1","revision":1,"entries":["worker"],
					"pending_notices":[{"recipient":"worker","messages":["Correct p1"]}]
				}}
			}}
		}}),
	]).await;
	tx.commit().await.unwrap();
	let resume = Change::Readmitted {
		queue: "items".into(),
		item: "p1".into(),
		attempt: 1,
		task: first,
	};
	let (Append::Written(resumed, notices, effects), _) =
		submit(&pool, &scope, &stream, "resume", &resume)
			.await
			.unwrap()
	else {
		panic!("missing readmission receipt");
	};
	assert!(matches!(resumed.change, Change::Readmitted { .. }));
	assert_eq!(resumed.sequence, 7);
	assert!(notices.is_empty() && effects.is_empty());

	// The correction released and reclaimed one slot. Both item search
	// rows from Taken must agree with the new reader without a rewrite.
	for _ in 0..2 {
		let mut tx = pool.begin(&read_scope).await.unwrap();
		let restored = read(&mut *tx, thread.id).await.unwrap().unwrap();
		let reloaded = &restored.runtime.queues["items"];
		assert_eq!(reloaded.summary(), expected);
		assert_eq!(
			reloaded.executions["p1"].participants["worker"].run,
			Some(run)
		);
		assert_eq!(
			reloaded.executions["p1"].pending_notices[0].messages,
			["Correct p1"]
		);
		compare_projections(&mut *tx, &stream).await;
		tx.commit().await.unwrap();
	}
	let (receipt, _) = submit(&pool, &scope, &stream, "take", &batch)
		.await
		.unwrap();
	assert!(matches!(receipt, Append::Replay(event) if event.sequence == 3));
	// A duplicate historical command returns its original receipt. A new
	// command with the same legacy snapshot cannot overwrite live bindings.
	assert!(matches!(
		submit(&pool, &scope, &stream, "import-4", &stale).await.unwrap().0,
		Append::Replay(event) if event.sequence == 4
	));
	assert!(matches!(
		submit(&pool, &scope, &stream, "stale", &stale).await,
		Err(Error::Conflict(reason)) if reason.contains("replay-only")
	));
	let stop = Change::Stopped {
		scope: journal::Stop::Parent,
		reason: "stop".into(),
	};
	let (Append::Written(stopped, _, effects), _) =
		submit(&pool, &scope, &stream, "stop", &stop).await.unwrap()
	else {
		panic!("missing stop receipt");
	};
	assert!(matches!(stopped.change, Change::Stopped { .. }));
	assert_eq!(stopped.sequence, 8, "a stale write must leave no receipt");
	assert_eq!(effects.len(), 4);
	for effect in [
		Effect::CancelItemTask { task: first },
		Effect::CancelItemTask { task: second },
		Effect::CancelParticipantTask { task: worker },
		Effect::CancelRun { run },
	] {
		assert!(effects.contains(&effect), "missing {effect:?}");
	}
	assert!(matches!(
		submit(&pool, &scope, &stream, "stop", &stop).await.unwrap().0,
		Append::Replay(event) if event.sequence == 8
	));
	let mut tx = pool.begin(&read_scope).await.unwrap();
	let waiting =
		journal::fold(&stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap()).unwrap();
	assert!(!waiting.finished());
	assert!(waiting.has_unconfirmed_run_end(run));
	compare_projections(&mut *tx, &stream).await;
	tx.commit().await.unwrap();

	let ended = Change::RunEnded {
		run,
		task: worker,
		phase: aidash_domain::RunPhase::Cancelled,
	};
	assert!(matches!(
		submit(&pool, &scope, &stream, "ended", &ended).await.unwrap().0,
		Append::Written(event, _, effects) if matches!(event.change, Change::RunEnded { .. }) && effects.is_empty()
	));
	let mut tx = pool.begin(&read_scope).await.unwrap();
	let stopped = read(&mut *tx, thread.id).await.unwrap().unwrap();
	let summary = stopped.runtime.queues["items"].summary();
	assert_eq!((summary.running, summary.cancelled), (0, 2));
	assert_eq!(summary.items[0].participants[0].status, "cancelled");
	let rows = stream.committed(&mut *tx).await.unwrap();
	assert_eq!(rows.len(), 9);
	let replay = journal::fold(&stream.decode(rows).unwrap()).unwrap();
	assert!(replay.finished() && replay.is_stop_settled());
	compare_projections(&mut *tx, &stream).await;
	tx.commit().await.unwrap();

	let mut tx = pool.begin(&scope).await.unwrap();
	import_changes(
		&mut *tx,
		&stream,
		[json!({"future_dispatch":{"item":"p3"}})],
	)
	.await;
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&read_scope).await.unwrap();
	assert!(matches!(
		read(&mut *tx, thread.id).await,
		Err(Error::Json(_))
	));
	assert_eq!(stream.committed(&mut *tx).await.unwrap().len(), 10);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn failed_item_notification_is_recoverable_without_readmitting_the_task(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::topology::{
		journal::{ItemExecutionProgress, ItemProgress, QueueDeltas, QueueProgress},
		work_queue::execution::PendingItemNotice,
	};
	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let pool = database.pool().await;
	let card = store
		.create_thread(&scope, "alice", "Deferred collector notice")
		.await
		.unwrap();
	let stream = Stream {
		tenant: "acme".into(),
		node: card.node.to_string(),
		card: card.id,
		subnode: card.id,
	};
	let task = Uuid::new_v4();
	for (key, change) in [
		("apply", queue_topology()),
		(
			"enqueue",
			Change::Enqueued {
				queue: "items".into(),
				waiter: None,
				wave: Some("pages".into()),
				items: vec![
					serde_json::from_value(json!({"item_id":"p1","instruction":"Read"})).unwrap(),
				],
			},
		),
		(
			"dispatch",
			Change::ItemDispatched {
				queue: "items".into(),
				item: "p1".into(),
				task,
				budget_refused: false,
			},
		),
		(
			"running",
			Change::ItemPhaseChanged {
				queue: "items".into(),
				item: "p1".into(),
				attempt: 1,
				phase: aidash_domain::topology::work_queue::execution::ItemPhase::Running,
			},
		),
		(
			"settle",
			Change::Settled {
				queue: "items".into(),
				item: "p1".into(),
				task,
				outcome: journal::Outcome::Failed("Unreadable".into()),
			},
		),
	] {
		let (Append::Written(event, _, _), _) =
			submit(&pool, &scope, &stream, key, &change).await.unwrap()
		else {
			panic!("missing {key}");
		};
		assert!(!matches!(event.change, Change::Refused(_)), "{event:?}");
	}
	for (key, pending, expected) in [
		("defer", true, "delivery_check"),
		("delivered", false, "failed"),
	] {
		let mut tx = pool.begin(&scope).await.unwrap();
		let events = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
		let state = journal::fold(&events).unwrap();
		let queue = &state.queues["items"];
		let mut item = ItemExecutionProgress::from_execution(&queue.executions["p1"]);
		assert_eq!(item.pending_notices.is_empty(), pending);
		item.pending_notices = if pending {
			vec![PendingItemNotice {
				recipient: Some("collector".into()),
				messages: vec!["Unreadable".into()],
			}]
		} else {
			Vec::new()
		};
		let change = Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: state.revision,
			work: None,
			draining: None,
			queues: QueueDeltas::Progress(BTreeMap::from([(
				"items".into(),
				QueueProgress {
					executions: BTreeMap::from([("p1".into(), item)]),
					wave_waiters: queue.wave_waiters.clone(),
					waiter: queue.waiter.clone(),
					last_evaluated_at: queue.last_evaluated_at,
					settled_trees: queue.settled_trees.clone(),
				},
			)])),
		}));
		tx.commit().await.unwrap();
		assert!(matches!(
			submit(&pool, &scope, &stream, key, &change)
				.await
				.unwrap()
				.0,
			Append::Written(_, _, _)
		));
		assert!(matches!(
			submit(&pool, &scope, &stream, key, &change)
				.await
				.unwrap()
				.0,
			Append::Replay(_)
		));
		let mut fresh = pool.begin(&scope).await.unwrap();
		let rows = JournalItem::objects()
			.filter(JournalItem::field_subnode().eq(card.id))
			.all_with_executor(&mut *fresh)
			.await
			.unwrap();
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].status, expected);
		assert_eq!(rows[0].record.0["status"], "failed");
		assert_eq!(rows[0].record.0["attempts"], 1);
		fresh.commit().await.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn keyed_asks_rollout_gate_controls_persisted_ids_and_restart_transition(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::topology::journal::{AdmissionPolicy, Route};

	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let pool = database.pool().await;
	let card = store
		.create_thread(&scope, "alice", "Keyed asks rollout gate")
		.await
		.unwrap();
	let stream = Stream {
		tenant: "acme".into(),
		node: card.node.to_string(),
		card: card.id,
		subnode: card.id,
	};
	let doc: aidash_domain::topology::Topology = serde_json::from_value(json!({
		"participants": [
			{"id": "a", "agent": "worker@1.0.0", "why": "review"},
			{"id": "b", "agent": "worker@1.0.0", "why": "review"},
			{"id": "c", "agent": "worker@1.0.0", "why": "review"}
		],
		"threads": [
			{"id": "a-b", "participants": ["a", "b"], "writers": ["a", "b"], "ask": [["a", "b"]], "pass": [], "why": "review"},
			{"id": "c-b", "participants": ["c", "b"], "writers": ["c", "b"], "ask": [["c", "b"]], "pass": [], "why": "review"}
		],
		"entry_points": ["a", "c"],
		"exit_points": ["a", "c"],
		"why_entry_exit": "review"
	}))
	.unwrap();
	let tasks: BTreeMap<&str, Uuid> = ["a", "b", "c"]
		.into_iter()
		.map(|id| (id, Uuid::new_v4()))
		.collect();
	let mut seq = 0u64;
	let mut setup = vec![(
		"apply",
		None,
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc,
			conductor: card.id,
			links: BTreeMap::from([
				("a-b".into(), Uuid::new_v4()),
				("c-b".into(), Uuid::new_v4()),
			]),
			limits: Default::default(),
			bindings: Default::default(),
		})),
	)];
	for (&id, &task) in &tasks {
		setup.push((
			id,
			None,
			Change::ParticipantJoined {
				participant: id.into(),
				task,
			},
		));
	}
	setup.push((
		"handoff",
		None,
		Change::Routed(Route::HandedOff {
			text: "Review".into(),
		}),
	));
	for (key, sender_task, change) in setup {
		let mut tx = pool.begin(&scope).await.unwrap();
		let command = Command {
			expected_sequence: seq,
			sender_task,
			trace_id: stream.card,
			cause: (seq > 0).then_some(seq),
			at: chrono::Utc::now(),
			dedup_key: format!("setup-{key}"),
			change,
		};
		let Append::Written(event, _, _) = stream.append(&mut *tx, command, None).await.unwrap()
		else {
			panic!("expected write for {key}");
		};
		assert!(!matches!(event.change, Change::Refused(_)), "{event:?}");
		seq = event.sequence;
		tx.commit().await.unwrap();
	}

	// Phase 1 (default off): persisted Ask keeps request_id = None.
	let mut tx = pool.begin(&scope).await.unwrap();
	let plain_cmd = Command {
		expected_sequence: seq,
		sender_task: Some(tasks["a"]),
		trace_id: stream.card,
		cause: Some(seq),
		at: chrono::Utc::now(),
		dedup_key: "ask-phase-1".into(),
		change: Change::Routed(Route::Asked {
			request_id: Some("req-ignored-in-phase-1".into()),
			from: "a".into(),
			thread: "a-b".into(),
			to: "b".into(),
			text: "phase 1".into(),
		}),
	};
	let Append::Written(plain_event, _, _) =
		stream.append(&mut *tx, plain_cmd, None).await.unwrap()
	else {
		panic!("expected phase 1 ask write");
	};
	assert!(matches!(
		plain_event.change,
		Change::Routed(Route::Asked {
			request_id: None,
			..
		})
	));
	tx.commit().await.unwrap();

	// Simulate restart with phase 2 enabled: reload from PostgreSQL, verify the
	// phase-1 Ask stays unkeyed, and admit a new keyed Ask.
	let mut tx = pool.begin(&scope).await.unwrap();
	let before_switch = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
	let state_before = journal::fold(&before_switch).unwrap();
	assert_eq!(state_before.work.held_requests("b").len(), 1);
	assert_eq!(state_before.work.held_requests("b")[0].request_id, None);
	let keyed_cmd = Command {
		expected_sequence: state_before.sequence,
		sender_task: Some(tasks["c"]),
		trace_id: stream.card,
		cause: Some(state_before.sequence),
		at: chrono::Utc::now(),
		dedup_key: "ask-phase-2".into(),
		change: Change::Routed(Route::Asked {
			request_id: None,
			from: "c".into(),
			thread: "c-b".into(),
			to: "b".into(),
			text: "phase 2".into(),
		}),
	};
	let expected_id = aidash_domain::topology::team::ask_request_id(stream.card, "ask-phase-2");
	let Append::Written(keyed_event, _, _) = stream
		.append_with_policy(
			&mut *tx,
			keyed_cmd,
			None,
			AdmissionPolicy {
				keyed_asks: true,
				..Default::default()
			},
		)
		.await
		.unwrap()
	else {
		panic!("expected phase 2 ask write");
	};
	assert!(matches!(
		&keyed_event.change,
		Change::Routed(Route::Asked {
			request_id: Some(id),
			..
		}) if id == &expected_id
	));
	tx.commit().await.unwrap();

	// Reload fresh after commit: phase-1 Ask still has no manufactured ID, phase-2 has its ID.
	let mut fresh = pool.begin(&scope).await.unwrap();
	let replayed_events = stream
		.decode(stream.rows(&mut *fresh).await.unwrap())
		.unwrap();
	let replayed = journal::fold(&replayed_events).unwrap();
	let held = replayed.work.held_requests("b");
	assert_eq!(held.len(), 2);
	assert!(
		held.iter()
			.any(|h| h.asker.as_deref() == Some("a") && h.request_id.is_none())
	);
	assert!(held.iter().any(|h| {
		h.asker.as_deref() == Some("c") && h.request_id.as_deref() == Some(expected_id.as_str())
	}));
	fresh.commit().await.unwrap();
}
