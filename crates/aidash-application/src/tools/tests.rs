//! Tool orchestration tests use portable identities and recording effect ports.
use super::*;
use crate::tenant_secrets::{CallSecret, SecretRecord};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{
	HumanRequest, NewTask, ReadyState, RecoveryState, Run, RunControl, RunState, StateVersion,
	Task, TaskStatus, context::Context, registry::SkillFile,
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::Mutex;
use uuid::Uuid;
async fn invoke_tool(
	tool: &Plugin,
	ctx: &ToolContext<'_>,
	transport: &dyn ToolTransport,
	input: Value,
	key: &str,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| tool.invoke(outside, ctx, transport, input, key).await,
	))
	.await
}
async fn invoke_builtin(
	builtin: &Builtin,
	ctx: &ToolContext<'_>,
	input: Value,
	key: &str,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| builtin.invoke(outside, ctx, input, key).await,
	))
	.await
}
struct Operations {
	proxy: Option<Value>,
	task: Task,
	skills: Vec<EntityRef>,
	skill_text: String,
	calls: Mutex<Vec<&'static str>>,
	inputs: Mutex<Vec<(String, Value)>>,
	connection: bool,
	anonymous_preinstalled: bool,
	person: bool,
	refuse_delegation: bool,
	/// The delegation grant is taken away after the first step of a call.
	revoke_grant: bool,
}
impl Operations {
	fn record(&self, name: &'static str) {
		self.calls.lock().unwrap().push(name);
	}
}
#[async_trait]
impl ToolOperations for Operations {
	fn deployment(&self) -> aidash_domain::nodes::DeploymentId {
		"aidash://fixture".parse().unwrap()
	}

	async fn memory_amend(
		&self,
		_: &str,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		self.record("memory_amend");
		Ok(json!({"revision":edit.expected_revision+1}))
	}

	async fn journal_query(
		&self,
		_outside: &mut crate::OutsideTx,
		code: &str,
		target_run: Option<Uuid>,
		range: Option<(u64, u64)>,
		key: &str,
	) -> Result<Value> {
		self.record("journal_query");
		Ok(json!({"code":code,"run_id":target_run,"range":range,"key":key}))
	}
	async fn journal(
		&self,
		_: Option<Uuid>,
		range: Option<(u64, u64)>,
	) -> Result<Vec<aidash_domain::context::journal_export::JournalLine>> {
		use aidash_domain::context::{ContextEvent, HistoryEntry};
		self.record("journal");
		Ok([
			(1, "alpha secret".to_string()),
			(2, "beta Needle".to_string()),
			(3, format!("{}İgamma needle", "東💡".repeat(38_000))),
			(4, "💡".repeat(10_000)),
		]
		.into_iter()
		.chain((5..30).map(|seq| (seq, format!("repeated {seq}"))))
		.filter(|(seq, _)| range.is_none_or(|(from, through)| *seq >= from && *seq <= through))
		.map(|(seq, text)| {
			aidash_domain::context::journal_export::JournalLine::from(&HistoryEntry::new(
				seq,
				ContextEvent::ModelMediaObservation {
					text,
					through_seq: None,
					truncated: false,
				},
			))
		})
		.collect())
	}
	async fn subnode_command(&self, _: &str, _: &crate::subnodes::Command) -> Result<Value> {
		panic!("unexpected Subnode effect")
	}
	async fn subnode_create(
		&self,
		_: &str,
		_: &crate::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode> {
		panic!("unexpected tool effect: subnode_create")
	}
	async fn connection_call(
		&self,
		call: &aidash_domain::identity::commands::connections::ConnectionCall,
	) -> Result<Option<Value>> {
		if let Some(result) = &self.proxy {
			self.record("home.call");
			self.inputs
				.lock()
				.unwrap()
				.push((call.idempotency_key.clone(), serde_json::to_value(call)?));
			Ok(Some(result.clone()))
		} else {
			Ok(None)
		}
	}

	async fn connection_person(&self) -> Result<bool> {
		Ok(self.person)
	}

	fn allows_anonymous_preinstalled_calls(&self) -> bool {
		self.anonymous_preinstalled
	}

	async fn registered_skills(&self) -> Result<Vec<EntityRef>> {
		self.record("skills.authorize");
		Ok(self.skills.clone())
	}
	async fn skill_files(&self, reference: &EntityRef) -> Result<Vec<SkillFile>> {
		self.record("skills.read");
		assert!(self.skills.contains(reference));
		Ok(vec![SkillFile {
			path: "SKILL.md".into(),
			content: self.skill_text.clone(),
			encoding: None,
		}])
	}
	async fn discover(
		&self,
		search: &Search,
		_: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<Value> {
		self.record("agent.discover");
		Ok(json!(search))
	}
	async fn create_task(&self, key: &str, input: &NewTask) -> Result<Task> {
		self.record("task.create");
		self.inputs
			.lock()
			.unwrap()
			.push((key.to_owned(), serde_json::to_value(input)?));
		Ok(self.task.clone())
	}
	async fn assign(
		&self,
		_id: Uuid,
		_policy: &str,
		_reason: &str,
		_draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<Value> {
		panic!("unexpected tool effect: assign")
	}
	async fn set_child_goal(&self, key: &str, id: Uuid, goal: &str) -> Result<()> {
		self.record("task.goal");
		assert_eq!(id, self.task.id);
		self.inputs
			.lock()
			.unwrap()
			.push((key.to_owned(), json!(goal)));
		Ok(())
	}
	async fn authorize_delegation(
		&self,
		_: &aidash_domain::provider::ToolCall,
		_: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		self.record("task.authorize");
		if self.revoke_grant {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		Ok(())
	}
	async fn delegate_with_key(
		&self,
		key: &str,
		id: Uuid,
		node: &str,
		agent: &EntityRef,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Value> {
		self.record("task.delegate");
		assert_eq!(id, self.task.id);
		if self.revoke_grant {
			return Err(Error::ForbiddenBecause(
				ForbiddenReason::CrossNodeGrantRevoked,
			));
		}
		if self.refuse_delegation {
			return Err(Error::Refused("not delegable".into()));
		}
		self.inputs
			.lock()
			.unwrap()
			.push((key.to_owned(), json!({"node":node,"agent":agent})));
		Ok(json!({"node_id":node}))
	}
	async fn message(&self, _key: &str, _content: &str) -> Result<()> {
		panic!("unexpected tool effect: message")
	}
	async fn message_with_files(
		&self,
		_outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
		files: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<Option<u64>> {
		self.record("message.files");
		let mut input = json!({"content":content,"files":files});
		if !descriptions.is_empty() {
			input["image_descriptions"] = json!(descriptions);
		}
		self.inputs.lock().unwrap().push((key.to_owned(), input));
		// A Home with a storage limit says how much it has left.
		Ok((content == "to a limited Home").then_some(4096))
	}
	async fn observation(&self, _offset: usize, _limit: usize) -> Result<Value> {
		panic!("unexpected tool effect: observation")
	}
	async fn read_record_chunk(
		&self,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		self.record("thread.read_record_chunk");
		self.inputs.lock().unwrap().push((
			"current".into(),
			json!({"kind":kind,"id":id,"offset":offset,"maximum":maximum}),
		));
		Ok(json!({
			"route": "current",
			"kind": kind,
			"id": id,
			"offset": offset,
			"maximum": maximum,
		}))
	}
	async fn read_subnode_record_chunk(
		&self,
		thread: Uuid,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		self.record("thread.read_subnode_record_chunk");
		self.inputs.lock().unwrap().push((
			"subnode".into(),
			json!({"thread":thread,"kind":kind,"id":id,"offset":offset,"maximum":maximum}),
		));
		Ok(json!({
			"route": "subnode",
			"thread": thread,
			"kind": kind,
			"id": id,
			"offset": offset,
			"maximum": maximum,
		}))
	}

	async fn thread_search(&self, _outside: &mut crate::OutsideTx, input: Value) -> Result<Value> {
		self.record("thread.search");
		self.inputs.lock().unwrap().push(("search".into(), input));
		Ok(json!({"matches":[]}))
	}
	async fn memory_lookup(
		&self,
		request: aidash_domain::memory::lookup::Lookup,
		_ere: Option<aidash_domain::memory::ere::Ere>,
	) -> Result<aidash_domain::memory::lookup::Data> {
		self.record("lookup");
		match request {
			aidash_domain::memory::lookup::Lookup::List(page) if page.cursor.is_some() => {
				Err(Error::ToolRefused(
					aidash_domain::tool::KnowledgeRefusal::MemoryCursorInvalid.boxed(),
				))
			}
			_ => Err(Error::Invalid("private backend content".into())),
		}
	}
	async fn human_request(&self, kind: &str, prompt: &str, key: &str) -> Result<HumanRequest> {
		self.record("human.request");
		self.inputs.lock().unwrap().push((
			key.into(),
			json!({"kind":kind,"prompt":serde_json::from_str::<Value>(prompt)?}),
		));
		Ok(HumanRequest {
			id: Uuid::now_v7(),
			run_id: Uuid::nil(),
			thread_id: Uuid::nil(),
			kind: kind.into(),
			prompt: prompt.into(),
			response: None,
			created_at: chrono::Utc::now(),
			answered_by: None,
			answer_by: None,
		})
	}
	async fn binding_specifications(&self) -> Result<BTreeMap<String, ToolSpec>> {
		panic!("unexpected tool effect: binding_specifications")
	}
	async fn conduct(
		&self,
		_outside: &mut crate::OutsideTx,
		operation: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		self.record("conduct");
		self.inputs.lock().unwrap().push((
			key.to_owned(),
			json!({"operation": operation, "input": input}),
		));
		Ok(json!({"operation": operation, "input": input}))
	}
	async fn direct_skills(&self) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		panic!("unexpected tool effect: direct_skills")
	}
	async fn direct_skill_file(&self, _: Uuid, _: &str, _: &str) -> Result<Option<Vec<u8>>> {
		panic!("unexpected tool effect: direct_skill_file")
	}
	fn skill_read_bytes(&self) -> Result<usize> {
		panic!("unexpected tool effect: skill_read_bytes")
	}
	async fn connection(
		&self,
		resource: &str,
		_call: SecretCall,
		_key: &str,
	) -> Result<CallSecret> {
		self.record("connection.resolve");
		assert_eq!(resource, "https://api.example.com/mcp");
		if !self.connection {
			return Err(Error::Invalid(
				aidash_domain::oauth_connections::CONNECTION_REQUIRED.into(),
			));
		}
		Ok(CallSecret::Connection {
			record: crate::tenant_secrets::ConnectionRecord {
				id: Uuid::now_v7(),
				resource: resource.into(),
				host: "api.example.com".into(),
			},
			source: std::sync::Arc::new(Token),
		})
	}

	async fn tenant_secret(
		&self,
		name: &str,
		endpoint: &str,
		call: SecretCall,
		key: &str,
	) -> Result<CallSecret> {
		self.record("secret.resolve");
		self.inputs.lock().unwrap().push((
			format!("{name}@{endpoint}"),
			json!({
				"key": key,
				"methods": call.methods,
				"subject": call.subject,
			}),
		));
		if name == "missing" {
			return Err(Error::Invalid(
				aidash_domain::tenant_secrets::UNAVAILABLE.into(),
			));
		}
		Ok(CallSecret::Value {
			record: SecretRecord {
				id: Uuid::now_v7(),
				version: "1".into(),
				host: "api.example.test".into(),
			},
			value: secrecy::SecretString::from("tenant-secret-value".to_owned()),
			attach: aidash_capability::tenant_secret::Attach::Bearer,
		})
	}
}

#[rstest]
#[case("memory_grep",json!({"scope":"tenant","query":r"(a)\1","regex":true}),"unsupported POSIX ERE")]
#[case("memory_read",json!({"scope":"personal","path":"../x"}),"invalid memory lookup")]
#[tokio::test]
async fn memory_argument_errors_are_rejected_before_dispatch(
	mut fixture: Fixture,
	#[case] tool: &str,
	#[case] input: Value,
	#[case] field: &str,
) {
	// Memory is built in; an explicit memory Binding is refused at admission.
	let node = "aidash://fixture";
	let agent = crate::test_support::agent("agent");
	let entries = crate::test_support::builtin_entries(node);
	fixture.run.context.binding_snapshot = Some(Box::new(crate::test_support::resolve(
		node, &agent, false, entries,
	)));
	let result = invoke_builtin(
		&builtins()[tool],
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		input,
		"invalid-memory-arguments",
	)
	.await;
	let Err(Error::Invalid(message)) = result else {
		panic!("expected a Rejected Call, got {result:?}");
	};
	assert!(message.starts_with("invalid arguments: "), "{message}");
	assert!(message.contains(field), "expected {field} in {message}");
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn journal_query_forwards_the_requested_cell_and_bounded_range(fixture: Fixture) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let query = builtins().remove("journal_query").unwrap();
	let result = invoke_builtin(&query, &ctx, json!({"code":"journal()","run_id":"00000000-0000-0000-0000-000000000001","journal_range":{"from_seq":4,"through_seq":9}}), "cell-key")
		.await
		.unwrap();
	assert_eq!(
		result,
		json!({"code":"journal()","run_id":"00000000-0000-0000-0000-000000000001","range":[4,9],"key":"cell-key"})
	);
	assert!(
		invoke_builtin(
			&query,
			&ctx,
			json!({"code":"journal()","journal_range":{"from_seq":9,"through_seq":4}}),
			"bad"
		)
		.await
		.is_err()
	);
	assert_eq!(
		query.contract().behavior.effect,
		aidash_domain::tool::ToolEffect::ReadOnly
	);
	assert_eq!(
		query.contract().disclosure,
		aidash_domain::tool::DisclosureBoundary::Local
	);
	assert!(!query.contract().behavior.tool_call_approval);
}

#[test]
fn subnode_task_accepts_a_journal_range_and_rejects_malformed_ranges() {
	let task = builtins().remove("subnode_task").unwrap();
	let validator = jsonschema::validator_for(&task.schema).unwrap();
	let base = json!({"subnode_id":"00000000-0000-0000-0000-000000000001","title":"Search","request":"Find evidence","journal_range":{"from_seq":1,"through_seq":4}});
	assert!(validator.is_valid(&base));
	let mut malformed = base.clone();
	malformed["journal_range"] = json!({"from_seq":1});
	assert!(!validator.is_valid(&malformed));
}

#[rstest]
#[tokio::test]
async fn subnode_task_rejects_a_reversed_journal_range(fixture: Fixture) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let task = builtins().remove("subnode_task").unwrap();
	assert!(invoke_builtin(&task, &ctx, json!({
		"subnode_id":"00000000-0000-0000-0000-000000000001", "title":"Search", "request":"Find evidence",
		"journal_range":{"from_seq":9,"through_seq":4}
	}), "reversed").await.is_err());
}

#[test]
fn journal_tool_selection_uses_the_deployment_runner_configuration() {
	assert_eq!(
		crate::registry::system::journal_tools(true),
		&["journal_query"]
	);
	assert_eq!(
		crate::registry::system::journal_tools(false),
		&["journal_search", "journal_read"]
	);
}

#[rstest]
#[case::ascii_at_limit("x".repeat(2048), Some(0))]
#[case::ascii_too_long("x".repeat(2049), None)]
// The end of line 3's prefix plus the start of İgamma takes 2048 bytes, then 2049 in lowercase.
#[case::expands("東💡".repeat(292) + "İGA", Some(1))]
#[case::shrinks("K".repeat(683), None)]
#[tokio::test]
async fn journal_search_limits_the_original_query_bytes(
	fixture: Fixture,
	#[case] query: String,
	#[case] hits: Option<usize>,
) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let search = builtins().remove("journal_search").unwrap();
	let result = invoke_builtin(&search, &ctx, json!({"query":query}), "").await;
	if let Some(count) = hits {
		assert_eq!(result.unwrap()["results"].as_array().unwrap().len(), count);
	} else {
		let Err(Error::ToolRefused(reason)) = result else {
			panic!("expected an overlong query refusal, got {result:?}");
		};
		assert_eq!(reason, KnowledgeRefusal::JournalQueryTooLong.boxed());
	}
}

#[rstest]
#[tokio::test]
async fn journal_hit_seeks_to_the_match_in_one_bounded_read(fixture: Fixture) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let search = builtins().remove("journal_search").unwrap();
	let result = invoke_builtin(&search, &ctx, json!({"query":"NEEDLE"}), "")
		.await
		.unwrap();
	let hit = &result["results"][1];
	assert_eq!(hit["seq"], 3);
	assert!(hit["offset"].as_u64().is_some_and(|offset| offset > 76_000));
	let page = invoke_builtin(
		&builtins().remove("journal_read").unwrap(),
		&ctx,
		json!({"from_seq":hit["seq"],"through_seq":hit["seq"],"offset":hit["offset"],"max_chars":6}),
		"",
	)
	.await
	.unwrap();
	assert_eq!(page["text"], "needle");
}

#[rstest]
#[tokio::test]
async fn journal_fallback_searches_and_reads_only_the_requested_range(fixture: Fixture) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let search = builtins().remove("journal_search").unwrap();
	let result = invoke_builtin(
		&search,
		&ctx,
		json!({"query":"NEEDLE","from_seq":2,"through_seq":2}),
		"",
	)
	.await
	.unwrap();
	assert_eq!(result["results"].as_array().unwrap().len(), 1);
	assert_eq!(result["results"][0]["seq"], 2);
	assert!(
		result["results"][0]["snippet"]
			.as_str()
			.unwrap()
			.contains("Needle")
	);
	let read = builtins().remove("journal_read").unwrap();
	let page = invoke_builtin(
		&read,
		&ctx,
		json!({"from_seq":2,"through_seq":2,"max_chars":12}),
		"",
	)
	.await
	.unwrap();
	let next = page["next_offset"].as_u64().unwrap();
	let rest = invoke_builtin(
		&read,
		&ctx,
		json!({"from_seq":2,"through_seq":2,"offset":next}),
		"",
	)
	.await
	.unwrap();
	let text = format!(
		"{}{}",
		page["text"].as_str().unwrap(),
		rest["text"].as_str().unwrap()
	);
	let line: Value = serde_json::from_str(text.trim()).unwrap();
	assert_eq!(line["seq"], 2);
	assert_eq!(line["text"], "beta Needle");
	let bounded = invoke_builtin(&read, &ctx, json!({"from_seq":4,"through_seq":4}), "")
		.await
		.unwrap();
	assert!(bounded["text"].as_str().unwrap().len() <= 16_000);
	assert!(bounded["next_offset"].is_u64());
	let first = invoke_builtin(&search, &ctx, json!({"query":"repeated"}), "")
		.await
		.unwrap();
	assert_eq!(first["results"].as_array().unwrap().len(), 20);
	assert_eq!(first["next_cursor"], "20");
	// Strict model outputs send an omitted cursor as "": the first page.
	let blank = invoke_builtin(&search, &ctx, json!({"query":"repeated","cursor":""}), "")
		.await
		.unwrap();
	assert_eq!(blank, first);
	let second = invoke_builtin(
		&search,
		&ctx,
		json!({"query":"repeated","cursor":first["next_cursor"]}),
		"",
	)
	.await
	.unwrap();
	assert_eq!(second["results"].as_array().unwrap().len(), 5);
	assert_eq!(second["results"][0]["seq"], 25);
	assert!(second["next_cursor"].is_null());
	assert!(
		invoke_builtin(&read, &ctx, json!({"from_seq":3,"through_seq":2}), "")
			.await
			.is_err()
	);
}
#[async_trait]
impl ToolTransport for Operations {
	async fn invoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_config: &ToolConfig,
		input: Value,
		key: &str,
		secret: Option<&CallSecret>,
	) -> Result<Value> {
		self.record(if secret.is_some() {
			"transport.invoke.with_secret"
		} else {
			"transport.invoke"
		});
		self.inputs
			.lock()
			.unwrap()
			.push((key.to_owned(), input.clone()));
		Ok(input)
	}
}
struct Fixture {
	operations: Operations,
	run: Run,
}
#[fixture]
fn fixture() -> Fixture {
	let now = "2026-10-02T00:00:00Z".parse().unwrap();
	let token = Uuid::new_v4();
	let thread = Uuid::new_v4();
	let task = Uuid::new_v4();
	let run = Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::new_v4(),
		task_id: task,
		thread_id: thread,
		home_node: "aidash://fixture".into(),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::Ready(ReadyState::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 0,
		revision: 0,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: Some(token),
		updated_at: now,
	};

	let task = Task {
		id: Uuid::new_v4(),
		thread_id: thread,
		title: "Child".into(),
		description: "Child task".into(),
		status: TaskStatus::Open,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: json!({}),
		owner: None,
		created_by: "fixture".into(),
		dependencies: vec![],
		parent_id: Some(run.task_id),
		task_model: None,
		started_by_duty: None,
		revision: 0,
		created_at: now,
	};
	Fixture {
		operations: Operations {
			proxy: None,
			refuse_delegation: false,
			revoke_grant: false,
			skill_text: "界ab".into(),
			connection: false,
			anonymous_preinstalled: true,
			person: false,
			task,
			skills: vec![],
			calls: Mutex::new(vec![]),
			inputs: Mutex::new(vec![]),
		},
		run,
	}
}
fn plugin(config: ToolConfig, schema: Value) -> Plugin {
	let entry: Entry = serde_json::from_value(json!({"id":"fixture-tool","version":"1.0.0","kind":"tool","name":{"en":"Fixture"},"description":{"en":"Fixture"},"config":{},"schema":schema})).unwrap();
	Plugin {
		entry,
		alias: "plugin_0".into(),
		config,
	}
}

