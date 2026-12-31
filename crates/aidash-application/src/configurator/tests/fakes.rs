//! A Tenant with scripted engines around it.
use super::*;

type Change = Box<dyn FnOnce(&mut TenantState) + Send>;

/// One answer of an engine.
pub(super) struct Reply {
	/// What it streams before it answers.
	chunks: Vec<&'static str>,
	/// What becomes of the Tenant while it answers.
	meanwhile: Option<Change>,
	/// Its credential was renewed instead, and it wants to be asked again.
	is_renewed: bool,
	result: Result<ModelResponse>,
}

pub(super) fn fails(error: Error) -> Reply {
	Reply {
		chunks: Vec::new(),
		meanwhile: None,
		is_renewed: false,
		result: Err(error),
	}
}

pub(super) fn renewed() -> Reply {
	Reply {
		is_renewed: true,
		..fails(Error::Unauthorized)
	}
}

pub(super) fn says(text: &str) -> Reply {
	Reply {
		result: Ok(ModelResponse {
			text: text.into(),
			..ModelResponse::default()
		}),
		..fails(Error::Unauthorized)
	}
}

pub(super) fn uses(calls: impl IntoIterator<Item = (&'static str, Value)>) -> Reply {
	says("").using(calls)
}

impl Reply {
	pub(super) fn using(mut self, calls: impl IntoIterator<Item = (&'static str, Value)>) -> Self {
		let calls = calls.into_iter().enumerate();
		self.result.as_mut().unwrap().tool_calls = calls
			.map(|(index, (name, arguments))| ToolCall {
				id: format!("call-{index}"),
				name: name.into(),
				arguments,
			})
			.collect();
		self
	}

	pub(super) fn in_chunks(self, chunks: impl Into<Vec<&'static str>>) -> Self {
		Self {
			chunks: chunks.into(),
			..self
		}
	}

	pub(super) fn costing(mut self, nanocredits: i64) -> Self {
		self.result.as_mut().unwrap().reported = ReportedUsage {
			input_tokens: Some(10),
			output_tokens: Some(2),
			cost: Some(ProviderCost {
				nanocredits,
				upstream_nanocredits: None,
			}),
			..ReportedUsage::default()
		};
		self
	}

	pub(super) fn while_it_answers(
		self,
		change: impl FnOnce(&mut TenantState) + Send + 'static,
	) -> Self {
		Self {
			meanwhile: Some(Box::new(change)),
			..self
		}
	}
}

/// Gives the planned replies in their order and remembers what it was asked.
pub(super) struct Engine {
	repository: Arc<MemoryRepository>,
	tenant: TenantId,
	replies: Mutex<VecDeque<Reply>>,
	pub(super) asked: Mutex<Vec<ModelRequest>>,
	pub(super) calls: Mutex<Vec<EngineCall>>,
}

impl Engine {
	pub(super) fn plan(&self, replies: impl IntoIterator<Item = Reply>) {
		self.replies.lock().unwrap().extend(replies);
	}

	async fn reply(&self, outside: &mut OutsideTx, mut say: impl FnMut(&str) + Send) -> Reply {
		let mut reply = self
			.replies
			.lock()
			.unwrap()
			.pop_front()
			.expect("a planned reply");
		for chunk in &reply.chunks {
			say(chunk);
		}
		if let Some(change) = reply.meanwhile.take() {
			self.repository
				.transact_tenant(outside, self.tenant, |state, _| {
					change(state);
					Ok(())
				})
				.await
				.unwrap();
		}
		reply
	}
}

#[async_trait]
impl ConfiguratorModels for Arc<Engine> {
	async fn bind(
		&self,
		_: &mut OutsideTx,
		call: EngineCall,
		_: &ModelConfig,
	) -> Result<Arc<dyn ModelProvider>> {
		self.calls.lock().unwrap().push(call);
		Ok(self.clone())
	}
}

#[async_trait]
impl ModelProvider for Engine {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		_: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		unreachable!("a turn settles each attempt")
	}

	async fn infer_attempt(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut PlanRetry,
	) -> Result<ModelResponse> {
		self.asked.lock().unwrap().push(request.clone());
		let reply = self
			.reply(outside, |text| {
				progress.offer(InferenceProgress::Text { text: text.into() });
			})
			.await;
		if reply.is_renewed {
			return Err(retry.refreshed(request, std::time::Instant::now()));
		}
		reply.result
	}
}

/// Runs the same replies as an External Agent would: in a loop of its own.
#[async_trait]
impl ConfiguratorAgents for Arc<Engine> {
	async fn answer(
		&self,
		outside: &mut OutsideTx,
		call: EngineCall,
		prompt: AgentPrompt,
		tools: &dyn ConfiguratorTools,
		say: &(dyn Fn(String) + Send + Sync),
	) -> Result<ReportedUsage> {
		self.calls.lock().unwrap().push(call);
		self.asked.lock().unwrap().push(ModelRequest {
			instructions: format!("{}\n{}", prompt.instructions, prompt.prompt),
			..ModelRequest::default()
		});
		loop {
			let reply = self
				.reply(outside, |text| say(text.to_owned()))
				.await
				.result?;
			if reply.tool_calls.is_empty() {
				return Ok(reply.reported);
			}
			for call in reply.tool_calls {
				tools.call(outside, call.name, call.arguments).await?;
			}
		}
	}
}

/// A Registry of Plugins that all have the same files: a Skill and the server `docs`.
#[derive(Default)]
pub(super) struct Plugins {
	pub(super) rows: Mutex<BTreeMap<PluginId, TenantPlugin>>,
	/// Never answers when somebody fetches a package.
	pub(super) hangs: bool,
}

fn files() -> Vec<PluginFile> {
	let file = |path: &str, bytes: String| PluginFile {
		path: path.into(),
		bytes: bytes.into_bytes(),
	};
	vec![
		file(
			"plugin.json",
			json!({"$schema": PLUGIN_SCHEMA, "name": "demo", "version": "1.0.0"}).to_string(),
		),
		file(
			"mcp.json",
			json!({"$schema": MCP_SCHEMA, "mcpServers": {
				"docs": {"type": "streamable-http", "url": "https://docs.example.com/mcp"},
			}})
			.to_string(),
		),
		file(
			"skills/docs/SKILL.md",
			"---\nname: docs\ndescription: Search docs.\n---\n\nCall search.\n".into(),
		),
	]
}

#[async_trait]
impl PluginRepository for Plugins {
	async fn package(
		&self,
		_: &mut OutsideTx,
		_: TenantAccess,
		_: &PluginSource,
	) -> Result<Vec<PluginFile>> {
		if self.hangs {
			std::future::pending::<()>().await;
		}
		Ok(files())
	}
	async fn admit(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<()> {
		unreachable!("no Run works here")
	}
	async fn artifact(
		&self,
		_: &mut OutsideTx,
		_: WorkspaceId,
		_: Principal,
		_: ArtifactVersionRef,
	) -> Result<(Artifact, Vec<PluginFile>)> {
		unreachable!("nobody here can read an Artifact")
	}
	async fn insert(
		&self,
		_: &mut OutsideTx,
		_: TenantAccess,
		plugin: &TenantPlugin,
		_: &[PluginFile],
	) -> Result<TenantPlugin> {
		self.rows.lock().unwrap().insert(plugin.id, plugin.clone());
		Ok(plugin.clone())
	}
	async fn get(&self, _: Caller, id: PluginId) -> Result<TenantPlugin> {
		let row = self.rows.lock().unwrap().get(&id).cloned();
		row.ok_or_else(|| Error::NotFound("Plugin".into()))
	}
	async fn list(&self, _: Caller) -> Result<Vec<TenantPlugin>> {
		Ok(self.rows.lock().unwrap().values().cloned().collect())
	}
	async fn pinned_files(
		&self,
		_: &mut OutsideTx,
		_: Caller,
		_: &TenantPlugin,
	) -> Result<Vec<PluginFile>> {
		Ok(files())
	}
	async fn record_check(
		&self,
		_: TenantAccess,
		plugin: &TenantPlugin,
		_: &CheckReport,
	) -> Result<()> {
		self.rows.lock().unwrap().insert(plugin.id, plugin.clone());
		Ok(())
	}
	async fn settings(&self, _: TenantAccess, plugin: &TenantPlugin) -> Result<()> {
		self.rows.lock().unwrap().insert(plugin.id, plugin.clone());
		Ok(())
	}
	async fn data(&self, _: Principal, _: DataKey<'_>) -> Result<StoredData> {
		unreachable!("only a Run has data")
	}
	async fn compare_and_save(&self, _: Principal, _: i64, _: &PluginData) -> Result<()> {
		unreachable!("only a Run has data")
	}
}

pub(super) struct Trials;

#[async_trait]
impl PluginTrialHost for Trials {
	async fn isolate(
		&self,
		_: &mut OutsideTx,
		_: Caller,
		_: SessionScope,
		_: &AgentPluginRef,
		_: &[PluginFile],
		_: &[TrialCall],
	) -> Result<Arc<dyn PluginSessions>> {
		let sessions = FakeSessions::default();
		sessions.script("docs", Listed::Tools(vec![listed_tool("search")]));
		Ok(Arc::new(sessions))
	}
}

/// Every Script here adds `a` and `b`, whatever its code says.
#[derive(Default)]
pub(super) struct Scripts(pub(super) Mutex<Vec<ScriptVersion>>);

#[async_trait]
impl ScriptRepository for Scripts {
	async fn save(&self, _: TenantAccess, version: &ScriptVersion) -> Result<()> {
		self.0.lock().unwrap().push(version.clone());
		Ok(())
	}
	async fn list(&self, _: TenantAccess) -> Result<Vec<ScriptVersion>> {
		Ok(self.0.lock().unwrap().clone())
	}
	async fn version(&self, _: &ScriptCall) -> Result<(TenantId, ScriptVersion)> {
		unreachable!("nobody calls a Script here")
	}
	async fn reserve(&self, _: &ScriptCall, _: &str) -> Result<ScriptAdmission> {
		unreachable!("nobody calls a Script here")
	}
	async fn settle(&self, _: &ScriptCall, _: Uuid, _: ScriptOutcome) -> Result<ScriptOutcome> {
		unreachable!("nobody calls a Script here")
	}
}

#[async_trait]
impl ScriptRunner for Scripts {
	async fn example(
		&self,
		_: &mut OutsideTx,
		operation_id: Uuid,
		_: &ScriptVersion,
		input: &Value,
	) -> Result<ScriptReceipt> {
		let sum = input["a"].as_i64().unwrap() + input["b"].as_i64().unwrap();
		Ok(ScriptReceipt {
			operation_id,
			status: ScriptStatus::Completed,
			ok: true,
			output: Some(json!({"sum": sum})),
			error: None,
			image_digest: Some(format!("sha256:{}", "a".repeat(64))),
			termination_confirmed: true,
		})
	}
	async fn start_or_poll(
		&self,
		_: &mut OutsideTx,
		_: &ScriptRun<'_>,
	) -> std::result::Result<ScriptReceipt, ScriptFailure> {
		unreachable!("nobody calls a Script here")
	}
	async fn stop(&self, _: &mut OutsideTx, _: &ScriptRun<'_>) -> Result<ScriptReceipt> {
		unreachable!("nobody calls a Script here")
	}
}

#[derive(Default)]
pub(super) struct Events(Mutex<Vec<ConfiguratorEvent>>);

impl Events {
	pub(super) fn take(&self) -> Vec<ConfiguratorEvent> {
		std::mem::take(&mut self.0.lock().unwrap())
	}
}

impl ConfiguratorProgressSink for Events {
	fn offer(&self, event: ConfiguratorEvent) {
		self.0.lock().unwrap().push(event);
	}
}

pub(super) struct World {
	pub(super) repository: Arc<MemoryRepository>,
	pub(super) tenant: TenantId,
	pub(super) owner: IdentityId,
	pub(super) engine: Arc<Engine>,
	pub(super) runs_agents: bool,
	pub(super) system: Option<SystemModel>,
	pub(super) plugins: Plugins,
	pub(super) scripts: Scripts,
	pub(super) events: Events,
}

/// A Tenant of `kind` with nothing in its Registry.
pub(super) fn bare(kind: TenantKind) -> TenantState {
	let owner = Uuid::new_v4().into();
	TenantState::new(tenant(Uuid::new_v4().into(), kind, owner, Utc::now()))
}

/// A Shared Tenant whose one Model asks for no key.
pub(super) fn shared() -> TenantState {
	let mut state = bare(TenantKind::Shared);
	let (owner, now) = (state.tenant.owner_identity_id, Utc::now());
	state
		.register_model(owner, "Local".into(), keyless_model(), None, now)
		.unwrap();
	state
}

/// Add an active Connection and a Model whose calls it pays. Takes the place of all others.
pub(super) fn paid(mut state: TenantState) -> TenantState {
	let (owner, now) = (state.tenant.owner_identity_id, Utc::now());
	let (connection_id, _) = state
		.draft_connection(
			owner,
			serde_json::from_value(json!({"name": "Router", "provider": "openrouter"})).unwrap(),
			now,
		)
		.unwrap();
	state.connect(owner, connection_id, None, now).unwrap();
	state.registry.models.clear();
	let draft = ModelDraft {
		slug: "example/model".into(),
		label: "Paid".into(),
		source: ModelSource::Connection { connection_id },
	};
	state.save_model(owner, &draft, now).unwrap();
	state
}

pub(super) fn add_member(state: &mut TenantState, role: TenantRole) -> IdentityId {
	let person = IdentityId::from(Uuid::new_v4());
	let member = TenantMembership {
		tenant_id: state.tenant.id,
		identity_id: person,
		role,
		joined_at: Utc::now(),
	};
	state.members.insert(person, member);
	person
}

impl World {
	pub(super) fn of(state: TenantState) -> Self {
		let (tenant, owner) = (state.tenant.id, state.tenant.owner_identity_id);
		let repository = Arc::new(MemoryRepository::of_tenant(state));
		repository.set_time(Utc::now());
		Self {
			engine: Arc::new(Engine {
				repository: repository.clone(),
				tenant,
				replies: Mutex::default(),
				asked: Mutex::default(),
				calls: Mutex::default(),
			}),
			repository,
			tenant,
			owner,
			runs_agents: false,
			system: None,
			plugins: Plugins::default(),
			scripts: Scripts::default(),
			events: Events::default(),
		}
	}

	pub(super) fn configurator(&self) -> Configurator<'_, MemoryRepository> {
		Configurator {
			repository: &self.repository,
			models: &self.engine,
			agents: self
				.runs_agents
				.then_some(&self.engine as &dyn ConfiguratorAgents),
			system: self.system.clone(),
			plugins: &self.plugins,
			trials: &Trials,
			scripts: &self.scripts,
			runner: &self.scripts,
		}
	}

	pub(super) fn tenant(&self) -> TenantState {
		self.repository.tenant(self.tenant).unwrap()
	}

	pub(super) async fn open(&self, outside: &mut OutsideTx) -> Uuid {
		self.configurator()
			.open(outside, self.tenant, self.owner, NewSession::default())
			.await
			.unwrap()
			.session
			.id
	}

	pub(super) async fn say(
		&self,
		outside: &mut OutsideTx,
		session: Uuid,
		prompt: &str,
	) -> Result<ConfiguratorMessage> {
		let prompt = NewPrompt {
			prompt: prompt.into(),
			selected_engine: None,
		};
		self.configurator()
			.say(
				outside,
				self.tenant,
				self.owner,
				session,
				prompt,
				&self.events,
			)
			.await
	}

	/// The answer to one prompt in a session of its own.
	pub(super) async fn turn(
		&self,
		outside: &mut OutsideTx,
		prompt: &str,
		replies: impl IntoIterator<Item = Reply>,
	) -> ConfiguratorMessage {
		let session = self.open(outside).await;
		self.engine.plan(replies);
		self.say(outside, session, prompt).await.unwrap()
	}

	/// What becomes of one tool call.
	pub(super) async fn tool(
		&self,
		outside: &mut OutsideTx,
		name: &'static str,
		arguments: Value,
	) -> ConfiguratorMessage {
		let replies = [uses([(name, arguments)]), says("Done.")];
		let answer = self.turn(outside, "Set this up", replies).await;
		assert_eq!(answer.tool_calls.len(), 1);
		answer
	}
}
