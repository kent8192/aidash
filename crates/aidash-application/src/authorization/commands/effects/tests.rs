use super::*;
use crate::ports::authorization::commands::RemoteCommandScope;
use aidash_domain::ForbiddenReason;
use aidash_domain::{Message, Task, identity::commands::Binding, policy::Resource};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::collections::HashMap;
struct Scope {
	person: bool,
	connection_result: Value,
	connection_cause: Option<aidash_domain::agent_plugin::ConnectionCause>,
	task: Task,
	additional: HashMap<Uuid, Task>,
	previous: Option<(String, Value)>,
	calls: Vec<String>,
	applied: Vec<Value>,
	delegate_models: Vec<Option<TaskModelSelection>>,
	journal: Vec<Value>,
	history: Vec<Message>,
	live: bool,
	created: bool,
	failure: Option<String>,
	output: Option<Uuid>,
	record: Value,
	excluded_run: Option<Uuid>,
	human: Option<aidash_domain::HumanRequest>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		person: true,
		connection_cause: None,
		connection_result: json!({"content":[{"type":"text","text":"called"}]}),
		task: Task {
			id: Uuid::from_u128(2),
			thread_id: Uuid::from_u128(3),
			title: String::new(),
			description: String::new(),
			status: TaskStatus::Claimed,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: Some(aidash_domain::agent_subject("aidash://peer", "agent", "1")),
			created_by: "root".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 8,
			created_at: chrono::Utc::now(),
		},
		additional: HashMap::new(),
		previous: None,
		calls: vec![],
		applied: vec![],
		delegate_models: vec![],
		journal: vec![],
		history: vec![],
		live: true,
		created: true,
		failure: None,
		output: Some(Uuid::from_u128(9)),
		record: json!({"visible":true}),
		excluded_run: None,
		human: None,
	}
}
impl Scope {
	fn call(&mut self, name: &str) -> Result<()> {
		self.calls.push(name.into());
		if self.failure.as_deref() == Some(name) {
			Err(Error::Internal(format!("fault:{name}")))
		} else {
			Ok(())
		}
	}
	fn res(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "source".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	fn child(&self) -> Task {
		Task {
			id: Uuid::from_u128(5),
			parent_id: Some(self.task.id),
			created_by: self.task.owner.clone().unwrap(),
			owner: None,
			status: TaskStatus::Open,
			..self.task.clone()
		}
	}
}
#[async_trait]
impl RemoteCommandScope for Scope {
	async fn binding(&mut self, _: Uuid) -> Result<Option<Binding>> {
		self.call("binding")?;
		Ok(Some(Binding {
			admission_id: Uuid::from_u128(1),
			task_id: self.task.id,
		}))
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		self.call(&format!("task:{id}"))?;
		Ok(if id == self.task.id {
			self.task.clone()
		} else {
			self.additional.get(&id).expect("fixture task").clone()
		})
	}
	async fn previous(&mut self, _: Uuid, key: &str) -> Result<Option<(String, Value)>> {
		self.call(&format!("previous:{key}"))?;
		Ok(self.previous.clone())
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.call("task_resource")?;
		Ok(self.res("task", &task.id.to_string(), json!({"saved":"attributes"})))
	}
	async fn require_builtin(&mut self, tool: &str) -> Result<()> {
		self.call(&format!("builtin:{tool}"))
	}
}
#[async_trait]
impl RemoteCommandEffects for Scope {
	async fn judgment_target(
		&mut self,
		task: Uuid,
	) -> Result<(Option<String>, aidash_domain::goal::scope::GoalRevision)> {
		assert_eq!(task, self.task.id);
		Ok((
			self.task.goal.clone(),
			aidash_domain::goal::scope::GoalRevision::new(3),
		))
	}

	async fn connection_target(
		&mut self,
		_: &aidash_domain::identity::commands::connections::ConnectionCall,
		_: bool,
	) -> Result<()> {
		self.call("connection_target")
	}

	fn connection_owner(&self) -> Option<crate::oauth_connections::Owner> {
		self.person.then(|| crate::oauth_connections::Owner {
			tenant: "source".into(),
			subject: "root".into(),
		})
	}

	async fn connection_unowned(
		&mut self,
		_: &aidash_domain::identity::commands::connections::ConnectionCall,
		_: bool,
	) -> Result<Value> {
		self.call("unowned_target")?;
		Ok(self.connection_result.clone())
	}

