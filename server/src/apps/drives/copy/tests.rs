use super::*;
use rstest::rstest;

#[rstest]
#[case::parent("../escape.txt")]
#[case::empty("")]
fn a_path_outside_the_drive_is_refused(#[case] path: &str) {
	assert!(destination(path).is_err());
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
