use super::*;
use rstest::rstest;

#[rstest]
#[case::top("report.pdf", "shared/drive/report.pdf")]
#[case::nested("books/strategy/part-1.pdf", "shared/drive/books/strategy/part-1.pdf")]
fn copies_land_under_the_shared_drive_directory(#[case] path: &str, #[case] expected: &str) {
	assert_eq!(destination(path).unwrap(), expected);
}

#[rstest]
#[case::parent("../escape.txt")]
#[case::empty("")]
fn a_path_outside_the_drive_is_refused(#[case] path: &str) {
	assert!(destination(path).is_err());
}

#[test]
fn the_input_names_a_key_and_one_drive_file() {
	let input: Copy = serde_json::from_value(json!({
		"idempotency_key": Uuid::nil(),
		"drive": {"node": "team", "path": "books/a.pdf", "version": 3}
	}))
	.unwrap();
	assert_eq!(input.drive.path, "books/a.pdf");
	assert!(
		serde_json::from_value::<Copy>(json!({
			"idempotency_key": Uuid::nil(),
			"drive": {"node": "team", "path": "a"},
			"destination": "elsewhere"
		}))
		.is_err()
	);
}

/// A copy whose phases record what ran and end as told.
#[derive(Default)]
struct Script {
	answer: Option<Value>,
	open_fails: bool,
	stream_fails: bool,
	stream_unavailable: bool,
	empty_fails: bool,
	completion: Option<Value>,
	ran: Vec<&'static str>,
}

#[async_trait::async_trait]
impl CopyPhases for Script {
	type Admitted = ();
	type Reader = ();
	async fn admit(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<std::result::Result<(), Value>> {
		self.ran.push("admit");
		Ok(self.answer.clone().map_or(Ok(()), Err))
	}
	async fn open(&mut self, _: &mut aidash_application::OutsideTx, _: &()) -> Result<()> {
		self.ran.push("open");
		if self.open_fails {
			return Err(Error::NotFound("Drive file bytes not found".into()));
		}
		Ok(())
	}
	async fn stream(
		&mut self,
		_: &mut aidash_application::OutsideTx,
		_: &(),
		_: (),
	) -> Result<u64> {
		self.ran.push("stream");
		if self.stream_unavailable {
			return Err(Error::Unavailable("store".into()));
		}
		if self.stream_fails {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(4)
	}
	async fn complete(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: &(),
		_: u64,
	) -> Result<Value> {
		self.ran.push("complete");
		self.completion.clone().ok_or_else(|| {
			super::super::tools::because(aidash_domain::drive::refusal::DriveReason::RunNotActive)
		})
	}
	fn destination(&self, _: &()) -> String {
		"shared/drive/a.txt".into()
	}
	async fn empty(&mut self, _: &mut aidash_application::OutsideTx, _: &()) -> Result<()> {
		self.ran.push("empty");
		if self.empty_fails {
			return Err(Error::Unavailable("pod".into()));
		}
		Ok(())
	}
}

#[tokio::test]
async fn a_completed_copy_keeps_its_bytes() {
	let mut script = Script {
		completion: Some(json!({"status": "completed"})),
		..Default::default()
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, &mut script).await,
	))
	.await
	.unwrap();
	assert_eq!(value["status"], "completed");
	assert_eq!(script.ran, ["admit", "open", "stream", "complete"]);
}

#[tokio::test]
async fn an_answer_at_admission_copies_nothing() {
	let mut script = Script {
		answer: Some(would_disclose()),
		..Default::default()
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, &mut script).await,
	))
	.await
	.unwrap();
	assert_eq!(value, would_disclose());
	assert_eq!(script.ran, ["admit"]);
}

#[tokio::test]
async fn a_copy_refused_on_its_second_admission_is_emptied() {
	// The audience widened while the bytes moved.
	let mut script = Script {
		completion: Some(would_disclose()),
		..Default::default()
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, &mut script).await,
	))
	.await
	.unwrap();
	assert_eq!(value["status"], "refused", "{value}");
	assert_eq!(value["error"]["code"], "copy_would_disclose", "{value}");
	assert_eq!(value["part_committed"], true, "{value}");
	assert_eq!(script.ran, ["admit", "open", "stream", "complete", "empty"]);
}

#[rstest]
#[case::run_stopped(false, "run_not_active")]
#[case::write_failed(true, "drive_conflict")]
#[tokio::test]
async fn a_copy_that_fails_after_its_bytes_began_is_emptied(
	#[case] stream_fails: bool,
	#[case] code: &str,
) {
	let mut script = Script {
		stream_fails,
		..Default::default()
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, &mut script).await,
	))
	.await
	.unwrap();
	assert_eq!(value["error"]["code"], code, "{value}");
	assert_eq!(value["part_committed"], true, "{value}");
	assert_eq!(
		value["refusal"]["data"]["drive"]["copy_undone"]["emptied"], true,
		"{value}"
	);
	assert_eq!(script.ran.last(), Some(&"empty"));
}

#[tokio::test]
async fn a_copy_that_could_not_be_emptied_says_so() {
	let mut script = Script {
		stream_fails: true,
		empty_fails: true,
		..Default::default()
	};
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, &mut script).await,
	))
	.await
	.unwrap();
	assert_eq!(
		value["refusal"]["data"]["drive"]["copy_undone"]["emptied"], false,
		"{value}"
	);
}

#[tokio::test]
async fn a_failure_that_is_no_refusal_stays_an_error_after_emptying() {
	let mut script = Script {
		stream_unavailable: true,
		..Default::default()
	};
	assert!(matches!(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| three_phases(outside, &mut script).await,
		))
		.await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(script.ran.last(), Some(&"empty"));
}

#[tokio::test]
async fn a_copy_that_could_not_open_its_file_leaves_an_earlier_copy_alone() {
	let mut script = Script {
		open_fails: true,
		..Default::default()
	};
	assert!(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| three_phases(outside, &mut script).await,
		))
		.await
		.is_err()
	);
	assert_eq!(script.ran, ["admit", "open"]);
}
