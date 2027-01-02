//! Pinning, exercising and saving one exact Plugin copy (ADR 0289).
//!
//! An administrator takes a package into the Registry of the Tenant and tests it there. A Run tests
//! what it published itself in its Workspace. That leaves nothing in the Registry.
use crate::{
	Error, OutsideTx, Result,
	coordination::Current,
	plugin_tools::list_servers,
	ports::tools::{PluginServer, PluginSessions, SessionScope, TrialPlace},
};
use aidash_domain::{
	Artifact, ForbiddenReason, PluginData, PluginSource, RunAuthority, TenantAccess, TenantPlugin,
	Workspace, WorkspaceId,
	agent_plugin::{
		self, AgentPluginRef, CheckReport, LoadedPlugin, McpServer, PluginFile, PluginRefusal,
		PluginSettings, PluginUse, PromotedArtifact,
		check::{self, Required, Trial, TrialCall},
	},
	agent_result::AgentResult,
	artifact::ArtifactVersionRef,
	capabilities::skills,
	identity::Principal,
	ids::PluginId,
	task::Actor,
	workspace::Access,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// The most characters of a server's own words about a failed call.
const MAX_CAUSE: usize = 500;

/// Under whose authority somebody reads a package or tries it out.
#[derive(Clone, Copy)]
pub enum Caller {
	/// In the Registry of the Tenant.
	Tenant(TenantAccess),
	/// In one Workspace of it.
	Workspace(WorkspaceId, Principal),
}

/// Fetching a package does not confer authority. All other methods require *current* membership or
/// a live Run generation. The pinned bytes are retained under their tree digest.
///
/// A Run comes as its authority alone. Its Worker renews the lease while a call here or a trial
/// takes its time, so each method reads the stored Run again.
#[async_trait]
pub trait PluginRepository: Send + Sync {
	/// Fetch the files of a public package.
	async fn package(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		source: &PluginSource,
	) -> Result<Vec<PluginFile>>;
	/// Refuse unless this Run may still read in its Workspace.
	async fn admit(&self, outside: &mut OutsideTx, run: RunAuthority) -> Result<()>;
	/// One published version of an Artifact and its unpacked files.
	async fn artifact(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Principal,
		version: ArtifactVersionRef,
	) -> Result<(Artifact, Vec<PluginFile>)>;
	/// Returns the copy that is there already, if the Registry has this package.
	async fn insert(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		plugin: &TenantPlugin,
		files: &[PluginFile],
	) -> Result<TenantPlugin>;
	async fn get(&self, by: Caller, id: PluginId) -> Result<TenantPlugin>;
	async fn list(&self, by: Caller) -> Result<Vec<TenantPlugin>>;
	async fn pinned_files(
		&self,
		outside: &mut OutsideTx,
		by: Caller,
		plugin: &TenantPlugin,
	) -> Result<Vec<PluginFile>>;
	/// Store the report alone.
	async fn record_check(
		&self,
		by: TenantAccess,
		plugin: &TenantPlugin,
		report: &CheckReport,
	) -> Result<()>;
	/// Store the settings alone.
	async fn settings(&self, by: TenantAccess, plugin: &TenantPlugin) -> Result<()>;
	/// Read all of it in one transaction.
	async fn data(&self, by: Principal, key: DataKey<'_>) -> Result<StoredData>;
	/// In one transaction recheck enablement, opt-in, current actor and the
	/// version of (workspace_id, agent_id, plugin_id). Zero means insert-only.
	/// A racing writer must see a conflict with the winner's version.
	async fn compare_and_save(
		&self,
		by: Principal,
		expected_version: i64,
		data: &PluginData,
	) -> Result<()>;
}

/// Creates fresh, disposable sessions. Only this package is available to this
/// trial, and of its tools only these exact `calls`. The host enforces Connection
/// and consent checks on each request, closes local and remote sessions together
/// and discards trial data.
#[async_trait]
pub trait PluginTrialHost: Send + Sync {
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: Caller,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> Result<Arc<dyn PluginSessions>>;
}

/// The exact copy that `files` hold of `source`.
fn read(source: &PluginSource, files: &[PluginFile]) -> Result<(LoadedPlugin, AgentPluginRef)> {
	let loaded = agent_plugin::load(files).map_err(aidash_domain::Error::from)?;
	let package = AgentPluginRef::of(&loaded, source);
	Ok((loaded, package))
}

/// Take a package into the Registry, so that it can be tested. An Artifact is copied from the
/// Workspace that `from` is in.
pub async fn pin(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	by: TenantAccess,
	source: PluginSource,
	from: Option<Access>,
) -> Result<TenantPlugin> {
	by.require_administrator(by.tenant_id())?;
	source.validate()?;
	let (id, now) = (Uuid::now_v7().into(), Utc::now());
	let (plugin, files) = if let PluginSource::Artifact {
		artifact_id,
		version,
	} = source
	{
		let from = from
			.filter(|access| access.identity_id() == by.identity_id())
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		let wanted = ArtifactVersionRef {
			artifact_id,
			version,
		};
		let (artifact, files) = repo
			.artifact(
				outside,
				from.workspace_id(),
				Principal::Person(from.identity_id()),
				wanted,
			)
			.await?;
		if artifact.reference() != wanted {
			return Err(Error::Conflict("wrong Artifact version".into()));
		}
		let copy = PromotedArtifact::copy(from, &artifact, &files)?;
		(TenantPlugin::promote(id, by, copy, now)?, files)
	} else {
		let files = repo.package(outside, by, &source).await?;
		let (_, package) = read(&source, &files)?;
		(TenantPlugin::pin(id, by, package, now)?, files)
	};
	insert(outside, repo, by, &plugin, &files).await
}

async fn insert(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	by: TenantAccess,
	plugin: &TenantPlugin,
	files: &[PluginFile],
) -> Result<TenantPlugin> {
	let stored = repo.insert(outside, by, plugin, files).await?;
	if stored.tenant_id != by.tenant_id() || stored.package != plugin.package {
		return Err(Error::Conflict(
			"pinned Plugin differs from its requested source".into(),
		));
	}
	Ok(stored)
}

/// Test a package that an administrator wrote, and take it into the Registry if it passes. One that
/// does not pass leaves nothing there: what is written next is another package.
pub async fn author(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	host: &dyn PluginTrialHost,
	by: TenantAccess,
	files: &[PluginFile],
	calls: Vec<TrialCall>,
) -> Result<(Option<TenantPlugin>, CheckReport)> {
	by.require_administrator(by.tenant_id())?;
	let (_, package) = read(&PluginSource::authored(files), files)?;
	let caller = Caller::Tenant(by);
	let needs = Needs::Everything(calls);
	let report = try_out(outside, host, caller, &package, files, needs).await?;
	if !report.passed() {
		return Ok((None, report));
	}
	let plugin = TenantPlugin::pin(Uuid::now_v7().into(), by, package, Utc::now())?;
	let mut stored = insert(outside, repo, by, &plugin, files).await?;
	stored.checked(report.clone())?;
	repo.record_check(by, &stored, &report).await?;
	Ok((Some(stored), report))
}

async fn registered(
	repo: &dyn PluginRepository,
	by: TenantAccess,
	id: PluginId,
) -> Result<TenantPlugin> {
	let plugin = repo.get(Caller::Tenant(by), id).await?;
	if plugin.id != id || plugin.tenant_id != by.tenant_id() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(plugin)
}

/// `keep_data` is whether it keeps data between Runs. `None` leaves that as it is.
pub async fn save_and_enable(
	repo: &dyn PluginRepository,
	by: TenantAccess,
	id: PluginId,
	keep_data: Option<bool>,
) -> Result<TenantPlugin> {
	let mut plugin = registered(repo, by, id).await?;
	let now = Utc::now();
	plugin.save_and_enable(by, now)?;
	if let Some(keep) = keep_data {
		plugin.keep_data(by, keep, now)?;
	}
	repo.settings(by, &plugin).await?;
	Ok(plugin)
}

pub async fn disable(
	repo: &dyn PluginRepository,
	by: TenantAccess,
	id: PluginId,
) -> Result<TenantPlugin> {
	let mut plugin = registered(repo, by, id).await?;
	plugin.disable(by, Utc::now())?;
	repo.settings(by, &plugin).await?;
	Ok(plugin)
}

/// What a test needs from a package.
pub enum Needs {
	Exactly(Required),
	/// All that it declares, and these calls.
	Everything(Vec<TrialCall>),
}

/// Test the copy in the Registry and keep the report with it.
pub async fn test(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	host: &dyn PluginTrialHost,
	by: TenantAccess,
	id: PluginId,
	needs: Needs,
) -> Result<CheckReport> {
	by.require_administrator(by.tenant_id())?;
	let mut plugin = registered(repo, by, id).await?;
	let caller = Caller::Tenant(by);
	let files = repo.pinned_files(outside, caller, &plugin).await?;
	let report = try_out(outside, host, caller, &plugin.package, &files, needs).await?;
	plugin.checked(report.clone())?;
	repo.record_check(by, &plugin, &report).await?;
	Ok(report)
}

/// Test a package that somebody published as an Artifact in the Run's Workspace. The report is all
/// that remains: an administrator decides what the Registry takes.
pub async fn check_artifact(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	host: &dyn PluginTrialHost,
	authority: RunAuthority,
	version: ArtifactVersionRef,
	calls: Vec<TrialCall>,
) -> Result<CheckReport> {
	let (workspace, by) = (authority.workspace_id, Principal::Run(authority));
	let (artifact, files) = repo.artifact(outside, workspace, by, version).await?;
	if artifact.reference() != version {
		return Err(Error::Conflict("wrong Artifact version".into()));
	}
	let source = PluginSource::of_artifact(workspace, &artifact, &files)?;
	let (_, package) = read(&source, &files)?;
	let report = try_out(
		outside,
		host,
		Caller::Workspace(workspace, by),
		&package,
		&files,
		Needs::Everything(calls),
	)
	.await?;
	// It may have ended, or lost its lease, while the trial ran.
	repo.admit(outside, authority).await?;
	Ok(report)
}

/// Run the workflow on one exact copy, including the real listing and
/// invocation paths. A missing server or a skipped Skill remains visible even
/// if the package as a whole loaded.
async fn try_out(
	outside: &mut OutsideTx,
	host: &dyn PluginTrialHost,
	by: Caller,
	package: &AgentPluginRef,
	files: &[PluginFile],
	needs: Needs,
) -> Result<CheckReport> {
	let (loaded, found) = read(&package.source, files)?;
	if found != *package {
		return Err(Error::Conflict("Plugin package changed".into()));
	}
	for skill in &loaded.skills {
		skills::validate(&skill.attachment(&loaded.digest, &package.source))?;
	}
	let required = match needs {
		Needs::Exactly(required) => required,
		Needs::Everything(calls) => Required::everything(&loaded, calls),
	};
	let trial_id = Uuid::new_v4();
	let scope = SessionScope::Trial {
		place: match by {
			Caller::Tenant(access) => TrialPlace::Tenant(access.tenant_id()),
			Caller::Workspace(workspace, _) => TrialPlace::Workspace(workspace),
		},
		id: trial_id,
	};
	let sessions = host
		.isolate(outside, by, scope, package, files, &required.calls)
		.await?;
	let trial = exercise(outside, &sessions, trial_id, package, &required.calls).await;
	let local_close = if let Some(stdio) = sessions.stdio() {
		stdio.close(outside).await
	} else {
		Ok(())
	};
	sessions.close(outside, trial_id).await;
	local_close?;
	Ok(check::check(
		&loaded,
		&package.source,
		&required,
		&trial,
		Utc::now(),
	))
}

async fn exercise(
	outside: &mut OutsideTx,
	sessions: &Arc<dyn PluginSessions>,
	trial_id: Uuid,
	package: &AgentPluginRef,
	calls: &[TrialCall],
) -> Trial {
	let packages = std::slice::from_ref(package);
	let listed = list_servers(outside, sessions, trial_id, packages).await;
	let pinned = agent_plugin::pin(packages, &PluginSettings::new(), &listed, &BTreeSet::new());
	let mut trial = Trial {
		listed: listed
			.into_iter()
			.map(|((_, name), listing)| (name, listing))
			.collect(),
		called: Vec::new(),
	};
	for call in calls {
		let Some(tool) = pinned
			.servers
			.iter()
			.find(|s| s.server == call.server)
			.and_then(|s| s.tools.iter().find(|tool| tool.name == call.tool))
		else {
			continue;
		};
		if !jsonschema::validator_for(&tool.input_schema)
			.is_ok_and(|schema| schema.is_valid(&call.arguments))
		{
			trial.called.push((
				call.clone(),
				Err("trial arguments do not match the pinned tool".into()),
			));
			continue;
		}
		let server = PluginServer {
			plugin: package.name.clone(),
			digest: package.digest.clone(),
			server: call.server.clone(),
		};
		let key = Uuid::new_v4().to_string();
		let result = match package.servers.get(&call.server) {
			Some(McpServer::Remote(config)) => {
				sessions
					.call(
						outside,
						trial_id,
						&server,
						config,
						&tool.name,
						&tool.schema_digest,
						false,
						call.arguments.clone(),
						&key,
						None,
					)
					.await
			}
			Some(McpServer::Stdio(config)) => {
				let Some(stdio) = sessions.stdio() else {
					continue;
				};
				stdio
					.call(
						outside,
						trial_id,
						&server,
						config,
						&tool.name,
						&tool.schema_digest,
						false,
						call.arguments.clone(),
						&key,
					)
					.await
			}
			None => continue,
		};
		// A local server has no Secret that its words could tell. A remote one may.
		let words = match (&result, package.servers.get(&call.server)) {
			(Ok(answer), Some(McpServer::Stdio(_))) => words_of(answer),
			_ => String::new(),
		};
		let passed = result
			.is_ok_and(|v| matches!(AgentResult::from_transport(v), AgentResult::Done { data } if data["content"].is_array()));
		trial.called.push((
			call.clone(),
			passed.then_some(()).ok_or_else(|| match words.as_str() {
				"" => "trial call failed".to_owned(),
				words => format!("trial call failed: {words}"),
			}),
		));
	}
	trial
}

/// What a server says about a call that failed, so that whoever wrote the server can repair it.
fn words_of(answer: &Value) -> String {
	let texts = answer["content"].as_array().into_iter().flatten();
	texts
		.filter_map(|part| part["text"].as_str())
		.chain(answer["error"]["message"].as_str())
		.flat_map(str::chars)
		.take(MAX_CAUSE)
		.collect()
}

/// The version that the caller must use for a later conditional save.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataSnapshot {
	pub version: i64,
	pub files: Vec<PluginFile>,
}

#[derive(Clone, Copy)]
pub struct DataKey<'a> {
	pub workspace_id: WorkspaceId,
	pub agent_id: &'a str,
	pub plugin_id: PluginId,
}

