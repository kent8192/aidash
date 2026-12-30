use super::*;
use crate::Error;
use async_trait::async_trait;
use rstest::{fixture, rstest};
use serde_json::json;
use std::sync::Mutex;
struct Repository {
	remote: bool,
	fail: Option<&'static str>,
	calls: Mutex<Vec<String>>,
	admitted: Mutex<Option<(Uuid, String)>>,
	summary: Mutex<Vec<bool>>,
}
#[fixture]
fn repository() -> Repository {
	Repository {
		remote: false,
		fail: None,
		calls: Mutex::new(vec![]),
		admitted: Mutex::new(None),
		summary: Mutex::new(vec![]),
	}
}
#[fixture]
fn request() -> ModelRequest {
	ModelRequest {
		provider_tools: vec![],
		instructions: "system".into(),
		context: json!({"text":"東京"}).into(),
		tools: vec![],
		max_output_tokens: Some(4096),
		response_format: None,
		media_anchors: Default::default(),
		content_parts: vec![],
		cache_scope: None,
		cache_breakpoints: false,
		cache_ttl: None,
		tool_choice_none: false,
		in_history_exposure: false,
		routing_run: None,
		input_format: Default::default(),
	}
}
fn attempt() -> Uuid {
	Uuid::from_u128(1)
}
impl Repository {
	fn record(&self, name: &str) -> Result<()> {
		self.calls.lock().unwrap().push(name.into());
		if self.fail == Some(name) {
			return Err(Error::Port(Box::new(std::io::Error::other(format!(
				"{name} fault"
			)))));
		}
		Ok(())
	}
}
async fn admit(
	repository: &Repository,
	attempt: Uuid,
	request: &ModelRequest,
) -> Result<Option<u64>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::admit(outside, repository, attempt, request).await,
	))
	.await
}
#[async_trait]
impl InferenceAdmissionRepository<u64> for Repository {
	async fn local_attribution(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Option<u64>> {
		Ok(None)
	}
	fn remote(&self) -> bool {
		self.remote
	}
	async fn admit_remote(
		&self,
		_outside: &mut crate::OutsideTx,
		attempt: Uuid,
		digest: String,
		summary: bool,
	) -> Result<u64> {
		self.record("remote")?;
		self.summary.lock().unwrap().push(summary);
		*self.admitted.lock().unwrap() = Some((attempt, digest));
		Ok(9)
	}
}
#[rstest]
#[tokio::test]
async fn local_inference_needs_no_token_reservation(repository: Repository, request: ModelRequest) {
	assert!(
		admit(&repository, attempt(), &request)
			.await
			.unwrap()
			.is_none()
	);
	assert!(repository.calls.lock().unwrap().is_empty());
}
#[rstest]
#[tokio::test]
async fn home_admission_binds_attempt_and_digest(
	mut repository: Repository,
	request: ModelRequest,
) {
	repository.remote = true;
	assert_eq!(
		admit(&repository, attempt(), &request).await.unwrap(),
		Some(9)
	);
	assert_eq!(*repository.calls.lock().unwrap(), vec!["remote"]);
	assert_eq!(*repository.summary.lock().unwrap(), vec![false]);
	assert_eq!(
		*repository.admitted.lock().unwrap(),
		Some((attempt(), request.inference_digest()))
	);
}

#[rstest]
#[tokio::test]
async fn home_admission_identifies_a_summary_request(
	mut repository: Repository,
	mut request: ModelRequest,
) {
	repository.remote = true;
	request.response_format =
		Some(aidash_domain::context::summary::SummaryContent::response_format());
	admit(&repository, attempt(), &request).await.unwrap();
	assert_eq!(*repository.summary.lock().unwrap(), vec![true]);
}
#[rstest]
#[case::home("remote", true)]
#[tokio::test]
async fn an_admission_fault_preserves_its_identity_without_switching_accounting_mode(
	mut repository: Repository,
	request: ModelRequest,
	#[case] boundary: &'static str,
	#[case] remote: bool,
) {
	repository.remote = remote;
	repository.fail = Some(boundary);
	let Error::Port(error) = admit(&repository, attempt(), &request).await.err().unwrap() else {
		panic!("expected admission fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		format!("{boundary} fault")
	);
	assert_eq!(
		*repository.calls.lock().unwrap(),
		match boundary {
			"remote" => vec!["remote"],
			_ => vec!["local"],
		}
	);
	assert_eq!(*repository.admitted.lock().unwrap(), None);
}