#[rstest]
#[case(json!({"on_trigger":null,"seconds":null}))]
#[case(json!({"on_trigger":"00000000-0000-0000-0000-000000000000"}))]
#[tokio::test]
async fn strict_task_wait_with_no_trigger_waits_for_own_tasks(
	fixture: Fixture,
	#[case] input: Value,
) {
	let wait = builtins().remove("task_wait").unwrap();
	super::check_call_arguments("test", &wait.specification().parameters, &input).unwrap();
	let ctx = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	assert_eq!(
		invoke_builtin(&wait, &ctx, input, "wait").await.unwrap(),
		json!({"wait_seconds":300})
	);
}

#[rstest]
#[case("", None)]
#[case("review", Some("review"))]
#[tokio::test]
async fn agent_discovery_ignores_blank_filters(
	fixture: Fixture,
	#[case] query: &str,
	#[case] expected_query: Option<&str>,
) {
	let tool = builtins().remove("agent_discover").unwrap();
	let input =
		json!({"query":query,"capability":"","language":"","tag":" ","model":"","skill":" "});
	let context = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	let search: Search = serde_json::from_value(
		invoke_builtin(&tool, &context, input, "discover")
			.await
			.unwrap(),
	)
	.unwrap();
	assert_eq!(search.query.as_deref(), expected_query);
	assert!(search.capability.is_none());
	assert!(search.language.is_none());
	assert!(search.tag.is_none());
	assert!(search.model.is_none());
	assert!(search.skill.is_none());
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["agent.discover"]
	);
}

#[test]
fn conducted_discovery_offers_filters_that_registry_search_accepts() {
	let tool = builtins().remove("agent_discover").unwrap();
	let spec = tool.declaration();
	let filters = spec.parameters["properties"].as_object().unwrap();
	assert!(!filters.is_empty());
	assert!(filters.contains_key("skill"));
	for field in filters.keys() {
		let input = json!({(field):"example"});
		super::check_call_arguments("test", &spec.parameters, &input).unwrap();
		// `node` scopes a Conductor's lookup and is removed before the search.
		if field != "node" {
			serde_json::from_value::<aidash_domain::registry::Search>(input).unwrap();
		}
	}
}

#[test]
fn conducted_goal_can_omit_playbooks_but_cannot_name_an_empty_one() {
	let tool = builtins().remove("goal_propose").unwrap();
	let schema = tool.declaration().parameters;
	for input in [
		json!({"goal":"Publish the report"}),
		json!({"goal":"Publish the report","playbooks":[]}),
		json!({"goal":"Publish the report","playbooks":[{"id":"report-team","version":"1.0.0"}]}),
	] {
		super::check_call_arguments("test", &schema, &input).unwrap();
	}
	for input in [
		json!({"goal":"Publish the report","playbooks":[{"id":"","version":""}]}),
		json!({"goal":"Publish the report","playbooks":[{"version":"1.0.0"}]}),
		json!({"goal":"Publish the report","playbooks":[{"id":"a"},{"id":"b"},{"id":"c"},{"id":"d"}]}),
	] {
		assert!(matches!(
			super::check_call_arguments("test", &schema, &input),
			Err(Error::Invalid(_))
		));
	}
}

#[rstest::rstest]
#[case::omitted("writer", Some("latest"))]
#[case::latest("writer@latest", Some("latest"))]
#[case::exact("writer@2.0.0-rc.1", Some("2.0.0-rc.1"))]
#[case::empty_version("writer@", None)]
#[case::no_id("@1.0.0", None)]
fn subnode_tools_read_an_agent_reference(#[case] text: &str, #[case] version: Option<&str>) {
	let reference = super::agent_reference(text);
	match version {
		Some(version) => {
			let reference = reference.unwrap();
			assert_eq!(
				(reference.id.as_str(), reference.version.as_str()),
				("writer", version)
			);
		}
		None => assert!(matches!(reference, Err(Error::ToolRefused(_)))),
	}
}

#[test]
fn playbook_read_and_goal_propose_accept_implicit_latest_and_exact_versions() {
	let tools = builtins();
	let read = &tools["playbook_read"].schema;
	let propose = &tools["goal_propose"].schema;
	for (reference, valid) in [
		(json!({"id":"report-team"}), true),
		(json!({"id":"report-team","version":"latest"}), true),
		(
			json!({"id":"report-team","version":"2.0.0-rc.1+build.7"}),
			true,
		),
		(json!({"id":"report-team","version":"2.x"}), false),
		(json!({"id":""}), false),
	] {
		let input = json!({"goal":"Publish the report","playbooks":[reference]});
		assert_eq!(
			super::check_call_arguments("test", read, &reference).is_ok(),
			valid,
			"{reference}"
		);
		assert_eq!(
			super::check_call_arguments("test", propose, &input).is_ok(),
			valid,
			"{input}"
		);
	}
}

