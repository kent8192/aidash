use super::*;
use crate::ports::authorization::visibility::provenance::{LocalOutputScope, OutputScope};
use async_trait::async_trait;
use rstest::rstest;

#[derive(Default)]
struct Scope {
	grants: Vec<Uuid>,
	producers: Vec<Uuid>,
	denied: Option<Uuid>,
	silent: Option<Uuid>,
	row_silence: Option<String>,
	fail: Option<&'static str>,
	calls: Vec<String>,
	scopes: Vec<(Uuid, String, Uuid)>,
	reader: Option<Uuid>,
}
impl Scope {
	fn touch(&mut self, name: &'static str) -> Result<()> {
		self.calls.push(name.into());
		if self.fail == Some(name) {
			return Err(Error::Port(Box::new(std::io::Error::other(
				"output adapter fault",
			))));
		}
		Ok(())
	}
}
impl crate::ports::authorization::visibility::RowOutcome for Scope {
	fn row_silence(&self) -> Option<String> {
		self.row_silence.clone()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.row_silence.take()
	}
	fn set_row_silence(&mut self, node: Option<String>) {
		self.row_silence = node;
	}
}
#[async_trait]
impl LocalOutputScope for Scope {
	fn reading_run(&self) -> Option<Uuid> {
		self.reader
	}
	async fn producers(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>> {
		self.touch("producers")?;
		self.scopes.push((thread, kind.into(), id));
		Ok(self.producers.clone())
	}
	async fn producer_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		self.touch("producer")?;
		self.calls.push(format!("producer:{run}"));
		if self.silent == Some(run) {
			self.row_silence = Some("aidash://other/silent".into());
			return Ok(false);
		}
		Ok(self.denied != Some(run))
	}
}
#[async_trait]
impl OutputScope for Scope {
	async fn remote_grants(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>> {
		self.touch("grants")?;
		self.scopes.push((thread, kind.into(), id));
		Ok(self.grants.clone())
	}
	async fn grant_visible(&mut self, grant: Uuid) -> Result<bool> {
		self.touch("grant")?;
		self.calls.push(format!("grant:{grant}"));
		if self.silent == Some(grant) {
			self.row_silence = Some("aidash://other/silent".into());
			return Ok(false);
		}
		Ok(self.denied != Some(grant))
	}
}
fn fixture() -> Scope {
	Scope {
		grants: vec![Uuid::from_u128(1), Uuid::from_u128(2)],
		producers: vec![Uuid::from_u128(3), Uuid::from_u128(4)],
		..Scope::default()
	}
}

#[rstest]
#[case(1)]
#[case(2)]
#[tokio::test]
async fn denied_remote_grants_stop_before_any_local_producer_lookup(#[case] denied: u128) {
	let mut scope = fixture();
	scope.denied = Some(Uuid::from_u128(denied));
	assert!(
		!output_visible(
			&mut scope,
			Uuid::from_u128(5),
			"message",
			Uuid::from_u128(6)
		)
		.await
		.unwrap()
	);
	assert!(!scope.calls.contains(&"producers".into()));
	assert_eq!(
		scope.calls.iter().filter(|c| c.as_str() == "grant").count(),
		denied as usize
	);
}

#[rstest]
#[tokio::test]
async fn the_native_local_reader_checks_only_its_local_producer_journal() {
	let mut scope = fixture();
	scope.denied = Some(Uuid::from_u128(1));
	assert!(
		local_output_visible(
			&mut scope,
			Uuid::from_u128(5),
			"artifact",
			Uuid::from_u128(6)
		)
		.await
		.unwrap()
	);
	assert!(!scope.calls.contains(&"grants".into()));
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|c| c.as_str() == "producer")
			.count(),
		2
	);
}

#[rstest]
#[case(1, 3)]
#[case(3, 4)]
#[tokio::test]
async fn a_silent_provenance_does_not_hide_a_separate_refusal(
	#[case] silent: u128,
	#[case] denied: u128,
) {
	let mut scope = fixture();
	scope.silent = Some(Uuid::from_u128(silent));
	scope.denied = Some(Uuid::from_u128(denied));
	assert!(
		!output_visible(
			&mut scope,
			Uuid::from_u128(5),
			"artifact",
			Uuid::from_u128(6)
		)
		.await
		.unwrap()
	);
	assert!(scope.row_silence.is_none());
}

/// #1058 decision 4: a Run sees its own outputs even when a walk of its Read
/// dependencies would stop; the other producers are still walked.
#[rstest]
#[case::reader_refused(3, true)]
#[case::other_refused(4, false)]
#[tokio::test]
async fn the_reading_run_is_not_walked_as_a_producer(#[case] denied: u128, #[case] visible: bool) {
	let mut scope = Scope {
		producers: vec![Uuid::from_u128(3), Uuid::from_u128(4)],
		denied: Some(Uuid::from_u128(denied)),
		reader: Some(Uuid::from_u128(3)),
		..Scope::default()
	};
	assert_eq!(
		local_output_visible(
			&mut scope,
			Uuid::from_u128(5),
			"message",
			Uuid::from_u128(6)
		)
		.await
		.unwrap(),
		visible
	);
	assert_eq!(
		scope.calls,
		vec![
			"producers".to_owned(),
			"producer".into(),
			format!("producer:{}", Uuid::from_u128(4))
		]
	);
}
