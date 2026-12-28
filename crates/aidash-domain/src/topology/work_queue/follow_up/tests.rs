use super::*;

fn delivery(recipient: &str, attempt_id: AttemptId, deliverable_id: DeliverableId) -> Delivery {
	let mut d = Delivery::new(
		recipient.into(),
		None,
		DeliveryProducer {
			participant: "exit".into(),
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			attempt_id,
			deliverable_id,
			agent_binding: EntityRef::parse_short("writer@1.0.0").unwrap(),
		},
	);
	d.destination = Destination::Member {
		task: Uuid::new_v4(),
		message: Uuid::new_v4(),
	};
	d
}

fn question(d: &Delivery) -> Question {
	let Destination::Member { task, .. } = d.destination else {
		unreachable!()
	};
	Question {
		origin: Origin {
			participant: d.recipient.clone(),
			task_id: task,
			run_id: Uuid::new_v4(),
		},
		operation: "first".into(),
		delivery_ref: Uuid::new_v4(),
		question: "Please add March".into(),
	}
}

fn live<'a>(d: &'a Delivery, graph: &'a WaitGraph) -> Admission<'a> {
	Admission {
		authorized: true,
		same_node: true,
		subnode_live: true,
		producer_binding: d.producer.as_ref().map(|p| &p.agent_binding),
		queue: "reports",
		item: "March",
		delivery: Some(d),
		graph,
		requester: WaitNode::team(&d.recipient),
		resource_holder: None,
	}
}

fn record(ledger: &mut Ledger, q: &Question, live: Admission<'_>, now: DateTime<Utc>) -> Event {
	let Decision::Record(event) = ledger.decide(q.clone(), live, now) else {
		panic!("new operation")
	};
	let event = serde_json::from_value(serde_json::to_value(event).unwrap()).unwrap();
	ledger.apply(&event, now).unwrap();
	event
}

#[test]
fn amendments_and_recipients_share_the_first_attempt_deadline_and_both_rounds() {
	let graph = WaitGraph::default();
	let now = Utc::now();
	let mut ledger = Ledger::default();
	let attempt = AttemptId::new();
	let file = DeliverableId::new();
	let x = delivery("x", attempt, file);
	let y = delivery("y", attempt, file);
	let q = question(&x);
	let id = q.request_id();
	let Event::Admitted(r) = record(&mut ledger, &q, live(&x, &graph), now) else {
		panic!()
	};
	assert_eq!(
		ledger.decide(q.clone(), live(&x, &graph), now),
		Decision::Replay(Ok(id.clone()))
	);
	assert_eq!(ledger.pending_wakes(now).count(), 1);
	let mut other = question(&y);
	assert!(matches!(
		record(&mut ledger, &other, live(&y, &graph), now),
		Event::Refused {
			cause: CallRefusal::FollowUpCapacityWait,
			..
		}
	));
	let run = Uuid::new_v4();
	ledger
		.apply(
			&Event::Started {
				request_id: id.clone(),
				task_id: r.task_id,
				run_id: run,
			},
			now,
		)
		.unwrap();
	assert_eq!(ledger.pending_wakes(now).count(), 0);
	let amendment = DeliverableId::new();
	let reply = Reply {
		answer: "Added March".into(),
		additions: [amendment].into(),
	};
	assert_eq!(
		ledger.complete(&id, run, reply.clone(), false, now),
		Err(CallRefusal::AuthorityRevoked)
	);
	let event = ledger.complete(&id, run, reply.clone(), true, now).unwrap();
	ledger.apply(&event, now).unwrap();
	assert!(ledger.reply(&id, &other.origin, true, now).is_none());
	assert!(ledger.reply(&id, &q.origin, false, now).is_none());
	assert_eq!(ledger.reply(&id, &q.origin, true, now), Some(&reply));
	let observed = Event::Observed {
		request_id: id.clone(),
		run_id: q.origin.run_id,
	};
	assert!(ledger.apply(&observed, now).is_err());
	ledger
		.apply(
			&Event::Delivered {
				request_id: id.clone(),
				run_id: q.origin.run_id,
			},
			now,
		)
		.unwrap();
	ledger.apply(&observed, now).unwrap();
	let amended = delivery("y", attempt, amendment);
	let q2 = question(&amended);
	let mut ledger: Ledger = serde_json::from_value(serde_json::to_value(ledger).unwrap()).unwrap();
	let Event::Admitted(second) = record(
		&mut ledger,
		&q2,
		live(&amended, &graph),
		now + Duration::seconds(899),
	) else {
		panic!()
	};
	assert_eq!(second.deadline, now + Duration::seconds(900));
	other.operation = "third".into();
	assert!(matches!(
		record(
			&mut ledger,
			&other,
			live(&y, &graph),
			now + Duration::seconds(899)
		),
		Event::Refused {
			cause: CallRefusal::FollowUpBudgetExhausted,
			..
		}
	));
	let expiry = ledger.expired(second.deadline).collect::<Vec<_>>();
	assert_eq!(expiry.len(), 1);
	ledger.apply(&expiry[0], second.deadline).unwrap();
	assert!(ledger.expired(second.deadline).next().is_none());
	other.operation = "late".into();
	assert!(matches!(
		record(&mut ledger, &other, live(&y, &graph), second.deadline),
		Event::Refused {
			cause: CallRefusal::FollowUpDeadlineExceeded,
			..
		}
	));
}

