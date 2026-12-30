use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	coordination::{self, task::TaskRefusal},
	tool::ReceiptRefusal,
};
use aidash_domain::{
	federation::execution::{
		Description, Inspection, Prepared, Refusal,
		admission::{RemoteExecutionControlState, RemoteExecutionPhase},
		home::HomeBinding,
	},
	identity::execution::ExecutionPrincipal,
	policy::Resource,
	semantic::{recovery::Action, remote::status::Status as SemanticStatus},
};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures_util::future::BoxFuture;
use rstest::rstest;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
/// The Task refusal of a call that ran nothing.
fn refusal(error: &Error) -> &TaskRefusal {
	let Error::ToolRefused(refusal) = error else {
		panic!("not a tool refusal: {error:?}");
	};
	let ReceiptRefusal::Coordination(coordination::Refusal::Task(refusal)) = refusal.as_ref()
	else {
		panic!("not a Task refusal: {refusal:?}");
	};
	refusal
}

#[derive(Default)]
struct State {
	mark_activated_fails: bool,
	task_read_unreachable: bool,
	grant_revoked: bool,
	grant_expired: bool,
	/// The Home Task's status when it is not the fixture's Running.
	task_status: Option<TaskStatus>,
	/// The Home binding recorded no activation.
	unactivated: bool,
	calls: Vec<String>,
	scopes: usize,
	rpcs: usize,
	max_rpcs: usize,
	denied: Option<&'static str>,
	replies: Vec<Value>,
	rpc_fails: bool,
	/// The next request whose path ends with the suffix answers this error.
	rpc_error: Option<(&'static str, Error)>,
	/// The Home refuses to read the admitted description.
	description_denied: bool,
	binding_changed: bool,
	grants: usize,
	semantic: bool,
	task_model: Option<aidash_domain::TaskModel>,
	delegation_task_model: Option<aidash_domain::TaskModel>,
	prepared_models: Vec<(bool, Option<aidash_domain::TaskModel>)>,
	concurrent_task_model_on_first_prepare: Option<aidash_domain::TaskModel>,
	delay_status: bool,
	delay_recheck: bool,
	close_error: bool,
	delay_close: bool,
	created: Option<(NewTask, String, String)>,
	cancelled: Option<(i64, String, Vec<String>)>,
	/// The Home's remote semantic operation holds a scheduled retry.
	semantic_retry: bool,
	revision: Option<i64>,
	output_hidden: bool,
	human_requests: Vec<aidash_domain::HumanRequest>,
	/// Who the grant acts for, when not the caller.
	grant_root: Option<&'static str>,
	/// The Home events written for a declined call.
	declined: Vec<Value>,
	requests: Vec<(String, Value)>,
	non_human: bool,
}
#[derive(Clone, Default)]
struct Repository {
	state: Arc<Mutex<State>>,
	deployment_administrator: bool,
}
struct Scope {
	repository: Repository,
}
impl Drop for Scope {
	fn drop(&mut self) {
		self.repository.state.lock().unwrap().scopes -= 1;
	}
}
struct RpcGuard(Repository);
impl Drop for RpcGuard {
	fn drop(&mut self) {
		self.0.state.lock().unwrap().rpcs -= 1;
	}
}
fn principal() -> ExecutionPrincipal {
	ExecutionPrincipal {
		tenant: "tenant".into(),
		subject: "requester".into(),
		credential_id: Uuid::from_u128(1),
	}
}
fn task() -> Task {
	Task {
		id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(3),
		title: "old intent".into(),
		description: "invalid producer context".into(),
		status: TaskStatus::Running,
		owner: Some("agent".into()),
		dependencies: vec![Uuid::from_u128(90)],
		parent_id: Some(Uuid::from_u128(91)),
		revision: 7,
		..crate::test_support::open_task("requester".into(), Utc.timestamp_opt(1, 0).unwrap())
	}
}
fn grant(required: bool) -> Grant {
	let binding: Binding = if required {
		serde_json::from_value(json!({"mode":"required_home","home_lineage":[],"execution_lineage":[],"version":1,"index_revision":1,"index_digest":"index","embedding":{"node_id":"aidash://home","entry":{"id":"embedding","version":"1"},"digest":"digest","configuration_digest":"config"}})).unwrap()
	} else {
		Binding::Disabled {}
	};
	Grant {
		id: Uuid::from_u128(4),
		task_id: task().id,
		task_revision: 7,
		thread_id: task().thread_id,
		node_id: "aidash://receiver".into(),
		tenant: "tenant".into(),
		credential_id: principal().credential_id,
		root_subject: "requester".into(),
		// The receiver's executor, which holds the fixture's Task (#1013).
		subject_chain: vec!["requester".into(), "agent".into()],
		inspection: json!({"node_id":"aidash://receiver","authority_digest":"authority","agent":crate::test_support::agent("agent"),"definitions":[],"binding_snapshot":crate::test_support::snapshot("aidash://receiver","agent")}),
		expires_at: Utc.timestamp_opt(3600, 0).unwrap(),
		revoked: false,
		semantic: serde_json::to_value(binding).unwrap(),
	}
}
fn description() -> Description {
	Description {
		node_handoff: None,
		authorization_details: Vec::new(),
		grant_id: Uuid::from_u128(4),
		source_node: "aidash://home/airy-hawk-2lu4as22".into(),
		target_node: "aidash://receiver".into(),
		source_tenant: "tenant".into(),
		source_subject: "requester".into(),
		task: task(),
		inspection: serde_json::from_value::<Inspection>(grant(false).inspection).unwrap(),
		expires_at: grant(false).expires_at,
		semantic: Binding::Disabled {},
	}
}
fn activation() -> Value {
	json!({"grant_id":Uuid::from_u128(4),"admission_id":Uuid::from_u128(5),"run_id":Uuid::from_u128(5),"phase":RemoteExecutionPhase::Ready,"control":RemoteExecutionControlState::Active,"error":null})
}
impl Repository {
	fn call(&self, name: &str) {
		self.state.lock().unwrap().calls.push(name.into());
	}
	fn calls(&self) -> Vec<String> {
		self.state.lock().unwrap().calls.clone()
	}
	fn scope(&self) -> Scope {
		self.state.lock().unwrap().scopes += 1;
		Scope {
			repository: self.clone(),
		}
	}
}
#[async_trait]
impl HomeRepository for Repository {
	async fn node_address(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<String> {
		Ok("aidash://home/airy-hawk-2lu4as22".into())
	}
	fn identity(&self) -> Option<ExecutionPrincipal> {
		(!self.deployment_administrator).then(principal)
	}
	fn with_scope<'o>(
		&'o self,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn HomeScope) -> BoxFuture<'s, Result<()>> + Send + 'static,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.call("begin");
			let slow = {
				let state = self.state.lock().unwrap();
				state.delay_recheck
					&& state
						.calls
						.iter()
						.any(|c| c == "rpc:/scoped/execution/status")
			};
			if slow {
				tokio::time::sleep(std::time::Duration::from_secs(5)).await;
			}
			let mut scope = self.scope();
			let result = work(&mut scope).await;
			drop(scope);
			self.call(if result.is_ok() {
				"commit"
			} else {
				"rollback_with_denial_audit"
			});
			result
		})
	}
	fn with_description<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		_: String,
		_: Uuid,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn HomeScope, Description) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.call("description");
			if self.state.lock().unwrap().description_denied {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			let mut scope = self.scope();
			let result = work(&mut scope, description()).await;
			drop(scope);
			self.call(if result.is_ok() {
				"commit"
			} else {
				"rollback_with_denial_audit"
			});
			result
		})
	}
	async fn request<T: DeserializeOwned + Send>(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		_: &str,
		path: &str,
		input: &Value,
	) -> Result<T> {
		let delay = {
			let mut state = self.state.lock().unwrap();
			assert_eq!(
				state.scopes, 0,
				"source locks must be released before peer RPC"
			);
			state.rpcs += 1;
			state.max_rpcs = state.max_rpcs.max(state.rpcs);
			state.calls.push(format!("rpc:{path}"));
			state.requests.push((path.to_owned(), input.clone()));
			if state.delay_status {
				std::time::Duration::from_secs(3)
			} else if state.delay_close && input["grant_id"] == json!(Uuid::from_u128(5)) {
				std::time::Duration::from_millis(1500)
			} else {
				std::time::Duration::ZERO
			}
		};
		let _guard = RpcGuard(self.clone());
		if path.ends_with("/status") && !delay.is_zero() {
			tokio::time::sleep(delay).await;
		}
		let value = {
			let mut state = self.state.lock().unwrap();
			if state.rpc_fails {
				return Err(Error::upstream(
					crate::upstream::Service::Federation,
					"call receiver",
					"receiver unavailable",
				));
			}
			if state
				.rpc_error
				.as_ref()
				.is_some_and(|(suffix, _)| path.ends_with(suffix))
			{
				return Err(state.rpc_error.take().expect("an error was just matched").1);
			}
			if !state.replies.is_empty() {
				state.replies.remove(0)
			} else if path.ends_with("/admissions") {
				json!({"id":Uuid::from_u128(5),"source_node":"aidash://home/airy-hawk-2lu4as22","grant_id":input["grant_id"],"task_id":task().id,"expires_at":grant(false).expires_at})
			} else if path.ends_with("/messages") {
				json!({"id":input["message"]["id"],"run_id":Uuid::from_u128(5),"accepted":true})
			} else if path.ends_with("/status") {
				Value::Null
			} else if path.ends_with("/activate") {
				let mut value = activation();
				value["grant_id"] = input["grant_id"].clone();
				value
			} else {
				let mut activated = activation();
				if let Some(grant) = input.get("grant_id") {
					activated["grant_id"] = grant.clone();
				}
				activated
			}
		};
		serde_json::from_value(value).map_err(Into::into)
	}
	async fn prepare(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		self.call("prepare");
		self.state
			.lock()
			.unwrap()
			.prepared_models
			.push((false, input.task_model));
		Ok(grant(false).prepared()?)
	}
	async fn prepare_inherited(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		self.call("prepare_inherited");
		let mut state = self.state.lock().unwrap();
		state.prepared_models.push((true, input.task_model));
		if let Some(committed) = state.concurrent_task_model_on_first_prepare.take() {
			state.task_model = Some(committed);
			return Err(Error::Conflict(
				"task changed during grant preparation".into(),
			));
		}
		Ok(grant(false).prepared()?)
	}
	async fn semantic_status(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		binding: &Binding,
		reason: Option<Failure>,
	) -> Result<SemanticStatus> {
		let mut status = aidash_domain::semantic::remote::status::project(binding, reason, None)?;
		if self.state.lock().unwrap().semantic_retry {
			status.retry_at = Some(Utc::now());
			status.recovery = reason.map(|reason| Recovery::new(reason, true));
		}
		Ok(status)
	}
}
#[async_trait]
impl HomeScope for Scope {
	async fn human_requests(
		&mut self,
		_: Uuid,
		_: Uuid,
	) -> Result<Vec<aidash_domain::HumanRequest>> {
		self.repository.call("human_requests");
		Ok(self.repository.state.lock().unwrap().human_requests.clone())
	}
	async fn close_human_requests(&mut self, _: Uuid, _: Uuid) -> Result<()> {
		self.repository.call("close_human_requests");
		let (delay, fail) = {
			let state = self.repository.state.lock().unwrap();
			(state.delay_close, state.close_error)
		};
		if delay {
			tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		}
		if fail {
			return Err(Error::Internal("journal unavailable".into()));
		}
		Ok(())
	}
	async fn answer_human(
		&mut self,
		_: Uuid,
		_: Uuid,
		_: Uuid,
		_: Value,
	) -> Result<aidash_domain::HumanRequest> {
		self.repository.call("answer_human");
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}

