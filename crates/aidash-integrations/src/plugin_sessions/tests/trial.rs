//! Exercise the Workspace use case through a streamable HTTP server and a
//! recording Execution Pod transport. The Pod never runs in this process.
use super::*;
use crate::{
	marketplace::Sources,
	plugin_trial::{IsolatedPluginTrialHost, Isolation},
};
use aidash_application::{
	OutsideTx,
	coordination::WorkspaceState,
	plugins::{self, Caller, DataKey, Needs, PluginRepository, StoredData},
	ports::tools::{StdioPluginHost, StdioStart, TrialPlace},
	test_support,
};
use aidash_domain::{
	Artifact, ArtifactVersionRef, ExecutionGeneration, PluginData, PluginSource, RunAuthority,
	TenantPlugin,
	agent_plugin::{
		self, AgentPluginRef, CheckReport, Component, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile,
		check::{Problem, Required, TrialCall},
	},
	artifact::ArtifactFile,
	identity::Principal,
	ids::PluginId,
	tenant::TenantAccess,
	workspace::Access,
};
use chrono::Utc;

struct Published {
	artifact: Artifact,
	files: Vec<PluginFile>,
}

impl Published {
	fn new(workspace_id: WorkspaceId, remote: &RemoteServer) -> Self {
		let manifest = json!({"$schema":PLUGIN_SCHEMA, "name":"sample"});
		let mcp = json!({"$schema":MCP_SCHEMA,"mcpServers":{
			"docs":{"type":"streamable-http","url":remote.url.as_str()},
			"local":{"type":"stdio","command":"python3","args":["server.py"]},
		}});
		let files = [
			("plugin.json", manifest.to_string()),
			("mcp.json", mcp.to_string()),
			("server.py", "print('ready')".into()),
			(
				"skills/docs/SKILL.md",
				"---\nname: docs\ndescription: Find examples.\n---\n\nCall alpha.\n".into(),
			),
			("skills/broken/SKILL.md", "missing front matter".into()),
		]
		.into_iter()
		.map(|(path, content)| PluginFile {
			path: path.into(),
			bytes: content.into_bytes(),
		})
		.collect::<Vec<_>>();
		Self {
			artifact: Artifact {
				id: Uuid::new_v4().into(),
				workspace_id,
				task_id: Uuid::new_v4().into(),
				name: "example".into(),
				version: 4,
				sha256: agent_plugin::tree_digest(&files),
				size_bytes: files.iter().map(|file| file.bytes.len() as i64).sum(),
				storage_key: "example/4".into(),
				media_type: "application/zip".into(),
				author_run_id: Uuid::new_v4().into(),
				author_generation: ExecutionGeneration::FIRST.next().unwrap(),
				input_version: None,
				completed_range: None,
				files_manifest: Some(
					files
						.iter()
						.map(|f| ArtifactFile {
							path: f.path.clone(),
							sha256: aidash_domain::digest::raw_hex_sha256(&f.bytes),
							size_bytes: f.bytes.len() as i64,
						})
						.collect(),
				),
				created_at: Utc::now(),
			},
			files,
		}
	}
}

struct Store {
	state: WorkspaceState,
	published: Arc<Published>,
	pin: Mutex<Option<TenantPlugin>>,
}

#[async_trait]
impl PluginRepository for Store {
	async fn package(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		source: &PluginSource,
	) -> Result<Vec<PluginFile>> {
		Sources { marketplace: None }
			.package(outside, by, source)
			.await
	}
	async fn admit(&self, _: &mut OutsideTx, run: RunAuthority) -> Result<()> {
		self.state.reader(run, Utc::now())?;
		Ok(())
	}
	async fn artifact(
		&self,
		_: &mut OutsideTx,
		workspace: WorkspaceId,
		_: Principal,
		_: ArtifactVersionRef,
	) -> Result<(Artifact, Vec<PluginFile>)> {
		assert_eq!(workspace, self.published.artifact.workspace_id);
		Ok((
			self.published.artifact.clone(),
			self.published.files.clone(),
		))
	}
	async fn insert(
		&self,
		_: &mut OutsideTx,
		_: TenantAccess,
		plugin: &TenantPlugin,
		files: &[PluginFile],
	) -> Result<TenantPlugin> {
		assert_eq!(files, self.published.files);
		*self.pin.lock().unwrap() = Some(plugin.clone());
		Ok(plugin.clone())
	}
	async fn get(&self, _: Caller, _: PluginId) -> Result<TenantPlugin> {
		Ok(self.pin.lock().unwrap().clone().unwrap())
	}
	async fn list(&self, _: Caller) -> Result<Vec<TenantPlugin>> {
		Ok(self.pin.lock().unwrap().iter().cloned().collect())
	}
	async fn pinned_files(
		&self,
		_: &mut OutsideTx,
		_: Caller,
		_: &TenantPlugin,
	) -> Result<Vec<PluginFile>> {
		Ok(self.published.files.clone())
	}
	async fn record_check(
		&self,
		_: TenantAccess,
		_: &TenantPlugin,
		report: &CheckReport,
	) -> Result<()> {
		self.pin.lock().unwrap().as_mut().unwrap().last_check = Some(report.clone());
		Ok(())
	}
	async fn settings(&self, _: TenantAccess, _: &TenantPlugin) -> Result<()> {
		panic!("a trial cannot enable the package")
	}
	async fn data(&self, _: Principal, _: DataKey<'_>) -> Result<StoredData> {
		panic!("a trial cannot read persistent data")
	}
	async fn compare_and_save(&self, _: Principal, _: i64, _: &PluginData) -> Result<()> {
		panic!("a trial cannot publish persistent data")
	}
}

