use super::*;

#[test]
fn a_run_pins_the_shared_task_contract() {
	let current = HarnessContract::from_omitted();
	assert_eq!(current.number(), 6);
	assert_eq!(serde_json::to_value(current).unwrap(), "structured@5");
	for previous in ["structured@3", "structured@4"] {
		assert!(serde_json::from_value::<HarnessContract>(previous.into()).is_err());
	}
}

#[test]
fn standing_text_cannot_move_the_fragment_boundary() {
	let standing = StandingInstructions {
		workspace: "Same fragment".into(),
	};
	let contract = HarnessContract::latest();
	let text = system_text(
		contract,
		&standing,
		"Check reports",
		&[
			("resident_skills", "Review changes"),
			("instructions", "Same fragment"),
		],
		"Tools index",
	);
	let start = fragments_start(contract, &standing, "Check reports");
	let segments = [
		"# Workspace instructions\n\nSame fragment",
		"# Agent instructions\n\nCheck reports",
	];
	let mut before = &text[..start];
	for segment in segments {
		before = before.split_once(segment).unwrap().1;
	}
	assert_eq!(
		text[start..].trim(),
		"Same fragment\n\nTools index\n\nReview changes"
	);
	let empty = system_text(contract, &StandingInstructions::default(), "  ", &[], "");
	assert!(!empty.contains("# Workspace instructions"));
	assert!(!empty.contains("# Agent instructions"));
	assert!(!empty.contains("# Duty"));
}