	fn identity(&self) -> ExecutionPrincipal {
		principal()
	}
	fn is_human(&self) -> bool {
		!self.repository.state.lock().unwrap().non_human
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.to_string(),
			attributes,
		}
	}
	async fn hold_task(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("task.hold");
		Ok(())
	}
	async fn task_read(&mut self, _: Uuid) -> Result<Task> {
		self.repository.call("task.read");
		if self.repository.state.lock().unwrap().task_read_unreachable {
			return Err(Error::NodeUnreachable {
				node: "aidash://other".into(),
				after_effect: false,
			});
		}
		if self.repository.state.lock().unwrap().denied == Some("task.read") {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let mut read = task();
		{
			let state = self.repository.state.lock().unwrap();
			if let Some(status) = state.task_status {
				read.status = status;
			}
			read.task_model = state.task_model.clone();
		}
		Ok(read)
	}
	async fn control_task(&mut self, _: Uuid, lock: bool) -> Result<Option<Task>> {
		self.repository.call(if lock {
			"task.control_lock"
		} else {
			"task.control_projection"
		});
		Ok(Some(task()))
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		Ok(self.resource("task", task.id, json!({})))
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		Ok(self.resource("thread", id, json!({})))
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		self.repository.call(action);
		if self.repository.state.lock().unwrap().denied == Some(action) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn task_grant(&mut self, _: Uuid, _: Uuid) -> Result<Option<Grant>> {
		self.repository.call("grant.by_task");
		let state = self.repository.state.lock().unwrap();
		let mut found = grant(state.semantic);
		found.revoked = state.grant_revoked;
		found.expires_at = if state.grant_expired {
			Utc::now() - chrono::Duration::hours(1)
		} else {
			Utc::now() + chrono::Duration::hours(1)
		};
		if let Some(root) = state.grant_root {
			found.root_subject = root.into();
		}
		Ok(Some(found))
	}
	async fn may(&mut self, _: &Resource, action: &str) -> Result<bool> {
		self.repository.call(&format!("may:{action}"));
		Ok(self.repository.state.lock().unwrap().denied != Some(action))
	}
	async fn call_declined(&mut self, _: Uuid, event: Value) -> Result<()> {
		self.repository.call("call_declined");
		self.repository.state.lock().unwrap().declined.push(event);
		Ok(())
	}
	async fn requester_grant(&mut self, _: Uuid, _: Uuid) -> Result<Option<Grant>> {
		let state = self.repository.state.lock().unwrap();
		// The repository filters requester grants by the signed-in subject.
		Ok(state
			.grant_root
			.is_none_or(|root| root == "requester")
			.then(|| grant(state.semantic)))
	}
	async fn binding_for_update(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		self.repository.call("binding_for_update");
		self.binding(grant).await
	}
	async fn binding(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		let changed = self.repository.state.lock().unwrap().binding_changed;
		let unactivated = self.repository.state.lock().unwrap().unactivated;
		Ok(Some(HomeBinding {
			grant_id: grant,
			admission_id: Uuid::from_u128(5),
			task_id: task().id,
			task_revision: 7,
			initial_task: if changed { json!({}) } else { json!(task()) },
			activated: !unactivated,
		}))
	}
	async fn grants(&mut self, _: Uuid) -> Result<Vec<Grant>> {
		let state = self.repository.state.lock().unwrap();
		Ok((0..state.grants.max(1))
			.map(|n| {
				let mut g = grant(state.semantic);
				g.id = Uuid::from_u128(4 + n as u128);
				g
			})
			.collect())
	}
	async fn holder_grants(&mut self, _: Uuid) -> Result<Vec<Grant>> {
		Ok(vec![])
	}
	async fn delegation_grants(&mut self, _: &Task, _: &str) -> Result<Vec<Grant>> {
		let state = self.repository.state.lock().unwrap();
		let mut existing = grant(state.semantic);
		existing.inspection["task_model"] = json!(state.delegation_task_model);
		Ok(vec![existing])
	}
	async fn insert_binding(
		&mut self,
		_: Uuid,
		_: Uuid,
		_: &Admission,
		_: &Description,
	) -> Result<()> {
		self.repository.call("insert_binding");
		Ok(())
	}
	async fn revoke(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("revoke");
		Ok(())
	}
	async fn delivered_inputs(&mut self, _: Uuid, _: Uuid) -> Result<Vec<String>> {
		self.repository.call("delivered_inputs");
		Ok(vec!["delivered-key".into()])
	}
	async fn cancel_task(
		&mut self,
		_: Uuid,
		revision: i64,
		owner: &str,
		_: Uuid,
		keys: &[String],
	) -> Result<Task> {
		self.repository.call("cancel_task");
		self.repository.state.lock().unwrap().cancelled =
			Some((revision, owner.into(), keys.to_vec()));
		let mut task = task();
		task.revision += 1;
		task.status = TaskStatus::Cancelled;
		Ok(task)
	}
	async fn binding_revision(&mut self, _: Uuid, revision: i64) -> Result<()> {
		self.repository.state.lock().unwrap().revision = Some(revision);
		Ok(())
	}
	async fn mark_activated(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("mark_activated");
		if self.repository.state.lock().unwrap().mark_activated_fails {
			return Err(Error::Internal("binding unavailable".into()));
		}
		Ok(())
	}
	async fn resume_semantic(&mut self, _: Uuid, _: Uuid, _: Uuid, _: &str) -> Result<()> {
		self.repository.call("resume_semantic");
		Ok(())
	}
	async fn remote_semantic_sources(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("semantic_sources");
		Ok(())
	}
	async fn grant_output_visible(&mut self, _: Uuid) -> Result<bool> {
		Ok(!self.repository.state.lock().unwrap().output_hidden)
	}
	async fn receipt(&mut self, _: Uuid) -> Result<Option<Value>> {
		self.repository.call("receipt");
		Ok(None)
	}
	async fn provenance(&mut self, _: Option<Value>) -> Result<Option<Provenance>> {
		self.repository.call("provenance");
		Ok(None)
	}
	async fn create_task(
		&mut self,
		_: Uuid,
		input: &NewTask,
		subject: &str,
		key: &str,
	) -> Result<Task> {
		self.repository.state.lock().unwrap().created =
			Some((input.clone(), subject.into(), key.into()));
		Ok(task())
	}
}
#[rstest]
#[tokio::test]
async fn denied_message_authority_prevents_peer_call() {
	let repository = Repository::default();
	repository.state.lock().unwrap().denied = Some("run.message");
	let result = crate::OutsideTx::test_root(async |outside| {
		message(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			Message {
				id: Uuid::from_u128(6),
				content: "text".into(),
			},
		)
		.await
	})
	.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(!repository.calls().iter().any(|c| c.starts_with("rpc:")));
	assert_eq!(
		repository.calls().last().unwrap(),
		"rollback_with_denial_audit"
	);
	assert_eq!(repository.state.lock().unwrap().scopes, 0);
}
#[rstest]
#[case("id",json!(Uuid::from_u128(99)))]
#[case("run_id",json!(Uuid::from_u128(99)))]
#[case("accepted",json!(false))]
#[tokio::test]
async fn message_requires_matching_positive_receipt(#[case] field: &str, #[case] value: Value) {
	let repository = Repository::default();
	let mut receipt = json!({"id":Uuid::from_u128(6),"run_id":Uuid::from_u128(5),"accepted":true});
	receipt[field] = value;
	repository.state.lock().unwrap().replies.push(receipt);
	let result = crate::OutsideTx::test_root(async |outside| {
		message(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			Message {
				id: Uuid::from_u128(6),
				content: "text".into(),
			},
		)
		.await
	})
	.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}
#[rstest]
#[tokio::test]
async fn failed_receiver_cancel_keeps_home_ledger_open() {
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_fails = true;
	let result = crate::OutsideTx::test_root(async |outside| {
		control(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			RemoteExecutionControl::Cancel,
		)
		.await
	})
	.await;
	assert!(matches!(result, Err(Error::Upstream(_))));
	assert!(!repository.calls().contains(&"revoke".into()));
	assert!(repository.state.lock().unwrap().cancelled.is_none());
}
#[rstest]
#[tokio::test]
async fn cancellation_fences_delivered_messages_and_task_revision_after_receiver_stop() {
	let repository = Repository::default();
	crate::OutsideTx::test_root(async |outside| {
		control(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			RemoteExecutionControl::Cancel,
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	let rpc = calls.iter().position(|c| c.ends_with("/control")).unwrap();
	let hold = calls.iter().rposition(|c| c == "task.hold").unwrap();
	let revoke = calls.iter().position(|c| c == "revoke").unwrap();
	let task_lock = calls.iter().position(|c| c == "task.control_lock").unwrap();
	let close = calls
		.iter()
		.position(|c| c == "close_human_requests")
		.unwrap();
	let cancel = calls.iter().position(|c| c == "cancel_task").unwrap();
	assert!(
		rpc < hold && hold < revoke && revoke < task_lock && task_lock < close && close < cancel
	);
	let state = repository.state.lock().unwrap();
	assert_eq!(
		state.cancelled,
		Some((
			7,
			aidash_domain::agent_subject("aidash://receiver", "agent", "1.0.0"),
			vec!["delivered-key".into()]
		))
	);
	assert_eq!(state.revision, Some(8));
	assert!(!calls.contains(&"task.read".into()));
}
#[rstest]
#[tokio::test]
async fn resume_rechecks_semantic_authority_before_receiver_control() {
	let repository = Repository::default();
	repository.state.lock().unwrap().semantic = true;
	crate::OutsideTx::test_root(async |outside| {
		control(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			RemoteExecutionControl::Resume,
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	let reset = calls.iter().position(|c| c == "resume_semantic").unwrap();
	let rpc = calls.iter().position(|c| c.ends_with("/control")).unwrap();
	assert!(reset < rpc);
	assert_eq!(calls[reset + 1], "commit");
	assert!(calls.contains(&"task.read".into()));
}
#[rstest]
#[tokio::test]
async fn changed_initial_task_binding_blocks_receiver_activation() {
	let repository = Repository::default();
	repository.state.lock().unwrap().binding_changed = true;
	let result = crate::OutsideTx::test_root(async |outside| {
		activate(outside, &repository, task().id, Uuid::from_u128(4)).await
	})
	.await;
	assert!(
		matches!(result,Err(Error::Conflict(ref text)) if text=="remote execution identity changed")
	);
	assert_eq!(
		repository
			.calls()
			.iter()
			.filter(|c| c.starts_with("rpc:"))
			.count(),
		1
	);
	assert_eq!(
		repository.calls().last().unwrap(),
		"rollback_with_denial_audit"
	);
}
/// The path of the receiver's activation of the admission built by `Repository::request`.
const ACTIVATE: &str = "/activate";

#[rstest]
#[tokio::test]
async fn an_unanswered_admission_tells_the_tool_outcome_is_uncertain_while_management_keeps_error()
{
	let task_id = task().id;
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((
		"/scoped/execution/admissions",
		Error::upstream(
			crate::upstream::Service::Federation,
			"call receiver",
			"remote execution authority unavailable",
		),
	));
	let tool_result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task_id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(&tool_result, Err(error) if matches!(refusal(error), TaskRefusal::AdmissionUnanswered { task } if *task == task_id)),
		"{tool_result:?}"
	);

	let mgmt = Repository::default();
	mgmt.state.lock().unwrap().rpc_error = Some((
		"/scoped/execution/admissions",
		Error::upstream(
			crate::upstream::Service::Federation,
			"call receiver",
			"remote execution authority unavailable",
		),
	));
	let mgmt_result = crate::OutsideTx::test_root(async |outside| {
		activate(outside, &mgmt, task_id, Uuid::from_u128(4)).await
	})
	.await;
	assert!(
		matches!(mgmt_result, Err(Error::Upstream(_))),
		"{mgmt_result:?}"
	);
}

#[rstest]
#[case::before_effect(false)]
#[case::after_effect(true)]
#[tokio::test]
async fn node_unreachable_during_admission_stays_an_outage_wait_for_reconciliation(
	#[case] after_effect: bool,
) {
	let task_id = task().id;
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((
		"/scoped/execution/admissions",
		Error::NodeUnreachable {
			node: "aidash://target/node".into(),
			after_effect,
		},
	));
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task_id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(
			&result,
			Err(Error::NodeUnreachable {
				node,
				after_effect: observed,
			}) if node == "aidash://target/node" && *observed == after_effect
		),
		"{result:?}"
	);
}

#[rstest]
#[case::not_found(Error::NotFound("the target Node did not find it".into()))]
#[case::denied(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))]
#[case::unauthorized(Error::Unauthorized)]
#[case::refused(Error::RemoteExecutionRefused(
	aidash_domain::federation::execution::Refusal::Policy
))]
#[case::unreachable(Error::upstream(
	crate::upstream::Service::Federation,
	"call receiver",
	"remote execution authority unavailable"
))]
#[tokio::test]
async fn a_refused_activation_after_admission_tells_the_tool_the_delegation_may_have_partly_happened(
	#[case] error: Error,
) {
	// Arrange: the target Node admitted the task and Home bound it, then activation is refused.
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((ACTIVATE, error));
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	// Assert
	assert!(
		matches!(&result, Err(error) if matches!(refusal(error), TaskRefusal::DelegationUnrecorded { .. })),
		"{result:?}"
	);
	assert!(repository.calls().contains(&"insert_binding".into()));
}

