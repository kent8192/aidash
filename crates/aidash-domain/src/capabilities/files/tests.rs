use super::*;
use rstest::rstest;

#[rstest]
#[case::no_run(None, WINDOW_READ_FLOOR_BYTES)]
#[case::small_window(Some(32_000), WINDOW_READ_FLOOR_BYTES)]
#[case::eighth_of_the_window(Some(400_000), 50_000)]
#[case::large_window(Some(16_000_000), WINDOW_READ_CAP_BYTES)]
fn a_read_takes_an_eighth_of_the_window_between_the_floor_and_the_cap(
	#[case] window: Option<usize>,
	#[case] expected: usize,
) {
	assert_eq!(window_read_bytes(window), expected);
}

#[test]
fn the_read_size_converts_tokens_with_the_harness_estimator() {
	let window = 1_000_000;
	let bytes = window_read_bytes(Some(window));
	assert_eq!(
		crate::context::estimated_tokens(&"x".repeat(bytes)),
		window / WINDOW_READ_SHARE
	);
}

#[test]
fn a_cursor_stops_holding_once_one_of_its_files_changed() {
	let file = |version, digest: &str| MountedFile {
		scope: FileScope::WorkspaceFiles,
		file_id: Uuid::from_u128(1),
		version,
		path: "plan.md".into(),
		digest: digest.into(),
		size: 1,
		media_type: "text/plain".into(),
	};
	let before = searched(&[file(1, "a")]);
	assert_eq!(before, searched(&[file(1, "a")]));
	assert_ne!(before, searched(&[file(2, "b")]));
	assert_ne!(before, searched(&[file(1, "a"), file(1, "a")]));
}