#[test]
fn legacy_goal_propose_1_1_0_uses_strict_nullable_saved_topology_in_responses() {
	let spec: aidash_domain::provider::ToolSpec = serde_json::from_str(include_str!(
		"../registry/system/legacy/goal_propose_1_1_0.json"
	))
	.unwrap();
	let request = aidash_domain::provider::ModelRequest {
		instructions: "Propose a Goal.".into(),
		tools: vec![spec],
		..Default::default()
	};
	let body =
		aidash_domain::provider::responses::input_body(&request, std::iter::empty()).unwrap();
	let tool = &body["tools"][0]["tools"][0];
	assert_eq!(tool["name"], "goal_propose");
	assert_eq!(tool["strict"], true);
	assert_eq!(
		tool["parameters"]["required"],
		json!(["goal", "saved_topology"])
	);
	let alternatives = tool["parameters"]["properties"]["saved_topology"]["anyOf"]
		.as_array()
		.expect("saved_topology must use anyOf with null");
	assert!(
		alternatives.iter().any(|branch| branch["type"] == "null"),
		"{alternatives:?}"
	);
}

#[rstest]
#[tokio::test]
async fn goal_propose_invoke_rejects_empty_version_and_blank_goal_while_accepting_strict_nulls(
	mut fixture: Fixture,
) {
	fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
	fixture.run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let tool = builtins().remove("goal_propose").unwrap();
	let context = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	for invalid in [
		json!({"goal":"   "}),
		json!({"goal":"Review","playbooks":[{"id":"review","version":""}]}),
		json!({"goal":"Review","playbooks":[{"id":"review","version":"2.x"}]}),
		json!({"goal":"Review","saved_topology":{"id":"review","version":"1.2.3"}}),
	] {
		assert!(
			matches!(
				crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
					|_| {},
					async |outside| {
						tool.invoke(outside, &context, invalid.clone(), "invalid")
							.await
					}
				))
				.await,
				Err(Error::Invalid(_))
			),
			"{invalid}"
		);
	}
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
	for valid in [
		json!({"goal":"Review","playbooks":null}),
		json!({"goal":"Review","playbooks":[{"id":"review","version":null}]}),
	] {
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, valid.clone(), "strict-null")
					.await
			},
		))
		.await
		.unwrap_or_else(|error| panic!("{valid} failed: {error:?}"));
	}
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["conduct", "conduct"]
	);

	// 1.2.0 (`PLAYBOOK_VERSION`) rejects null/missing/latest version.
	fixture.run.agent_version = aidash_domain::tool::conductor::PLAYBOOK_VERSION.into();
	let context = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	for invalid in [
		json!({"goal":"Review","playbooks":[{"id":"review"}]}),
		json!({"goal":"Review","playbooks":[{"id":"review","version":null}]}),
		json!({"goal":"Review","playbooks":[{"id":"review","version":"latest"}]}),
	] {
		assert!(
			matches!(
				crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
					|_| {},
					async |outside| {
						tool.invoke(outside, &context, invalid.clone(), "invalid-1-2-0")
							.await
					}
				))
				.await,
				Err(Error::Invalid(_))
			),
			"{invalid}"
		);
	}

	// Legacy (`REGISTRY_VERSION`) rejects empty saved_topology and accepts null.
	fixture.run.agent_version = aidash_domain::tool::conductor::REGISTRY_VERSION.into();
	let context = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	assert!(matches!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(
					outside,
					&context,
					json!({"goal":"Review","saved_topology":{"id":"","version":""}}),
					"invalid-legacy",
				)
				.await
			}
		))
		.await,
		Err(Error::Invalid(_))
	));
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			tool.invoke(
				outside,
				&context,
				json!({"goal":"Review","saved_topology":null}),
				"legacy-null",
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["conduct", "conduct", "conduct"]
	);
}

#[rstest]
#[tokio::test]
async fn each_conductor_invokes_only_its_published_selection_tools(mut fixture: Fixture) {
	use aidash_domain::tool::conductor::{
		ASK_VERIFICATION_VERSION, DECISIONS_VERSION, DISCOVERY_VERSION, ID, PLAYBOOK_VERSION,
		REGISTRY_VERSION, VERSION, WORK_QUEUE_ITEMS_VERSION,
	};
	fixture.run.agent_id = ID.into();
	let tools = builtins();
	let saved = json!({"goal":"Review","saved_topology":{"id":"review","version":"1.2.3"}});
	let implicit = json!({"goal":"Review","playbooks":[{"id":"review"}]});
	let exact = json!({"goal":"Review","playbooks":[{"id":"review","version":"1.2.3"}]});
	for (version, operation, input, allowed) in [
		(
			REGISTRY_VERSION,
			"topology_search",
			json!({"query":"Review"}),
			true,
		),
		(REGISTRY_VERSION, "goal_propose", saved.clone(), true),
		(REGISTRY_VERSION, "goal_propose", exact.clone(), false),
		(PLAYBOOK_VERSION, "goal_propose", exact, true),
		(PLAYBOOK_VERSION, "goal_propose", implicit.clone(), false),
		(
			PLAYBOOK_VERSION,
			"playbook_read",
			json!({"id":"review"}),
			false,
		),
		(
			DISCOVERY_VERSION,
			"topology_search",
			json!({"query":"Review"}),
			false,
		),
		(DISCOVERY_VERSION, "goal_propose", saved.clone(), false),
		(DISCOVERY_VERSION, "goal_propose", implicit.clone(), true),
		(
			DISCOVERY_VERSION,
			"playbook_read",
			json!({"id":"review"}),
			true,
		),
		(
			WORK_QUEUE_ITEMS_VERSION,
			"goal_propose",
			implicit.clone(),
			true,
		),
		(
			ASK_VERIFICATION_VERSION,
			"goal_propose",
			implicit.clone(),
			true,
		),
		(VERSION, "topology_search", json!({"query":"Review"}), false),
		(VERSION, "goal_propose", saved, false),
		(VERSION, "goal_propose", implicit, true),
		(VERSION, "playbook_read", json!({"id":"review"}), true),
		// Only the current Conductor answers Conductor Requests (ADR 0240).
		(
			VERSION,
			"request_reply",
			json!({"request_id":"creq-0","message":"Yes."}),
			true,
		),
		(
			DECISIONS_VERSION,
			"request_reply",
			json!({"request_id":"creq-0","message":"Yes."}),
			false,
		),
	] {
		fixture.run.agent_version = version.into();
		let context = ToolContext {
			run: &fixture.run,
			operations: &fixture.operations,
		};
		let result = invoke_builtin(&tools[operation], &context, input.clone(), "select").await;
		if allowed {
			assert_eq!(
				result.unwrap(),
				json!({"operation":operation,"input":input})
			);
		} else {
			assert!(
				matches!(result, Err(Error::Invalid(_) | Error::ForbiddenBecause(_))),
				"{version}: {operation}"
			);
		}
	}
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["conduct"; 10]);
}

#[test]
fn scratch_configuration_preserves_the_explicit_default_image() {
	let mut input = json!({"execution_image":null,"scratch_space_id":null,"expected_revision":3});
	let tool = &builtins()["scratch_space_configure"];
	arguments::omit_optional_placeholders(&tool.schema, &mut input);
	validate_arguments(&tool.schema, &input).unwrap();
	assert_eq!(input, json!({"execution_image":null,"expected_revision":3}));
}

#[rstest]
#[case::thread_read_omitted("thread_read", "thread_id", "message", None, "current")]
#[case::thread_read_null("thread_read", "thread_id", "message", Some(Value::Null), "current")]
#[case::thread_read_empty("thread_read", "thread_id", "message", Some(json!("")), "current")]
#[case::thread_read_nil("thread_read", "thread_id", "message", Some(json!(Uuid::nil())), "current")]
#[case::thread_read_current("thread_read", "thread_id", "message", Some(json!("CURRENT")), "current")]
#[case::thread_read_subnode("thread_read", "thread_id", "message", Some(json!("SUBNODE")), "subnode")]
#[case::workspace_read_omitted("workspace_read", "workspace_id", "workspace", None, "current")]
#[case::workspace_read_null(
	"workspace_read",
	"workspace_id",
	"workspace",
	Some(Value::Null),
	"current"
)]
#[case::workspace_read_empty("workspace_read", "workspace_id", "workspace", Some(json!("")), "current")]
#[case::workspace_read_nil("workspace_read", "workspace_id", "workspace", Some(json!(Uuid::nil())), "current")]
#[case::workspace_read_current("workspace_read", "workspace_id", "workspace", Some(json!("CURRENT")), "current")]
#[case::workspace_read_subnode("workspace_read", "workspace_id", "message", Some(json!("SUBNODE")), "subnode")]
#[tokio::test]
async fn thread_read_and_alias_route_current_empty_omitted_and_subnode_selectors(
	fixture: Fixture,
	#[case] tool_name: &str,
	#[case] selector_key: &str,
	#[case] kind: &str,
	#[case] selector: Option<Value>,
	#[case] expected_route: &str,
) {
	let tool = builtins().remove(tool_name).unwrap();
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let subnode_thread = Uuid::new_v4();
	let record_id = Uuid::new_v4();
	let mut input = json!({"kind": kind, "id": record_id});
	if let Some(value) = selector {
		let resolved = match value.as_str() {
			Some("CURRENT") => json!(fixture.run.thread_id),
			Some("SUBNODE") => json!(subnode_thread),
			_ => value,
		};
		input[selector_key] = resolved;
	}
	let result = invoke_builtin(&tool, &ctx, input, "read-key")
		.await
		.unwrap();
	assert_eq!(result["route"], expected_route, "{result}");
	assert_eq!(
		result["kind"],
		if kind == "workspace" { "thread" } else { kind }
	);
	if expected_route == "subnode" {
		assert_eq!(result["thread"], json!(subnode_thread));
		assert_eq!(
			*fixture.operations.calls.lock().unwrap(),
			["thread.read_subnode_record_chunk"]
		);
	} else {
		assert_eq!(
			*fixture.operations.calls.lock().unwrap(),
			["thread.read_record_chunk"]
		);
	}
}

#[rstest]
#[case("thread_read", "thread_id")]
#[case("workspace_read", "workspace_id")]
#[tokio::test]
async fn thread_read_and_alias_reject_non_uuid_selectors(
	fixture: Fixture,
	#[case] tool_name: &str,
	#[case] selector_key: &str,
) {
	let tool = builtins().remove(tool_name).unwrap();
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let err = invoke_builtin(
		&tool,
		&ctx,
		json!({"kind": "message", "id": Uuid::new_v4(), selector_key: "not-a-uuid"}),
		"bad-key",
	)
	.await
	.unwrap_err();
	assert!(
		matches!(
			err,
			Error::ToolRefused(ref refusal) if *refusal == CallRefusal::ThreadIdInvalid.refused()
		),
		"{err:?}"
	);
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

/// A schema mismatch names the field and what the schema expects, never the value.
#[rstest]
#[case::null(json!({"kind":"thread","id":null}), "invalid arguments: /id: expected string, got null")]
#[case::missing(json!({"id":"secret-value"}), "invalid arguments: /: missing required property \"kind\"")]
#[case::unexpected(json!({"kind":"thread","id":"x","extra":"secret-value"}), "invalid arguments: /: unexpected properties extra")]
#[case::wrong_type(json!({"kind":"thread","id":"x","offset":"secret-value"}), "invalid arguments: /offset: expected integer, got string")]
fn schema_mismatch_names_the_field_without_its_value(#[case] input: Value, #[case] expected: &str) {
	// Act
	let result = super::check_call_arguments("test", &builtins()["thread_read"].schema, &input);
	// Assert
	let Err(Error::Invalid(message)) = result else {
		panic!("expected a Rejected Call, got {result:?}");
	};
	assert_eq!(message, expected);
	assert!(!message.contains("secret-value"));
}

/// NUL cannot enter `jsonb` or a process argument: the sanitized marker is a
/// Rejected Call that names the fields, so the model corrects it and the Task
/// survives (#1373).
#[test]
fn a_nul_argument_is_a_correctable_rejected_call() {
	let input = json!({
		aidash_domain::provider::NUL_ARGUMENTS_MARKER: ["command", "path", "body"],
	});
	let result = super::check_call_arguments("test", &json!({"type":"object"}), &input);
	let Err(Error::Invalid(message)) = result else {
		panic!("expected a Rejected Call, got {result:?}");
	};
	assert!(message.contains("command, path, body"), "{message}");
	assert!(message.contains("NUL character (U+0000)"), "{message}");
	assert!(message.contains("\\0"), "{message}");
}

/// A schema that does not compile is left to the tool's own check.
#[rstest]
fn an_uncompilable_schema_does_not_reject_a_call() {
	assert!(
		super::check_call_arguments("test", &json!({"type":"no-such-type"}), &json!({})).is_ok()
	);
}

#[rstest]
#[tokio::test]
async fn thread_search_refuses_retired_working_area_selectors(fixture: Fixture) {
	let tool = builtins().remove("workspace_search").unwrap();
	let image = json!({"area_id":Uuid::from_u128(9),"generation":3,"file_id":Uuid::from_u128(10),"path":"chart.png","expected_digest":"file-digest"});
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &ctx, json!({"image":image}), "key").await,
		Err(Error::Invalid(_))
	));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());

	invoke_builtin(&tool, &ctx, json!({"query":"diagram"}), "key")
		.await
		.unwrap();
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["thread.search"]);
}

