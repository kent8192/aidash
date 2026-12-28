use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Error, OutsideTx, Result,
	authorization::{Authorization, Snapshot},
	outside_tx::Within,
	ports::{AuthorizationScope, AuthorizationStore, AuthorizationTransaction},
};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::json;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

async fn test_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	OutsideTx::with_owner(OutsideTx::with_root(|_| {}, work)).await
}

#[derive(Default)]
struct State {
	begun: usize,
	committed: usize,
	rolled_back: usize,
	decisions: Vec<Decision>,
}

struct Store {
	state: Arc<Mutex<State>>,
	fail_audit: bool,
}

struct Transaction {
	state: Arc<Mutex<State>>,
	decisions: Vec<Decision>,
	fail_audit: bool,
	committed: bool,
}

fn bundle() -> PolicyBundle {
	serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": {"worker": {"kind": "agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},
		"policies": [{"id":"read", "effect":"allow", "subjects":{"any":true},
			"actions":["thread.read"], "resources":{"kinds":["thread"]}}]
	}))
	.unwrap()
}

fn evaluation() -> Evaluation {
	serde_json::from_value(json!({
		"subject":"worker", "action":"thread.read",
		"resource":{"tenant":"acme", "kind":"thread", "id":"thread-1"},
		"environment":{}
	}))
	.unwrap()
}

impl AuthorizationStore for Store {
	fn with_transaction<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		scope: &'o TenancyScope,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn AuthorizationTransaction,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			assert_eq!(scope, &TenancyScope::tenant("acme").unwrap());
			self.state.lock().unwrap().begun += 1;
			let mut transaction = Transaction {
				state: self.state.clone(),
				decisions: Vec::new(),
				fail_audit: self.fail_audit,
				committed: false,
			};
			let result = work(&mut transaction, PhantomData).await;
			if result.is_ok() {
				let mut state = transaction.state.lock().unwrap();
				state.committed += 1;
				state.decisions.append(&mut transaction.decisions);
				transaction.committed = true;
			}
			result
		})
	}
}

#[async_trait]
impl AuthorizationScope for Transaction {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot> {
		assert_eq!(tenant, "acme");
		Ok(Snapshot {
			revision: 7,
			bundle: bundle(),
		})
	}

	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		assert_eq!(tenant, "acme");
		assert_eq!(input.subject, "worker");
		if self.fail_audit {
			return Err(Error::Internal("audit storage unavailable".into()));
		}
		self.decisions.push(decision.clone());
		Ok(())
	}
}

#[async_trait]
impl AuthorizationTransaction for Transaction {
	async fn replace(&mut self, _: &str, _: i64, _: &PolicyBundle, _: &str) -> Result<i64> {
		Err(Error::Conflict(
			"replacement is not expected in this fixture".into(),
		))
	}
}

impl Drop for Transaction {
	fn drop(&mut self) {
		if !self.committed {
			self.state.lock().unwrap().rolled_back += 1;
		}
	}
}

#[rstest::rstest]
#[case(false, true)]
#[case(true, false)]
#[tokio::test]
async fn decision_and_audit_commit_together(#[case] fail_audit: bool, #[case] succeeds: bool) {
	// Arrange: transaction writes stay private until the same transaction commits.
	let state = Arc::new(Mutex::new(State::default()));
	let service = Authorization::new(Arc::new(Store {
		state: state.clone(),
		fail_audit,
	}));

	// Act: the worker identity uses exactly the same use case as an HTTP caller.
	let result =
		test_root(async |outside| service.evaluate(outside, "acme", &evaluation()).await).await;

	// Assert: an audit failure cannot expose an unaudited successful decision.
	assert_eq!(result.is_ok(), succeeds);
	let state = state.lock().unwrap();
	assert_eq!(state.begun, 1);
	assert_eq!(state.committed, usize::from(succeeds));
	assert_eq!(state.rolled_back, usize::from(!succeeds));
	if let Ok(decision) = result {
		assert!(decision.allowed);
		assert_eq!(decision.revision, 7);
		assert_eq!(state.decisions.len(), 1);
		assert_eq!(state.decisions[0].revision, decision.revision);
	} else {
		assert!(state.decisions.is_empty());
	}
}

#[rstest::rstest]
#[tokio::test]
async fn simulation_has_no_decision_audit() {
	let state = Arc::new(Mutex::new(State::default()));
	let service = Authorization::new(Arc::new(Store {
		state: state.clone(),
		fail_audit: true,
	}));

	let decision =
		test_root(async |outside| service.simulate(outside, "acme", &evaluation()).await)
			.await
			.unwrap();

	assert!(decision.allowed);
	assert_eq!(decision.revision, 7);
	assert!(state.lock().unwrap().decisions.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn invalid_replacement_never_opens_a_transaction() {
	let state = Arc::new(Mutex::new(State::default()));
	let service = Authorization::new(Arc::new(Store {
		state: state.clone(),
		fail_audit: false,
	}));

	let result = test_root(async |outside| {
		service
			.replace(outside, "other", 7, bundle(), "deployment_administrator")
			.await
	})
	.await;

	assert!(matches!(result, Err(Error::Invalid(_))));
	assert_eq!(state.lock().unwrap().begun, 0);
}

#[rstest::rstest]
#[case("thread.read", true)]
#[case("thread.delete", false)]
#[tokio::test]
async fn borrowed_authorization_leaves_commit_to_the_protected_effect(
	#[case] action: &str,
	#[case] allowed: bool,
) {
	// Arrange: the enclosing use case owns both its write and authorization.
	let state = Arc::new(Mutex::new(State::default()));
	let store = Store {
		state: state.clone(),
		fail_audit: false,
	};
	let mut input = evaluation();
	input.action = action.into();
	let scope = TenancyScope::tenant("acme").unwrap();

	// Act: evaluating through a borrowed scope cannot finish the transaction.
	let decision = test_root(async |outside| {
		let slot = Arc::new(Mutex::new(None::<Decision>));
		let slot_for_work = Arc::clone(&slot);
		let state_for_check = state.clone();
		store
			.with_transaction(
				outside,
				&scope,
				Box::new(move |transaction, _within| {
					Box::pin(async move {
						let decision =
							Authorization::evaluate_in(transaction, "acme", &input).await?;
						assert_eq!(state_for_check.lock().unwrap().committed, 0);
						assert!(state_for_check.lock().unwrap().decisions.is_empty());
						*slot_for_work.lock().unwrap() = Some(decision);
						Ok(())
					})
				}),
			)
			.await
			.unwrap();
		slot.lock().unwrap().take().unwrap()
	})
	.await;

	// Assert: both allow and deny remain audited on the caller's boundary.
	assert_eq!(decision.allowed, allowed);
	let state = state.lock().unwrap();
	assert_eq!(state.committed, 1);
	assert_eq!(state.decisions.len(), 1);
	assert_eq!(state.decisions[0].allowed, allowed);
}
