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
fn documented_thread_rename_is_a_valid_manifest_mutation(mut manifest: Manifest) {
	let guide = include_str!("../../../../docs/transactions.md");
	let (_, section) = guide
		.split_once("### Rename a Thread")
		.expect("the Thread rename section linked from the authorization guide");
	let (_, example) = section
		.split_once("```json")
		.expect("the transaction guide includes a Thread rename example");
	let (json, _) = example.split_once("```").unwrap();
	let mutation: Mutation = serde_json::from_str(json).unwrap();
	assert!(matches!(mutation, Mutation::ThreadTitle { .. }));
	manifest.participants[0].mutations = vec![mutation];
	check(&manifest).unwrap();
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
fn local_participant_lookup_preserves_absence_as_a_distinct_authority_failure(manifest: Manifest) {
	assert_eq!(
		manifest
			.local("aidash://alpha/airy-hawk-2lu4as22")
			.unwrap()
			.node_id,
		"aidash://alpha/airy-hawk-2lu4as22"
	);
	assert_eq!(
		manifest.local("aidash://missing").unwrap_err().to_string(),
		"forbidden"
	);
}
#[rstest]
#[case::nil_id("nil")]
#[case::no_participants("empty")]
#[case::seventeen("seventeen")]
fn manifests_require_a_nonzero_identity_and_one_to_sixteen_participants(
	mut manifest: Manifest,
	#[case] invalid: &str,
) {
	match invalid {
		"nil" => manifest.id = Uuid::nil(),
		"empty" => manifest.participants.clear(),
		"seventeen" => manifest.participants = vec![manifest.participants[0].clone(); 17],
		_ => unreachable!(),
	}
	assert!(
		matches!(check(&manifest),Err(Error::Invalid(message)) if message=="transaction requires an ID and 1..16 participants")
	);
}
#[rstest]
#[case::duplicate("duplicate")]
#[case::unsorted("unsorted")]
#[case::too_many_mutations("mutations")]
fn ordering_unique_nodes_and_per_participant_mutation_capacity_remain_strict(
	mut manifest: Manifest,
	#[case] invalid: &str,
) {
	match invalid {
		"duplicate" => manifest.participants.push(manifest.participants[0].clone()),
		"unsorted" => {
			let mut second = manifest.participants[0].clone();
			second.node_id = "aidash://aardvark/airy-hawk-2lu4as22".into();
			manifest.participants.push(second);
		}
		"mutations" => {
			manifest.participants[0].mutations =
				vec![manifest.participants[0].mutations[0].clone(); 65]
		}
		_ => unreachable!(),
	}
	assert!(
		matches!(check(&manifest),Err(Error::Invalid(message)) if message=="participants must be unique, sorted by node ID, with at most 64 mutations each")
	);
}
#[rstest]
#[case::revision(-1, "Title")]
#[case::blank(0, " ")]
#[case::empty(0, "")]
fn thread_mutations_retain_revision_and_title_requirements(
	mut manifest: Manifest,
	#[case] revision: i64,
	#[case] title: &str,
) {
	manifest.participants[0].mutations = vec![Mutation::ThreadTitle {
		thread_id: Uuid::from_u128(2),
		expected_revision: revision,
		title: title.into(),
	}];
	assert!(
		matches!(check(&manifest),Err(Error::Invalid(message)) if message=="thread mutation requires a revision and a title")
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
#[case::pending(None)]
#[case::aborted(Some(CoordinatorDecision::Abort))]
fn visibility_cannot_precede_a_committed_decision(#[case] decision: Option<CoordinatorDecision>) {
	let mut state = CoordinatorState {
		decision,
		visible: false,
		complete: false,
	};
	let before = state;
	assert!(
		matches!(CoordinatorTransition::Publish.apply(&mut state),Err(Error::Conflict(message)) if message=="only a committed transaction can become visible")
	);
	assert_eq!(state, before);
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
#[rstest]
fn aborted_decisions_can_complete_without_publishing_visible_effects() {
	let mut state = CoordinatorState {
		decision: Some(CoordinatorDecision::Abort),
		visible: false,
		complete: false,
	};
	assert!(CoordinatorTransition::Complete.apply(&mut state).unwrap());
	assert!(!CoordinatorTransition::Complete.apply(&mut state).unwrap());
	assert_eq!(
		state,
		CoordinatorState {
			decision: Some(CoordinatorDecision::Abort),
			visible: false,
			complete: true
		}
	);
	assert_eq!(
		CoordinatorTransition::Decide(CoordinatorDecision::Commit)
			.phase()
			.as_str(),
		"COMMIT"
	);
	assert_eq!(
		CoordinatorTransition::Decide(CoordinatorDecision::Abort)
			.phase()
			.as_str(),
		"ABORT"
	);
	assert_eq!(CoordinatorTransition::Publish.phase().as_str(), "VISIBLE");
	assert_eq!(CoordinatorTransition::Complete.phase().as_str(), "COMPLETE");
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
fn a_coordinator_beside_a_participant_of_the_same_deployment_must_be_that_node(
	mut manifest: Manifest,
) {
	manifest.coordinator = "aidash://alpha/brave-otter-k3m9q2xa".into();
	assert!(check(&manifest).is_err());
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
