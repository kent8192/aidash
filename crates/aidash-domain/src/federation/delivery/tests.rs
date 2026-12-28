use super::*;
use rstest::rstest;

fn file(path: &str, size: u64) -> File {
	File {
		path: path.into(),
		digest: "a".repeat(64),
		size,
		media_type: "text/plain".into(),
	}
}
fn message(descriptions: &[(&str, &str)]) -> Purpose {
	Purpose::Message {
		content: "done".into(),
		descriptions: descriptions
			.iter()
			.map(|(path, text)| ((*path).into(), (*text).into()))
			.collect(),
	}
}

#[rstest]
#[case::path("../a.txt")]
#[case::absolute("/a.txt")]
#[case::backslash("a\\b")]
fn a_path_that_leaves_its_directory_is_refused(#[case] path: &str) {
	assert!(validate(&message(&[]), &[file(path, 1)]).is_err());
}
#[rstest]
fn a_message_describes_each_image_and_bounds_its_text() {
	let mut picture = file("p.png", 3);
	picture.media_type = "image/png".into();
	assert!(validate(&message(&[]), std::slice::from_ref(&picture)).is_err());
	assert!(
		validate(
			&message(&[("p.png", "a chart")]),
			std::slice::from_ref(&picture)
		)
		.is_ok()
	);
	// Files may travel without text, but the text is bounded as a message's is.
	let blank = Purpose::Message {
		content: String::new(),
		descriptions: BTreeMap::new(),
	};
	assert!(validate(&blank, &[file("a.txt", 1)]).is_ok());
	let long = Purpose::Message {
		content: "x".repeat(64_001),
		descriptions: BTreeMap::new(),
	};
	assert!(validate(&long, &[file("a.txt", 1)]).is_err());
	// A description of a file that is not attached has nothing to describe.
	assert!(validate(&message(&[("other.png", "x")]), &[file("a.txt", 1)]).is_err());
}
#[rstest]
fn the_input_digest_binds_the_message_the_manifest_and_the_grant() {
	let (grant, admission) = (Uuid::new_v4(), Uuid::new_v4());
	let files = vec![file("a.txt", 1)];
	let base = input_digest(grant, admission, "k", &message(&[]), &files);
	assert_eq!(
		base,
		input_digest(grant, admission, "k", &message(&[]), &files)
	);
	let different = Purpose::Message {
		content: "different".into(),
		descriptions: BTreeMap::new(),
	};
	assert_ne!(
		base,
		input_digest(grant, admission, "k", &different, &files)
	);
	assert_ne!(
		base,
		input_digest(grant, admission, "k", &message(&[]), &[file("b.txt", 1)])
	);
	assert_ne!(
		base,
		input_digest(Uuid::new_v4(), admission, "k", &message(&[]), &files)
	);
}

#[rstest]
fn only_the_committed_receipt_of_this_delivery_with_every_file_confirms_it() {
	let id = Uuid::new_v4();
	let files = vec![file("a.txt", 3), file("b.txt", 4)];
	let reply = |state: &str, id: Uuid, files: serde_json::Value| json!({"state":state,"transfer_id":id,"receipt":{"files":files}});
	let both = json!([
		{"digest":"a".repeat(64),"size":3},
		{"digest":"a".repeat(64),"size":4},
	]);
	assert!(receipt_matches(
		id,
		&files,
		&reply("committed", id, both.clone())
	));
	assert!(!receipt_matches(
		id,
		&files,
		&reply("staging", id, both.clone())
	));
	assert!(!receipt_matches(
		id,
		&files,
		&reply("committed", Uuid::new_v4(), both)
	));
	let short = json!([{"digest":"a".repeat(64),"size":3}]);
	assert!(!receipt_matches(id, &files, &reply("committed", id, short)));
	let altered = json!([
		{"digest":"a".repeat(64),"size":3},
		{"digest":"b".repeat(64),"size":4},
	]);
	assert!(!receipt_matches(
		id,
		&files,
		&reply("committed", id, altered)
	));
	assert!(!receipt_matches(
		id,
		&files,
		&json!({"state":"committed","transfer_id":id})
	));
}