#[test]
fn unchanged_refusals_do_not_notify_twice_or_spend_capacity_and_nested_asks_never_start() {
	let graph = WaitGraph::default();
	let now = Utc::now();
	let mut ledger = Ledger::default();
	let d = delivery("x", AttemptId::new(), DeliverableId::new());
	let mut q = question(&d);
	for i in 0..3 {
		q.operation = i.to_string();
		let event = record(
			&mut ledger,
			&q,
			Admission {
				producer_binding: None,
				..live(&d, &graph)
			},
			now,
		);
		let Event::Refused {
			cause,
			notified_conductor,
			..
		} = event
		else {
			panic!()
		};
		assert_eq!(notified_conductor, i == 0);
		assert_eq!(
			cause,
			if i == 0 {
				CallRefusal::ParticipantReplaced
			} else {
				CallRefusal::FollowUpDuplicateRefusal
			}
		);
	}
	q.operation = "valid".into();
	let Event::Admitted(r) = record(&mut ledger, &q, live(&d, &graph), now) else {
		panic!()
	};
	let mut nested = question(&d);
	nested.origin.task_id = r.task_id;
	assert!(matches!(
		record(&mut ledger, &nested, live(&d, &graph), now),
		Event::Refused {
			cause: CallRefusal::FollowUpNestedForbidden,
			..
		}
	));
	let d2 = delivery("y", AttemptId::new(), DeliverableId::new());
	let d3 = delivery("z", AttemptId::new(), DeliverableId::new());
	assert!(matches!(
		record(&mut ledger, &question(&d2), live(&d2, &graph), now),
		Event::Admitted(_)
	));
	assert!(matches!(
		record(&mut ledger, &question(&d3), live(&d3, &graph), now),
		Event::Refused {
			cause: CallRefusal::FollowUpCapacityWait,
			..
		}
	));
	assert_eq!(ledger.pending_wakes(now).count(), 2);
	for reason in [
		Closure::Cancelled,
		Closure::AuthorityRevoked,
		Closure::OriginEnded,
	] {
		let mut ledger = ledger.clone();
		ledger
			.apply(
				&Event::Closed {
					request_id: r.request_id.clone(),
					reason,
				},
				now,
			)
			.unwrap();
		assert!(
			ledger
				.apply(
					&Event::Started {
						request_id: r.request_id.clone(),
						task_id: r.task_id,
						run_id: Uuid::new_v4()
					},
					now
				)
				.is_err()
		);
		assert!(ledger.reply(&r.request_id, &q.origin, true, now).is_none());
		assert_eq!(ledger.pending_wakes(now).count(), 1);
	}
}

#[test]
fn authority_precedes_target_lookup_and_wait_cycles_are_refused() {
	let graph = WaitGraph::default();
	let now = Utc::now();
	let d = delivery("x", AttemptId::new(), DeliverableId::new());
	let q = question(&d);
	let no_pin = Delivery {
		producer: None,
		..d.clone()
	};
	for (facts, expected) in [
		(
			Admission {
				authorized: false,
				delivery: None,
				..live(&d, &graph)
			},
			CallRefusal::AuthorityRevoked,
		),
		(
			Admission {
				authorized: false,
				..live(&d, &graph)
			},
			CallRefusal::AuthorityRevoked,
		),
		(
			Admission {
				same_node: false,
				..live(&d, &graph)
			},
			CallRefusal::CrossNodeUnsupported,
		),
		(
			Admission {
				subnode_live: false,
				..live(&d, &graph)
			},
			CallRefusal::SubnodeEnded,
		),
		(live(&no_pin, &graph), CallRefusal::ProducerUnidentifiable),
		(
			Admission {
				resource_holder: Some(WaitNode::team("x")),
				..live(&d, &graph)
			},
			CallRefusal::FollowUpCapacityWait,
		),
	] {
		let mut ledger = Ledger::default();
		assert!(
			matches!(record(&mut ledger,&q,facts,now),Event::Refused {cause,..} if cause==expected)
		);
		assert_eq!(ledger.pending_wakes(now).count(), 0);
	}
}