#[rstest]
#[tokio::test]
async fn thread_search_accepts_the_selection_of_a_thread_attachment(fixture: Fixture) {
	// Arrange
	let tool = builtins().remove("workspace_search").unwrap();
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let selection = json!({"attachment_id":Uuid::from_u128(7),"message_id":Uuid::from_u128(8),"expected_digest":"d","wav":false});
	let mixed = json!({"attachment_id":Uuid::from_u128(7),"message_id":Uuid::from_u128(8),"expected_digest":"d","path":"x.png"});

	// Act
	let accepted = invoke_builtin(&tool, &ctx, json!({"image":selection}), "key").await;
	let refused = invoke_builtin(&tool, &ctx, json!({"image":mixed}), "key").await;

	// Assert
	assert!(accepted.is_ok());
	assert!(matches!(refused, Err(Error::Invalid(_))));
	assert!(matches!(
		invoke_builtin(
			&tool,
			&ctx,
			json!({"query":"text", "image":selection}),
			"key"
		)
		.await,
		Err(Error::ToolRefused(_))
	));
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["thread.search"]);
}

#[rstest]
#[tokio::test]
async fn thread_message_passes_image_descriptions_for_its_own_files(fixture: Fixture) {
	// Arrange
	let tool = builtins().remove("workspace_message").unwrap();
	let context = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};

	// Act
	let sent = invoke_builtin(&tool, &context, json!({"content":"sharing", "files":["chart.png"], "image_descriptions":{"chart.png":"Sales by month"}}), "call-1")
		.await;
	let stray = invoke_builtin(
		&tool,
		&context,
		json!({"content":"sharing", "files":["chart.png"], "image_descriptions":{"other.png":"Sales"}}),
		"call-2",
	)
	.await;
	let blank = invoke_builtin(
		&tool,
		&context,
		json!({"content":"sharing", "files":["chart.png"], "image_descriptions":{"chart.png":"  "}}),
		"call-3",
	)
	.await;

	// Assert
	assert!(sent.is_ok());
	assert_eq!(
		fixture.operations.inputs.lock().unwrap()[0].1["image_descriptions"],
		json!({"chart.png":"Sales by month"})
	);
	assert!(stray.is_err());
	assert!(blank.is_err());
	assert_eq!(
		fixture.operations.calls.lock().unwrap().as_slice(),
		&["message.files"]
	);
}

#[rstest]
#[tokio::test]
async fn thread_message_passes_paths_to_the_snapshot_operation_with_no_count_cap(fixture: Fixture) {
	let tool = builtins().remove("workspace_message").unwrap();
	let context = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let output = invoke_builtin(
		&tool,
		&context,
		json!({"content":"sharing", "files":["image.png"]}),
		"call-1",
	)
	.await
	.unwrap();
	assert_eq!(output["sent"], true);
	assert!(output.get("home_free_bytes").is_none(), "{output}");
	assert_eq!(
		fixture.operations.inputs.lock().unwrap()[0],
		(
			"call-1".to_owned(),
			json!({"content":"sharing","files":["image.png"]})
		)
	);
	// A ninth file is no reason to refuse: Tenant storage bounds a message's
	// attachments (#1168 decision 12).
	invoke_builtin(
		&tool,
		&context,
		json!({"content":"many", "files":vec!["x";9]}),
		"call-2",
	)
	.await
	.unwrap();
	assert_eq!(
		fixture.operations.calls.lock().unwrap().as_slice(),
		&["message.files", "message.files"]
	);
}
#[rstest]
#[tokio::test]
async fn thread_message_shows_how_much_storage_the_receiving_home_has_left(fixture: Fixture) {
	let tool = builtins().remove("thread_message").unwrap();
	let context = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let output = invoke_builtin(
		&tool,
		&context,
		json!({"content":"to a limited Home", "files":["report.pdf"]}),
		"call-1",
	)
	.await
	.unwrap();
	assert_eq!(output, json!({"sent":true,"home_free_bytes":4096}));
}
#[rstest]
#[case("http://other.invalid/path")]
#[case("http://allowed.invalid/path")]
#[case("https://allowed.invalid:8443/path")]
#[case("ftp://allowed.invalid/path")]
#[case("https://user:password@allowed.invalid/path")]
#[tokio::test]
async fn denied_native_urls_never_reach_the_transport(fixture: Fixture, #[case] url: &str) {
	// Arrange
	let tool = plugin(
		ToolConfig::Native {
			operation: "http_get".into(),
			allowed_hosts: vec!["allowed.invalid".into()],
		},
		json!({"type":"object"}),
	);
	// Act
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({"url":url}),
		"key",
	)
	.await;
	// Assert
	assert!(
		matches!(result, Err(Error::ToolRefused(ref refusal)) if matches!(
			**refusal,
			aidash_domain::tool::ReceiptRefusal::Outside(
				aidash_domain::tool::outside::OutsideRefusal::UrlNotAllowed
			)
		)),
		"{result:?}"
	);
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[test]
fn native_http_rejects_literal_ip_hosts_even_when_explicitly_allowlisted() {
	for (url, host) in [
		("https://127.0.0.1/", "127.0.0.1"),
		("https://[::1]/", "[::1]"),
	] {
		assert!(validate_native_http_url(url, &[host.to_owned()]).is_err());
	}
}
#[rstest]
#[tokio::test]
async fn schema_rejection_precedes_every_tool_effect(fixture: Fixture) {
	// Arrange
	let tool = plugin(
		ToolConfig::Http {
			oauth_connection: None,
			endpoint: "http://fixture.invalid".into(),
			replay: "idempotent".into(),
			secret: None,
			secret_owner: Default::default(),
		},
		json!({"type":"object","required":["name"]}),
	);
	// Act
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"key",
	)
	.await;
	// Assert
	assert!(matches!(result, Err(Error::Invalid(_))));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}
#[rstest]
#[tokio::test]
async fn agent_delegation_retains_parent_and_durable_operation_keys(fixture: Fixture) {
	// Arrange
	let agent = EntityRef {
		id: "agent".into(),
		version: "1.0.0".into(),
	};
	let tool = plugin(
		ToolConfig::Agent {
			node_id: "aidash://remote".into(),
			agent: agent.clone(),
		},
		json!({"type":"object"}),
	);
	// Act
	let output = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({"title":"Child","description":"Do the child task"}),
		"invocation-1",
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["task.create", "task.delegate"]
	);
	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(inputs[0].0, "invocation-1:task");
	assert_eq!(inputs[0].1["parent_id"], json!(fixture.run.task_id));
	assert_eq!(
		inputs[1],
		(
			"invocation-1:delegate".into(),
			json!({"node":"aidash://remote","agent":agent})
		)
	);
	assert_eq!(
		output,
		json!({"task":fixture.operations.task,"delegation":{"node_id":"aidash://remote"}})
	);
}
#[rstest]
#[tokio::test]
async fn the_child_writer_can_change_a_goal_without_delegating_again(fixture: Fixture) {
	let task_id = fixture.operations.task.id;
	let goal = "Check that the three receipts match.";
	let tool = builtins().remove("task_delegate").unwrap();
	let output = invoke_builtin(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		json!({"task_id": task_id, "goal": goal}),
		"child-goal",
	)
	.await
	.unwrap();
	assert_eq!(output, json!({"task_id": task_id, "goal": goal}));
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["task.goal"]);
	assert_eq!(
		*fixture.operations.inputs.lock().unwrap(),
		[("child-goal".into(), json!(goal))]
	);
}

#[rstest]
#[tokio::test]
async fn a_refused_delegation_after_the_goal_is_set_says_the_goal_was_kept(mut fixture: Fixture) {
	// Arrange
	fixture.operations.refuse_delegation = true;
	let task_id = fixture.operations.task.id;
	let tool = builtins().remove("task_delegate").unwrap();
	// Act
	let output = invoke_builtin(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		json!({"task_id": task_id, "goal": "Check the receipts.",
			"node_id": "aidash://remote", "agent": {"id": "worker", "version": "1.0.0"}}),
		"goal-then-delegate",
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(output["status"], "refused", "{output}");
	assert_eq!(output["part_committed"], true, "{output}");
	assert_eq!(
		output["refusal"]["coordination"]["goal_set_not_delegated"]["task"],
		json!(task_id)
	);
}

#[rstest]
#[case::create_then_delegate(
	"task_create",
	json!({"title":"Child","description":"Do the child task",
		"assignee":{"node_id":"aidash://remote","agent":{"id":"worker","version":"1.0.0"}}}),
	["task.create", "task.authorize"],
	"task_created_not_delegated"
)]
#[case::goal_then_delegate(
	"task_delegate",
	json!({"goal":"Check the receipts.",
		"node_id":"aidash://remote","agent":{"id":"worker","version":"1.0.0"}}),
	["task.goal", "task.delegate"],
	"goal_set_not_delegated"
)]
#[tokio::test]
async fn a_grant_revoked_between_two_steps_reports_the_step_that_was_kept(
	mut fixture: Fixture,
	#[case] name: &str,
	#[case] mut input: Value,
	#[case] steps: [&str; 2],
	#[case] code: &str,
) {
	// Arrange
	let node = "aidash://fixture";
	let root = crate::test_support::agent("agent");
	fixture.run.context.binding_snapshot = Some(Box::new(crate::test_support::resolve(
		node,
		&root,
		false,
		crate::test_support::builtin_entries(node),
	)));
	fixture.operations.revoke_grant = true;
	let task_id = fixture.operations.task.id;
	if name == "task_delegate" {
		input["task_id"] = json!(task_id);
	}
	let tool = builtins().remove(name).unwrap();
	let context = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};

	// Act
	let output = invoke_builtin(&tool, &context, input.clone(), "call")
		.await
		.unwrap();
	let retried = invoke_builtin(&tool, &context, input, "call")
		.await
		.unwrap();

	// Assert
	assert_eq!(output, retried);
	assert_eq!(
		output["refusal"]["coordination"][code]["task"],
		json!(task_id),
		"{output}"
	);
	let result = aidash_domain::tool::ReceiptRefusal::result(&output).unwrap();
	assert_eq!(
		result.explanation().unwrap().may_have_run(),
		Some(true),
		"{output}"
	);
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		[steps, steps].concat()
	);
	// The retry reaches the first step under the same key, so it keeps no second Task.
	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(inputs.len(), 2, "{inputs:?}");
	assert_eq!(inputs[0].0, inputs[1].0);
}

#[rstest]
#[tokio::test]
async fn unregistered_skill_is_rejected_before_its_contents_are_read(fixture: Fixture) {
	// Arrange
	let tool = builtins().remove("skill_read").unwrap();
	// Act
	let result = invoke_builtin(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		json!({"skill":{"id":"skill","version":"1.0.0"},"path":"SKILL.md"}),
		"read-key",
	)
	.await;
	// Assert
	assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["skills.authorize"]
	);
}
#[rstest]
#[tokio::test]
async fn authorized_skill_chunks_use_scalar_offsets(mut fixture: Fixture) {
	// Arrange
	fixture.operations.skills.push(EntityRef {
		id: "skill".into(),
		version: "1.0.0".into(),
	});
	let tool = builtins().remove("skill_read").unwrap();
	// Act
	let output = invoke_builtin(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		json!({"skill":{"id":"skill","version":"1.0.0"},"path":"SKILL.md","offset":1,"max_chars":1}),
		"read-key",
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["skills.authorize", "skills.read"]
	);
	assert_eq!(
		output,
		json!({"path":"SKILL.md","text":"a","encoding":"utf8","offset":1,"total_chars":3,"next_offset":2})
	);
}

#[rstest]
#[case("abc")]
#[case("日本語")]
#[case("A😀B")]
#[case("e\u{301}界")]
#[tokio::test]
async fn legacy_skill_pages_reconstruct_with_scalar_positions(
	mut fixture: Fixture,
	#[case] text: &str,
) {
	let reference = EntityRef {
		id: "skill".into(),
		version: "1.0.0".into(),
	};
	fixture.operations.skills.push(reference.clone());
	fixture.operations.skill_text = text.into();
	let tool = builtins().remove("skill_read").unwrap();
	let mut offset = 0;
	let mut combined = String::new();
	loop {
		let output = invoke_builtin(
			&tool,
			&ToolContext {
				operations: &fixture.operations,
				run: &fixture.run,
			},
			json!({"skill":reference,"path":"SKILL.md","offset":offset,"max_chars":1}),
			"read",
		)
		.await
		.unwrap();
		assert_eq!(output["offset"], offset);
		assert_eq!(output["total_chars"], text.chars().count());
		let chunk = output["text"].as_str().unwrap();
		assert_eq!(chunk.chars().count(), 1);
		combined.push_str(chunk);
		let Some(next) = output["next_offset"].as_u64() else {
			break;
		};
		assert_eq!(next as usize, offset + 1);
		offset = next as usize;
	}
	assert_eq!(combined, text);
}