#[rstest]
#[case::policy(Refusal::PolicyAsk)]
#[case::node_use(Refusal::NodeUseAsk)]
#[tokio::test]
async fn an_ask_after_admission_stays_an_authority_pause_for_the_tool(#[case] ask: Refusal) {
	// Arrange: a person on the target Node can lift an ask, so ADR 0109 keeps it a pause.
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error =
		Some((ACTIVATE, Error::RemoteExecutionRefused(ask.clone())));
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	// Assert
	assert!(
		matches!(&result, Err(Error::RemoteExecutionRefused(reason)) if reason == &ask),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_denial_after_admission_names_the_targets_reason_to_the_tool() {
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((
		ACTIVATE,
		Error::RemoteExecutionRefused(Refusal::CatalogApproval),
	));
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(
			&result,
			Err(error)
				if matches!(
					refusal(error),
					TaskRefusal::DelegationUnrecorded { words, .. }
						if words.contains("did not activate it")
							&& words.contains("no Catalog Approval")
				)
		),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn activation_reply_loss_never_claims_the_target_did_not_activate() {
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((
		ACTIVATE,
		Error::upstream(
			crate::upstream::Service::Federation,
			"call receiver",
			"remote execution authority unavailable",
		),
	));
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(
			&result,
			Err(error)
				if matches!(
					refusal(error),
					TaskRefusal::DelegationUnrecorded { words, .. }
						if words == "the target Node admitted the task, and this Node could not confirm whether it activated it"
							&& !words.contains("did not activate it")
				)
		),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_pending_transaction_after_admission_keeps_its_retry_path() {
	let repository = Repository::default();
	repository.state.lock().unwrap().rpc_error = Some((ACTIVATE, Error::TransactionPending));
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(result, Err(Error::TransactionPending)),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_denied_description_after_admission_tells_the_tool_the_delegation_may_have_partly_happened()
 {
	let repository = Repository::default();
	repository.state.lock().unwrap().description_denied = true;
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	assert!(
		matches!(&result, Err(error) if matches!(refusal(error), TaskRefusal::DelegationUnrecorded { .. })),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_conflict_after_admission_still_fails_the_tools_run() {
	// Arrange: Home's own record of the admission changed, which is an internal fault.
	let repository = Repository::default();
	repository.state.lock().unwrap().binding_changed = true;
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		activate_as(outside, &repository, task().id, Uuid::from_u128(4), true).await
	})
	.await;
	// Assert
	assert!(
		matches!(&result, Err(Error::Conflict(text)) if text == "remote execution identity changed"),
		"{result:?}"
	);
}

#[rstest]
#[case::not_found(Error::NotFound("the target Node did not find it".into()))]
#[case::denied(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))]
#[tokio::test]
async fn the_management_endpoint_keeps_the_error_of_a_refused_activation(#[case] error: Error) {
	// Arrange
	let repository = Repository::default();
	let expected = format!("{error:?}");
	repository.state.lock().unwrap().rpc_error = Some((ACTIVATE, error));
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		activate(outside, &repository, task().id, Uuid::from_u128(4)).await
	})
	.await;
	// Assert: a person is told what the target Node said, with no claim about a partial effect.
	assert_eq!(format!("{:?}", result.unwrap_err()), expected);
}

#[rstest]
#[tokio::test]
async fn delegating_a_task_the_caller_cannot_read_says_it_is_not_found_or_not_visible() {
	// Arrange
	let repository = Repository::default();
	repository.state.lock().unwrap().denied = Some("task.read");
	let agent = EntityRef {
		id: "agent".into(),
		version: "1".into(),
	};
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		delegate(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			true,
		)
		.await
	})
	.await;
	// Assert
	assert!(
		matches!(&result, Err(error) if *refusal(error) == TaskRefusal::NotVisible),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_person_delegating_a_task_they_cannot_read_gets_the_plain_refusal() {
	// Arrange
	let repository = Repository::default();
	repository.state.lock().unwrap().denied = Some("task.read");
	let agent = EntityRef {
		id: "agent".into(),
		version: "1".into(),
	};
	// Act
	let result = crate::OutsideTx::test_root(async |outside| {
		delegate(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			false,
		)
		.await
	})
	.await;
	// Assert: the API answers as it does for any read it refuses, in no Run's words.
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		),
		"{result:?}"
	);
}

#[rstest]
#[case::same_selection("model", false)]
#[case::different_selection("another-model", true)]
#[tokio::test]
async fn delegation_reuses_the_attested_task_model_of_a_fixed_model_agent(
	#[case] requested_model: &str,
	#[case] prepares_new_grant: bool,
) {
	let repository = Repository::default();
	let selected = aidash_domain::TaskModel {
		model: EntityRef {
			id: "model".into(),
			version: "1".into(),
		},
		reasoning_effort: None,
	};
	{
		let mut state = repository.state.lock().unwrap();
		state.semantic = true;
		state.delegation_task_model = Some(selected.clone());
		// Observe grant selection before the receiver performs admission.
		state.rpc_error = Some((
			"/admissions",
			Error::upstream(
				crate::upstream::Service::Federation,
				"call receiver",
				"admission unavailable",
			),
		));
	}
	// A fixed-model Agent's binding snapshot has no Task Model; its inspection
	// still attests the Task selection used to prepare this RequiredHome grant.
	let requested = aidash_domain::TaskModel {
		model: EntityRef {
			id: requested_model.into(),
			version: "1".into(),
		},
		..selected
	};
	let agent = EntityRef {
		id: "agent".into(),
		version: "1.0.0".into(),
	};
	let result = crate::OutsideTx::test_root(async |outside| {
		delegate_with_model(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			true,
			Some(&requested),
		)
		.await
	})
	.await;
	assert!(
		matches!(result, Err(Error::Upstream(failure)) if failure.to_string() == "admission unavailable")
	);
	assert_eq!(
		repository
			.calls()
			.iter()
			.filter(|call| call.as_str() == "prepare")
			.count(),
		usize::from(prepares_new_grant),
		"a matching prepared grant must retain its RequiredHome context; a changed selection needs new admission"
	);
}

#[rstest]
#[tokio::test]
async fn inherited_selection_yields_to_tasks_own_model_and_retries_concurrent_update() {
	use crate::ports::authorization::commands::effects::TaskModelSelection;
	let chosen = aidash_domain::TaskModel {
		model: EntityRef {
			id: "chosen-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	};
	let inherited = aidash_domain::TaskModel {
		model: EntityRef {
			id: "parent-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	};
	let explicit = aidash_domain::TaskModel {
		model: EntityRef {
			id: "explicit-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	};
	let agent = EntityRef {
		id: "flexible".into(),
		version: "1.0.0".into(),
	};

	// Case 1: task already has a person's chosen model before onward preparation.
	let repository = Repository::default();
	repository.state.lock().unwrap().task_model = Some(chosen.clone());
	crate::OutsideTx::test_root(async |outside| {
		delegate_with_selection(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			true,
			Some(&TaskModelSelection::Inherited(inherited.clone())),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.state.lock().unwrap().prepared_models,
		vec![(true, None)],
		"inherited selection must not override an existing Task model"
	);

	// Case 2: concurrent person commits chosen model between task_read and locked_task.
	let repository = Repository::default();
	repository
		.state
		.lock()
		.unwrap()
		.concurrent_task_model_on_first_prepare = Some(chosen.clone());
	crate::OutsideTx::test_root(async |outside| {
		delegate_with_selection(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			true,
			Some(&TaskModelSelection::Inherited(inherited.clone())),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.state.lock().unwrap().prepared_models,
		vec![(true, Some(inherited)), (true, None)],
		"retry after concurrent model commit must prepare without overriding chosen model"
	);

	// Case 3: explicit selection still overrides an existing Task model.
	let repository = Repository::default();
	repository.state.lock().unwrap().task_model = Some(chosen);
	crate::OutsideTx::test_root(async |outside| {
		delegate_with_selection(
			outside,
			&repository,
			task().id,
			"aidash://receiver",
			&agent,
			true,
			Some(&TaskModelSelection::Explicit(explicit.clone())),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.state.lock().unwrap().prepared_models,
		vec![(false, Some(explicit))]
	);
}

#[rstest]
#[tokio::test]
async fn a_confirmed_activation_is_marked_after_the_receiver_answers() {
	let repository = Repository::default();
	crate::OutsideTx::test_root(async |outside| {
		activate(outside, &repository, task().id, Uuid::from_u128(4)).await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	let started = calls
		.iter()
		.position(|call| call.ends_with("/activate"))
		.unwrap();
	let marked = calls
		.iter()
		.position(|call| call == "mark_activated")
		.unwrap();
	assert!(started < marked);
}
#[rstest]
#[tokio::test]
async fn a_started_run_is_not_reported_failed_when_the_mark_cannot_be_recorded() {
	let repository = Repository::default();
	repository.state.lock().unwrap().mark_activated_fails = true;
	let activation = crate::OutsideTx::test_root(async |outside| {
		activate(outside, &repository, task().id, Uuid::from_u128(4)).await
	})
	.await;
	assert!(activation.is_ok(), "{activation:?}");
	assert!(repository.calls().contains(&"mark_activated".into()));
}
#[rstest]
#[tokio::test]
async fn a_refused_activation_is_never_marked_as_started() {
	// The binding is committed before the receiver is asked to start; only a
	// matching activation response may say the Run started (#772).
	let repository = Repository::default();
	repository.state.lock().unwrap().binding_changed = true;
	assert!(
		crate::OutsideTx::test_root(async |outside| activate(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4)
		)
		.await)
		.await
		.is_err()
	);
	assert!(!repository.calls().contains(&"mark_activated".into()));
}
#[rstest]
#[case("grant_id")]
#[case("source_node")]
#[case("task_id")]
#[tokio::test]
async fn unrelated_admission_is_rejected_before_creating_home_binding(#[case] field: &str) {
	let repository = Repository::default();
	let mut value = json!({"id":Uuid::from_u128(5),"source_node":"aidash://home/airy-hawk-2lu4as22","grant_id":Uuid::from_u128(4),"task_id":task().id,"expires_at":grant(false).expires_at});
	value[field] = if field == "source_node" {
		json!("aidash://foreign")
	} else {
		json!(Uuid::from_u128(99))
	};
	repository.state.lock().unwrap().replies.push(value);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| activate(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4)
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(!repository.calls().contains(&"description".into()));
}
#[rstest]
#[tokio::test]
async fn follow_up_creates_independent_intent_with_durable_audit_key() {
	let repository = Repository::default();
	follow_up(
		&repository,
		task().id,
		Uuid::from_u128(4),
		FollowUpInput {
			id: Uuid::from_u128(6),
			title: "fresh title".into(),
			description: "fresh intent".into(),
			requirements: Default::default(),
		},
	)
	.await
	.unwrap();
	let state = repository.state.lock().unwrap();
	let (input, subject, key) = state.created.as_ref().unwrap();
	assert_eq!(input.title, "fresh title");
	assert_eq!(input.description, "fresh intent");
	assert_eq!(input.dependencies, Vec::<Uuid>::new());
	assert_eq!(input.parent_id, None);
	assert_eq!(subject, "requester");
	assert_eq!(
		key,
		&format!(
			"remote-follow-up:{}:{}",
			Uuid::from_u128(4),
			Uuid::from_u128(6)
		)
	);
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn status_fanout_is_bounded_and_preserves_grant_order() {
	// The repository returns more than one page so an unbounded fan-out fails.
	const EXPECTED_PEAK: usize = 25;
	const GRANTS: usize = EXPECTED_PEAK + 2;
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.grants = GRANTS;
		state.delay_status = true;
	}
	let repository = Arc::new(repository);
	let repo = Arc::clone(&repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repo, task().id).await,
	))
	.await
	.unwrap();
	assert_eq!(
		statuses.iter().map(|s| s.grant.id).collect::<Vec<_>>(),
		(4..4 + GRANTS as u128)
			.map(Uuid::from_u128)
			.collect::<Vec<_>>()
	);
	assert!(statuses.iter().all(|s| s.unavailable));
	assert_eq!(repository.state.lock().unwrap().max_rpcs, EXPECTED_PEAK);
	assert_eq!(repository.state.lock().unwrap().rpcs, 0);
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn slow_peer_status_preserves_home_owned_human_continuations() {
	let repository = Repository::default();
	let request = aidash_domain::HumanRequest {
		id: Uuid::from_u128(8),
		run_id: Uuid::from_u128(5),
		thread_id: task().thread_id,
		kind: "APPROVAL_REQUIRED".into(),
		prompt: "Approve the saved effect".into(),
		response: None,
		answered_by: None,
		answer_by: None,
		created_at: Utc.timestamp_opt(1, 0).unwrap(),
	};
	{
		let mut state = repository.state.lock().unwrap();
		state.delay_status = true;
		state.human_requests = vec![request.clone()];
	}
	let start = tokio::time::Instant::now();
	let repository = Arc::new(repository);
	let repo = Arc::clone(&repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repo, task().id).await,
	))
	.await
	.unwrap();
	assert_eq!(start.elapsed(), std::time::Duration::from_secs(2));
	assert!(statuses[0].unavailable);
	assert_eq!(statuses[0].human_requests.len(), 1);
	assert_eq!(statuses[0].human_requests[0].id, request.id);
	assert!(statuses[0].human_requests[0].response.is_none());
	let calls = repository.calls();
	assert!(
		calls
			.iter()
			.position(|call| call == "human_requests")
			.unwrap() < calls
			.iter()
			.position(|call| call == "rpc:/scoped/execution/status")
			.unwrap()
	);
	assert_eq!(repository.state.lock().unwrap().scopes, 0);
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn authority_recheck_uses_the_same_status_deadline() {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.semantic = true;
		state.delay_recheck = true;
	}
	let start = tokio::time::Instant::now();
	let repository = Arc::new(repository);
	let repo = Arc::clone(&repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repo, task().id).await,
	))
	.await
	.unwrap();
	assert_eq!(start.elapsed(), std::time::Duration::from_secs(2));
	assert!(statuses[0].unavailable);
	assert_eq!(statuses[0].semantic.reason, Some(Failure::Unavailable));
	assert_eq!(repository.state.lock().unwrap().scopes, 0);
}
#[rstest]
#[case::wrong_admission(true, false, false)]
#[case::journal_error(false, true, false)]
#[case::journal_timeout(false, false, true)]
#[tokio::test(start_paused = true)]
async fn ended_grant_cleanup_failure_is_isolated(
	#[case] wrong_admission: bool,
	#[case] close_error: bool,
	#[case] delay_close: bool,
) {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.grants = 2;
		state.close_error = close_error;
		state.delay_close = delay_close;
		let mut ended = activation();
		ended["grant_id"] = json!(Uuid::from_u128(5));
		ended["phase"] = json!(RemoteExecutionPhase::Failed);
		if wrong_admission {
			ended["admission_id"] = json!(Uuid::from_u128(6));
			ended["run_id"] = ended["admission_id"].clone();
		}
		state.replies = vec![activation(), ended];
	}

	let repository = Arc::new(repository);
	let repo = Arc::clone(&repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repo, task().id).await,
	))
	.await
	.unwrap();

	assert_eq!(statuses.len(), 2);
	assert!(!statuses[0].unavailable);
	assert_eq!(
		statuses[0].execution.as_ref().unwrap().phase,
		RemoteExecutionPhase::Ready,
	);
	assert!(statuses[1].unavailable);
	assert!(statuses[1].execution.is_none());
	if wrong_admission {
		assert!(
			!repository
				.calls()
				.iter()
				.any(|call| call == "close_human_requests")
		);
	}
}

/// A cancelled or finished remote Run keeps its semantic cause visible but
/// offers no recovery action, matching the local management view.
#[rstest]
#[case::cancelled(
	RemoteExecutionPhase::Waiting,
	RemoteExecutionControlState::Cancelled,
	false
)]
#[case::finished(
	RemoteExecutionPhase::Failed,
	RemoteExecutionControlState::Inactive,
	false
)]
#[case::paused(
	RemoteExecutionPhase::Waiting,
	RemoteExecutionControlState::Paused,
	true
)]
#[tokio::test]
async fn terminal_remote_run_reports_its_cause_without_recovery(
	#[case] phase: RemoteExecutionPhase,
	#[case] control: RemoteExecutionControlState,
	#[case] recoverable: bool,
) {
	// Arrange
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.semantic = true;
		let mut reply = activation();
		reply["phase"] = json!(phase);
		reply["control"] = json!(control);
		reply["semantic_reason"] = json!(Failure::Unavailable);
		state.replies = vec![reply];
	}

	// Act
	let repository = Arc::new(repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repository, task().id).await,
	))
	.await
	.unwrap();

	// Assert
	assert_eq!(statuses[0].semantic.reason, Some(Failure::Unavailable));
	assert_eq!(statuses[0].semantic.recovery.is_some(), recoverable);
}
/// A paused remote Run claims no retry, so a retry the Home still holds for its
/// semantic operation is not reported as scheduled, like a paused local Run.
#[rstest]
#[case::active_pending(RemoteExecutionControlState::Active, Failure::Pending, &[Action::Wait])]
#[case::paused_pending(RemoteExecutionControlState::Paused, Failure::Pending, &[Action::RetryUnchangedBinding, Action::CreateFollowUpTask])]
#[case::paused_outage(RemoteExecutionControlState::Paused, Failure::Unavailable, &[Action::RetryUnchangedBinding, Action::CreateFollowUpTask])]
#[case::paused_budget(RemoteExecutionControlState::Paused, Failure::ContextBudget, &[Action::CreateFollowUpTask])]
#[tokio::test]
async fn paused_remote_run_never_waits_on_a_scheduled_semantic_retry(
	#[case] control: RemoteExecutionControlState,
	#[case] reason: Failure,
	#[case] actions: &[Action],
) {
	// Arrange
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.semantic = true;
		state.semantic_retry = true;
		let mut reply = activation();
		reply["phase"] = json!(RemoteExecutionPhase::Waiting);
		reply["control"] = json!(control);
		reply["semantic_reason"] = json!(reason);
		state.replies = vec![reply];
	}

	// Act
	let repository = Arc::new(repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repository, task().id).await,
	))
	.await
	.unwrap();

	// Assert
	assert_eq!(
		statuses[0].semantic.recovery,
		Some(Recovery {
			cause: reason,
			actions: actions.to_vec(),
		})
	);
}
#[rstest]
#[tokio::test]
async fn hidden_grant_output_prevents_provenance_reads() {
	let repository = Repository::default();
	repository.state.lock().unwrap().output_hidden = true;
	assert!(matches!(
		provenance(&repository, task().id, Uuid::from_u128(4)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(!repository.calls().contains(&"receipt".into()));
}
#[rstest]
#[tokio::test]
async fn deployment_administrator_cannot_create_subject_remote_work() {
	let repository = Repository {
		deployment_administrator: true,
		..Default::default()
	};
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| activate(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4)
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
	assert_eq!(repository.calls(), Vec::<String>::new());
}

mod source_grants;

fn declined_reply() -> Value {
	json!({"activation":activation(),"tool":"task_delegate","kind":"policy"})
}
#[rstest]
#[case::single_call(false)]
#[case::rest_of_run(true)]
#[tokio::test]
async fn the_requester_declines_under_what_resuming_needs_and_the_home_names_them(
	#[case] rest_of_run: bool,
) {
	let repository = Repository::default();
	repository.state.lock().unwrap().semantic = true;
	repository.state.lock().unwrap().replies = vec![declined_reply()];
	crate::OutsideTx::test_root(async |outside| {
		decline_call(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			"run:7:0",
			rest_of_run,
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	// The same checks as resuming: the requester's `task.delegate`, then `run.control`.
	assert!(calls.contains(&"task.delegate".into()));
	assert!(calls.contains(&"run.control".into()));
	assert!(!calls.contains(&"run.decline_call".into()));
	let reset = calls.iter().position(|c| c == "resume_semantic").unwrap();
	let rpc = calls
		.iter()
		.position(|c| c.ends_with("/declined-calls"))
		.unwrap();
	assert!(reset < rpc);
	assert_eq!(
		calls
			.iter()
			.filter(|c| c.as_str() == "call_declined")
			.count(),
		1
	);
	let state = repository.state.lock().unwrap();
	let request = &state
		.requests
		.iter()
		.find(|(path, _)| path.ends_with("/declined-calls"))
		.unwrap()
		.1;
	assert_eq!(
		request.get("rest_of_run"),
		rest_of_run.then_some(&json!(true)),
		"{request}"
	);
	let event = &state.declined[0];
	assert_eq!(event["by"], "requester");
	assert_eq!(event["tool"], "task_delegate");
	assert_eq!(event["kind"], "policy");
	assert_eq!(event["call"], "run:7:0");
	assert!(event.get("action").is_none());
}
#[rstest]
#[tokio::test]
async fn someone_else_declines_under_run_decline_call_alone() {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.grant_root = Some("other");
		state.replies = vec![declined_reply()];
	}
	crate::OutsideTx::test_root(async |outside| {
		decline_call(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			"run:7:0",
			false,
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	assert!(calls.contains(&"run.decline_call".into()));
	// Neither the requester's task authority nor `run.control` stands in for it.
	assert!(!calls.contains(&"task.delegate".into()));
	assert!(!calls.contains(&"run.control".into()));
	assert!(calls.contains(&"task.read".into()));
}
#[rstest]
#[tokio::test]
async fn a_tool_ask_is_declined_by_a_list_holder_without_the_runs_own_rights() {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		// Neither the requester nor a holder of `run.decline_call`: only the caller's list
		// permission, checked before this function, stands for the right.
		state.grant_root = Some("other");
		state.replies = vec![declined_reply()];
	}
	crate::OutsideTx::test_root(async |outside| {
		decline_tool_ask(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			"run:7:0",
			"file_read",
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	for held in ["run.decline_call", "run.control", "task.delegate"] {
		assert!(!calls.contains(&held.into()), "{held}: {calls:?}");
	}
	assert!(calls.iter().any(|c| c.ends_with("/declined-calls")));
	let state = repository.state.lock().unwrap();
	assert_eq!(state.declined[0]["call"], "run:7:0");
	assert_eq!(state.declined[0]["tool_ask"], true);
}
#[rstest]
#[tokio::test]
async fn an_answer_that_allows_the_tool_resumes_the_remote_run_without_the_runs_own_rights() {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.grant_root = Some("other");
		state.replies = vec![activation()];
	}
	crate::OutsideTx::test_root(async |outside| {
		resume_after_tool_answer(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			&aidash_domain::federation::execution::admission::ToolAskTarget {
				call: "run:7:0".into(),
				key: "file_read".into(),
			},
		)
		.await
	})
	.await
	.unwrap();
	let calls = repository.calls();
	assert!(calls.iter().any(|c| c.ends_with("/control")), "{calls:?}");
	assert!(!calls.contains(&"run.control".into()));
	let state = repository.state.lock().unwrap();
	let request = &state
		.requests
		.iter()
		.find(|(path, _)| path.ends_with("/control"))
		.unwrap()
		.1;
	assert_eq!(request["action"], "resume");
}
#[rstest]
#[case::requester_without_run_control(None, "run.control")]
#[case::requester_without_task_authority(None, "task.delegate")]
#[case::holder_without_the_action(Some("other"), "run.decline_call")]
#[tokio::test]
async fn nobody_declines_without_the_right_for_their_relation(
	#[case] root: Option<&'static str>,
	#[case] denied: &'static str,
) {
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.grant_root = root;
		state.denied = Some(denied);
	}
	let result = crate::OutsideTx::test_root(async |outside| {
		decline_call(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			"run:7:0",
			false,
		)
		.await
	})
	.await;
	assert!(
		matches!(result, Err(Error::ForbiddenBecause(_))),
		"{result:?}"
	);
	assert!(!repository.calls().iter().any(|c| c.starts_with("rpc:")));
}
#[rstest]
#[tokio::test]
async fn a_list_shows_the_paused_call_only_to_someone_who_may_decline_it() {
	let mut paused = activation();
	paused["control"] = json!(RemoteExecutionControlState::Paused);
	paused["declinable_call"] = json!({"call":"run:7:0","tool":"task_delegate","kind":"policy"});
	for (denied, shown) in [(None, true), (Some("run.control"), false)] {
		let repository = Repository::default();
		{
			let mut state = repository.state.lock().unwrap();
			state.grants = 1;
			state.replies = vec![paused.clone()];
			state.denied = denied;
		}
		let repository = Arc::new(repository);
		let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async move |outside| list(outside, repository, task().id).await,
		))
		.await
		.unwrap();
		let call = statuses[0]
			.execution
			.as_ref()
			.and_then(|e| e.declinable_call.as_ref());
		assert_eq!(call.is_some(), shown, "{denied:?}");
	}
}

#[tokio::test]
async fn requester_list_survives_unreachable_holder_task_read() {
	let repository = Repository::default();
	repository.state.lock().unwrap().task_read_unreachable = true;
	let repository = Arc::new(repository);
	let statuses = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| list(outside, repository, task().id).await,
	))
	.await
	.unwrap();
	assert_eq!(statuses.len(), 1);
	assert!(statuses[0].requester);
}

#[tokio::test]
async fn holder_authority_rechecks_grant_liveness() {
	let repository = Repository::default();
	repository.state.lock().unwrap().grant_root = Some("other");
	assert!(
		holder_may_decline(&repository, task().id, Uuid::from_u128(4))
			.await
			.unwrap()
	);
	repository.state.lock().unwrap().grant_revoked = true;
	assert!(
		!holder_may_decline(&repository, task().id, Uuid::from_u128(4))
			.await
			.unwrap()
	);
	repository.state.lock().unwrap().grant_revoked = false;
	repository.state.lock().unwrap().grant_expired = true;
	// Past its lifetime a started grant still lives while its Task is open,
	// however long the remote Run sleeps (#1013).
	assert!(
		holder_may_decline(&repository, task().id, Uuid::from_u128(4))
			.await
			.unwrap()
	);
	// It ends with the Task.
	repository.state.lock().unwrap().task_status = Some(TaskStatus::Completed);
	assert!(
		!holder_may_decline(&repository, task().id, Uuid::from_u128(4))
			.await
			.unwrap()
	);
	// A running Task never stands in for an activation the binding did not record.
	repository.state.lock().unwrap().task_status = None;
	repository.state.lock().unwrap().unactivated = true;
	assert!(
		!holder_may_decline(&repository, task().id, Uuid::from_u128(4))
			.await
			.unwrap()
	);
}

#[tokio::test]
async fn a_person_answers_a_sleeping_remote_run_after_its_grants_lifetime() {
	// The fixture's grant expired long ago; its Task is still running, asleep
	// on this question, so the answer reaches the Run's question (#1013).
	let repository = Repository::default();
	let _ = answer_human(
		&repository,
		task().id,
		Uuid::from_u128(4),
		Uuid::from_u128(6),
		json!({"answer":"yes"}),
	)
	.await;
	assert!(repository.calls().contains(&"answer_human".to_owned()));
	// Once the Task has ended the grant has too, and the question is not open.
	let repository = Repository::default();
	repository.state.lock().unwrap().task_status = Some(TaskStatus::Cancelled);
	let result = answer_human(
		&repository,
		task().id,
		Uuid::from_u128(4),
		Uuid::from_u128(6),
		json!({"answer":"yes"}),
	)
	.await;
	assert!(
		matches!(result, Err(Error::ForbiddenBecause(_))),
		"{result:?}"
	);
	assert!(!repository.calls().contains(&"answer_human".to_owned()));
}

#[rstest]
#[tokio::test]
async fn recompact_rechecks_semantic_authority_forwards_pause_id_and_preserves_exhaustion() {
	let pause_id = Uuid::from_u128(88);
	let exhaustion: aidash_domain::context::recovery::SummaryExhaustion =
		serde_json::from_value(json!({
			"pause_id": pause_id,
			"scope": "until_accepted",
			"used": 8,
			"limit": 8,
			"last_reduction_tokens": 900,
			"needed_tokens": 3100
		}))
		.unwrap();
	let repository = Repository::default();
	{
		let mut state = repository.state.lock().unwrap();
		state.semantic = true;
		state.replies.push(json!({
			"grant_id": Uuid::from_u128(4),
			"admission_id": Uuid::from_u128(5),
			"run_id": Uuid::from_u128(5),
			"phase": RemoteExecutionPhase::Thinking,
			"control": RemoteExecutionControlState::Paused,
			"error": null,
			"context_reason": "summary_allowance_exhausted",
			"summary_exhaustion": exhaustion
		}));
	}
	let activation = crate::OutsideTx::test_root(async |outside| {
		control(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			RemoteExecutionControl::Recompact { pause_id },
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(activation.summary_exhaustion, Some(exhaustion));
	let calls = repository.calls();
	let reset = calls.iter().position(|c| c == "resume_semantic").unwrap();
	let rpc = calls.iter().position(|c| c.ends_with("/control")).unwrap();
	assert!(reset < rpc);
	assert!(calls.contains(&"task.read".into()));
	let requests = repository.state.lock().unwrap().requests.clone();
	let (_, body) = requests.last().unwrap();
	assert_eq!(body["action"], json!({"recompact": {"pause_id": pause_id}}));
}

#[rstest]
#[case::agent(true, false, false)]
#[case::administrator(false, true, false)]
#[case::non_requester(false, false, true)]
#[tokio::test]
async fn recompact_rejects_agents_administrators_and_non_requesters_before_peer_rpc(
	#[case] non_human: bool,
	#[case] administrator: bool,
	#[case] non_requester: bool,
) {
	let repository = Repository {
		deployment_administrator: administrator,
		..Default::default()
	};
	{
		let mut state = repository.state.lock().unwrap();
		state.non_human = non_human;
		if non_requester {
			state.grant_root = Some("other");
		}
	}
	let result = crate::OutsideTx::test_root(async |outside| {
		control(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4),
			RemoteExecutionControl::Recompact {
				pause_id: Uuid::from_u128(88),
			},
		)
		.await
	})
	.await;
	assert!(
		matches!(result, Err(Error::ForbiddenBecause(_))),
		"{result:?}"
	);
	assert!(repository.state.lock().unwrap().requests.is_empty());
}
