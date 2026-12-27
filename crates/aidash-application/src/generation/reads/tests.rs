use super::*;
use crate::{
	generation::test_support,
	ports::generation::{
		reads::{GenerationPages, GenerationReadScope},
		visibility::GenerationVisibility,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{entities::Task, policy::Resource};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::Value;
use std::{
	collections::BTreeSet,
	sync::{Arc, Mutex},
	time::Duration,
};

struct State {
	rows: Vec<Request>,
	job: Option<Request>,
	denied: BTreeSet<Uuid>,
	document: Value,
	calls: Vec<String>,
	active: usize,
	commits: usize,
	rollbacks: usize,
	failure: Option<&'static str>,
	pause_page: bool,
}
struct Repository {
	principal: Principal,
	state: Arc<Mutex<State>>,
}
impl Repository {
	fn new(subject: bool) -> Self {
		let mut job = test_support::request(1);
		job.home_node = "aidash://home".into();
		job.foreign_intent = Some(serde_json::json!({}));
		Self {
			principal: if subject {
				Principal::Subject {
					tenant: "tenant".into(),
					subject: "alice".into(),
				}
			} else {
				Principal::DeploymentAdministrator
			},
			state: Arc::new(Mutex::new(State {
				rows: vec![],
				job: Some(job),
				denied: BTreeSet::new(),
				document: test_support::specification(),
				calls: vec![],
				active: 0,
				commits: 0,
				rollbacks: 0,
				failure: None,
				pause_page: false,
			})),
		}
	}
	fn seed(&self, count: usize) {
		let mut state = self.state.lock().unwrap();
		let base = state.job.as_ref().unwrap().clone();
		state.rows = (1..=count)
			.map(|i| {
				let mut row = base.clone();
				row.id = Uuid::from_u128(i as u128);
				row
			})
			.collect();
	}
	fn calls(&self) -> Vec<String> {
		self.state.lock().unwrap().calls.clone()
	}
}
struct Pages {
	state: Arc<Mutex<State>>,
	subject: bool,
}
impl Drop for Pages {
	fn drop(&mut self) {
		self.state.lock().unwrap().calls.push("pages.drop".into());
	}
}
#[async_trait]
impl GenerationPages for Pages {
	async fn page(
		&mut self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		offset: usize,
	) -> Result<Vec<Request>> {
		let pause = {
			let mut state = self.state.lock().unwrap();
			if self.subject {
				assert_eq!(state.active, 0, "no scope stays open around a page read");
			}
			state.calls.push(format!("page:{offset}"));
			if state.failure == Some("page") {
				return Err(Error::Internal("page failed".into()));
			}
			state.pause_page
		};
		if pause {
			std::future::pending::<()>().await;
		}
		Ok(self
			.state
			.lock()
			.unwrap()
			.rows
			.iter()
			.skip(offset)
			.take(200)
			.cloned()
			.collect())
	}
}
struct Scope {
	state: Arc<Mutex<State>>,
	completed: bool,
}
impl Scope {
	fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
		let mut state = self.state.lock().unwrap();
		state.calls.push("finish".into());
		state.active -= 1;
		self.completed = true;
		if result.is_ok() {
			state.commits += 1;
		} else {
			state.rollbacks += 1;
		}
		result
	}
	fn point(&self, operation: &'static str) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		assert_eq!(state.active, 1);
		state.calls.push(operation.into());
		if state.failure == Some(operation) {
			return Err(Error::Internal(format!("{operation} failed")));
		}
		Ok(())
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		if !self.completed {
			let mut state = self.state.lock().unwrap();
			state.active -= 1;
			state.rollbacks += 1;
			state.calls.push("scope.drop".into());
		}
	}
}
fn usage_value() -> Usage {
	Usage {
		used_tokens: 2000,
		inference_attempts: 3,
		embedding_calls: 4,
		embedding_call_limit: 20,
	}
}
#[async_trait]
impl GenerationReads for Repository {
	fn principal(&self) -> &Principal {
		&self.principal
	}
	async fn pages(&self) -> Result<Box<dyn GenerationPages>> {
		let mut state = self.state.lock().unwrap();
		state.calls.push("pages".into());
		if state.failure == Some("pages") {
			return Err(Error::Internal("pages failed".into()));
		}
		Ok(Box::new(Pages {
			state: self.state.clone(),
			subject: matches!(self.principal, Principal::Subject { .. }),
		}))
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationReadScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			outside.assert_current_task("GenerationReads::with_scope");
			let mut scope = {
				let mut state = self.state.lock().unwrap();
				state.calls.push("begin".into());
				state.active += 1;
				Scope {
					state: self.state.clone(),
					completed: false,
				}
			};
			let result = work(&mut scope, std::marker::PhantomData).await;
			scope.finish(result)
		})
	}
}
async fn list(repository: &dyn GenerationReads, tenant: &str) -> Result<Vec<Request>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::list(outside, repository, tenant).await,
	))
	.await
}
async fn history(repository: &dyn GenerationReads, tenant: &str, id: Uuid) -> Result<Vec<History>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::history(outside, repository, tenant, id).await,
	))
	.await
}
async fn usage(repository: &dyn GenerationReads, tenant: &str, id: Uuid) -> Result<Usage> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::usage(outside, repository, tenant, id).await,
	))
	.await
}
async fn specification(repository: &dyn GenerationReads, tenant: &str, id: Uuid) -> Result<Spec> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::specification(outside, repository, tenant, id).await,
	))
	.await
}
#[async_trait]
impl GenerationVisibility for Scope {
	fn inherited_lease(&self) -> bool {
		false
	}
	fn context(&mut self, _value: Value) {}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	async fn thread(&mut self, _id: Uuid) -> Result<Resource> {
		panic!("foreign request must not query a local thread")
	}
	async fn task(&mut self, _id: Uuid, _thread: Uuid) -> Result<Option<Task>> {
		panic!("foreign request must not query a local task")
	}
	async fn person_visible_task(&mut self, _task: &Task) -> Result<bool> {
		panic!("foreign request has a qualified remote task")
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		let mut state = self.state.lock().unwrap();
		assert_eq!(state.active, 1);
		state.calls.push(format!("decide:{action}:{}", resource.id));
		Ok(action != "generation.read"
			|| !state
				.denied
				.contains(&Uuid::parse_str(&resource.id).unwrap()))
	}
}
#[async_trait]
impl GenerationReadScope for Scope {
	async fn job(&mut self, _tenant: &str, _id: Uuid) -> Result<Option<Request>> {
		self.point("job")?;
		Ok(self.state.lock().unwrap().job.clone())
	}
	async fn history(&mut self, _tenant: &str, _id: Uuid) -> Result<Vec<History>> {
		self.point("history")?;
		Ok(vec![])
	}
	async fn usage(&mut self, _tenant: &str, _id: Uuid) -> Result<Usage> {
		self.point("usage")?;
		Ok(usage_value())
	}
	async fn specification(&mut self, _tenant: &str, _id: Uuid) -> Result<Value> {
		self.point("specification")?;
		Ok(self.state.lock().unwrap().document.clone())
	}
}