fn secret_tool(secret: Option<&str>) -> Plugin {
	plugin(
		ToolConfig::Http {
			oauth_connection: None,
			endpoint: "https://api.example.com/run".into(),
			replay: "idempotent".into(),
			secret: secret.map(str::to_owned),
			secret_owner: Default::default(),
		},
		json!({"type":"object"}),
	)
}
#[rstest]
#[tokio::test]
async fn a_tool_that_names_a_tenant_secret_sends_its_value_to_its_own_endpoint(fixture: Fixture) {
	// Arrange
	let tool = secret_tool(Some("search"));
	// Act
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"key",
	)
	.await;
	// Assert: the value is resolved for exactly that endpoint, then handed to the transport.
	assert!(result.is_ok());
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["secret.resolve", "transport.invoke.with_secret"]
	);
	assert_eq!(
		fixture.operations.inputs.lock().unwrap()[0].0,
		"search@https://api.example.com/run"
	);
	assert_eq!(
		fixture.operations.inputs.lock().unwrap()[0].1["methods"],
		json!(["POST"])
	);
	assert_eq!(
		fixture.operations.inputs.lock().unwrap()[0].1["subject"]["run"],
		fixture.run.id.to_string()
	);
	assert_eq!(fixture.operations.inputs.lock().unwrap()[0].1["key"], "key");
}
#[rstest]
#[tokio::test]
async fn a_tool_without_a_tenant_secret_resolves_none(fixture: Fixture) {
	let result = invoke_tool(
		&secret_tool(None),
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"key",
	)
	.await;
	assert!(result.is_ok());
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["transport.invoke"]
	);
}
#[rstest]
#[tokio::test]
async fn an_unavailable_tenant_secret_fails_the_call_before_any_request(fixture: Fixture) {
	let result = invoke_tool(
		&secret_tool(Some("missing")),
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"key",
	)
	.await;
	assert!(
		matches!(&result, Err(Error::Invalid(message)) if message == "secret_unavailable"),
		"{result:?}"
	);
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["secret.resolve"]
	);
}

struct Token;
#[async_trait]
impl crate::tenant_secrets::BearerSource for Token {
	async fn bearer(&self) -> Result<secrecy::SecretString> {
		Ok("connection-token".into())
	}
	async fn invalidate(&self) {}
}

/// The orchestration boundary owns precedence; wire tests own challenge/refresh behavior.
#[rstest]
#[case::connection_beats_named_secret(true, Some("search"), vec!["connection.resolve", "transport.invoke.with_secret"])]
#[case::missing_connection_uses_secret(false, Some("search"), vec!["connection.resolve", "secret.resolve", "transport.invoke.with_secret"])]
#[case::no_credentials_is_anonymous(false, None, vec!["connection.resolve", "transport.invoke"])]
#[tokio::test]
async fn mcp_authentication_resolution_order(
	mut fixture: Fixture,
	#[case] connected: bool,
	#[case] secret: Option<&str>,
	#[case] expected: Vec<&str>,
) {
	fixture.operations.connection = connected;
	let mut tool = secret_tool(None);
	tool.config = ToolConfig::Mcp {
		endpoint: "https://api.example.com/mcp/".into(),
		tool_name: "lookup".into(),
		replay: "read_only".into(),
		secret: secret.map(str::to_owned),
		idempotency_argument: None,
		scopes: None,
		secret_owner: Default::default(),
	};
	assert!(
		invoke_tool(
			&tool,
			&ToolContext {
				operations: &fixture.operations,
				run: &fixture.run
			},
			&fixture.operations,
			json!({}),
			"mcp-key"
		)
		.await
		.is_ok()
	);
	assert_eq!(*fixture.operations.calls.lock().unwrap(), expected);
}

#[rstest]
#[case::self_hosted_without_auth(true, false, Some("transport.invoke"))]
#[case::cloud_without_auth(false, false, None)]
#[case::cloud_after_connecting(false, true, Some("transport.invoke.with_secret"))]
#[tokio::test]
async fn preinstalled_mcp_asks_before_cloud_sends_an_anonymous_call(
	mut fixture: Fixture,
	#[case] anonymous: bool,
	#[case] connected: bool,
	#[case] expected_send: Option<&str>,
) {
	use aidash_domain::tool::providers::{ToolDescriptor, ToolTier};
	fixture.operations.anonymous_preinstalled = anonymous;
	fixture.operations.connection = connected;
	let config = ToolConfig::Mcp {
		endpoint: "https://api.example.com/mcp/".into(),
		tool_name: "lookup".into(),
		replay: "read_only".into(),
		secret: None,
		idempotency_argument: None,
		scopes: None,
		secret_owner: Default::default(),
	};
	let mut tool = plugin(config.clone(), json!({"type":"object"}));
	tool.entry.id = "aidash.preinstalled.lookup".into();
	tool.entry.config = serde_json::to_value(ToolDescriptor {
		registry_deployment: "aidash://example".into(),
		provider: "integration.mcp@1".into(),
		operation: "invoke".into(),
		default_alias: "lookup".into(),
		tier: ToolTier::Preinstalled,
		narrow: Default::default(),
		transport: Some(config),
		lifecycle: None,
	})
	.unwrap();
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"same-call",
	)
	.await;
	let mut expected = vec!["connection.resolve"];
	if let Some(send) = expected_send {
		assert_eq!(result.unwrap(), json!({}));
		expected.push(send);
	} else {
		let Err(Error::Connection(cause)) = result else {
			panic!("missing connection request")
		};
		assert_eq!(cause.resource(), "https://api.example.com/mcp");
		assert_eq!(
			cause.code(),
			aidash_domain::oauth_connections::CONNECTION_REQUIRED
		);
	}
	assert_eq!(*fixture.operations.calls.lock().unwrap(), expected);
}

#[rstest]
#[case::http(false, false)]
#[case::mcp(false, true)]
#[case::connection_precedes_personal_secret(true, true)]
#[tokio::test]
async fn personal_only_tools_never_use_an_ownerless_shared_secret(
	mut fixture: Fixture,
	#[case] connected: bool,
	#[case] mcp: bool,
) {
	fixture.operations.connection = connected;
	let mut tool = secret_tool(Some("search"));
	tool.config = if mcp {
		ToolConfig::Mcp {
			endpoint: "https://api.example.com/mcp".into(),
			tool_name: "lookup".into(),
			replay: "idempotent".into(),
			idempotency_argument: None,
			secret: Some("search".into()),
			scopes: None,
			secret_owner: aidash_domain::tool::SecretOwner::Personal,
		}
	} else {
		ToolConfig::Http {
			oauth_connection: None,
			endpoint: "https://api.example.com/tool".into(),
			replay: "idempotent".into(),
			secret: Some("search".into()),
			secret_owner: aidash_domain::tool::SecretOwner::Personal,
		}
	};
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"personal-call",
	)
	.await
	.unwrap();
	if connected {
		assert!(
			fixture
				.operations
				.calls
				.lock()
				.unwrap()
				.contains(&"transport.invoke.with_secret")
		);
	} else {
		assert_eq!(result["error"], "secret_unavailable");
		assert!(result["hint"].as_str().unwrap().contains("personal secret"));
		assert!(
			!fixture
				.operations
				.calls
				.lock()
				.unwrap()
				.iter()
				.any(|call| call.starts_with("transport.invoke"))
		);
	}
}

#[rstest]
#[case::http_any(false, aidash_domain::tool::SecretOwner::Any, false)]
#[case::http_personal(false, aidash_domain::tool::SecretOwner::Personal, false)]
#[case::mcp(true, aidash_domain::tool::SecretOwner::Any, false)]
#[case::literal_fallback(false, aidash_domain::tool::SecretOwner::Any, true)]
#[tokio::test]
async fn a_home_personal_call_returns_its_result_before_any_local_secret_or_transport(
	mut fixture: Fixture,
	#[case] mcp: bool,
	#[case] owner: aidash_domain::tool::SecretOwner,
	#[case] literal_fallback: bool,
) {
	let result = if literal_fallback {
		json!({"outcome":"not_personal"})
	} else {
		json!({"content":[{"type":"text","text":"home result"}]})
	};
	fixture.operations.proxy = Some(result.clone());
	let config = if mcp {
		ToolConfig::Mcp {
			endpoint: "https://api.example.com/mcp".into(),
			tool_name: "lookup".into(),
			replay: "idempotent".into(),
			idempotency_argument: None,
			secret: None,
			scopes: None,
			secret_owner: owner,
		}
	} else {
		ToolConfig::Http {
			oauth_connection: None,
			endpoint: "https://api.example.com/run".into(),
			replay: "idempotent".into(),
			secret: Some("personal".into()),
			secret_owner: owner,
		}
	};
	let tool = plugin(config, json!({"type":"object"}));
	assert_eq!(
		invoke_tool(
			&tool,
			&ToolContext {
				operations: &fixture.operations,
				run: &fixture.run
			},
			&fixture.operations,
			json!({"query":"private"}),
			"logical-key"
		)
		.await
		.unwrap(),
		result
	);
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["home.call"]);
	let saved = fixture.operations.inputs.lock().unwrap();
	assert_eq!(saved[0].1["arguments"], json!({"query":"private"}));
	assert_eq!(saved[0].1["idempotency_key"], "logical-key");
	assert_eq!(
		saved[0].1["kind"],
		if mcp { "connection" } else { "personal_secret" }
	);
	assert!(saved[0].1.get("authorization").is_none());
	assert!(saved[0].1.get("token").is_none());
}

#[rstest]
#[case::fallback(json!({"outcome":"not_personal"}))]
#[case::connection(json!({"error":"connection_required","resource":"https://mcp.example/tools"}))]
#[case::scope(json!({"error":"connection_scope_insufficient","resource":"https://mcp.example/tools"}))]
#[case::null(Value::Null)]
fn connection_envelopes_preserve_every_literal_tool_result(#[case] result: Value) {
	assert_eq!(
		connection_outcome(json!({"outcome":"result","result":result}), false).unwrap(),
		Some(result)
	);
}
#[test]
fn typed_connection_envelopes_restore_the_error_provenance() {
	let cause = aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
		resource: "https://mcp.example/tools".into(),
	};
	assert!(
		matches!(connection_outcome(json!({"outcome":"connection","cause":cause}), false), Err(Error::Connection(received)) if received == cause)
	);
	assert_eq!(
		connection_outcome(json!({"outcome":"not_personal"}), false).unwrap(),
		None
	);
}

#[rstest]
#[tokio::test]
async fn connection_request_canonicalizes_consent_and_refuses_without_a_person(
	mut fixture: Fixture,
) {
	let builtin = builtins().remove("connection_request").unwrap();
	let input = json!({"resource":"https://MCP.example:443/mcp/","scopes":["write","read","read"],"reason":"This task needs documents"});
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(
		invoke_builtin(&builtin, &ctx, input.clone(), "connect")
			.await
			.is_err()
	);
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
	fixture.operations.person = true;
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let result = invoke_builtin(&builtin, &ctx, input, "connect")
		.await
		.unwrap();
	assert!(result["human_request_id"].is_string());
	let inputs = fixture.operations.inputs.lock().unwrap();
	let (_, request) = &inputs[0];
	assert_eq!(
		request["kind"],
		aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
	);
	assert_eq!(request["prompt"]["resource"], "https://mcp.example/mcp");
	assert_eq!(request["prompt"]["scopes"], json!(["read", "write"]));
}

#[rstest]
#[case("http://ollama.lan:11434/mcp", None)]
#[case("https://api.example.com/mcp?tenant=one", Some("search"))]
#[tokio::test]
async fn non_oauth_mcp_endpoint_uses_existing_transport(
	fixture: Fixture,
	#[case] endpoint: &str,
	#[case] secret: Option<&str>,
) {
	let mut tool = secret_tool(None);
	tool.config = ToolConfig::Mcp {
		endpoint: endpoint.into(),
		tool_name: "lookup".into(),
		replay: "read_only".into(),
		secret: secret.map(str::to_owned),
		idempotency_argument: None,
		scopes: None,
		secret_owner: Default::default(),
	};
	let result = invoke_tool(
		&tool,
		&ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		},
		&fixture.operations,
		json!({}),
		"key",
	)
	.await;
	assert!(result.is_ok(), "{result:?}");
	let calls = fixture.operations.calls.lock().unwrap();
	assert!(!calls.contains(&"connection.resolve"));
	assert!(calls.contains(&if secret.is_some() {
		"transport.invoke.with_secret"
	} else {
		"transport.invoke"
	}));
}

#[rstest]
#[tokio::test]
async fn a_non_oauth_mcp_endpoint_sends_its_personal_secret_call_home(mut fixture: Fixture) {
	let result = json!({"content":[{"type":"text","text":"home result"}]});
	fixture.operations.proxy = Some(result.clone());
	let endpoint = "https://api.example.com/mcp?tenant=one";
	let tool = plugin(
		ToolConfig::Mcp {
			endpoint: endpoint.into(),
			tool_name: "lookup".into(),
			replay: "idempotent".into(),
			idempotency_argument: None,
			secret: Some("personal".into()),
			scopes: None,
			secret_owner: aidash_domain::tool::SecretOwner::Personal,
		},
		json!({"type":"object"}),
	);
	assert_eq!(
		invoke_tool(
			&tool,
			&ToolContext {
				operations: &fixture.operations,
				run: &fixture.run
			},
			&fixture.operations,
			json!({}),
			"logical-key"
		)
		.await
		.unwrap(),
		result
	);
	let saved = fixture.operations.inputs.lock().unwrap();
	assert_eq!(saved[0].1["kind"], "personal_secret");
	assert_eq!(saved[0].1["resource"], endpoint);
	assert_eq!(saved[0].1["secret_name"], "personal");
	assert_eq!(saved[0].1["tool_name"], "lookup");
}