/// The Plugin is the Tenant's. Its data belongs to one Agent in one Workspace.
pub struct StoredData {
	/// Who asked for it.
	pub by: Current,
	pub workspace: Workspace,
	pub plugin: TenantPlugin,
	pub data: Option<PluginData>,
}

impl DataKey<'_> {
	fn admit(self, stored: &StoredData, now: DateTime<Utc>) -> Result<()> {
		let StoredData {
			by,
			workspace,
			plugin,
			data,
		} = stored;
		let is_other_agent = match by.actor() {
			Actor::Person(access) => {
				access.within(self.workspace_id)?;
				false
			}
			Actor::Run(run, authority) => {
				run.admits_work_on(self.workspace_id, run.task_id, authority, now)
					.map_err(aidash_domain::Error::from)?;
				run.agent_id != self.agent_id
			}
		};
		if workspace.id != self.workspace_id
			|| plugin.id != self.plugin_id
			|| plugin.tenant_id != workspace.tenant_id
			|| self.agent_id.is_empty()
			|| is_other_agent
			|| data.as_ref().is_some_and(|data| {
				data.workspace_id != self.workspace_id
					|| data.agent_id != self.agent_id
					|| data.plugin_id != self.plugin_id
			}) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if !plugin.enabled || plugin.saved_by.is_none() {
			return Err(aidash_domain::Error::from(PluginRefusal::NotEnabled).into());
		}
		if !plugin.keeps_data {
			return Err(aidash_domain::Error::from(PluginRefusal::DataNotKept).into());
		}
		Ok(())
	}

	async fn read(self, repo: &dyn PluginRepository, by: Principal) -> Result<StoredData> {
		let stored = repo.data(by, self).await?;
		self.admit(&stored, Utc::now())?;
		Ok(stored)
	}
}

pub async fn load_data(
	repo: &dyn PluginRepository,
	by: Principal,
	key: DataKey<'_>,
) -> Result<DataSnapshot> {
	let Some(data) = key.read(repo, by).await?.data else {
		return Ok(DataSnapshot::default());
	};
	let files = data
		.files()
		.ok_or_else(|| Error::Conflict("Plugin data is damaged".into()))?;
	Ok(DataSnapshot {
		version: data.version,
		files,
	})
}

pub async fn save_data(
	repo: &dyn PluginRepository,
	by: Principal,
	key: DataKey<'_>,
	expected_version: i64,
	files: &[PluginFile],
) -> Result<i64> {
	let StoredData {
		by: current,
		workspace,
		plugin,
		data,
	} = key.read(repo, by).await?;
	let next = PluginData::save(
		data.as_ref(),
		PluginUse::of(&plugin, &workspace, key.agent_id)?,
		current.actor(),
		expected_version,
		files,
		Utc::now(),
	)?;
	repo.compare_and_save(by, expected_version, &next).await?;
	Ok(next.version)
}

#[cfg(test)]
mod tests;
