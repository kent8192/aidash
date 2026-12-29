use super::*;
use crate::{
	plugin_stdio::StdioSessions,
	plugin_tools::test_support::{FakeSessions, Listed, listed_tool},
	ports::tools::{StdioInvocation, StdioPluginHost, StdioStart},
};
use aidash_domain::{
	Artifact, ExecutionGeneration, Workspace, WorkspaceKind,
	agent_plugin::{Component, MCP_SCHEMA, PLUGIN_SCHEMA, check::Problem, require_enabled},
	artifact::ArtifactFile,
	digest::raw_hex_sha256,
	workspace::WorkspaceSlug,
};
use serde_json::{Value, json};
use std::sync::Mutex;

#[derive(Default)]
struct Store {
	files: Vec<PluginFile>,
	artifact: Option<Artifact>,
	plugin: Mutex<Option<WorkspacePlugin>>,
	saved: Mutex<Option<PluginData>>,
	races: Option<tokio::sync::Barrier>,
}

#[async_trait]
impl PluginRepository for Store {
	async fn package(
		&self,
		_: &mut OutsideTx,
		_: WorkspaceId,
		_: Actor<'_>,
		_: &PluginSource,
	) -> Result<Package> {
		Ok(Package {
			files: self.files.clone(),
			artifact: self.artifact.clone(),
		})
	}
	async fn insert(
		&self,
		_: &mut OutsideTx,
		_: Actor<'_>,
		plugin: &WorkspacePlugin,
		_: &[PluginFile],
	) -> Result<WorkspacePlugin> {
		*self.plugin.lock().unwrap() = Some(plugin.clone());
		Ok(plugin.clone())
	}
	async fn get(&self, _: WorkspaceId, _: Actor<'_>, _: PluginId) -> Result<WorkspacePlugin> {
		self.plugin
			.lock()
			.unwrap()
			.clone()
			.ok_or_else(|| Error::NotFound("plugin".into()))
	}
	async fn list(&self, _: WorkspaceId, _: Actor<'_>) -> Result<Vec<WorkspacePlugin>> {
		Ok(self.plugin.lock().unwrap().iter().cloned().collect())
	}
	async fn pinned_files(
		&self,
		_: &mut OutsideTx,
		_: Actor<'_>,
		_: &WorkspacePlugin,
	) -> Result<Vec<PluginFile>> {
		Ok(self.files.clone())
	}
	async fn record_check(
		&self,
		_: Actor<'_>,
		_: &WorkspacePlugin,
		report: &CheckReport,
	) -> Result<()> {
		self.plugin.lock().unwrap().as_mut().unwrap().last_check = Some(report.clone());
		Ok(())
	}
	async fn settings(&self, _: Access, plugin: &WorkspacePlugin) -> Result<()> {
		*self.plugin.lock().unwrap() = Some(plugin.clone());
		Ok(())
	}
	async fn data(&self, _: Actor<'_>, _: &WorkspacePlugin, _: &str) -> Result<Option<PluginData>> {
		Ok(self.saved.lock().unwrap().clone())
	}
	async fn compare_and_save(&self, _: Actor<'_>, expected: i64, data: &PluginData) -> Result<()> {
		if let Some(barrier) = &self.races {
			barrier.wait().await;
		}
		let mut current = self.saved.lock().unwrap();
		if current.as_ref().map_or(0, |entry| entry.version) != expected {
			return Err(Error::Conflict("Plugin data changed".into()));
		}
		*current = Some(data.clone());
		Ok(())
	}
}

