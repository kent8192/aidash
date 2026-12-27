use super::{
	machines::{Rig, observed, started},
	*,
};
use crate::database::fixture::AccessFixture as _;
use crate::database::test_root;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::{Authorization, access::Access, identity::SubjectIdentity},
};
use aidash_domain::scratch::lifecycle::{
	CheckpointKey, CheckpointState, Command, SAVE_ATTEMPTS, layer::save_backoff,
};
use serde_json::json;

/// `unsaved::save_again` moves an ended Task's Unsaved Layer back to `Saving`,
/// resets its final checkpoint, and queues a `TakeSnapshot` command; it is
/// refused when the Layer is not `Unsaved` or when the caller lacks authority.
#[rstest::rstest]
#[tokio::test]
async fn save_again_retries_unsaved_layer_and_enforces_state_and_authority(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let auth = Authorization {
		pool: rig.store.pool.clone(),
	};
	let policy = json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [{
			"id": "allow-alice",
			"effect": "allow",
			"subjects": {"ids": ["alice"]},
			"actions": ["*"],
			"resources": {"kinds": ["*"]}
		}, {
			"id": "bob-denied-thread",
			"effect": "deny",
			"subjects": {"ids": ["bob"]},
			"actions": ["thread.read", "message.create"],
			"resources": {"kinds": ["thread"]}
		}]
	});
	let current_revision =
		crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap()
			.revision;
	auth.replace(
		"acme",
		current_revision,
		serde_json::from_value(policy).unwrap(),
		"fixture",
	)
	.await
	.unwrap();
	let alice_cred = test_root(async |outside| {
		auth.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let bob_cred = test_root(async |outside| {
		auth.issue_credential(outside, "acme", "bob", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let alice = SubjectIdentity {
		http_session: None,
		credential_id: alice_cred.credential.id,
		tenant: "acme".into(),
		subject: "alice".into(),
	};
	let bob = SubjectIdentity {
		http_session: None,
		credential_id: bob_cred.credential.id,
		tenant: "acme".into(),
		subject: "bob".into(),
	};

	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let mut now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;

	// Refused while the Layer is Active (not Unsaved).
	{
		let mut access = Access::begin(&rig.store, &alice).await.unwrap();
		let refused = unsaved::save_again(&mut access, rig.space, layer, false).await;
		assert!(
			matches!(refused, Err(Error::Conflict(_))),
			"Active Layer must refuse save_again: {refused:?}"
		);
		let _ = access.finish(refused).await;
	}

	// End the Task so the live Pod is held in Draining while the pre-stop final
	// snapshot fails SAVE_ATTEMPTS times and transitions the Layer to Unsaved.
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	for attempt in 1..=SAVE_ATTEMPTS {
		let task_generation = rig.slot(layer).await.layer.task_generation;
		let key = CheckpointKey::Final(task_generation);
		rig.step(
			layer,
			Event::SaveFailed {
				task_generation,
				checkpoint: key,
				counted: true,
			},
			now,
		)
		.await;
		if attempt < SAVE_ATTEMPTS {
			let target = now + save_backoff(attempt);
			while now + chrono::Duration::seconds(20) < target {
				now += chrono::Duration::seconds(20);
				rig.step(layer, observed(&placed, started("claim-1"), now), now)
					.await;
			}
			now = target;
			rig.step(layer, Event::Tick, now).await;
			rig.step(layer, observed(&placed, started("claim-1"), now), now)
				.await;
		}
	}
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Unsaved);

	// Refused for a person without permission.
	{
		let mut access = Access::begin(&rig.store, &bob).await.unwrap();
		let refused = unsaved::save_again(&mut access, rig.space, layer, false).await;
		assert!(
			matches!(&refused, Err(error) if error.is_forbidden()),
			"person without thread permission must be refused: {refused:?}"
		);
		let _ = access.finish(refused).await;
		assert_eq!(rig.slot(layer).await.layer.state, LayerState::Unsaved);
	}

	// Allowed for a participant: moves to Saving and queues a new TakeSnapshot.
	let snapshots_before = rig
		.commands(layer)
		.await
		.into_iter()
		.filter(|command| matches!(command, Command::TakeSnapshot { .. }))
		.count();
	{
		let mut access = Access::begin(&rig.store, &alice).await.unwrap();
		let result = unsaved::save_again(&mut access, rig.space, layer, false).await;
		access.finish(result).await.unwrap();
	}
	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Saving);
	let final_key = CheckpointKey::Final(slot.layer.task_generation);
	let checkpoint = slot
		.checkpoints
		.iter()
		.find(|checkpoint| checkpoint.key == final_key)
		.expect("final checkpoint present");
	assert_eq!(checkpoint.state, CheckpointState::Pending);
	assert_eq!(checkpoint.attempts, 0);
	assert!(checkpoint.requested);
	let snapshots_after: Vec<_> = rig
		.commands(layer)
		.await
		.into_iter()
		.filter(|command| {
			matches!(
				command,
				Command::TakeSnapshot {
					checkpoint,
					task_generation,
				} if *checkpoint == final_key && *task_generation == slot.layer.task_generation
			)
		})
		.collect();
	assert_eq!(snapshots_after.len(), snapshots_before + 1);

	// Refused once the Layer is back in Saving (not Unsaved).
	{
		let mut access = Access::begin(&rig.store, &alice).await.unwrap();
		let refused = unsaved::save_again(&mut access, rig.space, layer, false).await;
		assert!(
			matches!(refused, Err(Error::Conflict(_))),
			"Saving Layer must refuse save_again: {refused:?}"
		);
		let _ = access.finish(refused).await;
	}
}
