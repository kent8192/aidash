use super::*;
use std::sync::{Arc, Mutex};

/// A send whose phases record what ran, and whose staged files record when
/// they are removed.
struct Script {
	files: usize,
	posted: bool,
	stage_fails_at: Option<usize>,
	refused: bool,
	log: Arc<Mutex<Vec<String>>>,
}

struct Staged(usize, Arc<Mutex<Vec<String>>>);

impl Drop for Staged {
	fn drop(&mut self) {
		self.1.lock().unwrap().push(format!("removed {}", self.0));
	}
}

impl Script {
	fn new(files: usize) -> Self {
		Self {
			files,
			posted: false,
			stage_fails_at: None,
			refused: false,
			log: Default::default(),
		}
	}
	fn ran(&self) -> Vec<String> {
		self.log.lock().unwrap().clone()
	}
}

#[async_trait::async_trait]
impl SendPhases for Script {
	type Admitted = ();
	type Staged = Staged;
	async fn admit(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<Option<()>> {
		self.log.lock().unwrap().push("admit".into());
		Ok((!self.posted).then_some(()))
	}
	fn files(&self, _: &()) -> usize {
		self.files
	}
	async fn stage(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: &(),
		index: usize,
	) -> Result<Staged> {
		self.log.lock().unwrap().push(format!("stage {index}"));
		if self.stage_fails_at == Some(index) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(Staged(index, self.log.clone()))
	}
	async fn complete(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: &(),
		staged: Vec<Staged>,
	) -> Result<()> {
		self.log
			.lock()
			.unwrap()
			.push(format!("complete {}", staged.len()));
		if self.refused {
			return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
		}
		Ok(())
	}
}

async fn run_three_phases(script: &mut Script) -> Result<()> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| three_phases(outside, script).await,
	))
	.await
}

#[tokio::test]
async fn a_message_admits_streams_with_no_transaction_and_admits_again() {
	let mut script = Script::new(2);
	run_three_phases(&mut script).await.unwrap();
	assert_eq!(
		script.ran(),
		[
			"admit",
			"stage 0",
			"stage 1",
			"complete 2",
			"removed 0",
			"removed 1"
		]
	);
}

#[tokio::test]
async fn a_message_already_sent_streams_nothing() {
	let mut script = Script::new(2);
	script.posted = true;
	run_three_phases(&mut script).await.unwrap();
	assert_eq!(script.ran(), ["admit"]);
}

#[tokio::test]
async fn a_refused_completion_leaves_no_staged_file() {
	let mut script = Script::new(2);
	script.refused = true;
	let refused = run_three_phases(&mut script).await;
	assert!(
		matches!(&refused, Err(Error::Conflict(message)) if message == "RUN_NOT_ACTIVE"),
		"{refused:?}"
	);
	assert_eq!(
		script.ran(),
		[
			"admit",
			"stage 0",
			"stage 1",
			"complete 2",
			"removed 0",
			"removed 1"
		]
	);
}

#[tokio::test]
async fn a_file_that_does_not_match_its_digest_removes_what_streamed() {
	let mut script = Script::new(3);
	script.stage_fails_at = Some(1);
	assert!(run_three_phases(&mut script).await.is_err());
	assert_eq!(script.ran(), ["admit", "stage 0", "stage 1", "removed 0"]);
}

#[test]
fn each_effect_of_a_call_has_its_own_stable_id() {
	let run = Uuid::from_u128(7);
	assert_eq!(operation_id(run, "k", 0), operation_id(run, "k", 0));
	assert_ne!(operation_id(run, "k", 0), operation_id(run, "k", 8));
	assert_ne!(operation_id(run, "k", 0), operation_id(run, "j", 0));
}
