//! Issue #127 change matrix: current-behavior fixtures for dependent Runs.
//! Each case maps to a row of `docs/memory-recovery.md#change-matrix`.
use super::policy_bounds::{recorded_run, run_visible};
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;

/// The shape a caller chooses for a change is not an exemption. A correction
/// that keeps the text byte-identical and only edits metadata still creates a
/// new revision, and so do withdrawal (a contradicted claim) and deletion. A
/// write identical to the current revision is not a change (#127 decision 1):
/// it keeps the revision. Built-in Memory forgives a Run that read the old
/// revision instead of fencing it (#852 decision 8); the `memory_reads`
/// repository tests cover that.
#[rstest]
#[case::text("text")]
#[case::metadata_only("metadata_only")]
#[case::identical("identical")]
#[case::withdrawal("withdrawal")]
#[case::deletion("deletion")]
#[tokio::test]
async fn every_unit_change_takes_a_new_revision_regardless_of_its_shape(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] shape: &str,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let id = Uuid::now_v7();
	let original = content("Deploy from the release branch only.");
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: original.clone(),
			},
		),
	)
	.await
	.unwrap();

	// Act
	let change = match shape {
		"deletion" => Change::Delete {
			id,
			expected_revision: 1,
		},
		_ => {
			let mut next = original.clone();
			match shape {
				"text" => next.text = "Deploy from any reviewed branch.".into(),
				"metadata_only" => {
					next.learning = Learning::Procedure;
					next.entities = vec![Entity {
						name: "release branch".into(),
						category: "branch".into(),
						aliases: vec![],
					}];
				}
				"withdrawal" => next.verification = Verification::Contradicted,
				_ => {}
			}
			Change::Correct {
				id,
				expected_revision: 1,
				content: next,
			}
		}
	};
	let written = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(&bank, change),
	)
	.await
	.unwrap();

	// Assert
	let expected = if shape == "identical" { 1 } else { 2 };
	assert_eq!(
		written.iter().map(|unit| unit.revision).collect::<Vec<_>>(),
		vec![expected],
		"a {shape} write is checked against revision 1 and returns revision {expected}"
	);
	let current = memory::list(
		&store,
		&administrator(&store).await,
		memory::ReadBank {
			provider: builtin_memory(),
			bank: bank.clone(),
		},
	)
	.await
	.unwrap();
	match shape {
		"deletion" | "withdrawal" => assert!(
			current.is_empty(),
			"a {shape} excludes the Unit from listing immediately"
		),
		"identical" => assert_eq!(
			current.iter().map(|unit| unit.revision).collect::<Vec<_>>(),
			vec![1],
			"an identical write creates no revision"
		),
		_ => assert_eq!(
			current.iter().map(|unit| unit.revision).collect::<Vec<_>>(),
			vec![2],
			"a {shape} correction creates a new revision"
		),
	}
}

/// A batch names its Units in any order, and a fact may depend on a Unit with a
/// larger ID. The write takes the rows in lock order whatever the caller chose.
#[rstest]
#[tokio::test]
async fn a_batch_deletes_units_in_any_order_with_their_dependents(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let actor = administrator(&store).await;
	let agent = reference("a");
	let bank =
		memory::create_participant(&store, &actor, thread, memory::CreateParticipant { agent })
			.await
			.unwrap()
			.bank;
	let mut ids = [(); 3].map(|()| Uuid::now_v7());
	ids.sort_unstable();
	let [dependent, low, high] = ids;
	let derived = Content {
		evidence: vec![Evidence::Unit {
			bank: bank.clone(),
			id: high,
			revision: 1,
		}],
		..content("Deployments leave from a reviewed branch.")
	};
	for (id, content) in [
		(high, content("Deploy from the release branch only.")),
		(low, content("Tag every release.")),
		(dependent, derived),
	] {
		memory::mutate(&store, &actor, mutation(&bank, Change::Add { id, content }))
			.await
			.unwrap();
	}

	let written = memory::mutate(
		&store,
		&actor,
		Mutation {
			changes: [high, low]
				.map(|id| Change::Delete {
					id,
					expected_revision: 1,
				})
				.into(),
			..mutation(
				&bank,
				Change::Delete {
					id: high,
					expected_revision: 1,
				},
			)
		},
	)
	.await
	.unwrap();

	let mut deleted: Vec<_> = written
		.iter()
		.filter(|unit| unit.deleted)
		.map(|unit| unit.id)
		.collect();
	deleted.sort_unstable();
	assert_eq!(deleted, [low, high]);
	let visible = memory::list(
		&store,
		&actor,
		memory::ReadBank {
			provider: builtin_memory(),
			bank,
		},
	)
	.await
	.unwrap();
	assert!(
		visible.iter().all(|unit| unit.id == dependent),
		"{visible:?}"
	);
}