#[rstest]
#[tokio::test]
async fn subject_scan_skips_denied_rows_and_decides_each_page_in_a_scope_of_its_own() {
	let repo = Repository::new(true);
	repo.seed(550);
	repo.state.lock().unwrap().denied = (1..=300).map(Uuid::from_u128).collect();
	let rows = list(&repo, "tenant").await.unwrap();
	assert_eq!(
		rows.iter().map(|r| r.id).collect::<Vec<_>>(),
		(301..=500).map(Uuid::from_u128).collect::<Vec<_>>()
	);
	assert_eq!(
		repo.calls()
			.into_iter()
			.filter(|c| c.starts_with("page:"))
			.collect::<Vec<_>>(),
		vec!["page:0", "page:200", "page:400"]
	);
	let calls = repo.calls();
	assert_eq!(&calls[..3], ["pages", "page:0", "begin"]);
	assert_eq!(&calls[calls.len() - 2..], ["finish", "pages.drop"]);
	let state = repo.state.lock().unwrap();
	// 3 per-page scopes plus 1 final single-snapshot revalidation scope.
	assert_eq!((state.active, state.commits, state.rollbacks), (0, 4, 0));
}
#[rstest]
#[tokio::test]
async fn revoking_an_earlier_page_row_between_pages_excludes_it_from_the_response() {
	struct RevokingPages {
		state: Arc<Mutex<State>>,
		revoked: Uuid,
	}
	#[async_trait]
	impl GenerationPages for RevokingPages {
		async fn page(
			&mut self,
			_outside: &mut crate::OutsideTx,
			_tenant: &str,
			offset: usize,
		) -> Result<Vec<Request>> {
			if offset == 200 {
				self.state.lock().unwrap().denied.insert(self.revoked);
			}
			Ok(self
				.state
				.lock()
				.unwrap()
				.rows
				.iter()
				.skip(offset)
				.take(200)
				.cloned()
				.collect())
		}
	}
	struct RevokingRepo {
		inner: Repository,
		revoked: Uuid,
	}
	#[async_trait]
	impl GenerationReads for RevokingRepo {
		fn principal(&self) -> &Principal {
			self.inner.principal()
		}
		async fn pages(&self) -> Result<Box<dyn GenerationPages>> {
			Ok(Box::new(RevokingPages {
				state: Arc::clone(&self.inner.state),
				revoked: self.revoked,
			}))
		}
		fn with_scope<'o>(
			&'o self,
			outside: &'o mut crate::OutsideTx,
			work: Box<
				dyn for<'s> FnOnce(
						&'s mut dyn GenerationReadScope,
						crate::outside_tx::Within<'s, 'o>,
					) -> futures_util::future::BoxFuture<'s, Result<()>>
					+ Send
					+ 'o,
			>,
		) -> futures_util::future::BoxFuture<'o, Result<()>> {
			self.inner.with_scope(outside, work)
		}
	}
	let inner = Repository::new(true);
	inner.seed(250);
	let revoked = Uuid::from_u128(1);
	let kept = Uuid::from_u128(201);
	// Make page 1 return fewer than 200 visible rows so page 2 is fetched.
	inner.state.lock().unwrap().denied = (2..=200).map(Uuid::from_u128).collect();
	let repo = RevokingRepo { inner, revoked };
	let rows = list(&repo, "tenant").await.unwrap();
	let ids = rows.iter().map(|r| r.id).collect::<Vec<_>>();
	assert!(!ids.contains(&revoked), "revoked row A must not leak");
	assert!(ids.contains(&kept), "still-authorized row B must remain");
}
#[rstest]
#[tokio::test]
async fn a_deployment_administrator_reads_no_generation_request() {
	let repo = Repository::new(false);
	repo.seed(5);
	assert!(matches!(
		list(&repo, "tenant").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
	for operation in ["history", "usage", "specification"] {
		assert!(matches!(
			detail(&repo, "tenant", operation).await,
			Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
		));
	}
	assert!(!repo.calls().contains(&"begin".into()));
	assert!(!repo.calls().iter().any(|c| c.starts_with("page:")));
}
#[rstest]
#[tokio::test]
async fn all_denied_pages_exhaust_without_repeating_or_skipping_a_cursor() {
	let repo = Repository::new(true);
	repo.seed(400);
	repo.state.lock().unwrap().denied = (1..=400).map(Uuid::from_u128).collect();
	assert!(list(&repo, "tenant").await.unwrap().is_empty());
	assert_eq!(
		repo.calls()
			.into_iter()
			.filter(|c| c.starts_with("page:"))
			.collect::<Vec<_>>(),
		vec!["page:0", "page:200", "page:400"]
	);
}
#[rstest]
#[tokio::test]
async fn cross_tenant_list_acquires_the_existing_page_owner_without_querying_rows_or_authority() {
	let repo = Repository::new(true);
	assert!(matches!(
		list(&repo, "other").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(repo.calls(), vec!["pages", "pages.drop"]);
}
#[rstest]
#[tokio::test]
async fn page_owner_failure_preserves_the_original_error_before_tenant_dispatch() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().failure = Some("pages");
	assert!(
		matches!(list(&repo,"other").await,Err(Error::Internal(message)) if message=="pages failed")
	);
	assert_eq!(repo.calls(), vec!["pages"]);
}
#[rstest]
#[tokio::test]
async fn a_page_that_fails_opens_no_subject_scope() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().failure = Some("page");
	assert!(
		matches!(list(&repo,"tenant").await,Err(Error::Internal(message)) if message=="page failed")
	);
	assert_eq!(repo.calls(), vec!["pages", "page:0", "pages.drop"]);
	let state = repo.state.lock().unwrap();
	assert_eq!((state.active, state.commits, state.rollbacks), (0, 0, 0));
}
#[rstest]
#[tokio::test]
async fn cancelling_a_page_read_releases_its_owner_and_opens_no_subject_scope() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().pause_page = true;
	assert!(
		tokio::time::timeout(Duration::from_millis(10), list(&repo, "tenant"))
			.await
			.is_err()
	);
	let state = repo.state.lock().unwrap();
	assert_eq!((state.active, state.commits, state.rollbacks), (0, 0, 0));
	assert_eq!(state.calls, ["pages", "page:0", "pages.drop"]);
}
async fn detail(repo: &Repository, tenant: &str, operation: &str) -> Result<()> {
	match operation {
		"history" => history(repo, tenant, Uuid::from_u128(1)).await.map(|_| ()),
		"usage" => usage(repo, tenant, Uuid::from_u128(1)).await.map(|_| ()),
		"specification" => specification(repo, tenant, Uuid::from_u128(1))
			.await
			.map(|_| ()),
		_ => panic!("unknown operation"),
	}
}
#[rstest]
#[case("history")]
#[case("usage")]
#[case("specification")]
#[tokio::test]
async fn direct_subject_detail_requires_current_visibility_before_any_ledger_read(
	#[case] operation: &str,
) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().denied.insert(Uuid::from_u128(1));
	assert!(matches!(
		detail(&repo, "tenant", operation).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(!repo.calls().iter().any(|c| c == operation));
	assert_eq!(repo.calls().last().unwrap(), "finish");
	assert_eq!(repo.state.lock().unwrap().rollbacks, 1);
}
#[rstest]
#[case("history")]
#[case("usage")]
#[case("specification")]
#[tokio::test]
async fn missing_subject_request_returns_forbidden_and_never_reads_detail(#[case] operation: &str) {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().job = None;
	assert!(matches!(
		detail(&repo, "tenant", operation).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(repo.calls(), vec!["begin", "job", "finish"]);
}
#[rstest]
#[case("history")]
#[case("usage")]
#[case("specification")]
#[tokio::test]
async fn cross_tenant_detail_rejects_before_authority_or_ledger_query(#[case] operation: &str) {
	let repo = Repository::new(true);
	assert!(matches!(
		detail(&repo, "other", operation).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(repo.calls().is_empty());
}
#[rstest]
#[tokio::test]
async fn usage_and_pinned_specification_preserve_the_saved_contract() {
	let repo = Repository::new(true);
	let usage = usage(&repo, "tenant", Uuid::from_u128(1)).await.unwrap();
	assert_eq!(
		serde_json::to_value(usage).unwrap(),
		serde_json::to_value(usage_value()).unwrap()
	);
	let spec = specification(&repo, "tenant", Uuid::from_u128(1))
		.await
		.unwrap();
	assert_eq!(
		serde_json::to_value(spec).unwrap(),
		test_support::specification()
	);
	assert_eq!(repo.state.lock().unwrap().commits, 2);
}
#[rstest]
#[tokio::test]
async fn malformed_pinned_specification_retains_json_failure() {
	let repo = Repository::new(true);
	repo.state.lock().unwrap().document = serde_json::json!({"corrupt":true});
	assert!(matches!(
		specification(&repo, "tenant", Uuid::from_u128(1)).await,
		Err(Error::Json(_))
	));
	assert_eq!(repo.state.lock().unwrap().rollbacks, 1);
}