struct Environment {
	tenant: Mutex<TenantId>,
	places: Mutex<Vec<TrialPlace>>,
	discarded: Mutex<Vec<Uuid>>,
	methods: Arc<Mutex<Vec<String>>>,
}
struct Pod {
	scope: SessionScope,
	methods: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TrialEnvironment for Environment {
	async fn isolate(
		&self,
		_: &mut OutsideTx,
		_: Caller,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		_: &[TrialCall],
	) -> Result<Isolation> {
		let SessionScope::Trial { place, .. } = scope else {
			panic!("a trial has a scope of its own")
		};
		self.places.lock().unwrap().push(place);
		assert_eq!(agent_plugin::tree_digest(files), package.digest);
		Ok(Isolation {
			tenant_id: *self.tenant.lock().unwrap(),
			host: Arc::new(Pod {
				scope,
				methods: self.methods.clone(),
			}),
		})
	}
	async fn connection(
		&self,
		_: &mut OutsideTx,
		_: SessionScope,
		_: &PluginServer,
		_: &RemoteServer,
	) -> Result<Option<CallSecret>> {
		Ok(None)
	}
	async fn admit_call(
		&self,
		_: &mut OutsideTx,
		_: SessionScope,
		_: &PluginServer,
		_: &RemoteServer,
		_: Option<&CallSecret>,
		call: StdioInvocation<'_>,
	) -> Result<()> {
		assert_eq!(call.schema_digest, digest(&alpha()));
		if call.tool == "alpha" && call.arguments == &json!({"q":"intro"}) {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		}
	}
	async fn discard(&self, _: &mut OutsideTx, scope: SessionScope) -> Result<()> {
		self.discarded.lock().unwrap().push(scope.id());
		Ok(())
	}
}

#[async_trait]
impl StdioPluginHost for Pod {
	async fn admit(
		&self,
		_: &mut OutsideTx,
		scope: SessionScope,
		_: &PluginServer,
		call: Option<StdioInvocation<'_>>,
	) -> Result<()> {
		assert_eq!(scope, self.scope);
		if let Some(call) = call {
			assert_eq!(call.tool, "echo");
			assert_eq!(call.arguments["text"], "test");
		}
		Ok(())
	}
	async fn start(&self, _: &mut OutsideTx, start: &StdioStart) -> Result<()> {
		assert_eq!(start.scope, self.scope);
		assert!(
			start
				.launch
				.plugin_data
				.contains(&self.scope.id().to_string())
		);
		Ok(())
	}
	async fn exchange(
		&self,
		_: &mut OutsideTx,
		scope: SessionScope,
		_: Uuid,
		message: Value,
		_: u32,
	) -> Result<Value> {
		assert_eq!(scope, self.scope);
		let method = message["method"].as_str().unwrap();
		self.methods.lock().unwrap().push(method.into());
		let result = match method {
			"initialize" => json!({"protocolVersion":"2025-06-18"}),
			"notifications/initialized" => return Ok(Value::Null),
			"tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
			"tools/call" => {
				json!({"content":[{"type":"text","text":message["params"]["arguments"]["text"]}]})
			}
			other => panic!("unexpected request {other}"),
		};
		Ok(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
	}
	async fn stop(&self, _: &mut OutsideTx, scope: SessionScope, _: Uuid) -> Result<()> {
		assert_eq!(scope, self.scope);
		self.methods.lock().unwrap().push("stop".into());
		Ok(())
	}
}

#[tokio::test]
async fn artifact_trial_checks_required_skills_and_exact_calls_then_discards_both_sessions() {
	let fixture = Fixture::start().await;
	let (state, runs) = test_support::participants(1, Utc::now());
	let (tenant, workspace) = (&state.tenant, &state.workspace);
	let by = TenantAccess::read(tenant, Some(&tenant.owner_membership())).unwrap();
	let from = Some(Access::read(workspace, by, None).unwrap());
	let published = Arc::new(Published::new(workspace.id, &fixture.config));
	let source = |version| PluginSource::Artifact {
		artifact_id: published.artifact.id,
		version,
	};
	let store = Store {
		state: state.clone(),
		published: published.clone(),
		pin: Mutex::default(),
	};
	let environment = Arc::new(Environment {
		tenant: Mutex::new(tenant.id),
		places: Mutex::default(),
		discarded: Mutex::default(),
		methods: Arc::default(),
	});
	let host = IsolatedPluginTrialHost {
		origins: fixture.sessions.origins.clone(),
		clients: fixture.sessions.clients.clone(),
		environment: environment.clone(),
	};
	OutsideTx::test_root(async |outside| {
		assert!(matches!(
			plugins::pin(outside, &store, by, source(5), from).await,
			Err(Error::Conflict(_))
		));
		let pin = plugins::pin(outside, &store, by, source(4), from)
			.await
			.unwrap();
		let mut required = Required::everything(
			&agent_plugin::load(&published.files).unwrap(),
			vec![
				TrialCall {
					server: "docs".to_owned().try_into().unwrap(),
					tool: "alpha".into(),
					arguments: json!({"q":"changed"}),
				},
				TrialCall {
					server: "local".to_owned().try_into().unwrap(),
					tool: "echo".into(),
					arguments: json!({"text":"test"}),
				},
			],
		);
		let failed = plugins::test(
			outside,
			&store,
			&host,
			by,
			pin.id,
			Needs::Exactly(required.clone()),
		)
		.await
		.unwrap();
		let broken = Component::Skill("broken".into());
		assert!(
			failed
				.problems
				.iter()
				.any(|p| matches!(p, Problem::Skipped { component, .. } if component == &broken))
		);
		assert!(
			failed
				.problems
				.iter()
				.any(|p| matches!(p, Problem::CallFailed { tool, .. } if tool == "alpha"))
		);
		assert_eq!(fixture.fake.count("tools/call"), 0);

		required.components.remove(&broken);
		required.calls[0].arguments = json!({"q":"intro"});
		let passed = plugins::test(
			outside,
			&store,
			&host,
			by,
			pin.id,
			Needs::Exactly(required.clone()),
		)
		.await
		.unwrap();
		assert!(passed.passed(), "{passed:?}");
		let stored = store.pin.lock().unwrap().clone().unwrap();
		assert_eq!(stored.last_check, Some(passed));
		assert!(!stored.enabled);

		// A Run tests the same Artifact in its Workspace, and the Registry learns nothing.
		let checked = plugins::check_artifact(
			outside,
			&store,
			&host,
			runs[0],
			published.artifact.reference(),
			required.calls.clone(),
		)
		.await
		.unwrap();
		assert_eq!(
			checked.problems.len(),
			1,
			"only the broken Skill: {checked:?}"
		);
		assert_eq!(*store.pin.lock().unwrap(), Some(stored));

		// Another Tenant's Connections never serve this trial.
		*environment.tenant.lock().unwrap() = Uuid::new_v4().into();
		assert!(matches!(
			plugins::test(outside, &store, &host, by, pin.id, Needs::Exactly(required)).await,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
	})
	.await;
	assert_eq!(fixture.fake.count("initialize"), 3);
	assert_eq!(fixture.fake.count("tools/call"), 2);
	assert_eq!(
		fixture.fake.call_params()[0]["arguments"],
		json!({"q":"intro"})
	);
	assert_eq!(fixture.fake.deleted(), ["s1", "s2", "s3"]);
	let discarded = environment.discarded.lock().unwrap();
	assert_eq!(discarded.iter().collect::<HashSet<_>>().len(), 4);
	let in_tenant = TrialPlace::Tenant(tenant.id);
	assert_eq!(
		*environment.places.lock().unwrap(),
		[
			in_tenant,
			in_tenant,
			TrialPlace::Workspace(workspace.id),
			in_tenant
		]
	);
	assert_eq!(
		*environment.methods.lock().unwrap(),
		[
			"initialize",
			"notifications/initialized",
			"tools/list",
			"tools/call",
			"stop"
		]
		.repeat(3)
	);
}