/// A batch adds Units in any order, although their IDs are claimed in lock order.
#[rstest]
#[tokio::test]
async fn a_batch_adds_units_in_any_order(#[future] database: DatabaseFixture, bounds: Bounds) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let actor = administrator(&store).await;
	let bank = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let mut ids = [(); 3].map(|()| Uuid::now_v7());
	ids.sort_unstable();
	let [low, middle, high] = ids;
	let add = |id| Change::Add {
		id,
		content: content(&format!("Fact {id}")),
	};
	let written = memory::mutate(
		&store,
		&actor,
		Mutation {
			changes: vec![add(high), add(low), add(middle)],
			..mutation(&bank, add(high))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		written.iter().map(|unit| unit.id).collect::<Vec<_>>(),
		[high, low, middle]
	);
}

/// A Unit may support a Unit of another bank, as a publication does. Correcting
/// it writes that bank too, whose lock must not start as a reader's.
#[rstest]
#[tokio::test]
async fn correcting_a_unit_reaches_its_dependent_in_another_bank(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use aidash_server::database::native;
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let actor = administrator(&store).await;
	let private = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let shared = Bank {
		participant: None,
		..private.clone()
	};
	let (source, dependent) = (Uuid::now_v7(), Uuid::now_v7());
	for (bank, id) in [(&private, source), (&shared, dependent)] {
		let content = content("Deploy from the release branch only.");
		memory::mutate(&store, &actor, mutation(bank, Change::Add { id, content }))
			.await
			.unwrap();
	}
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_dependencies"))
			.columns(
				[
					"unit_id",
					"bank_id",
					"tenant",
					"source_kind",
					"source_id",
					"source_revision",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.columns(["id", "bank_id", "tenant"].map(Alias::new))
					.expr(Expr::value("unit"))
					.expr(Expr::value(source))
					.expr(Expr::value(1_i64))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("id").eq(Expr::value(dependent)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	memory::mutate(
		&store,
		&actor,
		mutation(
			&private,
			Change::Correct {
				id: source,
				expected_revision: 1,
				content: content("Deploy from any reviewed branch."),
			},
		),
	)
	.await
	.unwrap();

	let stale: bool = native::query_scalar(
		&Query::select()
			.column(Alias::new("stale"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(dependent)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert!(stale, "the other bank's Unit must not outlive its source");
}

/// A stale observed revision is rejected by compare-and-set: the caller cannot
/// override another writer's change by restating the revision it last saw.
/// Readers of revision 1 are forgiven by Built-in Memory, not fenced (#852
/// decision 8).
#[rstest]
#[tokio::test]
async fn concurrent_writers_on_one_unit_have_a_single_winner(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let id = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: content("Shared runbook step one."),
			},
		),
	)
	.await
	.unwrap();
	let correct = |text: &str| {
		mutation(
			&bank,
			Change::Correct {
				id,
				expected_revision: 1,
				content: content(text),
			},
		)
	};

	// Act
	let actor = administrator(&store).await;
	let (left, right) = tokio::join!(
		memory::mutate(
			&store,
			&actor,
			correct("Shared runbook step one, writer A.")
		),
		memory::mutate(
			&store,
			&actor,
			correct("Shared runbook step one, writer B.")
		),
	);

	// Assert
	assert_eq!(
		[left.is_ok(), right.is_ok()]
			.iter()
			.filter(|ok| **ok)
			.count(),
		1,
		"exactly one writer wins the revision-1 compare-and-set: {left:?} {right:?}"
	);
	let loser = if left.is_ok() { right } else { left };
	assert!(
		matches!(loser, Err(aidash_server::Error::Conflict(_))),
		"the losing writer observes a conflict, not a silent overwrite: {loser:?}"
	);
	let current = memory::list(
		&store,
		&administrator(&store).await,
		memory::ReadBank {
			provider: builtin_memory(),
			bank,
		},
	)
	.await
	.unwrap();
	assert_eq!(current.len(), 1);
	assert_eq!(current[0].revision, 2, "no third revision was created");
}

/// In a batch, only the Units a write changes gain a revision (#127 decision
/// 2). The identical one keeps its revision, its readers and its history, and
/// an identical write against a revision that has since moved on is still a
/// compare-and-set conflict.
#[rstest]
#[tokio::test]
async fn an_identical_write_changes_nothing_but_still_checks_its_revision(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup_endpoint_flags_with_window(
		&database,
		bounds,
		"http://127.0.0.1:9/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let actor = administrator(&store).await;
	let bank = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let (kept, edited) = (Uuid::now_v7(), Uuid::now_v7());
	let kept_content = content("Tag releases from main.");
	let mut seed = mutation(
		&bank,
		Change::Add {
			id: kept,
			content: kept_content.clone(),
		},
	);
	seed.changes.push(Change::Add {
		id: edited,
		content: content("Review every migration."),
	});
	memory::mutate(&store, &actor, seed).await.unwrap();
	// Fencing the reader of a changed Unit is the case above; this reader read
	// only the Unit the batch repeats.
	let (scope, kept_reader) = recorded_run(&store, &bank, &[kept]).await;
	assert!(
		run_visible(&scope, &store, kept_reader).await,
		"the reader is visible before any mutation"
	);
	let history = |unit: Uuid| {
		let store = store.clone();
		async move {
			aidash_server::database::native::query_scalar::<i64>(
				&Query::select()
					.expr(reinhardt::query::Func::count(
						Expr::col(reinhardt::query::ColumnRef::Asterisk).into(),
					))
					.from(Alias::new("memory_history"))
					.and_where(Expr::col("unit_id").eq(Expr::value(unit)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap()
		}
	};
	let kept_history = history(kept).await;

	// Act
	let mut batch = mutation(
		&bank,
		Change::Correct {
			id: kept,
			expected_revision: 1,
			content: kept_content.clone(),
		},
	);
	batch.changes.push(Change::Correct {
		id: edited,
		expected_revision: 1,
		content: content("Review every migration twice."),
	});
	let written = memory::mutate(&store, &actor, batch.clone()).await.unwrap();
	let replayed = memory::mutate(&store, &actor, batch.clone()).await.unwrap();
	let late = memory::mutate(
		&store,
		&actor,
		mutation(
			&bank,
			Change::Correct {
				id: edited,
				expected_revision: 1,
				content: content("Review every migration twice."),
			},
		),
	)
	.await;

	// Assert
	let revisions: Vec<_> = written
		.iter()
		.map(|unit| (unit.id, unit.revision))
		.collect();
	assert_eq!(revisions, vec![(kept, 1), (edited, 2)]);
	for (units, label) in [(written, "first write"), (replayed, "receipt replay")] {
		let flags: Vec<_> = Mutated::of(&batch.changes, units)
			.into_iter()
			.map(|mutated| (mutated.unit.id, mutated.unchanged))
			.collect();
		assert_eq!(
			flags,
			vec![(kept, true), (edited, false)],
			"only the repeated Unit is flagged on the {label}"
		);
	}
	assert!(
		run_visible(&scope, &store, kept_reader).await,
		"the reader of the identical Unit goes on"
	);
	assert_eq!(
		history(kept).await,
		kept_history,
		"an identical write records no history"
	);
	assert!(
		matches!(late, Err(aidash_server::Error::Conflict(_))),
		"identical content does not excuse a stale revision: {late:?}"
	);
}

/// A batch that repeats a Unit and then corrects the Unit it cites fences the
/// repeated one, so its body is no longer current and the whole batch fails,
/// as a changed write citing the old revision does.
#[rstest]
#[tokio::test]
async fn an_identical_write_fails_when_its_batch_changes_what_it_cites(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let actor = administrator(&store).await;
	let bank = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let (source, dependent) = (Uuid::now_v7(), Uuid::now_v7());
	memory::mutate(
		&store,
		&actor,
		mutation(
			&bank,
			Change::Add {
				id: source,
				content: content("Releases ship on Fridays."),
			},
		),
	)
	.await
	.unwrap();
	let mut cited = content("Freeze merges on Friday mornings.");
	cited.evidence = vec![Evidence::Unit {
		bank: bank.clone(),
		id: source,
		revision: 1,
	}];
	memory::mutate(
		&store,
		&actor,
		mutation(
			&bank,
			Change::Add {
				id: dependent,
				content: cited.clone(),
			},
		),
	)
	.await
	.unwrap();

	// Act
	let mut batch = mutation(
		&bank,
		Change::Correct {
			id: dependent,
			expected_revision: 1,
			content: cited,
		},
	);
	batch.changes.push(Change::Correct {
		id: source,
		expected_revision: 1,
		content: content("Releases ship on Thursdays."),
	});
	let written = memory::mutate(&store, &actor, batch).await;

	// Assert
	assert!(
		matches!(written, Err(aidash_server::Error::Conflict(_))),
		"a fenced repeat cannot be returned as current: {written:?}"
	);
	let current = memory::list(
		&store,
		&actor,
		memory::ReadBank {
			provider: builtin_memory(),
			bank,
		},
	)
	.await
	.unwrap();
	let mut revisions: Vec<_> = current
		.iter()
		.map(|unit| (unit.id, unit.revision, unit.stale))
		.collect();
	revisions.sort();
	let mut expected = vec![(source, 1, false), (dependent, 1, false)];
	expected.sort();
	assert_eq!(revisions, expected, "the failed batch changed nothing");
}

/// Impact inspection is one content-free view: before a change it lists the
/// visible Runs that would be fenced and the Units that rest on the Unit;
/// after the change the same Runs are reported as fenced. A Run the requester
/// cannot see is neither listed nor counted.
#[rstest]
#[tokio::test]
async fn impact_lists_visible_dependents_before_and_after_a_change(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use aidash_domain::memory::impact::ImpactQuery;
	use aidash_server::apps::knowledge::services::memory_impact::impact;
	// Arrange: a Unit that rests on the source. Built-in Memory derives only
	// inside a Run, whose Agent model is its derivation role (ADR 0126), so the
	// dependent is an ordinary Unit citing the source; a change fences both
	// kinds alike.
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let source = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("Secret rollout window: Tuesday."),
			},
		),
	)
	.await
	.unwrap()
	.remove(0);
	let mut draft = content("Rollouts happen early in the week.");
	draft.evidence = vec![source.evidence()];
	let dependent = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: draft,
			},
		),
	)
	.await
	.unwrap()
	.remove(0);
	let (scope, run) = recorded_run(&store, &bank, &[source.id]).await;
	let actor = Actor::Subject(scope.identity.clone());
	let query = ImpactQuery {
		provider: builtin_memory(),
		bank: bank.clone(),
		units: vec![source.id],
	};

	// Act: preview
	let before =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			impact(outside, &store, &actor, query.clone()).await
		}))
		.await
		.unwrap();

	// Assert
	assert!(before.complete);
	assert_eq!(before.units[0].readable_revision, Some(1));
	assert_eq!(
		before.units[0]
			.runs
			.iter()
			.map(|run| (run.id, run.read_revision, run.fenced))
			.collect::<Vec<_>>(),
		vec![(run, 1, false)],
		"the reader would be fenced by a change but is not yet"
	);
	assert_eq!(
		before.units[0]
			.derived
			.iter()
			.map(|unit| unit.id)
			.collect::<Vec<_>>(),
		vec![dependent.id]
	);
	assert!(
		!serde_json::to_string(&before).unwrap().contains("rollout"),
		"the view carries no memory content"
	);

	// Act: change, then the post-change view
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Correct {
				id: source.id,
				expected_revision: 1,
				content: content("Secret rollout window: Thursday."),
			},
		),
	)
	.await
	.unwrap();
	let after =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			impact(outside, &store, &actor, query.clone()).await
		}))
		.await
		.unwrap();

	// Assert
	assert_eq!(after.units[0].readable_revision, Some(2));
	assert_eq!(
		after.units[0]
			.runs
			.iter()
			.map(|run| (run.id, run.read_revision, run.fenced))
			.collect::<Vec<_>>(),
		vec![(run, 1, false)],
		"Built-in Memory marks facts instead of fencing readers (#928, #1256)"
	);
	assert!(
		after.units[0].derived.is_empty(),
		"the dependent went stale with its source revision: {:?}",
		after.units[0].derived
	);

	// Act: the requester loses sight of the Run
	aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		"acme",
		2,
		serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[
			{"id":"read","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
			{"id":"hide-runs","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["*"]}}
		]}))
		.unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let hidden =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			impact(outside, &store, &actor, query).await
		}))
		.await
		.unwrap();

	// Assert
	assert!(hidden.units[0].runs.is_empty());
	assert!(
		hidden.complete,
		"a hidden Run within the scan bound leaves no trace, not even an incomplete flag"
	);
}