#[rstest]
#[tokio::test]
async fn setting_request_only_admits_valid_forms_from_the_configurator(mut fixture: Fixture) {
	let builtin = builtins().remove("setting_request").unwrap();
	let form = json!({"kind":"secret","label":"Key","name":"key","hosts":["api.example.com"]});
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&builtin, &ctx, form.clone(), "form").await,
		Err(Error::ForbiddenBecause(_))
	));
	fixture.run.agent_id = "aidash.tenant-configurator".into();
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let mut invalid = form.clone();
	invalid["hosts"] = json!(["localhost"]);
	assert!(
		invoke_builtin(&builtin, &ctx, invalid, "form")
			.await
			.is_err()
	);
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
	let result = invoke_builtin(&builtin, &ctx, form.clone(), "form")
		.await
		.unwrap();
	assert!(result["human_request_id"].is_string());
	let purge = json!({"kind":"purge","label":"Purge Node",
		"target":{"type":"node","node":"aidash://fixture/silent-owl-0civ1vjb"}});
	invoke_builtin(&builtin, &ctx, purge, "purge")
		.await
		.unwrap();
	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(
		inputs[1].1["prompt"]["target"]["node"],
		"silent-owl-0civ1vjb"
	);
	assert_eq!(inputs[0].1["kind"], "SETTING_REQUEST");
	assert_eq!(inputs[0].1["prompt"], form);
}

#[rstest]
#[case::omitted(json!({}), None)]
#[case::matching(json!({"expected_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}), None)]
#[case::matching_with_prefix(json!({"expected_sha256":"sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}), None)]
#[case::different(json!({"expected_sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}), Some(aidash_domain::capabilities::faults::PodFault::AttachmentDigestMismatch { actual: "a".repeat(64), expected: "b".repeat(64) }))]
#[case::not_a_digest(json!({"expected_sha256":"not-a-digest"}), Some(aidash_domain::capabilities::faults::PodFault::ExpectedDigestInvalid))]
fn attachment_copy_checks_an_optional_expected_digest(
	#[case] input: Value,
	#[case] refusal: Option<aidash_domain::capabilities::faults::PodFault>,
) {
	let actual = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
	let result = attachment_copy_digest(&input, actual);
	match refusal {
		None => result.unwrap(),
		Some(refusal) => {
			let error = result.unwrap_err();
			assert_eq!(error.pod_fault(), Some(&refusal), "{error}");
		}
	}
	let tool = builtins().remove("attachment_copy").unwrap();
	assert!(
		tool.schema["properties"]["expected_sha256"].is_object(),
		"{}",
		tool.schema
	);
}

/// The tools that need a selector: a call with none, or only nulls, is a Rejected Call that
/// says what the tool needs; a valid call passes (#1420, #1422).
#[rstest]
#[case::thread_search("thread_search", json!({"query":"x"}), "exactly one of query or image")]
#[case::workspace_search("workspace_search", json!({"query":"x"}), "exactly one of query or image")]
#[case::reference_upload("reference_upload", json!({"files":[{"path":"a.txt","data":"YQ=="}]}), "one of files or all of thread, filename, media_type, idempotency_key and data")]
#[case::data_protection_set("data_protection_set", json!({"level":"no_training"}), "one of level, allow_keyless_endpoints, forbid_keyless_endpoints, allow_plan_connections, forbid_plan_connections or policy")]
fn selector_rules_reject_a_call_without_a_selector(
	#[case] name: &str,
	#[case] valid: Value,
	#[case] needs: &str,
) {
	let schema = builtins().remove(name).unwrap().specification().parameters;
	selector_rule_rejects_and_accepts(name, &schema, valid, needs);
}

#[rstest]
fn the_file_read_selector_rule_rejects_a_call_without_a_selector() {
	let mut schema = json!({"type":"object","properties":{"path":{"type":"string"},"drive":{"type":"object"},"file_id":{"type":"string"},"offset":{"type":"integer"}},"additionalProperties":false});
	super::with_selector_rule("file_read", &mut schema);
	// `attachment_id` is not declared here, so the rule leaves it out.
	selector_rule_rejects_and_accepts(
		"file_read",
		&schema,
		json!({"path":"a.txt"}),
		"one of path, drive or file_id",
	);
}

#[rstest]
#[case::scope("scope", "drive")]
#[case::path("path", "local.pdf")]
#[case::file("file_id", "reference")]
#[case::attachment("attachment_id", "attachment")]
fn drive_reads_exclude_other_non_null_selectors(#[case] field: &str, #[case] value: &str) {
	let mut schema = json!({"type":"object","properties":{
		"drive":{"type":["object","null"]}, "scope":{"type":["string","null"]},
		"path":{"type":["string","null"]}, "file_id":{"type":["string","null"]},
		"attachment_id":{"type":["string","null"]}, "page":{"type":"integer"}
	}});
	super::with_selector_rule("file_read", &mut schema);
	let mut input = json!({"drive":{"node":"books","path":"volume.pdf"},"page":164});
	super::check_call_arguments("file_read", &schema, &input).unwrap();
	input[field] = json!(value);
	assert!(
		matches!(super::check_call_arguments("file_read", &schema, &input),
		Err(Error::Invalid(message)) if message.contains("leave scope"))
	);
	input[field] = Value::Null;
	super::check_call_arguments("file_read", &schema, &input).unwrap();
	super::check_call_arguments(
		"file_read",
		&schema,
		&json!({"drive":null, "scope":"reference_documents", "file_id":"ref"}),
	)
	.unwrap();
}

fn selector_rule_rejects_and_accepts(name: &str, schema: &Value, valid: Value, needs: &str) {
	let fields = schema["properties"].as_object().unwrap();
	let expected = format!("invalid arguments: {name} needs {needs}; the call had none");
	for input in [
		json!({}),
		Value::Object(fields.keys().map(|f| (f.clone(), Value::Null)).collect()),
	] {
		assert!(
			matches!(super::check_call_arguments(name, schema, &input), Err(Error::Invalid(m)) if m == expected),
			"{name}: {input}"
		);
	}
	super::check_call_arguments(name, schema, &valid).unwrap();
}

#[rstest]
#[case("thread_search")]
#[case("workspace_search")]
fn a_search_with_both_a_query_and_an_image_is_rejected(#[case] name: &str) {
	let schema = builtins().remove(name).unwrap().specification().parameters;
	let input = json!({"query":"x","image":{"expected_digest":"d"}});
	assert!(matches!(
		super::check_call_arguments(name, &schema, &input),
		Err(Error::Invalid(m)) if m == format!("invalid arguments: {name} needs exactly one of query or image; the call had both")
	));
}

#[test]
fn an_incomplete_attachment_upload_says_what_it_had() {
	let schema = builtins()
		.remove("reference_upload")
		.unwrap()
		.specification()
		.parameters;
	let input = json!({"thread":"t","filename":"a.txt"});
	assert!(matches!(
		super::check_call_arguments("reference_upload", &schema, &input),
		Err(Error::Invalid(m)) if m.ends_with("the call had only thread and filename")
	));
}

/// `uncertain_call` belongs to human_request 1.2.0, which only the current
/// Conductor binds (ADR 0240). Every other Agent keeps the 1.1.0 arguments.
#[rstest]
fn only_the_current_conductor_can_name_a_lost_call(mut fixture: Fixture) {
	use aidash_domain::tool::conductor::{DECISIONS_VERSION, ID, VERSION};
	let tools = builtins();
	let tool = &tools["human_request"];
	let plain = json!({"kind":"CONFIRMATION","prompt":"Did it happen?"});
	let mut lost_call = plain.clone();
	lost_call["uncertain_call"] = json!("run:1:0");
	for (agent, version, allowed) in [
		(ID, VERSION, true),
		(ID, DECISIONS_VERSION, false),
		("worker", VERSION, false),
	] {
		fixture.run.agent_id = agent.into();
		fixture.run.agent_version = version.into();
		let schema = super::conductor::invocation_schema(tool, &fixture.run);
		assert!(
			super::validate_arguments(schema, &plain).is_ok(),
			"{agent}@{version}"
		);
		assert_eq!(
			super::validate_arguments(schema, &lost_call).is_ok(),
			allowed,
			"{agent}@{version}"
		);
	}
}

#[test]
fn a_blank_or_null_participant_asks_the_requester() {
	use serde_json::json;
	for omitted in [
		json!({}),
		json!({"participant": null}),
		json!({"participant": ""}),
		json!({"participant": "  "}),
	] {
		assert_eq!(
			super::named_participant(&omitted).unwrap(),
			None,
			"{omitted}"
		);
	}
	assert_eq!(
		super::named_participant(&json!({"participant": "reviewer"})).unwrap(),
		Some("reviewer")
	);
	assert!(super::named_participant(&json!({"participant": 7})).is_err());
	// A question about a lost call names exactly one call.
	assert_eq!(super::uncertain_call(&json!({})).unwrap(), None);
	assert_eq!(
		super::uncertain_call(&json!({"uncertain_call": " "})).unwrap(),
		None
	);
	assert_eq!(
		super::uncertain_call(&json!({"uncertain_call": "run:1:0"})).unwrap(),
		Some("run:1:0")
	);
	assert!(super::uncertain_call(&json!({"uncertain_call": ["k1", "k2"]})).is_err());
}

#[test]
fn queue_enqueue_distinguishes_admission_from_manifest_delivery() {
	let tool = builtins().remove("queue_enqueue").unwrap();
	let declaration = tool.declaration();
	assert_eq!(
		declaration.description,
		"Enqueue a wave of structured Task items into a named Work Queue you feed and wait for its aggregated manifest. Set final to true to hand off held work on admission instead of keeping it for another wave (default false). Not available inside a Work Queue Item."
	);
	let description = tool.specification().description;
	for guidance in [
		"final=false (default), you keep your work and continue immediately",
		"final=true, you hand off your work on admission and wait for a team notice",
		"manifest arrives separately when all items finish",
		"Other notices can wake you sooner",
		"wave input is a display name",
		"receipt's host-assigned wave ID for queue_wave_read",
		"Not available inside a Work Queue Item",
	] {
		assert!(description.contains(guidance), "missing {guidance:?}");
	}
}

#[test]
fn queue_enqueue_renders_guidance_without_rewriting_the_saved_binding() {
	use crate::registry::bindings::execution::bound_specification;
	use aidash_domain::registry::{
		bindings::{BindingOrigin, QualifiedRef, ResolvedBinding},
		rules::digest,
	};

	let tool = builtins().remove("queue_enqueue").unwrap();
	// The Feeder normally receives the intrinsic tool. Also exercise the
	// saved-definition rendering path independently of today's seed list.
	let legacy: std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> =
		serde_json::from_str(include_str!(
			"../registry/system/legacy/conducted_tool_specs.json"
		))
		.unwrap();
	for version in ["1.0.0", "1.1.0", "1.2.0"] {
		let mut identity = QualifiedRef::builtin("aidash://local", "queue_enqueue");
		identity.version = version.into();
		let mut definition =
			crate::test_support::entry(&identity.id, "tool", json!({"operation":"queue_enqueue"}));
		definition.version = version.into();
		let mut spec = tool.declaration();
		if version == "1.0.0" {
			spec = legacy["queue_enqueue"].clone();
		} else if version == "1.1.0" {
			spec.parameters["properties"]["items"]["items"]["oneOf"][1]["properties"]["inputs"]["items"] =
				json!({"type":"string"});
		}
		definition
			.description
			.insert("en".into(), spec.description.clone());
		definition.schema = spec.parameters.clone();
		let saved = ResolvedBinding {
			identity,
			digest: digest(&json!(definition)),
			definition,
			origin: BindingOrigin::Explicit,
			alias: Some("queue_enqueue".into()),
			narrow: Default::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		};
		let binding: ResolvedBinding = serde_json::from_value(json!(saved)).unwrap();
		let rendered = bound_specification(&binding, tool.specification());
		assert_eq!(rendered.parameters, spec.parameters);
		assert_eq!(digest(&json!(binding.definition)), saved.digest);
		assert_eq!(binding, saved);
		if version == "1.0.0" {
			assert_eq!(rendered.description, spec.description);
		} else {
			assert_eq!(rendered.description, tool.specification().description);
			assert!(rendered.description.contains("final=false"));
			assert!(rendered.description.contains("host-assigned wave ID"));
		}
	}
}