	async fn human_read(
		&mut self,
		_: Uuid,
		_: Uuid,
		_: Uuid,
	) -> Result<aidash_domain::HumanRequest> {
		self.human
			.clone()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	fn local_node(&self) -> &str {
		"aidash://home"
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.res(kind, id, attributes)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		if action == "run.message" {
			assert_eq!(resource.kind, "run");
			assert_eq!(resource.id, Uuid::from_u128(1).to_string());
			assert_eq!(resource.attributes, json!({"saved":"attributes"}));
		}
		self.call(&format!("require:{action}"))
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		assert_eq!(id, self.task.thread_id);
		self.call("thread")?;
		Ok(self.res("thread", &id.to_string(), json!({})))
	}
	async fn snapshot(&mut self, _: Uuid) -> Result<Value> {
		self.call("snapshot")?;
		Ok(json!({"snapshot":"visible"}))
	}
	async fn observation(
		&mut self,
		_: Uuid,
		_: usize,
		_: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		self.call("observation")?;
		self.excluded_run = exclude_run;
		Ok(self.record.clone())
	}
	async fn record(&mut self, _: Uuid, kind: &str, id: Uuid) -> Result<Value> {
		self.call(&format!("record:{kind}:{id}"))?;
		Ok(self.record.clone())
	}
	async fn children(&mut self, _: Uuid, parent: Uuid) -> Result<Value> {
		assert_eq!(parent, self.task.id);
		self.call("children")?;
		Ok(json!([]))
	}
	async fn discover(
		&mut self,
		thread: Uuid,
		search: &aidash_domain::registry::Search,
	) -> Result<aidash_domain::federation::DiscoveryCards> {
		assert_eq!(thread, self.task.thread_id);
		self.call(&format!(
			"discover:{}",
			search.kind.as_deref().unwrap_or("")
		))?;
		Ok(aidash_domain::federation::DiscoveryCards {
			agents: vec![],
			errors: vec![],
		})
	}
	async fn created_by_grant(&mut self, _: Uuid, child: Uuid) -> Result<bool> {
		assert_eq!(child, Uuid::from_u128(5));
		self.call("provenance")?;
		Ok(self.created)
	}
	async fn apply(&mut self, context: WriteContext<'_>, effect: Effect<'_>) -> Result<Applied> {
		self.call("apply")?;
		let effect = match effect {
			Effect::HumanRequest { kind, prompt } => {
				json!({"kind":"human_request","request_kind":kind,"prompt":prompt})
			}
			Effect::Claim { revision, agent } => {
				json!({"kind":"claim","revision":revision,"agent":agent})
			}
			Effect::Transition {
				revision,
				next,
				through,
				reason,
				settlement,
			} => {
				json!({"kind":"transition","revision":revision,"next":next,"through":through,"reason":reason,"settlement":settlement})
			}
			Effect::Complete {
				completion,
				through,
				abandon,
				settlement,
			} => {
				json!({"kind":"completion","completion":completion,"through":through,"abandon":abandon,"settlement":settlement})
			}
			Effect::ChildGoal { child, goal } => json!({"child":child,"goal":goal}),
			Effect::GoalVerdict { verdict, revision } => {
				json!({"kind":"goal_verdict","verdict":verdict,"revision":revision})
			}
			Effect::AbandonUnassigned { ids } => json!({"kind":"abandon_unassigned","ids":ids}),
			Effect::CreateTask { task } => json!({"kind":"create_task","task":task}),
			Effect::Delegate {
				child,
				agent,
				task_model,
			} => {
				self.delegate_models.push(task_model);
				json!({"kind":"delegate","child":child,"agent":agent})
			}
			Effect::Assign {
				child,
				policy,
				reason,
			} => json!({"kind":"assign","child":child,"policy":policy,"reason":reason}),
			Effect::Message { content, through } => {
				json!({"kind":"message","content":content,"through":through})
			}
			Effect::ReserveInput { node, key, content } => {
				json!({"kind":"reserve","node":node,"key":key,"content":content})
			}
			Effect::CommitInput { key, content, seq } => {
				json!({"kind":"commit","key":key,"content":content,"seq":seq})
			}
			Effect::DeliverInput { node, key, content } => {
				json!({"kind":"deliver","node":node,"key":key,"content":content})
			}
			Effect::ReleaseInputs { node, keys } => {
				json!({"kind":"release","node":node,"keys":keys})
			}
			Effect::Event { kind, data } => json!({"kind":"event","event_kind":kind,"data":data}),
		};
		self.applied.push(json!({"effect":effect,"task":context.task.id,"owner":context.owner,"key":context.key,"admission":context.admission}));
		Ok(Applied {
			value: json!({"saved":true}),
			output_id: self.output,
		})
	}
	async fn record_output(
		&mut self,
		grant: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<()> {
		assert_eq!(grant, Uuid::from_u128(4));
		assert_eq!(thread, self.task.thread_id);
		assert_eq!(id, Uuid::from_u128(9));
		self.call(&format!("output:{kind}"))
	}
	async fn history(
		&mut self,
		_: Uuid,
		task: Uuid,
		node: &str,
		offset: usize,
	) -> Result<Vec<Message>> {
		assert_eq!(task, self.task.id);
		assert_eq!(node, "aidash://peer");
		assert_eq!(offset, 7);
		self.call("history")?;
		Ok(self.history.clone())
	}
	async fn persist_replay(
		&mut self,
		grant: Uuid,
		task: Uuid,
		key: &str,
		digest: &str,
		result: &Value,
	) -> Result<()> {
		self.call("journal")?;
		self.journal
			.push(json!({"grant":grant,"task":task,"key":key,"digest":digest,"result":result}));
		Ok(())
	}
	async fn live(&mut self, _: Uuid) -> Result<bool> {
		self.call("live")?;
		Ok(self.live)
	}
	async fn thread_search(&mut self, thread: Uuid, input: &Value) -> Result<Value> {
		assert_eq!(thread, self.task.thread_id);
		self.call("thread_search")?;
		self.applied.push(json!({"search":input}));
		Ok(json!({"results":[]}))
	}
}
fn input<'a>(operation: &'a str, data: &'a Value) -> Command<'a> {
	Command {
		grant_id: Uuid::from_u128(4),
		admission_id: Uuid::from_u128(1),
		operation,
		data,
		node: "aidash://peer",
		agent: "agent",
		version: "1",
		request: None,
	}
}
fn agent() -> Entry {
	serde_json::from_value(json!({"id":"agent","version":"1","kind":"agent","name":{"en":"Fixture agent"},"description":{"en":"Fixture description"},"config":{"tools":["saved-tool"]}})).unwrap()
}
async fn run(scope: &mut Scope, operation: &str, data: &Value) -> Result<Value> {
	if !is_connection(operation) {
		return execute(scope, input(operation, data), &agent()).await;
	}
	match connection(scope, input(operation, data)).await? {
		ConnectionStep::Answer(result) => Ok(result),
		ConnectionStep::Call(work) => {
			let result = scope.connect(&work);
			settle_connection(scope, input(operation, data), result).await
		}
	}
}
impl Scope {
	/// Stand in for the call that the Home makes between the two leases.
	fn connect(&mut self, work: &ConnectionWork) -> Value {
		assert_eq!(work.owner.subject, "root");
		self.applied
			.push(json!({"resource":work.call.resource,"list":work.list}));
		match &self.connection_cause {
			Some(cause) => json!({"outcome":"connection","cause":cause}),
			None if work.list => self.connection_result.clone(),
			None => json!({"outcome":"result","result":self.connection_result}),
		}
	}
}
#[rstest]
#[case::ended(None)]
#[case::finished_meanwhile(Some(json!({"outcome":"result","result":"first"})))]
#[tokio::test]
async fn a_connection_result_needs_the_command_to_be_admitted_again(
	mut scope: Scope,
	#[case] saved: Option<Value>,
) {
	let data = connection_data();
	let command = input("mcp.connection_call", &data);
	let ConnectionStep::Call(work) = connection(&mut scope, command).await.unwrap() else {
		panic!("a personal connection is called")
	};
	assert!(scope.journal.is_empty());
	let result = scope.connect(&work);
	let digest = commands::prepare("mcp.connection_call", &data)
		.unwrap()
		.digest;
	scope.live = saved.is_some();
	scope.previous = saved.clone().map(|saved| (digest, saved));
	let settled = settle_connection(&mut scope, command, result).await;
	match saved {
		Some(saved) => assert_eq!(settled.unwrap(), saved),
		None => assert!(matches!(settled, Err(Error::ForbiddenBecause(_)))),
	}
}
#[rstest]
#[tokio::test]
async fn a_connection_result_refuses_disclosure_after_target_revocation(mut scope: Scope) {
	let data = connection_data();
	let command = input("mcp.connection_call", &data);
	let ConnectionStep::Call(work) = connection(&mut scope, command).await.unwrap() else {
		panic!("a personal connection is called")
	};
	let result = scope.connect(&work);
	// A target policy change can withdraw tool.invoke even while the grant stays live.
	scope.failure = Some("connection_target".into());
	let settled = settle_connection(&mut scope, command, result).await;
	assert!(settled.is_err());
	assert!(scope.journal.is_empty());
}
#[rstest]
#[tokio::test]
async fn a_connection_recheck_refuses_revoked_grant_or_changed_owner(mut scope: Scope) {
	let data = connection_data();
	let command = input("mcp.connection_call", &data);
	let ConnectionStep::Call(work) = connection(&mut scope, command).await.unwrap() else {
		panic!("a personal connection is called")
	};
	assert!(
		recheck_connection(&mut scope, command, &work.owner)
			.await
			.is_ok()
	);
	scope.live = false;
	assert!(matches!(
		recheck_connection(&mut scope, command, &work.owner).await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
	scope.live = true;
	scope.person = false;
	assert!(matches!(
		recheck_connection(&mut scope, command, &work.owner).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
}
#[rstest]
#[tokio::test]
async fn remote_judgment_requires_an_explicit_revision_only_for_a_goal(mut scope: Scope) {
	use aidash_domain::goal::scope::GoalRevision;
	let plain = run(&mut scope, "task", &json!({})).await.unwrap();
	assert_eq!(
		remote_judgment_target(plain).unwrap(),
		(scope.task.clone(), GoalRevision::INITIAL)
	);
	scope.task.goal = Some("Pre-edited Goal".into());
	let mut legacy = run(&mut scope, "task", &json!({})).await.unwrap();
	assert!(
		matches!(remote_judgment_target(legacy.clone()),Err(Error::Invalid(reason)) if reason.contains("goal_revision"))
	);
	for invalid in [Value::Null, json!(0), json!("3"), json!(-1)] {
		legacy["goal_revision"] = invalid;
		assert!(remote_judgment_target(legacy.clone()).is_err());
	}
}

#[rstest]
#[tokio::test]
async fn remote_judgment_carries_the_home_goal_revision_separately_from_the_task(mut scope: Scope) {
	scope.task.goal = Some("Read the report".into());
	scope.task.status = TaskStatus::Running;
	let plain = run(&mut scope, "task", &json!({})).await.unwrap();
	assert!(plain.get("goal_revision").is_none());
	let target = run(&mut scope, "task", &json!({"with_goal_revision":true}))
		.await
		.unwrap();
	assert_eq!(target["revision"], 8);
	assert_eq!(target["goal_revision"], 3);
	assert_eq!(
		remote_judgment_target(target.clone()).unwrap(),
		(
			scope.task.clone(),
			aidash_domain::goal::scope::GoalRevision::new(3)
		)
	);
	let data = json!({
		"key": "verdict",
		"goal_revision": target["goal_revision"],
		"verdict": {
			"run_id": Uuid::from_u128(1), "response_epoch": 1, "goal": target["goal"],
			"judgment": {"verdict": "met", "reason": "Reviewed"},
			"judged_at": chrono::Utc::now()
		}
	});
	run(&mut scope, "goal_verdict", &data).await.unwrap();
	assert_eq!(scope.applied[0]["effect"]["revision"], 3);
	assert_eq!(scope.calls.last().unwrap(), "live");
}

#[rstest]
#[tokio::test]
async fn remote_observation_keeps_attachment_metadata_and_rechecks_grant(mut scope: Scope) {
	scope.record = json!({"messages":[{"id":Uuid::from_u128(6),"attachments":[{"id":Uuid::from_u128(7),"filename":"image.png","media_type":"image/png","size_bytes":32}]}]});
	let data = json!({"offset":0,"limit":20});
	let result = run(&mut scope, "workspace_observation", &data)
		.await
		.unwrap();
	assert_eq!(
		result["messages"][0]["attachments"][0]["filename"],
		"image.png"
	);
	assert_eq!(scope.calls.last().unwrap(), "live");
	scope.live = false;
	assert!(matches!(
		run(&mut scope, "workspace_observation", &data).await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
}
#[rstest]
#[tokio::test]
async fn remote_observation_passes_an_optional_run_to_leave_out(mut scope: Scope) {
	// A caller that sends no key, as older Nodes do, gets every event.
	run(
		&mut scope,
		"workspace_observation",
		&json!({"offset":0,"limit":20}),
	)
	.await
	.unwrap();
	assert_eq!(scope.excluded_run, None);
	// A per-step view names its own Run (#942).
	let own = Uuid::from_u128(11);
	run(
		&mut scope,
		"workspace_observation",
		&json!({"offset":0,"limit":20,"exclude_run":own}),
	)
	.await
	.unwrap();
	assert_eq!(scope.excluded_run, Some(own));
	assert!(
		run(
			&mut scope,
			"workspace_observation",
			&json!({"offset":0,"limit":20,"exclude_run":"not-a-run"}),
		)
		.await
		.is_err()
	);
}
#[rstest]
#[tokio::test]
async fn message_effect_output_journal_and_final_lease_check_keep_their_order(mut scope: Scope) {
	let data = json!({"key":"id","content":"saved"});
	assert_eq!(
		run(&mut scope, "message", &data).await.unwrap(),
		json!({"sent":true})
	);
	assert_eq!(
		&scope.calls[4..],
		&[
			"task_resource",
			"thread",
			"require:message.create",
			"apply",
			"output:message",
			"journal",
			"live"
		]
	);
	assert_eq!(
		scope.applied[0],
		json!({"effect":{"kind":"message","content":"saved","through":null},"task":Uuid::from_u128(2),"owner":aidash_domain::agent_subject("aidash://peer","agent","1"),"key":format!("scoped:{}:message:id",Uuid::from_u128(4)),"admission":Uuid::from_u128(1)})
	);
	assert_eq!(scope.journal[0]["result"], json!({"sent":true}));
	assert_eq!(scope.journal[0]["key"], json!("message:id"));
}
#[rstest]
#[tokio::test]
async fn exact_durable_replays_repeat_neither_effects_nor_fresh_lease_checks(mut scope: Scope) {
	let data = json!({"key":"id","content":"saved"});
	scope.previous = Some((
		commands::prepare("message", &data).unwrap().digest,
		json!({"saved":"original"}),
	));
	scope.task.status = TaskStatus::Completed;
	scope.task.owner = Some("other".into());
	scope.live = false;
	assert_eq!(
		run(&mut scope, "message", &data).await.unwrap(),
		json!({"saved":"original"})
	);
	assert_eq!(scope.calls.len(), 4);
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
}
#[rstest]
#[case::builtin("builtin:thread_message")]
#[case::thread("thread")]
#[case::permission("require:message.create")]
#[case::effect("apply")]
#[case::output("output:message")]
#[case::journal("journal")]
#[case::lease("live")]
#[tokio::test]
async fn port_failures_stop_the_procedure_at_the_failed_boundary(
	mut scope: Scope,
	#[case] failure: &str,
) {
	scope.failure = Some(failure.into());
	assert!(
		matches!(run(&mut scope,"message",&json!({"key":"id","content":"saved"})).await,Err(Error::Internal(message)) if message==format!("fault:{failure}"))
	);
	assert_eq!(scope.calls.last().unwrap(), failure);
}
#[rstest]
#[tokio::test]
async fn lease_revocation_after_journaling_rejects_the_transaction_result(mut scope: Scope) {
	scope.live = false;
	assert!(matches!(
		run(
			&mut scope,
			"message",
			&json!({"key":"id","content":"saved"})
		)
		.await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
	assert_eq!(&scope.calls[scope.calls.len() - 2..], &["journal", "live"]);
}
#[rstest]
#[tokio::test]
async fn a_dependency_in_another_thread_stops_child_creation_before_any_effect(mut scope: Scope) {
	let mut dependency = scope.child();
	dependency.thread_id = Uuid::nil();
	let id = dependency.id;
	scope.additional.insert(id, dependency);
	let data = json!({"key":"id","task":{"title":"child","description":"","requirements":{},"dependencies":[id],"parent_id":scope.task.id}});
	assert!(matches!(
		run(&mut scope, "create_task", &data).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
}
#[rstest]
#[case::another_grant_of_the_same_parent(false, true)]
#[case::this_grant(true, true)]
#[case::another_parent(true, false)]
#[tokio::test]
async fn abandoning_asks_for_the_parent_not_for_the_grant_that_created_the_child(
	mut scope: Scope,
	#[case] created: bool,
	#[case] of_this_parent: bool,
) {
	// A follow-up Run under another grant completes a Task whose child an
	// earlier Run of the same parent created: that is the same parent.
	let mut child = scope.child();
	if !of_this_parent {
		child.parent_id = Some(Uuid::from_u128(77));
	}
	let id = child.id;
	scope.additional.insert(id, child);
	scope.created = created;
	let data = json!({"key":"abandon-1","abandon":[id]});
	let result = run(&mut scope, "run_abandon_unassigned", &data).await;
	if of_this_parent {
		assert!(result.is_ok(), "{result:?}");
		assert_eq!(
			scope.applied[0]["effect"],
			json!({"kind":"abandon_unassigned","ids":[id]})
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		assert!(scope.applied.is_empty());
	}
	// Who created the child is the Home's row-lock check, not this one.
	assert!(!scope.calls.contains(&"provenance".into()));
}
#[rstest]
#[case::provenance(false, "aidash://home", false)]
#[case::foreign_target(true, "aidash://other", false)]
#[case::bound_child(true, "aidash://home", true)]
#[tokio::test]
async fn delegation_requires_both_grant_output_provenance_and_the_local_target(
	mut scope: Scope,
	#[case] created: bool,
	#[case] node: &str,
	#[case] allowed: bool,
) {
	let child = scope.child();
	let id = child.id;
	scope.additional.insert(id, child);
	scope.created = created;
	let data = json!({"key":"id","task_id":id,"node_id":node,"agent":{"id":"next","version":"2"}});
	let result = run(&mut scope, "delegate", &data).await;
	if allowed {
		assert!(result.is_ok());
		assert_eq!(
			scope.applied[0]["effect"],
			json!({"kind":"delegate","child":id,"agent":{"id":"next","version":"2"}})
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		assert!(scope.applied.is_empty());
	}
	assert!(scope.calls.contains(&"provenance".into()));
}
#[rstest]
#[case::third_node("aidash://third/quiet-falcon-4f8k2m1z")]
#[case::receivers_own_node("aidash://peer/brave-otter-k3m9q2xa")]
#[tokio::test]
async fn a_child_handed_to_another_node_is_checked_here_and_granted_after_the_lease(
	mut scope: Scope,
	#[case] node: &str,
) {
	// Multi-hop delegation (#654): the Home checks the child under the command's
	// lease exactly as for its own Node, applies nothing and leaves the grant
	// to the caller, which prepares it after the lease ends.
	let child = scope.child();
	let id = child.id;
	scope.additional.insert(id, child);
	let data = json!({"key":"id","task_id":id,"node_id":node,"agent":{"id":"next","version":"2"}});
	assert!(is_onward(scope.local_node(), "delegate", &data));
	let onward = onward(&mut scope, input("delegate", &data)).await.unwrap();
	assert_eq!(
		onward,
		OnwardStep::HandOn(Onward {
			task_model: None,
			child: id,
			node: node.into(),
			agent: EntityRef {
				id: "next".into(),
				version: "2".into()
			},
			replay: OnwardReplay {
				request_key: "delegate:id".into(),
				digest: commands::prepare("delegate", &data).unwrap().digest,
			},
		})
	);
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
	assert_eq!(
		scope.calls,
		[
			"binding".to_owned(),
			"task:00000000-0000-0000-0000-000000000002".to_owned(),
			"builtin:task_delegate".to_owned(),
			"previous:delegate:id".to_owned(),
			"task_resource".to_owned(),
			format!("task:{id}"),
			"provenance".to_owned(),
			"live".to_owned(),
		]
	);
}
#[rstest]
#[case::not_created_by_this_grant(false, true, true, ForbiddenReason::WrongScope)]
#[case::grant_ended(true, false, true, ForbiddenReason::CrossNodeGrantRevoked)]
#[case::someone_elses_child(true, true, false, ForbiddenReason::WrongScope)]
#[tokio::test]
async fn an_onward_delegation_fails_closed_like_a_local_one(
	mut scope: Scope,
	#[case] created: bool,
	#[case] live: bool,
	#[case] own_child: bool,
	#[case] expected: ForbiddenReason,
) {
	let mut child = scope.child();
	if !own_child {
		child.parent_id = Some(Uuid::from_u128(77));
	}
	let id = child.id;
	scope.additional.insert(id, child);
	scope.created = created;
	scope.live = live;
	let data = json!({"key":"id","task_id":id,"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent":{"id":"next","version":"2"}});
	let result = onward(&mut scope, input("delegate", &data)).await;
	assert!(
		matches!(result, Err(Error::ForbiddenBecause(reason)) if reason == expected),
		"{result:?}"
	);
	assert!(scope.applied.is_empty());
}

#[rstest]
#[tokio::test]
async fn delegate_and_onward_preserve_explicit_vs_inherited_model_intent(mut scope: Scope) {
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
	let child = scope.child();
	let id = child.id;
	scope.additional.insert(id, child);

	// Local delegate with only inherited_task_model must stay Inherited so
	// precedence is resolved under the child Task lock.
	let local_inherited = json!({
		"key": "local-inherited",
		"task_id": id,
		"node_id": scope.local_node(),
		"agent": {"id": "flexible", "version": "1.0.0"},
		"inherited_task_model": inherited
	});
	run(&mut scope, "delegate", &local_inherited).await.unwrap();
	assert_eq!(
		scope.delegate_models,
		vec![Some(TaskModelSelection::Inherited(inherited.clone()))]
	);

	// Explicit task_model overrides inherited_task_model on both local and onward paths.
	let local_explicit = json!({
		"key": "local-explicit",
		"task_id": id,
		"node_id": scope.local_node(),
		"agent": {"id": "flexible", "version": "1.0.0"},
		"task_model": explicit,
		"inherited_task_model": inherited
	});
	run(&mut scope, "delegate", &local_explicit).await.unwrap();
	assert_eq!(
		scope.delegate_models.last(),
		Some(&Some(TaskModelSelection::Explicit(explicit.clone())))
	);

	let onward_inherited = json!({
		"key": "onward-inherited",
		"task_id": id,
		"node_id": "aidash://third/quiet-falcon-4f8k2m1z",
		"agent": {"id": "flexible", "version": "1.0.0"},
		"inherited_task_model": inherited
	});
	assert_eq!(
		onward(&mut scope, input("delegate", &onward_inherited))
			.await
			.unwrap(),
		OnwardStep::HandOn(Onward {
			task_model: Some(TaskModelSelection::Inherited(inherited.clone())),
			child: id,
			node: "aidash://third/quiet-falcon-4f8k2m1z".into(),
			agent: EntityRef {
				id: "flexible".into(),
				version: "1.0.0".into(),
			},
			replay: OnwardReplay {
				request_key: "delegate:onward-inherited".into(),
				digest: commands::prepare("delegate", &onward_inherited)
					.unwrap()
					.digest,
			},
		})
	);

	let onward_explicit = json!({
		"key": "onward-explicit",
		"task_id": id,
		"node_id": "aidash://third/quiet-falcon-4f8k2m1z",
		"agent": {"id": "flexible", "version": "1.0.0"},
		"task_model": explicit,
		"inherited_task_model": inherited
	});
	assert!(matches!(
		onward(&mut scope, input("delegate", &onward_explicit))
			.await
			.unwrap(),
		OnwardStep::HandOn(Onward {
			task_model: Some(TaskModelSelection::Explicit(model)),
			..
		}) if model == explicit
	));
}
/// A repeat of an onward `delegate` the Home already handed on answers what it
/// answered then (#1013 review), though the target has claimed the child since
/// and a fresh check would refuse it.
#[rstest]
#[tokio::test]
async fn a_repeated_onward_delegation_answers_its_saved_result(mut scope: Scope) {
	let mut child = scope.child();
	child.owner = Some(aidash_domain::agent_subject("aidash://third", "next", "2"));
	child.status = TaskStatus::Claimed;
	let id = child.id;
	scope.additional.insert(id, child);
	let data = json!({"key":"id","task_id":id,"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent":{"id":"next","version":"2"}});
	let saved = json!({"task_id":id,"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent_id":"next","agent_version":"2"});
	let digest = commands::prepare("delegate", &data).unwrap().digest;
	scope.previous = Some((digest, saved.clone()));
	assert_eq!(
		onward(&mut scope, input("delegate", &data)).await.unwrap(),
		OnwardStep::Replay(saved)
	);
	assert!(scope.applied.is_empty());
	// Other input under the same key is still a conflict.
	scope.previous = Some(("another digest".into(), json!({})));
	assert!(matches!(
		onward(&mut scope, input("delegate", &data)).await,
		Err(Error::Conflict(_))
	));
	// Without a saved answer the claimed child is refused, as before.
	scope.previous = None;
	assert!(matches!(
		onward(&mut scope, input("delegate", &data)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}

/// A fake Home for [`hand_on`]: `revoked` stands for a revocation of the
/// asking grant after the command's lease ended.
#[derive(Default)]
struct Handing {
	revoked: bool,
	refused: Option<&'static str>,
	save_fails: bool,
	calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
	saved: std::sync::Mutex<Vec<(Uuid, OnwardReplay, Value)>>,
}
struct HandingScope {
	revoked: bool,
	refused: Option<&'static str>,
	calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
	chain: Vec<String>,
}
impl Handing {
	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
}
impl HandingScope {
	fn call(&self, name: impl Into<String>) {
		self.calls.lock().unwrap().push(name.into());
	}
	fn resource(kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "source".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
}
impl HandOnRepository for Handing {
	fn with_scope<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		chain: &'o [String],
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn HandOnScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.calls
				.lock()
				.unwrap()
				.push(format!("begin:{}", chain.join(",")));
			let mut scope = HandingScope {
				revoked: self.revoked,
				refused: self.refused,
				calls: self.calls.clone(),
				chain: chain.to_vec(),
			};
			let result = work(&mut scope, std::marker::PhantomData).await;
			scope
				.calls
				.lock()
				.unwrap()
				.push(if result.is_ok() { "commit" } else { "refuse" }.into());
			result
		})
	}
	fn delegate<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		chain: Vec<String>,
		onward: &'o Onward,
	) -> futures_util::future::BoxFuture<'o, Result<Delegation>> {
		Box::pin(async move {
			self.calls
				.lock()
				.unwrap()
				.push(format!("delegate:{}", chain.len()));
			Ok(Delegation {
				task_id: onward.child,
				node_id: onward.node.clone(),
				agent_id: onward.agent.id.clone(),
				agent_version: onward.agent.version.clone(),
			})
		})
	}
	fn save_replay<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		grant: Uuid,
		replay: &'o OnwardReplay,
		result: &'o Value,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.calls.lock().unwrap().push("save".into());
			if self.save_fails {
				return Err(Error::Internal("fault:save".into()));
			}
			self.saved
				.lock()
				.unwrap()
				.push((grant, replay.clone(), result.clone()));
			Ok(())
		})
	}
}
#[async_trait]
impl HandOnScope for HandingScope {
	async fn live(&mut self, _: Uuid) -> Result<bool> {
		self.call("live");
		Ok(!self.revoked)
	}
	async fn task_read(&mut self, id: Uuid) -> Result<Task> {
		self.call("task_read");
		Ok(Task {
			id,
			thread_id: Uuid::from_u128(3),
			title: String::new(),
			description: String::new(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: self.chain[1].clone(),
			dependencies: vec![],
			parent_id: Some(Uuid::from_u128(2)),
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: chrono::Utc::now(),
		})
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		Ok(Self::resource("task", &task.id.to_string(), json!({})))
	}
	fn node_resource(&self, node: &str) -> Resource {
		Self::resource("node", node, json!({"remote_node": node}))
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		assert_eq!(self.chain.len(), 3, "the whole chain decides");
		self.call(format!("require:{action}"));
		if self.refused == Some(action) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
}
fn handed() -> Onward {
	Onward {
		task_model: None,
		child: Uuid::from_u128(5),
		node: "aidash://third/quiet-falcon-4f8k2m1z".into(),
		agent: EntityRef {
			id: "next".into(),
			version: "2".into(),
		},
		replay: OnwardReplay {
			request_key: "delegate:id".into(),
			digest: "digest".into(),
		},
	}
}
fn chain() -> Vec<String> {
	vec![
		"root".into(),
		aidash_domain::agent_subject("aidash://peer", "agent", "1"),
		aidash_domain::agent_subject("aidash://third/quiet-falcon-4f8k2m1z", "next", "2"),
	]
}

/// The asking grant is checked again after the command's lease: one revoked
/// in between hands nothing on (#1013 review).
#[tokio::test]
async fn a_grant_revoked_after_the_lease_hands_nothing_on() {
	let home = Handing {
		revoked: true,
		..Default::default()
	};
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			hand_on(
				&home,
				outside,
				"root",
				Uuid::from_u128(4),
				chain(),
				handed(),
			)
			.await
		},
	))
	.await;
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(
				ForbiddenReason::CrossNodeGrantRevoked
			))
		),
		"{result:?}"
	);
	assert_eq!(
		home.calls(),
		[
			format!("begin:{}", chain().join(",")),
			"live".into(),
			"refuse".into()
		]
	);
	assert!(home.saved.lock().unwrap().is_empty());
}

/// A live grant whose chain may hand the child on is handed on and its answer
/// saved under the asking grant's command; a refusal of the chain or a chain
/// that does not start with the authenticated root hands nothing on.
#[rstest]
#[case::handed(None, "root", None)]
#[case::child_refused(Some("task.delegate"), "root", Some(ForbiddenReason::PolicyDenied))]
#[case::node_refused(
	Some("federation.execute"),
	"root",
	Some(ForbiddenReason::PolicyDenied)
)]
#[case::another_root(None, "someone-else", Some(ForbiddenReason::WrongScope))]
#[tokio::test]
async fn a_live_grant_hands_on_only_what_its_whole_chain_may(
	#[case] refused: Option<&'static str>,
	#[case] root: &str,
	#[case] refusal: Option<ForbiddenReason>,
) {
	let home = Handing {
		refused,
		..Default::default()
	};
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| hand_on(&home, outside, root, Uuid::from_u128(4), chain(), handed()).await,
	))
	.await;
	let calls = home.calls();
	if let Some(expected) = refusal {
		assert!(
			matches!(result, Err(Error::ForbiddenBecause(reason)) if reason == expected),
			"{result:?}"
		);
		assert!(!calls.iter().any(|call| call.starts_with("delegate")));
		assert!(home.saved.lock().unwrap().is_empty());
	} else {
		let result = result.unwrap();
		assert_eq!(result["task_id"], json!(Uuid::from_u128(5)));
		assert_eq!(
			*home.saved.lock().unwrap(),
			[(Uuid::from_u128(4), handed().replay, result)]
		);
		assert_eq!(
			calls[1..],
			[
				"live",
				"task_read",
				"require:task.delegate",
				"require:federation.execute",
				"commit",
				"delegate:3",
				"save"
			]
		);
	}
}

/// The child is handed on whether or not its answer is saved, so a failed save
/// still answers the delegation.
#[tokio::test]
async fn a_hand_on_whose_answer_is_not_saved_still_answers_it() {
	let home = Handing {
		save_fails: true,
		..Default::default()
	};
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			hand_on(
				&home,
				outside,
				"root",
				Uuid::from_u128(4),
				chain(),
				handed(),
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(result["node_id"], "aidash://third/quiet-falcon-4f8k2m1z");
	assert_eq!(home.calls().last().unwrap(), "save");
}
#[rstest]
#[tokio::test]
async fn the_homes_own_node_is_never_handed_on(mut scope: Scope) {
	let child = scope.child();
	let id = child.id;
	scope.additional.insert(id, child);
	let data = json!({"key":"id","task_id":id,"node_id":"aidash://home","agent":{"id":"next","version":"2"}});
	assert!(!is_onward(scope.local_node(), "delegate", &data));
	assert!(!is_onward(
		scope.local_node(),
		"create_task",
		&json!({"node_id":"aidash://third/quiet-falcon-4f8k2m1z"})
	));
	assert!(matches!(
		onward(&mut scope, input("delegate", &data)).await,
		Err(Error::Invalid(_))
	));
	assert!(scope.calls.is_empty());
}
#[rstest]
#[case::created(true)]
#[case::not_created(false)]
#[tokio::test]
async fn a_receiver_asks_whether_its_grant_created_a_task(mut scope: Scope, #[case] created: bool) {
	scope.created = created;
	let result = run(
		&mut scope,
		"created_task",
		&json!({"task_id":Uuid::from_u128(5)}),
	)
	.await
	.unwrap();
	assert_eq!(result, json!({"created": created}));
	assert_eq!(
		scope.calls,
		[
			"binding",
			"task:00000000-0000-0000-0000-000000000002",
			"builtin:task_delegate",
			"task_resource",
			"provenance",
			"live"
		]
	);
	assert!(scope.journal.is_empty());
}
#[rstest]
#[tokio::test]
async fn a_remote_run_discovers_from_its_homes_task_node_and_rechecks_the_grant(mut scope: Scope) {
	let result = run(&mut scope, "discover", &json!({"search":{"kind":"agent"}}))
		.await
		.unwrap();
	assert_eq!(result, json!({"agents":[],"errors":[]}));
	assert_eq!(
		scope.calls,
		[
			"binding",
			"task:00000000-0000-0000-0000-000000000002",
			"builtin:agent_discover",
			"task_resource",
			"discover:agent",
			"live"
		]
	);
	// Discovery writes nothing and is never recorded for replay.
	assert!(scope.journal.is_empty());
	scope.live = false;
	assert!(matches!(
		run(&mut scope, "discover", &json!({})).await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
}
#[rstest]
#[tokio::test]
async fn remote_failure_accepts_the_declared_kind_without_private_text(mut scope: Scope) {
	let data =
		json!({"key":"id","revision":8,"status":"FAILED","through_seq":0,"reason":"could_not"});
	run(&mut scope, "run_message_terminal_transition", &data)
		.await
		.unwrap();
	assert_eq!(scope.applied[0]["effect"]["reason"], "could_not");
}

fn frozen(disposition: aidash_domain::settlement::RunDisposition) -> Value {
	use aidash_domain::settlement::{AttemptId, SettlementId, SettlementOutcome, SettlementRecord};
	let run = Uuid::from_u128(1);
	let attempt = AttemptId::for_run(run, 0);
	json!(
		SettlementRecord::new(
			SettlementId::for_attempt(attempt),
			SettlementOutcome::RunAttempt {
				task_id: Uuid::from_u128(2),
				run_id: run,
				attempt_id: attempt,
				disposition,
			},
			vec![],
			vec![],
			vec![aidash_domain::settlement::UnrecordedCallRecord {
				invocation_id: Uuid::from_u128(77),
				tool: "shell".into(),
				moved_on: false,
			}],
			None,
			"2030-01-01T00:00:00Z".parse().unwrap(),
		)
		.unwrap()
	)
}

/// The Home stores what the executing Node froze, so the effect has to carry
/// it: a checked but dropped record loses its Unrecorded Calls.
#[rstest]
#[tokio::test]
async fn a_frozen_settlement_reaches_the_home_effect(mut scope: Scope) {
	use aidash_domain::settlement::{ApplicationFailureCode, BoundaryFailure, RunDisposition};
	let completed = frozen(RunDisposition::Completed { verdict_ref: None });
	let failed = frozen(RunDisposition::Failed {
		failure: BoundaryFailure::Application(ApplicationFailureCode::Unclassified),
	});
	let task = Uuid::from_u128(2);
	let key = "id";
	let mut complete = json!({
		"key":key,"settlement_version":3,"settlement":completed,"through_seq":0,
		"completion":aidash_domain::deliverable::Completion::new(
			task,
			key,
			"saved".into(),
			None,
		),
	});
	complete["completion"]["message_id"] = json!(
		aidash_domain::deliverable::Completion::message_id(task, key)
	);
	run(&mut scope, "run_message_complete", &complete)
		.await
		.unwrap();
	assert_eq!(scope.applied[0]["effect"]["settlement"], completed);

	let transition = json!({
		"revision":8,"status":"FAILED","through_seq":0,"settlement_version":3,"settlement":failed
	});
	run(&mut scope, "run_message_terminal_transition", &transition)
		.await
		.unwrap();
	assert_eq!(scope.applied[1]["effect"]["settlement"], failed);
}

#[rstest]
#[case::another_end(json!({"settlement_version":3,"settlement":frozen(
	aidash_domain::settlement::RunDisposition::Completed { verdict_ref: None }
)}), "The settlement does not end the Task that way")]
#[case::none(json!({"settlement_version":3}), "Invalid v3 completion settlement record")]
#[case::earlier_version(json!({"settlement_version":2,"settlement":{}}), "This settlement version carries no settlement record")]
#[case::unknown_version(json!({"settlement_version":4}), "Unsupported completion settlement version")]
#[tokio::test]
async fn a_terminal_transition_needs_the_settlement_its_version_names(
	mut scope: Scope,
	#[case] extra: Value,
	#[case] message: &str,
) {
	let mut data = json!({"revision":8,"status":"FAILED","through_seq":0});
	for (name, value) in extra.as_object().unwrap() {
		data[name] = value.clone();
	}
	assert!(matches!(
		run(&mut scope, "run_message_terminal_transition", &data).await,
		Err(Error::Invalid(error)) if error == message
	));
	assert!(scope.applied.is_empty());
}

#[rstest]
#[case::private("run_message_terminal_transition",json!({"key":"id","revision":8,"status":"FAILED","through_seq":0,"reason":"private"}),"invalid remote failure reason")]
#[case::terminal("run_message_terminal_transition",json!({"key":"id","revision":8,"status":"COMPLETED","through_seq":-1}),"invalid terminal sequence")]
#[case::complete("run_message_complete",json!({"key":"id","settlement_version":2,"completion":aidash_domain::deliverable::Completion::new(Uuid::nil(), "id", "saved".into(), None),"through_seq":-1}),"Invalid completion settlement identity")]
#[case::complete_v3_bad_record("run_message_complete",json!({"key":"id","settlement_version":3,"completion":aidash_domain::deliverable::Completion::new(Uuid::from_u128(2), "id", "saved".into(), None),"through_seq":0,"settlement":{"invalid":true}}),"Invalid v3 completion settlement record")]
#[tokio::test]
async fn negative_terminal_boundaries_fail_before_persistence(
	mut scope: Scope,
	#[case] operation: &str,
	#[case] data: Value,
	#[case] message: &str,
) {
	assert!(
		matches!(run(&mut scope,operation,&data).await,Err(Error::Invalid(error)) if error==message)
	);
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
}
#[rstest]
#[case::reserve("run_message_reserve", "reserve")]
#[case::commit("run_message_commit", "commit")]
#[case::deliver("run_message_delivery", "deliver")]
#[tokio::test]
async fn input_delivery_uses_run_and_thread_authority_without_mutation_replay(
	mut scope: Scope,
	#[case] operation: &str,
	#[case] kind: &str,
) {
	let key = format!("human:{}:input", Uuid::from_u128(1));
	let data = json!({"key":key,"content":"input","input_seq":17});
	assert!(run(&mut scope, operation, &data).await.is_ok());
	assert_eq!(
		&scope.calls[2..],
		&[
			"task_resource",
			"require:run.message",
			"thread",
			"require:message.create",
			"apply",
			"live"
		]
	);
	assert_eq!(scope.applied[0]["effect"]["kind"], json!(kind));
	assert_eq!(scope.applied[0]["effect"]["key"], json!(key));
	if kind == "commit" {
		assert_eq!(scope.applied[0]["effect"]["seq"], json!(17));
	} else {
		assert_eq!(scope.applied[0]["effect"]["node"], json!("aidash://peer"));
	}
	assert!(scope.journal.is_empty());
}
#[rstest]
#[tokio::test]
async fn empty_inputs_are_rejected_after_both_authority_checks(mut scope: Scope) {
	let data = json!({"key":format!("human:{}:input",Uuid::from_u128(1)),"content":""});
	assert!(
		matches!(run(&mut scope,"run_message_reserve",&data).await,Err(Error::Domain(aidash_domain::Error::Invalid(message))) if message=="run message must contain 1 to 64000 bytes")
	);
	assert_eq!(scope.calls.last().unwrap(), "require:message.create");
	assert!(scope.applied.is_empty());
}
#[rstest]
#[case::ack("run_message_ack", false)]
#[case::release("run_message_release", true)]
#[tokio::test]
async fn input_acknowledgement_and_release_keep_their_existing_effect_contract(
	mut scope: Scope,
	#[case] operation: &str,
	#[case] written: bool,
) {
	let keys = vec![format!("human:{}:input", Uuid::from_u128(1))];
	assert_eq!(
		run(&mut scope, operation, &json!({"keys":keys}))
			.await
			.unwrap(),
		json!({"acknowledged":true})
	);
	assert_eq!(!scope.applied.is_empty(), written);
	assert!(scope.journal.is_empty());
	assert_eq!(scope.calls.last().unwrap(), "live");
}
#[rstest]
#[case::foreign_run(vec![format!("human:{}:input",Uuid::nil())],true)]
#[case::too_many(vec![format!("human:{}:input",Uuid::from_u128(1));1025],false)]
#[tokio::test]
async fn release_validates_every_key_before_its_effect(
	mut scope: Scope,
	#[case] keys: Vec<String>,
	#[case] domain: bool,
) {
	let result = run(&mut scope, "run_message_release", &json!({"keys":keys})).await;
	if domain {
		assert!(
			matches!(result,Err(Error::Domain(aidash_domain::Error::Invalid(message))) if message=="invalid scoped run message key")
		);
	} else {
		assert!(matches!(result,Err(Error::Invalid(message)) if message=="too many input keys"));
	}
	assert!(scope.applied.is_empty());
}
#[rstest]
#[tokio::test]
async fn audit_effects_bind_the_saved_task_grant_and_admission_without_protected_bytes(
	mut scope: Scope,
) {
	let data = json!({"key":"id","kind":"remote.tool.completed","data":{"run_id":Uuid::from_u128(1),"call":{"id":"call","name":"tool","arguments":"protected"},"result":"protected"}});
	assert_eq!(
		run(&mut scope, "event", &data).await.unwrap(),
		json!({"recorded":true})
	);
	assert_eq!(
		scope.applied[0]["effect"],
		json!({"kind":"event","event_kind":"task.remote_tool_completed","data":{"task_id":Uuid::from_u128(2),"grant_id":Uuid::from_u128(4),"remote_run_id":Uuid::from_u128(1),"detail":{"call":{"id":"call","name":"tool"}}}})
	);
	assert_eq!(scope.journal.len(), 1);
}
#[rstest]
#[tokio::test]
async fn history_rechecks_disclosure_for_every_stored_message(mut scope: Scope) {
	scope.history = (10..12)
		.map(|id| Message {
			causing_event: None,
			dedup_key: None,
			trace_id: None,
			id: Uuid::from_u128(id),
			thread_id: scope.task.thread_id,
			sender: "human@aidash://peer".into(),
			content: "protected".into(),
			completion: None,
			idempotency_key: None,
			created_at: chrono::Utc::now(),
			run_id: None,
		})
		.collect();
	assert_eq!(
		run(&mut scope, "run_message_history", &json!({"offset":7}))
			.await
			.unwrap(),
		json!([{"visible":true},{"visible":true}])
	);
	assert_eq!(
		&scope.calls[3..],
		&[
			"history",
			&format!("record:message:{}", Uuid::from_u128(10)),
			&format!("record:message:{}", Uuid::from_u128(11)),
			"live"
		]
	);
	assert!(scope.journal.is_empty());
}
#[rstest]
#[tokio::test]
async fn chunk_size_errors_follow_the_original_record_disclosure_check(mut scope: Scope) {
	let id = Uuid::from_u128(9);
	let data = json!({"kind":"artifact","id":id,"offset":0,"max_chars":16001});
	assert!(
		matches!(run(&mut scope,"thread_record_chunk",&data).await,Err(Error::Invalid(message)) if message=="thread chunk exceeds 16000 characters")
	);
	assert_eq!(
		scope.calls.last().unwrap(),
		&format!("record:artifact:{id}")
	);
}
#[rstest]
#[tokio::test]
async fn a_missing_output_identifier_rejects_the_effect_before_journaling(mut scope: Scope) {
	scope.output = None;
	assert!(
		matches!(run(&mut scope,"message",&json!({"key":"id","content":"saved"})).await,Err(Error::Upstream(failure)) if failure.to_string()=="remote output identifier missing")
	);
	assert!(scope.journal.is_empty());
	assert_eq!(scope.calls.last().unwrap(), "apply");
}

#[rstest]
#[tokio::test]
async fn claims_bind_the_complete_inspected_agent_definition(mut scope: Scope) {
	let definition = agent();
	let data = json!({"entry":definition,"revision":8});
	assert!(run(&mut scope, "claim", &data).await.is_ok());
	assert_eq!(
		scope.applied[0]["effect"],
		json!({"kind":"claim","revision":8,"agent":definition})
	);
}
#[rstest]
#[case::only_reference(json!({"id":"agent","version":"1"}))]
#[case::changed_config(json!({"id":"agent","version":"1","kind":"agent","name":{"en":"Fixture agent"},"description":{"en":"Fixture description"},"capabilities":[],"tags":[],"languages":[],"skills":[],"schema":{},"config":{"tools":["other-tool"]}}))]
#[tokio::test]
async fn a_matching_agent_id_and_version_do_not_authorize_an_incomplete_or_changed_claim_definition(
	mut scope: Scope,
	#[case] entry: Value,
) {
	assert!(matches!(
		run(&mut scope, "claim", &json!({"entry":entry,"revision":8})).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
}

fn connection_data() -> Value {
	json!({"tool_key":{"source":"registry","registry_deployment":"aidash://peer","id":"mcp","version":"1"},"resource":"https://mcp.example/tools","tool_name":"search","arguments":{"query":"private"},"idempotency_key":"logical-call","kind":"connection"})
}
#[rstest]
#[tokio::test]
async fn connection_consent_retries_the_same_key_then_replays_its_success(mut scope: Scope) {
	let data = connection_data();
	scope.connection_cause = Some(
		aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
			resource: data["resource"].as_str().unwrap().into(),
		},
	);
	let missing = run(&mut scope, "mcp.connection_call", &data).await.unwrap();
	assert_eq!(missing["cause"]["error"], "connection_required");
	assert!(scope.journal.is_empty());
	scope.connection_cause = None;
	scope.connection_result = json!({"content":[{"type":"text","text":"called"}]});
	let called = run(&mut scope, "mcp.connection_call", &data).await.unwrap();
	assert_eq!(
		called,
		json!({"outcome":"result","result":scope.connection_result})
	);
	assert_eq!(scope.journal.len(), 1);
	scope.previous = Some((
		scope.journal[0]["digest"].as_str().unwrap().into(),
		called.clone(),
	));
	scope.applied.clear();
	assert_eq!(
		run(&mut scope, "mcp.connection_call", &data).await.unwrap(),
		called
	);
	assert!(scope.applied.is_empty());
	let mut changed = data;
	changed["arguments"] = json!({"query":"other"});
	assert!(matches!(
		run(&mut scope, "mcp.connection_call", &changed).await,
		Err(Error::Conflict(_))
	));
}
#[rstest]
#[case::scope_shaped_result(json!({"error":"connection_scope_insufficient","resource":"https://mcp.example/tools"}), true)]
#[case::connection_shaped_result(json!({"error":"connection_required","resource":"https://mcp.example/tools"}), true)]
#[case::refused(json!({"error":"connection_remote_refused"}), true)]
#[tokio::test]
async fn only_pre_execution_connection_outcomes_can_retry(
	mut scope: Scope,
	#[case] value: Value,
	#[case] persisted: bool,
) {
	scope.connection_result = value.clone();
	let wire = run(&mut scope, "mcp.connection_call", &connection_data())
		.await
		.unwrap();
	assert_eq!(wire, json!({"outcome":"result","result":value}));
	assert_eq!(!scope.journal.is_empty(), persisted);
}
#[rstest]
#[case::optional(json!({"outcome":"not_personal"}))]
#[case::personal_only(json!({"outcome":"result","result":{"error":"secret_unavailable"}}))]
#[tokio::test]
async fn a_non_person_root_uses_only_the_validated_unowned_path(
	mut scope: Scope,
	#[case] value: Value,
) {
	scope.person = false;
	scope.connection_result = value.clone();
	assert_eq!(
		run(&mut scope, "mcp.connection_call", &connection_data())
			.await
			.unwrap(),
		value
	);
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
	assert!(scope.calls.contains(&"unowned_target".into()));
	assert!(!scope.calls.iter().any(|c| c.starts_with("previous:")));
}

#[rstest]
#[tokio::test]
async fn connection_call_requires_run_tool_authority_before_replay(mut scope: Scope) {
	scope.failure = Some("require:tool.invoke".into());
	assert!(
		run(&mut scope, "mcp.connection_call", &connection_data())
			.await
			.is_err()
	);
	assert!(scope.applied.is_empty());
	assert!(!scope.calls.iter().any(|c| c.starts_with("previous:")));
}

// Remote Agent Plugins remain banned at admission. These effect tests retain the
// metadata-only protocol for when the plugin admission contract is introduced.
#[rstest]
#[case::tools(json!({"outcome":"tools","tools":[]}))]
#[case::fallback(json!({"outcome":"not_personal"}))]
#[case::required(json!({"outcome":"connection","cause":{"error":"connection_required","resource":"https://mcp.example/tools"}}))]
#[case::scope(json!({"outcome":"connection","cause":{"error":"connection_scope_insufficient","resource":"https://mcp.example/tools","scope":"read"}}))]
#[tokio::test]
async fn connection_listing_is_authorized_and_never_replay_persisted(
	mut scope: Scope,
	#[case] value: Value,
) {
	let mut data = connection_data();
	data["tool_key"] = json!({"source":"plugin","plugin":"docs","digest":"sha256:copy","server":"docs","schema_digest":null});
	data["tool_name"] = json!("");
	data["arguments"] = json!({});
	data["idempotency_key"] = json!("");
	scope.connection_result = value.clone();
	assert_eq!(
		run(&mut scope, "mcp.connection_list", &data).await.unwrap(),
		value
	);
	assert!(scope.journal.is_empty());
	assert!(scope.applied[0]["list"].as_bool().unwrap());
	assert!(scope.calls.contains(&"require:tool.invoke".into()));
	assert!(!scope.calls.iter().any(|call| call.starts_with("previous:")));
	scope.failure = Some("require:tool.invoke".into());
	scope.applied.clear();
	assert!(run(&mut scope, "mcp.connection_list", &data).await.is_err());
	assert!(scope.applied.is_empty());
}

#[rstest]
#[tokio::test]
async fn current_tool_and_destination_authority_are_checked_before_personal_lookup_or_replay(
	mut scope: Scope,
) {
	scope.failure = Some("connection_target".into());
	assert!(
		run(&mut scope, "mcp.connection_call", &connection_data())
			.await
			.is_err()
	);
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
	assert!(
		!scope
			.calls
			.iter()
			.any(|call| call.starts_with("previous:") || call == "unowned_target")
	);
}

fn assign_data() -> Value {
	json!({"key":"assign","task_id":Uuid::from_u128(5),"policy":"policy","reason":"work"})
}
#[rstest]
#[tokio::test]
async fn forwarded_assignment_needs_the_grants_own_child_and_is_replay_journaled(mut scope: Scope) {
	let child = scope.child();
	scope.additional.insert(child.id, child);
	let data = assign_data();
	assert_eq!(
		run(&mut scope, "task_assign", &data).await.unwrap(),
		json!({"saved":true})
	);
	assert!(scope.calls.contains(&"builtin:task_assign".to_string()));
	assert_eq!(
		scope.applied[0]["effect"],
		json!({"kind":"assign","child":Uuid::from_u128(5),"policy":"policy","reason":"work"})
	);
	assert_eq!(scope.journal[0]["key"], json!("task_assign:assign"));
	assert_eq!(scope.calls.last().unwrap(), "live");
}
#[rstest]
#[case::not_created_by_this_grant(false, false)]
#[case::another_task_of_the_thread(true, true)]
#[tokio::test]
async fn forwarded_assignment_refuses_a_task_the_grant_did_not_create(
	mut scope: Scope,
	#[case] created: bool,
	#[case] foreign_parent: bool,
) {
	let mut child = scope.child();
	if foreign_parent {
		child.parent_id = Some(Uuid::from_u128(77));
	}
	scope.additional.insert(child.id, child);
	scope.created = created;
	assert!(matches!(
		run(&mut scope, "task_assign", &assign_data()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.applied.is_empty());
	assert!(scope.journal.is_empty());
}
#[rstest]
#[tokio::test]
async fn forwarded_assignment_refuses_fields_it_does_not_define(mut scope: Scope) {
	let child = scope.child();
	scope.additional.insert(child.id, child);
	let mut data = assign_data();
	data["node_id"] = json!("aidash://elsewhere");
	assert!(matches!(
		run(&mut scope, "task_assign", &data).await,
		Err(Error::Invalid(_))
	));
	assert!(scope.applied.is_empty());
}
fn connection_prompt() -> String {
	json!({"resource":"https://mcp.example.com","scopes":["read"],"reason":"needed","tool":"connection_request","message":"Connect"}).to_string()
}
#[rstest]
#[tokio::test]
async fn forwarded_connection_request_asks_the_home_person_under_human_request_authority(
	mut scope: Scope,
) {
	let data = json!({"key":"ask","prompt":connection_prompt()});
	run(&mut scope, "connection_request", &data).await.unwrap();
	assert!(
		scope
			.calls
			.contains(&"builtin:connection_request".to_string())
	);
	assert!(scope.calls.contains(&"require:human.request".to_string()));
	assert_eq!(
		scope.applied[0]["effect"]["request_kind"],
		aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
	);
}
#[rstest]
#[tokio::test]
async fn forwarded_connection_request_needs_a_person_at_the_root(mut scope: Scope) {
	scope.person = false;
	let data = json!({"key":"ask","prompt":connection_prompt()});
	assert!(matches!(
		run(&mut scope, "connection_request", &data).await,
		Err(Error::Invalid(_))
	));
	assert!(scope.applied.is_empty());
}
#[rstest]
#[case::not_json("not json")]
#[case::other_tool(r#"{"tool":"human_request","resource":"https://mcp.example.com/"}"#)]
#[case::not_canonical(r#"{"tool":"connection_request","resource":"HTTPS://MCP.EXAMPLE.COM"}"#)]
#[tokio::test]
async fn forwarded_connection_request_rechecks_the_prompt_the_tool_composed(
	mut scope: Scope,
	#[case] prompt: &str,
) {
	let data = json!({"key":"ask","prompt":prompt});
	assert!(run(&mut scope, "connection_request", &data).await.is_err());
	assert!(scope.applied.is_empty());
}
#[rstest]
#[tokio::test]
async fn forwarded_thread_search_needs_thread_read_and_refuses_images(mut scope: Scope) {
	let data = json!({"run_id":Uuid::from_u128(1),"input":{"query":"notes","limit":3}});
	run(&mut scope, "thread_search", &data).await.unwrap();
	assert!(scope.calls.contains(&"require:thread.read".to_string()));
	assert_eq!(
		scope.applied[0],
		json!({"search":{"query":"notes","limit":3}})
	);
	assert!(scope.journal.is_empty(), "a search is a read");
	scope.applied.clear();
	let image = json!({"input":{"query":"x","image":{"file_id":"a"}}});
	assert!(matches!(
		run(&mut scope, "thread_search", &image).await,
		Err(Error::Invalid(_))
	));
	assert!(scope.applied.is_empty());
}

fn outbound_prompt() -> String {
	aidash_domain::capabilities::approvals::outbound_prompt(
		"https://docs.example.com/a.txt",
		"https://docs.example.com",
	)
}
#[rstest]
#[tokio::test]
async fn forwarded_outbound_request_asks_the_home_person_under_human_request_authority(
	mut scope: Scope,
) {
	let data = json!({"run_id":Uuid::from_u128(1),"key":"ask","prompt":outbound_prompt()});
	run(&mut scope, "outbound_request", &data).await.unwrap();
	assert!(scope.calls.contains(&"builtin:outbound_get".to_string()));
	assert!(scope.calls.contains(&"require:human.request".to_string()));
	assert_eq!(
		scope.applied[0]["effect"]["request_kind"],
		aidash_domain::capabilities::approvals::OUTBOUND_REQUEST_KIND
	);
	assert_eq!(
		scope.journal.len(),
		1,
		"a retried ask finds the same request"
	);
}
#[rstest]
#[tokio::test]
async fn forwarded_outbound_request_needs_a_person_at_the_root(mut scope: Scope) {
	scope.person = false;
	let data = json!({"key":"ask","prompt":outbound_prompt()});
	assert!(matches!(
		run(&mut scope, "outbound_request", &data).await,
		Err(Error::Invalid(_))
	));
	assert!(scope.applied.is_empty());
}
#[rstest]
#[case::not_json("not json")]
#[case::other_tool(
	r#"{"tool":"connection_request","url":"https://a.example/x","origin":"https://a.example"}"#
)]
#[case::plain_http(
	r#"{"tool":"outbound_get","url":"http://a.example/x","origin":"http://a.example"}"#
)]
#[tokio::test]
async fn forwarded_outbound_request_rechecks_the_prompt_the_tool_composed(
	mut scope: Scope,
	#[case] prompt: &str,
) {
	let data = json!({"key":"ask","prompt":prompt});
	assert!(run(&mut scope, "outbound_request", &data).await.is_err());
	assert!(scope.applied.is_empty());
}
#[rstest]
#[tokio::test]
async fn an_outbound_read_returns_only_the_question_this_tool_asked(mut scope: Scope) {
	let request = |kind: &str| aidash_domain::HumanRequest {
		answered_by: None,
		id: Uuid::from_u128(77),
		thread_id: Uuid::from_u128(3),
		run_id: Uuid::from_u128(1),
		kind: kind.into(),
		prompt: outbound_prompt(),
		response: None,
		created_at: chrono::Utc::now(),
		answer_by: None,
	};
	let data = json!({"run_id":Uuid::from_u128(1),"id":Uuid::from_u128(77)});
	scope.human = Some(request(
		aidash_domain::capabilities::approvals::OUTBOUND_REQUEST_KIND,
	));
	let read = run(&mut scope, "outbound_read", &data).await.unwrap();
	assert_eq!(read["id"], json!(Uuid::from_u128(77)));
	assert!(scope.calls.contains(&"builtin:outbound_get".to_string()));
	assert!(scope.journal.is_empty(), "a read is not a mutation");
	scope.human = Some(request("MCP_CONNECTION"));
	assert!(matches!(
		run(&mut scope, "outbound_read", &data).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	// Another tool's approval request is an approval request too, but not this tool's.
	let mut other = request(aidash_domain::capabilities::approvals::OUTBOUND_REQUEST_KIND);
	other.prompt = "Approve this exact external tool action once? Tool: x".into();
	scope.human = Some(other);
	assert!(matches!(
		run(&mut scope, "outbound_read", &data).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
}
fn home_request(tools: &[&str]) -> aidash_domain::federation::tool_lists::FederationToolRequest {
	use aidash_domain::federation::tool_lists::{FederationToolRequest, ToolList, ToolPattern};
	FederationToolRequest {
		tools: ToolList::new(tools.iter().map(|tool| ToolPattern::new(*tool).unwrap())).unwrap(),
		hosts: vec![],
	}
}
async fn run_requested(
	scope: &mut Scope,
	operation: &str,
	data: &Value,
	request: &aidash_domain::federation::tool_lists::FederationToolRequest,
) -> Result<Value> {
	let mut command = input(operation, data);
	command.request = Some(request);
	execute(scope, command, &agent()).await
}
fn forwarded_calls() -> Vec<(&'static str, Value)> {
	vec![
		(
			"thread_search",
			json!({"run_id":Uuid::from_u128(1),"input":{"query":"notes","limit":3}}),
		),
		("task_assign", assign_data()),
		(
			"connection_request",
			json!({"run_id":Uuid::from_u128(1),"key":"ask","prompt":connection_prompt()}),
		),
		(
			"outbound_request",
			json!({"run_id":Uuid::from_u128(1),"key":"ask","prompt":outbound_prompt()}),
		),
	]
}
#[rstest]
#[tokio::test]
async fn the_home_refuses_a_forwarded_tool_its_own_request_does_not_name(mut scope: Scope) {
	// The receiving Node skipped its gate: the Home's Request names only the defaults it kept.
	let request = home_request(&["thread_message", "human_request"]);
	for (operation, data) in forwarded_calls() {
		let refused = run_requested(&mut scope, operation, &data, &request).await;
		assert!(
			matches!(&refused, Err(Error::Invalid(message)) if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL),
			"{operation}: {refused:?}"
		);
		assert!(scope.applied.is_empty(), "{operation} took effect");
		assert!(scope.journal.is_empty(), "{operation} was journaled");
		assert!(
			!scope.calls.iter().any(|call| call.starts_with("builtin:")),
			"{operation} reached the Binding check"
		);
	}
}
#[rstest]
#[tokio::test]
async fn the_home_serves_a_forwarded_tool_its_request_or_a_run_only_answer_names(mut scope: Scope) {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	let listed = home_request(&["thread_search"]);
	let data = json!({"run_id":Uuid::from_u128(1),"input":{"query":"notes","limit":3}});
	run_requested(&mut scope, "thread_search", &data, &listed)
		.await
		.unwrap();
	// The Home's "this Run only" answer travels inside the Request it describes.
	let run_only = ToolList::new([ToolPattern::new("task_assign").unwrap()]).unwrap();
	let answered = home_request(&["thread_message"])
		.with_run_tools(&run_only)
		.unwrap();
	let child = scope.child();
	scope.additional.insert(child.id, child);
	run_requested(&mut scope, "task_assign", &assign_data(), &answered)
		.await
		.unwrap();
}
#[rstest]
#[tokio::test]
async fn older_operations_keep_only_the_binding_check_under_a_request(mut scope: Scope) {
	// A Run's own traffic (here, a record read for its context) names no list.
	let request = home_request(&[]);
	let data = json!({"kind":"message","id":Uuid::from_u128(6)});
	run_requested(&mut scope, "thread_record", &data, &request)
		.await
		.unwrap();
	assert!(scope.calls.contains(&"builtin:thread_read".to_string()));
}
