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
	let topology = Change::TopologyApplied(Box::new(AppliedTopology {
		document: doc,
		conductor: Uuid::new_v4(),
		links: Default::default(),
		bindings: Default::default(),
		limits: Default::default(),
	}));
	let (Append::Written(applied, _), _) = submit(&pool, &scope, &stream, "apply", &topology)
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
							Ok((Append::Written(event, _), elapsed)) => {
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
		matches!(submit(&pool,&scope,&stream,"stop-item",&stop).await.unwrap().0,Append::Written(e,_) if matches!(e.change,Change::Stopped{..}))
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
					tx.rollback_to_savepoint("discard_proposal").await.unwrap();
					tx.release_savepoint("discard_proposal").await.unwrap();
					assert!(stream.rows(&mut *tx).await.unwrap().is_empty());
				}
				let Append::Written(event, notices) = stream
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
			matches!(append, Append::Written(event, _) if !matches!(event.change, Change::Refused(_)))
		);
		let mut tx = pool.begin(&scope).await.unwrap();
		compare_projections(&mut *tx, &stream).await;
		tx.commit().await.unwrap();
	}
}
