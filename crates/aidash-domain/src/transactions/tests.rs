use super::*;
use rstest::{fixture, rstest};

#[fixture]
fn manifest() -> Manifest {
	serde_json::from_str(GOLDEN).unwrap()
}
fn check(manifest: &Manifest) -> crate::Result<()> {
	manifest.validate()
}
#[rstest]
fn manifest_encoding_and_digest_preserve_the_original_wire_bytes(manifest: Manifest) {
	check(&manifest).unwrap();
	assert_eq!(serde_json::to_string(&manifest).unwrap(), GOLDEN);
	// Pins the sealed digest every participant agrees on (ADR 0151).
	assert_eq!(
		manifest.sealed_digest(&"5e".repeat(32)).unwrap(),
		GOLDEN_DIGEST
	);
}
#[rstest]
fn duplicate_mutation_identity_is_checked_per_participant_and_not_across_nodes(
	mut manifest: Manifest,
) {
	let duplicate = manifest.participants[0].mutations[0].clone();
	manifest.participants[0].mutations.push(duplicate);
	assert!(
		matches!(check(&manifest),Err(Error::Invalid(message)) if message=="a resource can be mutated only once per manifest")
	);
	manifest.participants[0].mutations.pop();
	let mut peer = manifest.participants[0].clone();
	peer.node_id = "aidash://beta/airy-hawk-2lu4as22".into();
	manifest.participants.push(peer);
	check(&manifest).unwrap();
}
#[rstest]
#[case::no_effects("effects")]
#[case::no_coordinator("coordinator")]
#[case::too_large("size")]
fn manifests_keep_the_original_completeness_and_size_gate(
	mut manifest: Manifest,
	#[case] invalid: &str,
) {
	match invalid {
		"effects" => manifest.participants[0].mutations.clear(),
		"coordinator" => manifest.coordinator = "aidash://beta/airy-hawk-2lu4as22".into(),
		"size" => {
			manifest.participants[0].mutations = vec![Mutation::ThreadTitle {
				thread_id: Uuid::from_u128(2),
				expected_revision: 0,
				title: "a".repeat(524_288),
			}]
		}
		_ => unreachable!(),
	}
	assert!(
		matches!(check(&manifest),Err(Error::Invalid(message)) if message=="transaction needs mutations, its coordinator as a participant, and a manifest within 512 KiB")
	);
}
#[rstest]
#[case::commit(CoordinatorDecision::Commit)]
#[case::abort(CoordinatorDecision::Abort)]
fn durable_coordinator_decisions_never_change_after_the_first_decision(
	#[case] decision: CoordinatorDecision,
) {
	let mut state = CoordinatorState {
		decision: None,
		visible: false,
		complete: false,
	};
	assert!(
		CoordinatorTransition::Decide(decision)
			.apply(&mut state)
			.unwrap()
	);
	let saved = state;
	for later in [CoordinatorDecision::Commit, CoordinatorDecision::Abort] {
		assert!(
			!CoordinatorTransition::Decide(later)
				.apply(&mut state)
				.unwrap()
		);
		assert_eq!(state, saved);
	}
}
#[rstest]
fn committed_visibility_and_completion_are_each_monotonic_and_idempotent() {
	let mut state = CoordinatorState {
		decision: Some(CoordinatorDecision::Commit),
		visible: false,
		complete: false,
	};
	assert!(
		matches!(CoordinatorTransition::Complete.apply(&mut state),Err(Error::Conflict(message)) if message=="transaction must have a finalized decision")
	);
	assert!(!state.complete);
	assert!(CoordinatorTransition::Publish.apply(&mut state).unwrap());
	assert!(!CoordinatorTransition::Publish.apply(&mut state).unwrap());
	assert!(CoordinatorTransition::Complete.apply(&mut state).unwrap());
	assert!(!CoordinatorTransition::Complete.apply(&mut state).unwrap());
	assert_eq!(
		state,
		CoordinatorState {
			decision: Some(CoordinatorDecision::Commit),
			visible: true,
			complete: true
		}
	);
}
const GOLDEN: &str = r#"{"id":"00000000-0000-0000-0000-000000000001","coordinator":"aidash://alpha/airy-hawk-2lu4as22","isolation":"serializable","deadline":"2030-01-01T00:00:00Z","participants":[{"node_id":"aidash://alpha/airy-hawk-2lu4as22","mutations":[{"kind":"thread_title","thread_id":"00000000-0000-0000-0000-000000000002","expected_revision":0,"title":"Count"}]}]}"#;
// The Thread title mutation replaced `workspace_state` (#1008).
const GOLDEN_DIGEST: &str = "334cae3776b9645209f329138c8368a60282df667aa02d05be53122afb404e61";

#[rstest]
fn a_manifest_naming_two_nodes_of_one_deployment_is_refused(mut manifest: Manifest) {
	let mut second = manifest.participants[0].clone();
	second.node_id = "aidash://alpha/brave-otter-k3m9q2xa".into();
	manifest.participants.push(second);
	manifest
		.participants
		.sort_by(|a, b| a.node_id.cmp(&b.node_id));
	assert!(
		matches!(check(&manifest), Err(Error::Invalid(message)) if message == "a transaction names at most one Node of each Deployment")
	);
}

#[rstest]
fn local_finds_exactly_the_named_node_and_never_another_node_of_its_deployment(manifest: Manifest) {
	assert!(manifest.local("aidash://alpha/airy-hawk-2lu4as22").is_ok());
	assert!(
		manifest
			.local("aidash://alpha/brave-otter-k3m9q2xa")
			.is_err()
	);
	assert!(manifest.local("aidash://alpha").is_err());
}