fn package(workspace_id: WorkspaceId) -> Store {
	let files = vec![
		PluginFile {
			path: "plugin.json".into(),
			bytes: json!({"$schema":PLUGIN_SCHEMA,"name":"demo","version":"1.0.0"})
				.to_string()
				.into_bytes(),
		},
		PluginFile {
			path: "mcp.json".into(),
			bytes: json!({"$schema":MCP_SCHEMA,"mcpServers":{
				"docs":{"type":"streamable-http","url":"https://docs.example.com/mcp"},
				"local":{"type":"stdio","command":"python3","args":["server.py"]},
			}})
			.to_string()
			.into_bytes(),
		},
		PluginFile {
			path: "server.py".into(),
			bytes: b"print('hello')".to_vec(),
		},
		PluginFile {
			path: "skills/docs/SKILL.md".into(),
			bytes: b"---\nname: docs\ndescription: Search docs.\n---\n\nCall search.\n".to_vec(),
		},
		PluginFile {
			path: "skills/broken/SKILL.md".into(),
			bytes: b"no frontmatter".to_vec(),
		},
	];
	let artifact = Artifact {
		id: Uuid::new_v4().into(),
		workspace_id,
		task_id: Uuid::new_v4().into(),
		name: "demo".into(),
		version: 4,
		sha256: agent_plugin::tree_digest(&files),
		size_bytes: files.iter().map(|f| f.bytes.len() as i64).sum(),
		storage_key: "demo/4".into(),
		media_type: "application/zip".into(),
		author_run_id: Uuid::new_v4().into(),
		author_generation: ExecutionGeneration::FIRST,
		input_version: None,
		completed_range: None,
		files_manifest: Some(
			files
				.iter()
				.map(|f| ArtifactFile {
					path: f.path.clone(),
					sha256: raw_hex_sha256(&f.bytes),
					size_bytes: f.bytes.len() as i64,
				})
				.collect(),
		),
		created_at: DateTime::UNIX_EPOCH,
	};
	Store {
		files,
		artifact: Some(artifact),
		..Store::default()
	}
}

fn access() -> Access {
	let workspace = Workspace::new(
		Uuid::new_v4().into(),
		WorkspaceKind::Personal,
		Uuid::new_v4().into(),
		WorkspaceSlug::parse("one").unwrap(),
		"One",
		Utc::now(),
	)
	.unwrap();
	Access::read(&workspace, Some(&workspace.owner_membership())).unwrap()
}

type Exchanges = Arc<Mutex<Vec<(Uuid, String)>>>;
#[derive(Default)]
struct Host {
	exchanges: Exchanges,
	sessions: Mutex<Vec<Arc<FakeSessions>>>,
}
struct Pod(Exchanges);