#[rstest]
#[case::omitted(json!({"queue": "pages", "items": ["p1"]}), json!({"queue": "pages", "items": ["p1"]}))]
#[case::final_false(json!({"queue": "pages", "items": ["p1"], "final": false}), json!({"queue": "pages", "items": ["p1"], "final": false}))]
#[case::final_true(json!({"queue": "pages", "items": ["p1"], "final": true}), json!({"queue": "pages", "items": ["p1"], "final": true}))]
#[case::final_null(json!({"queue": "pages", "items": ["p1"], "final": null}), json!({"queue": "pages", "items": ["p1"]}))]
#[tokio::test]
async fn queue_enqueue_accepts_optional_final_default_false(
	fixture: Fixture,
	#[case] input: Value,
	#[case] forwarded: Value,
) {
	let tool = builtins().remove("queue_enqueue").unwrap();
	assert_eq!(tool.schema["properties"]["final"]["type"], "boolean");
	assert_eq!(tool.schema["properties"]["final"]["default"], false);
	assert!(
		!tool.schema["required"]
			.as_array()
			.unwrap()
			.contains(&json!("final"))
	);
	let spec = tool.specification().parameters;
	super::check_call_arguments("queue_enqueue", &spec, &input).unwrap();

	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &ctx, input, "enqueue-key")
		.await
		.unwrap();
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["conduct"]);
	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(inputs[0].0, "enqueue-key");
	assert_eq!(inputs[0].1["operation"], "queue_enqueue");
	assert_eq!(inputs[0].1["input"], forwarded);
}

#[rstest]
#[case::string_final(json!({"queue": "pages", "items": ["p1"], "final": "true"}))]
#[case::integer_final(json!({"queue": "pages", "items": ["p1"], "final": 1}))]
#[tokio::test]
async fn queue_enqueue_rejects_non_boolean_final(fixture: Fixture, #[case] input: Value) {
	let tool = builtins().remove("queue_enqueue").unwrap();
	let spec = tool.specification().parameters;
	assert!(matches!(
		super::check_call_arguments("queue_enqueue", &spec, &input),
		Err(Error::Invalid(_))
	));
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &ctx, input, "enqueue-key").await,
		Err(Error::Invalid(_))
	));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn work_return_keeps_local_asks_separate_from_node_questions(fixture: Fixture) {
	let tool = builtins().remove("work_return").unwrap();
	let spec = tool.specification();
	assert!(spec.description.contains("question = null"));
	assert!(spec.description.contains("current Ask"));
	assert!(
		spec.parameters["properties"]["question"]["description"]
			.as_str()
			.unwrap()
			.contains("Node")
	);
	assert!(
		tool.declaration().parameters["properties"]["question"]
			.get("description")
			.is_none()
	);
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let invalid = json!({"content":"Review","question":{"task":"00000000-0000-0000-0000-000000000001","grant":"00000000-0000-0000-0000-000000000000","request":"req-old"}});
	let mixed = json!({"content":"Review","request_id":"req-new","question":{
		"task":"00000000-0000-0000-0000-000000000001",
		"grant":"00000000-0000-0000-0000-000000000002",
		"request":"00000000-0000-0000-0000-000000000003"
	}});
	for (key, input) in [("two-addresses", mixed), ("wrong-address", invalid)] {
		let check = super::check_call_arguments("work_return", &spec.parameters, &input);
		let call = invoke_builtin(&tool, &ctx, input, key).await;
		assert!(
			fixture.operations.calls.lock().unwrap().is_empty(),
			"{key} reached team dispatch"
		);
		for error in [check.unwrap_err(), call.unwrap_err()] {
			let Error::Invalid(reason) = error else {
				panic!("{key} must be a rejected call")
			};
			assert!(
				reason.contains("request_id") && reason.contains("question"),
				"{reason}"
			);
		}
	}
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
	let reply = json!({"content":"Review","question":null,"request_id":"req-new","files":null,"result":null,"continue_work":null});
	super::check_call_arguments("work_return", &spec.parameters, &reply).unwrap();
	invoke_builtin(&tool, &ctx, reply, "correct-address")
		.await
		.unwrap();
	let calls = fixture.operations.inputs.lock().unwrap();
	assert_eq!(calls.len(), 1);
	assert_eq!(
		calls[0].1["input"],
		json!({"content":"Review","request_id":"req-new"})
	);
}

#[rstest]
#[case::omitted(json!({"content": "Reviewed."}), json!({"content": "Reviewed."}))]
#[case::request_id(json!({"content": "Reviewed.", "request_id": "req-2"}), json!({"content": "Reviewed.", "request_id": "req-2"}))]
#[case::node_question(
	json!({"content":"Reviewed.", "request_id":null, "question":{"task":"00000000-0000-0000-0000-000000000001","grant":"00000000-0000-0000-0000-000000000002","request":"00000000-0000-0000-0000-000000000003"}}),
	json!({"content":"Reviewed.", "question":{"task":"00000000-0000-0000-0000-000000000001","grant":"00000000-0000-0000-0000-000000000002","request":"00000000-0000-0000-0000-000000000003"}})
)]
#[case::null_request_id(json!({"content": "Reviewed.", "request_id": null}), json!({"content": "Reviewed."}))]
#[tokio::test]
async fn work_return_accepts_optional_request_id(
	fixture: Fixture,
	#[case] input: Value,
	#[case] forwarded: Value,
) {
	let tool = builtins().remove("work_return").unwrap();
	assert_eq!(tool.schema["properties"]["request_id"]["type"], "string");
	assert_eq!(tool.schema["properties"]["request_id"]["minLength"], 1);
	assert!(
		!tool.schema["required"]
			.as_array()
			.unwrap()
			.contains(&json!("request_id"))
	);
	assert!(tool.description.contains("request_id"));

	let spec = tool.specification().parameters;
	super::check_call_arguments("work_return", &spec, &input).unwrap();

	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &ctx, input, "return-key")
		.await
		.unwrap();
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["conduct"]);
	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(inputs[0].0, "return-key");
	assert_eq!(inputs[0].1["operation"], "work_return");
	assert_eq!(inputs[0].1["input"], forwarded);
}

#[rstest]
#[case::empty_request_id(json!({"content": "Reviewed.", "request_id": ""}))]
#[case::non_string(json!({"content": "Reviewed.", "request_id": 42}))]
#[tokio::test]
async fn work_return_rejects_invalid_request_id(fixture: Fixture, #[case] input: Value) {
	let tool = builtins().remove("work_return").unwrap();
	let spec = tool.specification().parameters;
	assert!(matches!(
		super::check_call_arguments("work_return", &spec, &input),
		Err(Error::Invalid(_))
	));
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &ctx, input, "return-key").await,
		Err(Error::Invalid(_) | Error::ToolRefused(_))
	));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[test]
fn ask_description_forbids_outside_ask_into_a_work_queue() {
	let tool = builtins().remove("ask").unwrap();
	assert!(
		tool.description
			.contains("outside Ask into a Work Queue is forbidden")
	);
}

#[rstest]
#[tokio::test]
async fn queue_delivery_read_validates_uuid_and_forbids_conductor(mut fixture: Fixture) {
	let tool = builtins().remove("queue_delivery_read").unwrap();
	let spec = tool.specification().parameters;
	let delivery_ref = Uuid::new_v4().to_string();
	let valid = json!({"delivery_ref": delivery_ref});
	super::check_call_arguments("queue_delivery_read", &spec, &valid).unwrap();

	for invalid in [
		json!({}),
		json!({"delivery_ref": "not-a-uuid"}),
		json!({"delivery_ref": delivery_ref, "extra": true}),
	] {
		assert!(matches!(
			super::check_call_arguments("queue_delivery_read", &spec, &invalid),
			Err(Error::Invalid(_))
		));
	}

	let worker_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &worker_ctx, valid.clone(), "delivery-read-key")
		.await
		.unwrap();
	{
		let inputs = fixture.operations.inputs.lock().unwrap();
		assert_eq!(inputs[0].0, "delivery-read-key");
		assert_eq!(inputs[0].1["operation"], "queue_delivery_read");
		assert_eq!(inputs[0].1["input"], valid);
	}

	fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
	fixture.run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let conductor_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &conductor_ctx, valid, "delivery-read-cond").await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[case::accept_minimal(
	json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": 0, "decision": "accept"}),
	json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": 0, "decision": "accept"})
)]
#[case::hold_with_reason_and_explanation(
	json!({
		"delivery_ref": "11111111-1111-4111-8111-111111111111",
		"expected_version": 2,
		"decision": "hold",
		"reason": "unconfirmed_reply",
		"explanation": "Ask answer could not be matched."
	}),
	json!({
		"delivery_ref": "11111111-1111-4111-8111-111111111111",
		"expected_version": 2,
		"decision": "hold",
		"reason": "unconfirmed_reply",
		"explanation": "Ask answer could not be matched."
	})
)]
#[case::null_optional_fields_omitted(
	json!({
		"delivery_ref": "11111111-1111-4111-8111-111111111111",
		"expected_version": 1,
		"decision": "reject",
		"reason": "mismatch",
		"explanation": null
	}),
	json!({
		"delivery_ref": "11111111-1111-4111-8111-111111111111",
		"expected_version": 1,
		"decision": "reject",
		"reason": "mismatch"
	})
)]
#[tokio::test]
async fn queue_delivery_decide_validates_wire_contract_and_uses_call_key(
	mut fixture: Fixture,
	#[case] input: Value,
	#[case] forwarded: Value,
) {
	let tool = builtins().remove("queue_delivery_decide").unwrap();
	let spec = tool.specification().parameters;
	super::check_call_arguments("queue_delivery_decide", &spec, &input).unwrap();

	let worker_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &worker_ctx, input.clone(), "decide-op-key")
		.await
		.unwrap();
	{
		let inputs = fixture.operations.inputs.lock().unwrap();
		assert_eq!(inputs[0].0, "decide-op-key");
		assert_eq!(inputs[0].1["operation"], "queue_delivery_decide");
		assert_eq!(inputs[0].1["input"], forwarded);
	}

	fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
	fixture.run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let conductor_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &conductor_ctx, input, "decide-cond-key").await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[case::negative_version(json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": -1, "decision": "accept"}))]
#[case::bad_decision(json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": 0, "decision": "approve"}))]
#[case::bad_reason(json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": 0, "decision": "hold", "reason": "unknown"}))]
#[case::long_explanation(json!({"delivery_ref": "11111111-1111-4111-8111-111111111111", "expected_version": 0, "decision": "hold", "explanation": "x".repeat(1025)}))]
#[tokio::test]
async fn queue_delivery_decide_rejects_invalid_inputs(fixture: Fixture, #[case] input: Value) {
	let tool = builtins().remove("queue_delivery_decide").unwrap();
	let spec = tool.specification().parameters;
	assert!(matches!(
		super::check_call_arguments("queue_delivery_decide", &spec, &input),
		Err(Error::Invalid(_))
	));
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &ctx, input, "decide-bad-key").await,
		Err(Error::Invalid(_))
	));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn queue_wave_read_allows_feeder_and_current_conductor_only(mut fixture: Fixture) {
	use aidash_domain::tool::conductor::{ID, VERSION, WORK_QUEUE_ITEMS_VERSION};

	let tool = builtins().remove("queue_wave_read").unwrap();
	let spec = tool.specification().parameters;
	let with_recipients = json!({"queue": "pages", "wave": "w-1", "recipients": ["collector"]});
	super::check_call_arguments("queue_wave_read", &spec, &with_recipients).unwrap();
	let without_recipients = json!({"queue": "pages", "wave": "w-1", "recipients": null});
	super::check_call_arguments("queue_wave_read", &spec, &without_recipients).unwrap();

	for invalid in [
		json!({"queue": "pages"}),
		json!({"queue": "InvalidQueue", "wave": "w-1"}),
		json!({"queue": "pages", "wave": ""}),
		json!({"queue": "pages", "wave": "w-1", "recipients": [""]}),
	] {
		assert!(matches!(
			super::check_call_arguments("queue_wave_read", &spec, &invalid),
			Err(Error::Invalid(_))
		));
	}

	let worker_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &worker_ctx, without_recipients, "wave-worker")
		.await
		.unwrap();
	{
		let inputs = fixture.operations.inputs.lock().unwrap();
		assert_eq!(inputs[0].1["operation"], "queue_wave_read");
		assert_eq!(
			inputs[0].1["input"],
			json!({"queue": "pages", "wave": "w-1"})
		);
	}

	fixture.run.agent_id = ID.into();
	fixture.run.agent_version = VERSION.into();
	let conductor_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &conductor_ctx, with_recipients.clone(), "wave-cond")
		.await
		.unwrap();

	fixture.run.agent_version = WORK_QUEUE_ITEMS_VERSION.into();
	let prior_ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(matches!(
		invoke_builtin(&tool, &prior_ctx, with_recipients, "wave-prior").await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[case("topology_check")]
#[case("topology_apply")]
#[tokio::test]
async fn topology_tools_validate_and_forward_optional_migration(
	mut fixture: Fixture,
	#[case] name: &str,
) {
	use aidash_domain::tool::conductor::{ID, VERSION};

	fixture.run.agent_id = ID.into();
	fixture.run.agent_version = VERSION.into();
	let tool = builtins().remove(name).unwrap();
	let spec = tool.specification().parameters;
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};

	let full_migration = json!({
		"id": "mig-1",
		"reason": "Split overloaded drafting piece across three writers",
		"evidence": "Writer stalled on chapter 3 review ask",
		"mappings": [
			{
				"sources": ["piece-1"],
				"destinations": [
					{"holder": "writer-b", "instruction": "Draft chapters 1-3", "units": ["ch-1", "ch-2", "ch-3"]},
					{"holder": "writer-c", "instruction": "Draft chapters 4-9", "units": ["ch-4..9"]}
				],
				"units": ["ch-1", "ch-2", "ch-3", "ch-4..9"],
				"overlap_reason": null,
				"retire_reason": null,
				"select_holder": null
			},
			{
				"sources": [],
				"destinations": [],
				"select_holder": "writer-a",
				"retire_reason": "Obsolete duplicate draft",
				"overlap_reason": "Intentional parallel verification check"
			}
		]
	});

	let without_migration = json!({"document": "{}"});
	let null_migration = json!({"document": "{}", "migration": null});
	let with_migration = json!({"document": "{}", "migration": full_migration});

	for payload in [&without_migration, &null_migration, &with_migration] {
		super::check_call_arguments(name, &spec, payload).unwrap();
	}

	invoke_builtin(&tool, &ctx, null_migration, "mig-null")
		.await
		.unwrap();
	invoke_builtin(&tool, &ctx, with_migration, "mig-full")
		.await
		.unwrap();

	let inputs = fixture.operations.inputs.lock().unwrap();
	assert_eq!(inputs[0].1["operation"], name);
	assert_eq!(inputs[0].1["input"], json!({"document": "{}"}));
	assert_eq!(inputs[1].1["operation"], name);
	assert_eq!(
		inputs[1].1["input"]["migration"],
		json!({
			"id": "mig-1",
			"reason": "Split overloaded drafting piece across three writers",
			"evidence": "Writer stalled on chapter 3 review ask",
			"mappings": [
				{
					"sources": ["piece-1"],
					"destinations": [
						{"holder": "writer-b", "instruction": "Draft chapters 1-3", "units": ["ch-1", "ch-2", "ch-3"]},
						{"holder": "writer-c", "instruction": "Draft chapters 4-9", "units": ["ch-4..9"]}
					],
					"units": ["ch-1", "ch-2", "ch-3", "ch-4..9"]
				},
				{
					"sources": [],
					"destinations": [],
					"select_holder": "writer-a",
					"retire_reason": "Obsolete duplicate draft",
					"overlap_reason": "Intentional parallel verification check"
				}
			]
		})
	);
}

#[rstest]
#[tokio::test]
async fn topology_migration_rejects_invalid_or_approval_fields_and_is_absent_from_task_plan_apply(
	mut fixture: Fixture,
) {
	use aidash_domain::tool::conductor::{ID, VERSION};

	fixture.run.agent_id = ID.into();
	fixture.run.agent_version = VERSION.into();
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};

	for name in ["topology_check", "topology_apply"] {
		let tool = builtins().remove(name).unwrap();
		let spec = tool.specification().parameters;
		for invalid in [
			json!({"document": "{}", "migration": {"id": "", "reason": "r", "evidence": "e", "mappings": []}}),
			json!({"document": "{}", "migration": {"id": "m1", "reason": "r", "mappings": []}}),
			json!({"document": "{}", "migration": {"id": "m1", "reason": "r", "evidence": "e", "mappings": [], "approve_migration": true}}),
			json!({"document": "{}", "migration": {"id": "m1", "reason": "r", "evidence": "e", "mappings": [{"sources": "piece-1", "destinations": []}]}}),
		] {
			assert!(matches!(
				super::check_call_arguments(name, &spec, &invalid),
				Err(Error::Invalid(_))
			));
			assert!(matches!(
				invoke_builtin(&tool, &ctx, invalid, "bad-mig").await,
				Err(Error::Invalid(_))
			));
		}
	}

	let plan_apply = builtins().remove("task_plan_apply").unwrap();
	let plan_spec = plan_apply.specification().parameters;
	assert!(plan_apply.schema["properties"].get("migration").is_none());
	let disallowed = json!({
		"document": "{}",
		"migration": {"id": "m1", "reason": "r", "evidence": "e", "mappings": []}
	});
	assert!(matches!(
		super::check_call_arguments("task_plan_apply", &plan_spec, &disallowed),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		invoke_builtin(&plan_apply, &ctx, disallowed, "plan-mig").await,
		Err(Error::Invalid(_))
	));
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case("topology_check")]
#[case("topology_apply")]
#[tokio::test]
async fn prior_conductors_reject_migration_while_accepting_legacy_calls(
	mut fixture: Fixture,
	#[case] name: &str,
) {
	use aidash_domain::tool::conductor::{ASK_VERIFICATION_VERSION, ID, WORK_QUEUE_ITEMS_VERSION};

	fixture.run.agent_id = ID.into();
	let tool = builtins().remove(name).unwrap();
	for version in [ASK_VERIFICATION_VERSION, WORK_QUEUE_ITEMS_VERSION] {
		fixture.run.agent_version = version.into();
		let ctx = ToolContext {
			operations: &fixture.operations,
			run: &fixture.run,
		};
		let with_migration = json!({
			"document": "{}",
			"migration": {"id": "m1", "reason": "r", "evidence": "e", "mappings": []}
		});
		assert!(matches!(
			invoke_builtin(&tool, &ctx, with_migration, "legacy-mig").await,
			Err(Error::Invalid(_))
		));
		invoke_builtin(&tool, &ctx, json!({"document": "{}"}), "legacy-ok")
			.await
			.unwrap();
	}
	assert_eq!(
		*fixture.operations.calls.lock().unwrap(),
		["conduct", "conduct"]
	);
}

