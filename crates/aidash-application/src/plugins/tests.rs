use super::*;
use crate::{
	plugin_stdio::StdioSessions,
	plugin_tools::test_support::{FakeSessions, Listed, listed_tool},
	ports::tools::{StdioInvocation, StdioPluginHost, StdioStart},
	test_support::{open_workspace, shared_tenant, tenant_owner},
};
use aidash_domain::{
	Artifact, ExecutionGeneration, Tenant,
	agent_plugin::{Component, MCP_SCHEMA, PLUGIN_SCHEMA, check::Problem, require_enabled},
	artifact::ArtifactFile,
	digest::raw_hex_sha256,
};
use serde_json::{Value, json};
use std::sync::Mutex;

struct Store {
	workspace: Workspace,
	files: Vec<PluginFile>,
	artifact: Artifact,
	plugin: Mutex<Option<TenantPlugin>>,
	saved: Mutex<Option<PluginData>>,
	races: Option<tokio::sync::Barrier>,
}

#[async_trait]
impl PluginRepository for Store {
	async fn package(
		&self,
		_: &mut OutsideTx,
		_: TenantAccess,
		_: &PluginSource,
	) -> Result<Vec<PluginFile>> {
		Ok(self.files.clone())
	}
	async fn artifact(
		&self,
		_: &mut OutsideTx,
		workspace: WorkspaceId,
		_: Actor<'_>,
		_: ArtifactVersionRef,
	) -> Result<(Artifact, Vec<PluginFile>)> {
		assert_eq!(workspace, self.workspace.id);
		Ok((self.artifact.clone(), self.files.clone()))
	}
	async fn insert(
		&self,
		_: &mut OutsideTx,
		_: TenantAccess,
		plugin: &TenantPlugin,
		_: &[PluginFile],
	) -> Result<TenantPlugin> {
		*self.plugin.lock().unwrap() = Some(plugin.clone());
		Ok(plugin.clone())
	}
	async fn get(&self, _: Caller<'_>, _: PluginId) -> Result<TenantPlugin> {
		self.plugin
			.lock()
			.unwrap()
			.clone()
			.ok_or_else(|| Error::NotFound("plugin".into()))
	}
	async fn list(&self, _: Caller<'_>) -> Result<Vec<TenantPlugin>> {
		Ok(self.plugin.lock().unwrap().iter().cloned().collect())
	}
	async fn pinned_files(
		&self,
		_: &mut OutsideTx,
		_: Caller<'_>,
		_: &TenantPlugin,
	) -> Result<Vec<PluginFile>> {
		Ok(self.files.clone())
	}
	async fn record_check(
		&self,
		_: TenantAccess,
		_: &TenantPlugin,
		report: &CheckReport,
	) -> Result<()> {
		self.plugin.lock().unwrap().as_mut().unwrap().last_check = Some(report.clone());
		Ok(())
	}
	async fn settings(&self, _: TenantAccess, plugin: &TenantPlugin) -> Result<()> {
		*self.plugin.lock().unwrap() = Some(plugin.clone());
		Ok(())
	}
	async fn data(&self, by: Actor<'_>, _: DataKey<'_>) -> Result<StoredData> {
		Ok(StoredData {
			workspace: self.workspace.clone(),
			plugin: self
				.get(Caller::Workspace(self.workspace.id, by), Uuid::nil().into())
				.await?,
			data: self.saved.lock().unwrap().clone(),
		})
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

fn owner_in(tenant: &Tenant, workspace: &Workspace) -> Access {
	let owner = TenantAccess::read(tenant, Some(&tenant.owner_membership())).unwrap();
	Access::read(workspace, owner, None).unwrap()
}

/// A published package, its Workspace and the Owner of the Tenant in it.
fn published() -> (Store, Access) {
	let tenant = shared_tenant(Uuid::new_v4().into(), Uuid::new_v4().into());
	let workspace = open_workspace(&tenant, "one", Utc::now());
	let access = owner_in(&tenant, &workspace);
	(package(workspace), access)
}

fn package(workspace: Workspace) -> Store {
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
		workspace_id: workspace.id,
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
		workspace,
		files,
		artifact,
		plugin: Mutex::default(),
		saved: Mutex::default(),
		races: None,
	}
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
		by: Caller<'_>,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> Result<Arc<dyn PluginSessions>> {
		assert_eq!(
			scope.place(),
			match by {
				Caller::Tenant(access) => TrialPlace::Tenant(access.tenant_id()),
				Caller::Workspace(workspace, _) => TrialPlace::Workspace(workspace),
			}
		);
		assert_eq!(agent_plugin::tree_digest(files), package.digest);
		assert_eq!(calls, trial_calls());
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

fn trial_calls() -> Vec<TrialCall> {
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
	]
}

fn run_in(workspace_id: WorkspaceId) -> TaskRun {
	use aidash_domain::{RunKind, RunPhase};
	TaskRun {
		id: Uuid::new_v4().into(),
		workspace_id,
		task_id: Uuid::new_v4().into(),
		role_kind: RunKind::Participant,
		agent_id: "alpha".into(),
		agent_version: "1.0.0".into(),
		is_task_local_specialist: false,
		phase: RunPhase::Running,
		wait_reason: None,
		execution_generation: ExecutionGeneration::FIRST,
		lease_holder_worker_id: Some("worker".into()),
		lease_expires_at: Some(Utc::now() + chrono::Duration::minutes(5)),
		last_progress_at: Utc::now(),
		stall_warned_at: None,
		scratch_checkpoint_id: None,
		scratch_gap_detected: false,
	}
}

#[tokio::test]
async fn pinned_artifact_trial_calls_both_transports_and_never_enables_the_plugin() {
	let (repo, person) = published();
	let by = person.tenant();
	let tenant = by.tenant_id();
	let host = Host::default();
	let artifact_id = repo.artifact.id;
	OutsideTx::test_root(async |outside| {
		let wrong = PluginSource::Artifact {
			artifact_id,
			version: 5,
		};
		assert!(matches!(
			pin(outside, &repo, by, wrong, Some(person)).await,
			Err(Error::Conflict(_))
		));
		let source = PluginSource::Artifact {
			artifact_id,
			version: 4,
		};
		// Whoever takes it into the Registry has to be in its Workspace.
		assert!(pin(outside, &repo, by, source.clone(), None).await.is_err());
		let plugin = pin(outside, &repo, by, source, Some(person)).await.unwrap();
		assert_eq!(plugin.tenant_id, tenant);
		let everything = Needs::Everything(trial_calls());
		let report = test(outside, &repo, &host, by, plugin.id, everything)
			.await
			.unwrap();
		let broken = Component::Skill("broken".into());
		assert!(
			matches!(&report.problems[..],[Problem::Skipped{component,..}] if component==&broken),
			"{report:?}"
		);
		let loaded = agent_plugin::load(&repo.files).unwrap();
		let mut required = Required::everything(&loaded, trial_calls());
		assert!(required.components.remove(&broken));
		let report = test(
			outside,
			&repo,
			&host,
			by,
			plugin.id,
			Needs::Exactly(required),
		)
		.await
		.unwrap();
		assert!(report.passed(), "{report:?}");
		let saved = repo.list(Caller::Tenant(by)).await.unwrap();
		assert_eq!(saved[0].last_check.as_ref(), Some(&report));
		assert!(require_enabled(&saved, tenant, &plugin.package).is_err());
		save_and_enable(&repo, by, plugin.id, None).await.unwrap();
		let saved = repo.list(Caller::Tenant(by)).await.unwrap();
		assert!(require_enabled(&saved, tenant, &plugin.package).is_ok());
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
async fn a_run_tests_its_own_package_and_leaves_no_row_in_the_registry() {
	let (repo, person) = published();
	let run = run_in(repo.workspace.id);
	let (authority, version) = (run.authority(), repo.artifact.reference());
	let host = Host::default();
	OutsideTx::test_root(async |outside| {
		let report = check_artifact(
			outside,
			&repo,
			&host,
			&run,
			&authority,
			version,
			trial_calls(),
		)
		.await
		.unwrap();
		assert_eq!(report.digest, agent_plugin::tree_digest(&repo.files));
		assert_eq!(report.problems.len(), 1, "{report:?}");
		// Another version than the one that comes back, or a Run that lost its lease, tests nothing.
		let newer = ArtifactVersionRef {
			version: version.version + 1,
			..version
		};
		assert!(
			check_artifact(
				outside,
				&repo,
				&host,
				&run,
				&authority,
				newer,
				trial_calls()
			)
			.await
			.is_err()
		);
		let mut recovered = run.clone();
		recovered.execution_generation = run.execution_generation.next().unwrap();
		assert!(
			check_artifact(
				outside,
				&repo,
				&host,
				&recovered,
				&authority,
				version,
				trial_calls()
			)
			.await
			.is_err()
		);
	})
	.await;
	assert_eq!(host.sessions.lock().unwrap().len(), 1);
	assert!(repo.plugin.lock().unwrap().is_none());
	let listed = repo.list(Caller::Tenant(person.tenant())).await.unwrap();
	assert!(listed.is_empty());
}

#[tokio::test]
async fn what_an_administrator_wrote_is_kept_only_after_it_passed() {
	let (repo, person) = published();
	let by = person.tenant();
	let host = Host::default();
	let mut files = repo.files.clone();
	OutsideTx::test_root(async |outside| {
		let (kept, report) = author(outside, &repo, &host, by, &files, trial_calls())
			.await
			.unwrap();
		assert!(kept.is_none() && !report.passed());
		assert!(repo.plugin.lock().unwrap().is_none());

		files.retain(|file| !file.path.starts_with("skills/broken/"));
		let (kept, report) = author(outside, &repo, &host, by, &files, trial_calls())
			.await
			.unwrap();
		let kept = kept.unwrap();
		assert_eq!(kept.package.source, PluginSource::authored(&files));
		assert_eq!(kept.last_check, Some(report));
		assert!(!kept.enabled && kept.saved_by.is_none());
	})
	.await;
}

#[test]
fn a_local_server_says_why_a_call_failed() {
	let content = json!([{"type": "image"}, {"type": "text", "text": "no such city"}]);
	assert_eq!(
		words_of(&json!({"is_error": true, "content": content})),
		"no such city"
	);
	let refused = json!({"error": {"kind": "mcp_error", "message": "x".repeat(MAX_CAUSE + 1)}});
	assert_eq!(words_of(&refused).len(), MAX_CAUSE);
}

#[tokio::test]
async fn only_an_administrator_changes_the_plugins_of_the_registry() {
	let (repo, person) = published();
	let member = aidash_domain::TenantMembership {
		tenant_id: person.tenant().tenant_id(),
		identity_id: Uuid::new_v4().into(),
		role: aidash_domain::TenantRole::Member,
		joined_at: Utc::now(),
	};
	let tenant = shared_tenant(member.tenant_id, person.identity_id());
	let member = TenantAccess::read(&tenant, Some(&member)).unwrap();
	let in_workspace = Access::read(&repo.workspace, member, None).unwrap();
	let source = PluginSource::Artifact {
		artifact_id: repo.artifact.id,
		version: 4,
	};
	let elsewhere = tenant_owner(Uuid::new_v4().into());
	OutsideTx::test_root(async |outside| {
		assert!(
			pin(outside, &repo, member, source.clone(), Some(in_workspace))
				.await
				.is_err()
		);
		assert!(repo.plugin.lock().unwrap().is_none());
		let by = person.tenant();
		let plugin = pin(outside, &repo, by, source, Some(person)).await.unwrap();
		let host = Host::default();
		let written = author(outside, &repo, &host, member, &repo.files, trial_calls());
		assert!(written.await.is_err());
		for other in [member, elsewhere] {
			assert!(
				save_and_enable(&repo, other, plugin.id, None)
					.await
					.is_err()
			);
			let needs = Needs::Everything(trial_calls());
			assert!(
				test(outside, &repo, &Host::default(), other, plugin.id, needs)
					.await
					.is_err()
			);
		}
	})
	.await;
	assert!(!repo.plugin.lock().unwrap().as_ref().unwrap().enabled);
}

/// The Plugin of `published`, enabled to keep data.
async fn keeping_data(repo: &Store, person: Access) -> TenantPlugin {
	let source = PluginSource::Artifact {
		artifact_id: repo.artifact.id,
		version: 4,
	};
	let plugin = OutsideTx::test_root(async |outside| {
		pin(outside, repo, person.tenant(), source.clone(), Some(person)).await
	})
	.await
	.unwrap();
	save_and_enable(repo, person.tenant(), plugin.id, Some(true))
		.await
		.unwrap()
}

#[tokio::test]
async fn private_plugin_data_needs_opt_in_and_a_current_version() {
	let (repo, person) = published();
	let by = Actor::Person(person);
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: repo.workspace.id,
		agent_id: "alpha",
		plugin_id: plugin.id,
	};
	save_and_enable(&repo, person.tenant(), plugin.id, Some(false))
		.await
		.unwrap();
	let files = [PluginFile {
		path: "entry".into(),
		bytes: b"first".to_vec(),
	}];
	assert!(save_data(&repo, by, key, 0, &files).await.is_err());
	save_and_enable(&repo, person.tenant(), plugin.id, Some(true))
		.await
		.unwrap();
	assert_eq!(load_data(&repo, by, key).await.unwrap().version, 0);
	assert_eq!(save_data(&repo, by, key, 0, &files).await.unwrap(), 1);
	assert!(save_data(&repo, by, key, 0, &[]).await.is_err());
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
	let (_, stranger) = published();
	assert!(
		load_data(&repo, Actor::Person(stranger), key)
			.await
			.is_err()
	);
	disable(&repo, person.tenant(), plugin.id).await.unwrap();
	assert!(load_data(&repo, by, key).await.is_err());
}

#[tokio::test]
async fn data_of_another_tenants_plugin_stays_closed() {
	let (mut repo, person) = published();
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: repo.workspace.id,
		agent_id: "alpha",
		plugin_id: plugin.id,
	};
	assert!(load_data(&repo, Actor::Person(person), key).await.is_ok());
	repo.workspace.tenant_id = Uuid::new_v4().into();
	assert!(matches!(
		load_data(&repo, Actor::Person(person), key).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}

#[tokio::test]
async fn two_runs_cannot_commit_over_the_same_snapshot() {
	let (mut repo, person) = published();
	repo.races = Some(tokio::sync::Barrier::new(2));
	let workspace = repo.workspace.id;
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: workspace,
		agent_id: "alpha",
		plugin_id: plugin.id,
	};
	let mut a = run_in(workspace);
	let b = run_in(workspace);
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
