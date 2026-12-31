use super::*;
use crate::{
	coordination::WorkspaceState,
	memory::Dreaming,
	plugin_stdio::StdioSessions,
	plugin_tools::test_support::{FakeSessions, Listed, listed_tool},
	ports::tools::{StdioInvocation, StdioPluginHost, StdioStart},
	test_support::{participants, tenant_owner},
};
use aidash_domain::{
	Artifact,
	agent_plugin::{Component, MCP_SCHEMA, PLUGIN_SCHEMA, check::Problem, require_enabled},
	artifact::ArtifactFile,
	candidate::Submission,
	digest::raw_hex_sha256,
	ids::GoalRevision,
	task::{Leave, run::RunRefusal},
	tool::ReceiptRefusal,
};
use rstest::rstest;
use serde_json::{Value, json};
use std::sync::{Mutex, MutexGuard};

struct Store {
	state: Mutex<WorkspaceState>,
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
	async fn admit(&self, _: &mut OutsideTx, run: RunAuthority) -> Result<()> {
		self.state().reader(run, Utc::now())?;
		Ok(())
	}
	async fn artifact(
		&self,
		_: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Principal,
		wanted: ArtifactVersionRef,
	) -> Result<(Artifact, Vec<PluginFile>)> {
		let state = self.state();
		assert_eq!(workspace, state.workspace.id);
		if let Principal::Run(_) = by {
			state.readable_artifact(by, wanted, Utc::now())?;
		}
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
	async fn get(&self, _: Caller, _: PluginId) -> Result<TenantPlugin> {
		self.plugin
			.lock()
			.unwrap()
			.clone()
			.ok_or_else(|| Error::NotFound("plugin".into()))
	}
	async fn list(&self, _: Caller) -> Result<Vec<TenantPlugin>> {
		Ok(self.plugin.lock().unwrap().iter().cloned().collect())
	}
	async fn pinned_files(
		&self,
		_: &mut OutsideTx,
		_: Caller,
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
	async fn data(&self, by: Principal, _: DataKey<'_>) -> Result<StoredData> {
		let (by, workspace) = {
			let state = self.state();
			let by = match by {
				Principal::Person(person) => Current::Person(state.access(person)?),
				Principal::Run(run) => {
					Current::Run(Box::new(state.admit(run, Utc::now())?.clone()), run)
				}
			};
			(by, state.workspace.clone())
		};
		Ok(StoredData {
			by,
			workspace,
			plugin: self.plugin.lock().unwrap().clone().unwrap(),
			data: self.saved.lock().unwrap().clone(),
		})
	}
	async fn compare_and_save(&self, _: Principal, expected: i64, data: &PluginData) -> Result<()> {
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

impl Store {
	fn state(&self) -> MutexGuard<'_, WorkspaceState> {
		self.state.lock().unwrap()
	}

	fn workspace_id(&self) -> WorkspaceId {
		self.state().workspace.id
	}

	/// Change the lease of `run` as the store has it. No copy that anybody took knows.
	fn lease_ends(&self, run: RunAuthority, at: DateTime<Utc>) {
		let mut state = self.state();
		let task = state.task_mut(run.task_id).unwrap();
		task.runs.get_mut(&run.run_id).unwrap().lease_expires_at = Some(at);
	}
}

/// A published package, the Owner of its Tenant and two Runs of the Agent `reader`.
fn published() -> (Store, Access, Vec<RunAuthority>) {
	let (mut state, runs) = participants(2, Utc::now());
	let access = state.access(state.tenant.owner_identity_id).unwrap();
	let author = runs[0];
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
		workspace_id: author.workspace_id,
		task_id: author.task_id,
		name: "demo".into(),
		version: 4,
		sha256: agent_plugin::tree_digest(&files),
		size_bytes: files.iter().map(|f| f.bytes.len() as i64).sum(),
		storage_key: "demo/4".into(),
		media_type: "application/zip".into(),
		author_run_id: author.run_id,
		author_generation: author.generation,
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
	let task = state.task_mut(author.task_id).unwrap();
	task.artifacts.push(artifact.clone());
	let store = Store {
		state: Mutex::new(state),
		files,
		artifact,
		plugin: Mutex::default(),
		saved: Mutex::default(),
		races: None,
	};
	(store, access, runs)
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
		by: Caller,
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

#[tokio::test]
async fn pinned_artifact_trial_calls_both_transports_and_never_enables_the_plugin() {
	let (repo, person, _) = published();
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
	let (repo, person, runs) = published();
	let (author, version) = (runs[0], repo.artifact.reference());
	let host = Host::default();
	let report = check_as(&repo, &host, author, version).await.unwrap();
	assert_eq!(report.digest, agent_plugin::tree_digest(&repo.files));
	assert_eq!(report.problems.len(), 1, "{report:?}");
	// A version that nobody published, or a Run that somebody took over, tests nothing.
	let newer = ArtifactVersionRef {
		version: version.version + 1,
		..version
	};
	assert!(check_as(&repo, &host, author, newer).await.is_err());
	let recovered = RunAuthority {
		generation: author.generation.next().unwrap(),
		..author
	};
	assert!(is_superseded(
		&check_as(&repo, &host, recovered, version).await
	));
	assert_eq!(host.sessions.lock().unwrap().len(), 1);
	assert!(repo.plugin.lock().unwrap().is_none());
	let listed = repo.list(Caller::Tenant(person.tenant())).await.unwrap();
	assert!(listed.is_empty());
}

async fn check_as(
	repo: &Store,
	host: &dyn PluginTrialHost,
	run: RunAuthority,
	version: ArtifactVersionRef,
) -> Result<CheckReport> {
	OutsideTx::test_root(async |outside| {
		check_artifact(outside, repo, host, run, version, trial_calls()).await
	})
	.await
}

fn refuses<T>(result: &Result<T>, why: RunRefusal) -> bool {
	let why = ReceiptRefusal::Work(why.into());
	matches!(result, Err(Error::ToolRefused(refusal)) if **refusal == why)
}

fn is_superseded<T>(result: &Result<T>) -> bool {
	refuses(result, RunRefusal::Superseded)
}

/// What happens to the Run in the store while its trial runs.
#[derive(Clone, Copy)]
enum Meanwhile {
	Renewed,
	Lapsed,
	TakenOver,
	Ended,
}

struct SlowHost<'a> {
	host: Host,
	repo: &'a Store,
	run: RunAuthority,
	meanwhile: Meanwhile,
}

#[async_trait]
impl PluginTrialHost for SlowHost<'_> {
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: Caller,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> Result<Arc<dyn PluginSessions>> {
		let (run, now) = (self.run, Utc::now());
		let past = now - chrono::Duration::seconds(1);
		match self.meanwhile {
			Meanwhile::Renewed => {
				let lease = {
					let mut state = self.repo.state();
					let end = state.tasks[&run.task_id].runs[&run.run_id].lease_expires_at;
					state.heartbeat(run, chrono::Duration::minutes(1), now)?;
					end.unwrap()
				};
				// Go on until the lease that the Run had at the start is over.
				tokio::time::sleep((lease - now).to_std().unwrap()).await;
				assert!(Utc::now() >= lease);
			}
			Meanwhile::Lapsed => self.repo.lease_ends(run, past),
			Meanwhile::TakenOver => {
				self.repo.lease_ends(run, past);
				let lease = chrono::Duration::minutes(1);
				self.repo
					.state()
					.acquire(run.task_id, run.run_id, "other", lease, now)?;
			}
			Meanwhile::Ended => self.repo.state().leave(run, Leave::Retire, now)?,
		}
		self.host
			.isolate(outside, by, scope, package, files, calls)
			.await
	}
}

/// Regression: a trial takes longer than one lease. The Worker renews it, and the check compared
/// the clock with the end that the lease had before the trial.
#[rstest]
#[case::renewed(Meanwhile::Renewed, None)]
#[case::lapsed(Meanwhile::Lapsed, Some(RunRefusal::Superseded))]
#[case::taken_over(Meanwhile::TakenOver, Some(RunRefusal::Superseded))]
#[case::ended(Meanwhile::Ended, Some(RunRefusal::Ended))]
#[tokio::test]
async fn a_trial_ends_under_the_lease_that_the_run_has_by_then(
	#[case] meanwhile: Meanwhile,
	#[case] refusal: Option<RunRefusal>,
) {
	let (repo, _, runs) = published();
	repo.lease_ends(runs[0], Utc::now() + chrono::Duration::seconds(1));
	let host = SlowHost {
		host: Host::default(),
		repo: &repo,
		run: runs[0],
		meanwhile,
	};
	let result = check_as(&repo, &host, runs[0], repo.artifact.reference()).await;
	match refusal {
		None => assert_eq!(result.unwrap().problems.len(), 1),
		Some(why) => assert!(refuses(&result, why), "{result:?}"),
	}
	// The sandbox is closed either way.
	let sessions = host.host.sessions.lock().unwrap();
	assert_eq!(sessions[0].closed().len(), 1);
}

/// Submit `versions` as the candidate and start the Run that judges it.
fn judge(repo: &Store, author: RunAuthority, versions: Vec<ArtifactVersionRef>) -> RunAuthority {
	let (mut state, now) = (repo.state(), Utc::now());
	let candidate = Submission {
		id: Uuid::new_v4().into(),
		goal_revision: GoalRevision::FIRST,
		answer_text: "The package".into(),
		artifact_versions: versions,
		replaces: None,
	};
	state.submit(author, candidate, now).unwrap();
	let run = state.tasks[&author.task_id].judgments[0].judge_run_id;
	let lease = chrono::Duration::minutes(5);
	state
		.acquire(author.task_id, run, "judge", lease, now)
		.unwrap()
}

#[tokio::test]
async fn a_goal_judge_tests_what_its_candidate_names_and_nothing_else() {
	let (repo, _, runs) = published();
	let version = repo.artifact.reference();
	let judge_run = judge(&repo, runs[0], vec![version]);
	let report = check_as(&repo, &Host::default(), judge_run, version).await;
	assert_eq!(report.unwrap().problems.len(), 1);
	// Its own lease ends like any other.
	repo.lease_ends(judge_run, Utc::now());
	let late = check_as(&repo, &Host::default(), judge_run, version).await;
	assert!(is_superseded(&late), "{late:?}");

	let (repo, _, runs) = published();
	let judge_run = judge(&repo, runs[0], vec![]);
	let host = Host::default();
	let unnamed = check_as(&repo, &host, judge_run, repo.artifact.reference()).await;
	assert!(matches!(unnamed, Err(Error::NotFound(_))), "{unnamed:?}");
	assert!(host.sessions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_dreaming_run_tests_nothing() {
	let (repo, person, runs) = published();
	let dreamer = {
		let (mut state, now) = (repo.state(), Utc::now());
		let task = runs[0].task_id;
		state.workspace.dreaming_enabled = true;
		state.stop_task(task, person.identity_id(), now).unwrap();
		let Dreaming::Started(run) = state.start_dreaming(task, now).unwrap() else {
			panic!("Dreaming expected");
		};
		let lease = chrono::Duration::minutes(5);
		let dreamer = state.acquire(task, run, "dreamer", lease, now).unwrap();
		assert!(state.admit(dreamer, now).is_ok());
		dreamer
	};
	let result = check_as(&repo, &Host::default(), dreamer, repo.artifact.reference()).await;
	assert!(refuses(&result, RunRefusal::NotAParticipant), "{result:?}");
}

#[tokio::test]
async fn what_an_administrator_wrote_is_kept_only_after_it_passed() {
	let (repo, person, _) = published();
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
	let (repo, person, _) = published();
	let member = aidash_domain::TenantMembership {
		tenant_id: person.tenant().tenant_id(),
		identity_id: Uuid::new_v4().into(),
		role: aidash_domain::TenantRole::Member,
		joined_at: Utc::now(),
	};
	let member = TenantAccess::read(&repo.state().tenant, Some(&member)).unwrap();
	let in_workspace = Access::read(&repo.state().workspace, member, None).unwrap();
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
	let (repo, person, _) = published();
	let by = Principal::Person(person.identity_id());
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: repo.workspace_id(),
		agent_id: "reader",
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
	let stranger = Principal::Person(Uuid::new_v4().into());
	assert!(load_data(&repo, stranger, key).await.is_err());
	disable(&repo, person.tenant(), plugin.id).await.unwrap();
	assert!(load_data(&repo, by, key).await.is_err());
}

#[tokio::test]
async fn data_of_another_tenants_plugin_stays_closed() {
	let (repo, person, _) = published();
	let plugin = keeping_data(&repo, person).await;
	let by = Principal::Person(person.identity_id());
	let key = DataKey {
		workspace_id: repo.workspace_id(),
		agent_id: "reader",
		plugin_id: plugin.id,
	};
	assert!(load_data(&repo, by, key).await.is_ok());
	repo.plugin.lock().unwrap().as_mut().unwrap().tenant_id = Uuid::new_v4().into();
	assert!(matches!(
		load_data(&repo, by, key).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}

#[tokio::test]
async fn data_opens_to_the_participants_of_its_agent_under_their_current_lease() {
	let (repo, person, runs) = published();
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: repo.workspace_id(),
		agent_id: "reader",
		plugin_id: plugin.id,
	};
	let by = Principal::Run(runs[0]);
	assert_eq!(save_data(&repo, by, key, 0, &[]).await.unwrap(), 1);
	let other = DataKey {
		agent_id: "writer",
		..key
	};
	assert!(load_data(&repo, by, other).await.is_err());
	repo.lease_ends(runs[0], Utc::now());
	assert!(is_superseded(&load_data(&repo, by, key).await));
	assert!(is_superseded(&save_data(&repo, by, key, 1, &[]).await));

	let judge_run = Principal::Run(judge(&repo, runs[1], vec![]));
	let result = load_data(&repo, judge_run, key).await;
	assert!(refuses(&result, RunRefusal::NotAParticipant), "{result:?}");
	let result = save_data(&repo, judge_run, key, 1, &[]).await;
	assert!(refuses(&result, RunRefusal::NotAParticipant), "{result:?}");
}

#[tokio::test]
async fn two_runs_cannot_commit_over_the_same_snapshot() {
	let (mut repo, person, runs) = published();
	repo.races = Some(tokio::sync::Barrier::new(2));
	let plugin = keeping_data(&repo, person).await;
	let key = DataKey {
		workspace_id: repo.workspace_id(),
		agent_id: "reader",
		plugin_id: plugin.id,
	};
	let from_a = [PluginFile {
		path: "entry".into(),
		bytes: b"one".to_vec(),
	}];
	let from_b = [PluginFile {
		path: "entry".into(),
		bytes: b"two".to_vec(),
	}];
	let (left, right) = tokio::join!(
		save_data(&repo, Principal::Run(runs[0]), key, 0, &from_a),
		save_data(&repo, Principal::Run(runs[1]), key, 0, &from_b),
	);
	let winner = match (left, right) {
		(Ok(1), Err(Error::Conflict(_))) => from_a,
		(Err(Error::Conflict(_)), Ok(1)) => from_b,
		result => panic!("conflicting saves did not choose exactly one winner: {result:?}"),
	};
	repo.lease_ends(runs[0], Utc::now());
	let recovered = {
		let lease = chrono::Duration::minutes(5);
		let mut state = repo.state();
		state
			.acquire(runs[0].task_id, runs[0].run_id, "other", lease, Utc::now())
			.unwrap()
	};
	let stale = load_data(&repo, Principal::Run(runs[0]), key).await;
	assert!(is_superseded(&stale), "{stale:?}");
	let recovered = load_data(&repo, Principal::Run(recovered), key)
		.await
		.unwrap();
	assert_eq!(recovered.files, winner);
	assert_eq!(recovered.version, 1);
}