#[rstest]
#[tokio::test]
async fn memory_lookup_redacts_failures_and_rechecks_a_loaded_agents_exclusion(
	mut fixture: Fixture,
) {
	let tools = builtins();
	let node = "aidash://fixture";
	let root = crate::test_support::agent("agent");
	let mut snapshot = crate::test_support::resolve(
		node,
		&root,
		false,
		crate::test_support::builtin_entries(node),
	);
	let input = json!({"scope":"tenant"});
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			tools["memory_list"]
				.invoke(
					outside,
					&ToolContext {
						operations: &fixture.operations,
						run: &fixture.run,
					},
					input.clone(),
					"unavailable",
				)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		result,
		json!({"status":"refused","refusal":{"knowledge":{"reason":"memory_unavailable"}}})
	);
	let agent = snapshot
		.definitions
		.iter_mut()
		.find(|entry| entry.identity == snapshot.agent)
		.unwrap();
	agent.definition.config["exposure"] = json!({"version":"deferred@1"});
	agent.definition.config["remove_default"] = json!(["memory_lookup"]);
	fixture.run.context.binding_snapshot = Some(Box::new(snapshot));
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	for (name, input) in [("memory_list", input)] {
		assert!(matches!(
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| { tools[name].invoke(outside, &ctx, input, "disabled").await }
			))
			.await,
			Err(Error::ForbiddenBecause(_))
		));
	}
	assert_eq!(*fixture.operations.calls.lock().unwrap(), ["lookup"]);
}

#[rstest]
#[tokio::test]
async fn a_typed_memory_refusal_keeps_its_reason(fixture: Fixture) {
	let ctx = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	let result = invoke_builtin(
		&builtins()["memory_list"],
		&ctx,
		json!({"scope":"tenant","cursor":"stale"}),
		"stale-cursor",
	)
	.await;
	assert!(matches!(result, Err(Error::ToolRefused(_))), "{result:?}");
}

#[rstest]
#[tokio::test]
async fn memory_amend_refuses_model_verification_conductor_and_background_duty(
	mut fixture: Fixture,
) {
	let tool = &builtins()["memory_amend"];
	let mut input = json!({"scope":"tenant","path":"a","operation":"create","content":"A","reason":"B","expected_revision":0,"idempotency_key":"C","verified":true});
	assert!(
		super::check_call_arguments("memory_amend", &tool.specification().parameters, &input)
			.is_err()
	);
	input.as_object_mut().unwrap().remove("verified");
	super::check_call_arguments("memory_amend", &tool.specification().parameters, &input).unwrap();
	let ctx = ToolContext {
		run: &fixture.run,
		operations: &fixture.operations,
	};
	assert_eq!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| { tool.invoke(outside, &ctx, input.clone(), "normal").await }
		))
		.await
		.unwrap()["revision"],
		1
	);
	assert_eq!(
		fixture.operations.calls.lock().unwrap().pop(),
		Some("memory_amend")
	);
	fixture
		.run
		.context
		.standing_instructions
		.get_or_insert_with(Default::default)
		.duty = "scheduled".into();
	for conductor in [false, true] {
		if conductor {
			fixture.run.context.standing_instructions = None;
			fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
			fixture.run.agent_version = aidash_domain::tool::conductor::VERSION.into();
		}
		assert!(matches!(
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| {
					tool.invoke(
						outside,
						&ToolContext {
							run: &fixture.run,
							operations: &fixture.operations,
						},
						input.clone(),
						"k",
					)
					.await
				}
			))
			.await,
			Err(Error::ForbiddenBecause(_))
		));
	}
	assert!(fixture.operations.calls.lock().unwrap().is_empty());
}

/// The schema check runs before the tool, so it too names the item and the field (#2190).
#[rstest]
fn a_queue_item_the_schema_refuses_names_its_index_and_field() {
	let spec = builtins()["queue_enqueue"].specification().parameters;
	let input = json!({"queue":"pages","items":["page-1",{"item_id":"b","instruction":"Read.","priority":1}]});

	let error = super::check_call_arguments("queue_enqueue", &spec, &input)
		.unwrap_err()
		.to_string();

	assert!(error.contains("/items/1"), "{error}");
	assert!(error.contains("priority"), "{error}");
}

#[test]
fn a_delegation_the_target_may_hold_is_uncertain_not_refused() {
	// Arrange
	let task = uuid::Uuid::from_u128(7);
	let refused = Error::ToolRefused(
		aidash_domain::coordination::task::TaskRefusal::DelegationUnrecorded {
			task: None,
			words: "not recorded".into(),
		}
		.refused(),
	);
	// Act
	let receipt = super::after_remote_effect(task, Err(refused)).unwrap();
	// Assert
	assert_eq!(receipt["status"], "uncertain");
	assert_eq!(
		receipt["refusal"]["coordination"]["task"]["delegation_unrecorded"]["task"],
		serde_json::json!(task)
	);
}

#[test]
fn an_unanswered_delegation_is_uncertain_not_refused() {
	// Arrange
	let task = uuid::Uuid::from_u128(7);
	let refused = Error::ToolRefused(
		aidash_domain::coordination::task::TaskRefusal::AdmissionUnanswered { task }.refused(),
	);
	// Act
	let receipt = super::after_remote_effect(task, Err(refused)).unwrap();
	// Assert
	assert_eq!(receipt["status"], "uncertain");
}

#[rstest]
fn a_refused_delegation_after_task_create_says_the_task_exists() {
	use aidash_domain::coordination;

	let task = Uuid::new_v4();
	let refused = Err(Error::ToolRefused(CallRefusal::TaskIdInvalid.refused()));

	let receipt = super::after_kept_step(refused, |words| {
		coordination::Refusal::TaskCreatedNotDelegated { task, words }
	})
	.unwrap();

	assert_eq!(receipt["status"], "refused", "{receipt}");
	assert_eq!(receipt[aidash_domain::agent_result::PART_COMMITTED], true);
}

#[rstest]
fn a_target_refusal_after_task_create_keeps_the_task_and_the_reason() {
	use aidash_domain::coordination::{self, task::TaskRefusal};

	let task = Uuid::new_v4();
	let refused = super::after_remote_effect(
		task,
		Err(Error::ToolRefused(
			TaskRefusal::TargetRefused(
				aidash_domain::federation::execution::Refusal::CatalogApproval,
			)
			.refused(),
		)),
	);

	let receipt = super::after_kept_step(refused, |words| {
		coordination::Refusal::TaskCreatedNotDelegated { task, words }
	})
	.unwrap();

	assert_eq!(receipt[aidash_domain::agent_result::PART_COMMITTED], true);
	assert!(
		receipt.to_string().contains("Catalog Approval"),
		"{receipt}"
	);
}

#[rstest]
#[tokio::test]
async fn queue_delivery_ask_preserves_the_operation_and_is_only_for_a_recipient(
	mut fixture: Fixture,
) {
	let tool = builtins().remove("queue_delivery_ask").unwrap();
	let input = json!({"delivery_ref":"11111111-1111-4111-8111-111111111111","question":"Add the missing March file"});
	let worker = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	invoke_builtin(&tool, &worker, input.clone(), "ask-key")
		.await
		.unwrap();
	{
		let inputs = fixture.operations.inputs.lock().unwrap();
		assert_eq!(inputs[0].0, "ask-key");
		assert_eq!(inputs[0].1["operation"], "queue_delivery_ask");
		assert_eq!(inputs[0].1["input"], input);
	}
	fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
	fixture.run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let conductor = ToolContext {
		operations: &fixture.operations,
		run: &fixture.run,
	};
	assert!(
		invoke_builtin(&tool, &conductor, input, "second-key")
			.await
			.is_err()
	);
	assert_eq!(fixture.operations.inputs.lock().unwrap().len(), 1);
}
