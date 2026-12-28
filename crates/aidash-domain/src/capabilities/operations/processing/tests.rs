use super::*;
use rstest::rstest;
#[rstest]
#[case::unknown_old(None,json!({"instance":"new"}),false)]
#[case::same(Some("old"),json!({"instance":"old"}),false)]
#[case::changed(Some("old"),json!({"instance":"new"}),true)]
#[case::missing_current(Some("old"),json!({}),false)]
#[case::invalid_current(Some("old"),json!({"instance":42}),false)]
fn only_a_known_changed_identity_proves_the_old_runner_journal_lost(
	#[case] old: Option<&str>,
	#[case] health: Value,
	#[case] lost: bool,
) {
	assert_eq!(journal_lost(old, &health), lost);
}

#[test]
fn stopped_output_digest_matches_the_runner_canonical_wire_contract() {
	let observed = json!({"operation_id":"00000000-0000-0000-0000-000000000002","digest":"intent","stdout":"aGk=",
		"files":[{"path":"結果.txt","size":2,"object_id":"file","digest":"hash"}],"truncated":true});
	assert_eq!(
		output_digest("00000000-0000-0000-0000-000000000001", &observed).unwrap(),
		"0b9c0a8283390da0eb7572f59944f0a7dff0f8503cf29dc25bb74dc2d5d62503"
	);
}