/// Impact inspection cannot probe identities outside the authorized Bank: a
/// Unit of another Bank answers exactly like an unknown ID, with no readers.
#[rstest]
#[tokio::test]
async fn impact_answers_a_foreign_unit_like_an_unknown_id(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use aidash_domain::memory::impact::ImpactQuery;
	use aidash_server::apps::knowledge::services::memory_impact::impact;
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let foreign = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("Belongs to the participant Bank only."),
			},
		),
	)
	.await
	.unwrap()
	.remove(0);
	let (scope, _) = recorded_run(&store, &bank, &[foreign.id]).await;
	let actor = Actor::Subject(scope.identity.clone());
	memory::operate(
		&store,
		&administrator(&store).await,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: builtin_memory(),
			bank: Bank {
				participant: None,
				..bank.clone()
			},
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let shared = Bank {
		participant: None,
		..bank
	};
	let unknown = Uuid::now_v7();

	// Act
	let view =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			impact(
				outside,
				&store,
				&actor,
				ImpactQuery {
					provider: builtin_memory(),
					bank: shared,
					units: vec![foreign.id, unknown],
				},
			)
			.await
		}))
		.await
		.unwrap();

	// Assert
	for unit in &view.units {
		assert_eq!(unit.readable_revision, None);
		assert!(unit.runs.is_empty() && unit.derived.is_empty());
	}
	assert_eq!(
		serde_json::to_value(&view.units[0]).unwrap()["runs"],
		serde_json::to_value(&view.units[1]).unwrap()["runs"]
	);
}