#[async_trait]
impl StdioPluginHost for Pod {
	async fn admit(
		&self,
		_: &mut OutsideTx,
		scope: SessionScope,
		_: &PluginServer,
		call: Option<StdioInvocation<'_>>,
	) -> Result<()> {
		assert!(matches!(scope, SessionScope::Trial { .. }));
		if let Some(call) = call {
			assert_eq!(call.tool, "echo");
			assert_eq!(call.arguments["text"], "hello");
		}
		Ok(())
	}
	async fn start(&self, _: &mut OutsideTx, start: &StdioStart) -> Result<()> {
		assert!(
			start
				.launch
				.plugin_root
				.contains(&start.scope.id().to_string())
		);
		Ok(())
	}
	async fn exchange(
		&self,
		_: &mut OutsideTx,
		scope: SessionScope,
		_: Uuid,
		request: Value,
		_: u32,
	) -> Result<Value> {
		let method = request["method"].as_str().unwrap();
		self.0.lock().unwrap().push((scope.id(), method.to_owned()));
		let result = match method {
			"initialize" => json!({"protocolVersion":"2025-06-18"}),
			"notifications/initialized" => return Ok(Value::Null),
			"tools/list" => {
				json!({"tools":[{"name":"echo","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]})
			}
			"tools/call" => {
				json!({"content":[{"type":"text","text":request["params"]["arguments"]["text"]}]})
			}
			other => panic!("unexpected method {other}"),
		};
		Ok(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
	}
	async fn stop(&self, _: &mut OutsideTx, scope: SessionScope, _: Uuid) -> Result<()> {
		self.0.lock().unwrap().push((scope.id(), "stop".into()));
		Ok(())
	}
}

#[async_trait]
impl PluginTrialHost for Host {
	async fn isolate(
		&self,
		_: &mut OutsideTx,
		_: Actor<'_>,
		scope: SessionScope,
		plugin: &WorkspacePlugin,
		files: &[PluginFile],
	) -> Result<Arc<dyn PluginSessions>> {
		assert_eq!(scope.workspace_id(), plugin.workspace_id);
		assert_eq!(agent_plugin::tree_digest(files), plugin.package.digest);
		let stdio = Arc::new(StdioSessions::bind(
			scope,
			Arc::new(Pod(self.exchanges.clone())),
		));
		let remote = Arc::new(FakeSessions::default().with_stdio(stdio));
		remote.script("docs", Listed::Tools(vec![listed_tool("search")]));
		self.sessions.lock().unwrap().push(remote.clone());
		Ok(remote)
	}
}

#[tokio::test]
async fn pinned_artifact_trial_calls_both_transports_and_never_enables_the_plugin() {
	let person = access();
	let by = Actor::Person(person);
	let workspace = person.workspace_id();
	let repo = package(workspace);
	let host = Host::default();
	let artifact_id = repo.artifact.as_ref().unwrap().id;
	OutsideTx::test_root(async |outside| {
		let wrong = PluginSource::Artifact {
			artifact_id,
			version: 5,
		};
		assert!(matches!(
			pin(outside, &repo, workspace, by, wrong).await,
			Err(Error::Conflict(_))
		));
		let source = PluginSource::Artifact {
			artifact_id,
			version: 4,
		};
		let plugin = pin(outside, &repo, workspace, by, source).await.unwrap();
		let loaded = agent_plugin::load(&repo.files).unwrap();
		let mut required = Required::everything(
			&loaded,
			vec![
				TrialCall {
					server: "docs".to_owned().try_into().unwrap(),
					tool: "search".into(),
					arguments: json!({"q":"intro"}),
				},
				TrialCall {
					server: "local".to_owned().try_into().unwrap(),
					tool: "echo".into(),
					arguments: json!({"text":"hello"}),
				},
			],
		);
		let report = test(outside, &repo, &host, workspace, by, plugin.id, &required)
			.await
			.unwrap();
		let broken = Component::Skill("broken".into());
		assert!(
			matches!(&report.problems[..],[Problem::Skipped{component,..}] if component==&broken),
			"{report:?}"
		);
		assert!(required.components.remove(&broken));
		let report = test(outside, &repo, &host, workspace, by, plugin.id, &required)
			.await
			.unwrap();
		assert!(report.passed(), "{report:?}");
		let saved = repo.list(workspace, by).await.unwrap();
		assert_eq!(saved[0].last_check.as_ref(), Some(&report));
		assert!(require_enabled(&saved, workspace, &plugin.package).is_err());
		save_and_enable(&repo, person, plugin.id, false)
			.await
			.unwrap();
		assert!(
			require_enabled(
				&repo.list(workspace, by).await.unwrap(),
				workspace,
				&plugin.package
			)
			.is_ok()
		);
	})
	.await;
	let sessions = host.sessions.lock().unwrap();
	assert_eq!(sessions.len(), 2);
	let exchanges = host.exchanges.lock().unwrap();
	for session in sessions.iter() {
		let calls = session.calls();
		assert_eq!(calls.len(), 1);
		let run = calls[0].run;
		assert_eq!(session.closed(), [run]);
		assert_eq!(calls[0].arguments, json!({"q":"intro"}));
		let methods: Vec<_> = exchanges
			.iter()
			.filter(|(id, _)| *id == run)
			.map(|(_, m)| m.as_str())
			.collect();
		assert_eq!(
			methods,
			[
				"initialize",
				"notifications/initialized",
				"tools/list",
				"tools/call",
				"stop"
			]
		);
	}
	assert_ne!(sessions[0].closed(), sessions[1].closed());
}

#[tokio::test]
async fn private_plugin_data_needs_opt_in_and_a_current_version() {
	let person = access();
	let workspace = person.workspace_id();
	let by = Actor::Person(person);
	let repo = package(workspace);
	let source = PluginSource::Artifact {
		artifact_id: repo.artifact.as_ref().unwrap().id,
		version: 4,
	};
	let plugin = OutsideTx::test_root(async |outside| {
		pin(outside, &repo, workspace, by, source.clone()).await
	})
	.await
	.unwrap();
	let key = DataKey {
		workspace_id: workspace,
		agent_id: "alpha",
		plugin_id: plugin.id,
	};
	save_and_enable(&repo, person, plugin.id, false)
		.await
		.unwrap();
	let files = [PluginFile {
		path: "entry".into(),
		bytes: b"first".to_vec(),
	}];
	assert!(save_data(&repo, by, key, 0, &files).await.is_err());
	save_and_enable(&repo, person, plugin.id, true)
		.await
		.unwrap();
	assert_eq!(load_data(&repo, by, key).await.unwrap().version, 0);
	assert_eq!(save_data(&repo, by, key, 0, &files).await.unwrap(), 1);
	assert!(matches!(
		save_data(&repo, by, key, 0, &[]).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(load_data(&repo, by, key).await.unwrap().files, files);
	assert!(
		load_data(
			&repo,
			by,
			DataKey {
				agent_id: "beta",
				..key
			}
		)
		.await
		.is_err()
	);
	assert!(
		load_data(&repo, Actor::Person(access()), key)
			.await
			.is_err()
	);
	disable(&repo, person, plugin.id).await.unwrap();
	assert!(load_data(&repo, by, key).await.is_err());
}

#[tokio::test]
async fn two_runs_cannot_commit_over_the_same_snapshot() {
	use aidash_domain::{RunKind, RunPhase, TaskRun};
	let person = access();
	let workspace = person.workspace_id();
	let start = || TaskRun {
		id: Uuid::new_v4().into(),
		workspace_id: workspace,
		task_id: Uuid::new_v4().into(),
		role_kind: RunKind::Participant,
		agent_id: "alpha".into(),
		agent_version: "1.0.0".into(),
		is_task_local_specialist: false,
		phase: RunPhase::Running,
		execution_generation: ExecutionGeneration::FIRST,
		lease_holder_worker_id: Some("worker".into()),
		lease_expires_at: Some(Utc::now() + chrono::Duration::minutes(5)),
		last_progress_at: Utc::now(),
		stall_warned_at: None,
		scratch_checkpoint_id: None,
		scratch_gap_detected: false,
	};
	let mut repo = package(workspace);
	repo.races = Some(tokio::sync::Barrier::new(2));
	let source = PluginSource::Artifact {
		artifact_id: repo.artifact.as_ref().unwrap().id,
		version: 4,
	};
	let plugin = OutsideTx::test_root(async |outside| {
		pin(
			outside,
			&repo,
			workspace,
			Actor::Person(person),
			source.clone(),
		)
		.await
	})
	.await
	.unwrap();
	save_and_enable(&repo, person, plugin.id, true)
		.await
		.unwrap();
	let key = DataKey {
		workspace_id: workspace,
		agent_id: "alpha",
		plugin_id: plugin.id,
	};
	let mut a = start();
	let b = start();
	let (first, second) = (a.authority(), b.authority());
	let from_a = [PluginFile {
		path: "entry".into(),
		bytes: b"one".to_vec(),
	}];
	let from_b = [PluginFile {
		path: "entry".into(),
		bytes: b"two".to_vec(),
	}];
	let (left, right) = tokio::join!(
		save_data(&repo, Actor::Run(&a, &first), key, 0, &from_a),
		save_data(&repo, Actor::Run(&b, &second), key, 0, &from_b),
	);
	let winner = match (left, right) {
		(Ok(1), Err(Error::Conflict(_))) => from_a,
		(Err(Error::Conflict(_)), Ok(1)) => from_b,
		result => panic!("conflicting saves did not choose exactly one winner: {result:?}"),
	};
	a.execution_generation = a.execution_generation.next().unwrap();
	assert!(load_data(&repo, Actor::Run(&a, &first), key).await.is_err());
	let recovered = load_data(&repo, Actor::Run(&a, &a.authority()), key)
		.await
		.unwrap();
	assert_eq!(recovered.files, winner);
	assert_eq!(recovered.version, 1);
}
