//! Pinning, exercising and saving one exact Plugin copy (ADR 0286).
use crate::{
	Error, OutsideTx, Result,
	plugin_tools::list_servers,
	ports::tools::{PluginServer, PluginSessions, SessionScope},
};
use aidash_domain::{
	Artifact, ForbiddenReason, PluginData, PluginSource, WorkspaceId, WorkspacePlugin,
	agent_plugin::{
		self, AgentPluginRef, CheckReport, LoadedPlugin, McpServer, PluginFile, PluginRefusal,
		PluginSettings,
		check::{self, Required, Trial, TrialCall},
	},
	agent_result::AgentResult,
	capabilities::skills,
	ids::PluginId,
	task::Actor,
	workspace::Access,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// Fetching does not confer authority. For Artifact sources the repository
/// returns the current published version as well as the unpacked bytes.
pub struct Package {
	pub files: Vec<PluginFile>,
	pub artifact: Option<Artifact>,
}

impl Package {
	fn load(&self, workspace: WorkspaceId, source: &PluginSource) -> Result<LoadedPlugin> {
		source.validate()?;
		if matches!(source, PluginSource::Artifact { .. }) {
			let artifact = self
				.artifact
				.as_ref()
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			if PluginSource::of_artifact(workspace, artifact, &self.files)? != *source {
				return Err(Error::Conflict("wrong Artifact version".into()));
			}
		}
		Ok(agent_plugin::load(&self.files).map_err(aidash_domain::Error::from)?)
	}
}

/// All methods require *current* membership or a live Run generation in the
/// given Workspace. The pinned bytes are retained under their tree digest.
/// Store the report alone on check, and the settings alone on a human edit.
#[async_trait]
pub trait PluginRepository: Send + Sync {
	async fn package(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Actor<'_>,
		source: &PluginSource,
	) -> Result<Package>;
	async fn insert(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		files: &[PluginFile],
	) -> Result<WorkspacePlugin>;
	async fn get(
		&self,
		workspace: WorkspaceId,
		by: Actor<'_>,
		id: PluginId,
	) -> Result<WorkspacePlugin>;
	async fn list(&self, workspace: WorkspaceId, by: Actor<'_>) -> Result<Vec<WorkspacePlugin>>;
	async fn pinned_files(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
	) -> Result<Vec<PluginFile>>;
	async fn record_check(
		&self,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		report: &CheckReport,
	) -> Result<()>;
	async fn settings(&self, by: Access, plugin: &WorkspacePlugin) -> Result<()>;
	async fn data(
		&self,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		agent_id: &str,
	) -> Result<Option<PluginData>>;
	/// In one transaction recheck enablement, opt-in, current actor and the
	/// version of (workspace_id, agent_id, plugin_id). Zero means insert-only.
	/// A racing writer must see a conflict with the winner's version.
	async fn compare_and_save(
		&self,
		by: Actor<'_>,
		expected_version: i64,
		data: &PluginData,
	) -> Result<()>;
}

/// Creates fresh, disposable sessions. Only this package is available to this
/// trial. The host enforces Workspace Connection and consent checks on each
/// request, closes local and remote sessions together and discards trial data.
#[async_trait]
pub trait PluginTrialHost: Send + Sync {
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		scope: SessionScope,
		plugin: &WorkspacePlugin,
		files: &[PluginFile],
	) -> Result<Arc<dyn PluginSessions>>;
}

pub async fn pin(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	workspace: WorkspaceId,
	by: Actor<'_>,
	source: PluginSource,
) -> Result<WorkspacePlugin> {
	by.within(workspace, Utc::now())?;
	source.validate()?;
	let package = repo.package(outside, workspace, by, &source).await?;
	let loaded = package.load(workspace, &source)?;
	let plugin = WorkspacePlugin::pin(
		Uuid::now_v7().into(),
		workspace,
		AgentPluginRef::of(&loaded, &source),
		by,
		Utc::now(),
	)?;
	let stored = repo.insert(outside, by, &plugin, &package.files).await?;
	if stored.workspace_id != workspace || stored.package != plugin.package {
		return Err(Error::Conflict(
			"pinned Plugin differs from its requested source".into(),
		));
	}
	Ok(stored)
}

pub async fn save_and_enable(
	repo: &dyn PluginRepository,
	by: Access,
	id: PluginId,
	keep_data: bool,
) -> Result<WorkspacePlugin> {
	let mut plugin = repo.get(by.workspace_id(), Actor::Person(by), id).await?;
	if plugin.id != id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let now = Utc::now();
	plugin.save_and_enable(by, now)?;
	plugin.keep_data(by, keep_data, now)?;
	repo.settings(by, &plugin).await?;
	Ok(plugin)
}

pub async fn disable(repo: &dyn PluginRepository, by: Access, id: PluginId) -> Result<()> {
	let mut plugin = repo.get(by.workspace_id(), Actor::Person(by), id).await?;
	if plugin.id != id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	plugin.disable(by, Utc::now())?;
	repo.settings(by, &plugin).await
}

/// Run the workflow on the pinned copy, including the real listing and
/// invocation paths. A missing server or a skipped Skill remains visible even
/// if the package as a whole loaded.
pub async fn test(
	outside: &mut OutsideTx,
	repo: &dyn PluginRepository,
	host: &dyn PluginTrialHost,
	workspace: WorkspaceId,
	by: Actor<'_>,
	id: PluginId,
	required: &Required,
) -> Result<CheckReport> {
	by.within(workspace, Utc::now())?;
	let mut plugin = repo.get(workspace, by, id).await?;
	if plugin.id != id || plugin.workspace_id != workspace {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let files = repo.pinned_files(outside, by, &plugin).await?;
	let loaded = agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
	if AgentPluginRef::of(&loaded, &plugin.package.source) != plugin.package {
		return Err(Error::Conflict("Plugin package changed".into()));
	}
	for skill in &loaded.skills {
		skills::validate(&skill.attachment(&loaded.digest, &plugin.package.source))?;
	}
	let trial_id = Uuid::new_v4();
	let scope = SessionScope::Trial {
		workspace_id: workspace,
		id: trial_id,
	};
	let sessions = host.isolate(outside, by, scope, &plugin, &files).await?;
	let trial = exercise(
		outside,
		&sessions,
		trial_id,
		&plugin.package,
		&required.calls,
	)
	.await;
	let local_close = if let Some(stdio) = sessions.stdio() {
		stdio.close(outside).await
	} else {
		Ok(())
	};
	sessions.close(outside, trial_id).await;
	local_close?;
	let now = Utc::now();
	by.within(workspace, now)?;
	let report = check::check(&loaded, &plugin.package.source, required, &trial, now);
	plugin.checked(report.clone())?;
	repo.record_check(by, &plugin, &report).await?;
	Ok(report)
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
		let passed = result
			.is_ok_and(|v| matches!(AgentResult::from_transport(v), AgentResult::Done { data } if data["content"].is_array()));
		trial.called.push((
			call.clone(),
			passed
				.then_some(())
				.ok_or_else(|| "trial call failed".to_owned()),
		));
	}
	trial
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

impl DataKey<'_> {
	fn admit(self, plugin: &WorkspacePlugin, by: Actor<'_>, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id, now)?;
		if plugin.id != self.plugin_id
			|| plugin.workspace_id != self.workspace_id
			|| self.agent_id.is_empty()
			|| matches!(by, Actor::Run(run,_) if run.agent_id != self.agent_id)
		{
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
	async fn read(
		self,
		repo: &dyn PluginRepository,
		by: Actor<'_>,
	) -> Result<(WorkspacePlugin, Option<PluginData>)> {
		by.within(self.workspace_id, Utc::now())?;
		let plugin = repo.get(self.workspace_id, by, self.plugin_id).await?;
		self.admit(&plugin, by, Utc::now())?;
		let data = repo.data(by, &plugin, self.agent_id).await?;
		if data.as_ref().is_some_and(|d| {
			d.workspace_id != self.workspace_id
				|| d.agent_id != self.agent_id
				|| d.plugin_id != self.plugin_id
		}) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok((plugin, data))
	}
}

pub async fn load_data(
	repo: &dyn PluginRepository,
	by: Actor<'_>,
	key: DataKey<'_>,
) -> Result<DataSnapshot> {
	let (_, data) = key.read(repo, by).await?;
	let Some(data) = data else {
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
	by: Actor<'_>,
	key: DataKey<'_>,
	expected_version: i64,
	files: &[PluginFile],
) -> Result<i64> {
	let (plugin, current) = key.read(repo, by).await?;
	if current.as_ref().map_or(0, |d| d.version) != expected_version {
		return Err(Error::Conflict(format!(
			"current Plugin data version is {}",
			current.as_ref().map_or(0, |d| d.version)
		)));
	}
	let next = PluginData::save(
		current.as_ref(),
		&plugin,
		key.agent_id,
		by,
		expected_version,
		files,
		Utc::now(),
	)?;
	repo.compare_and_save(by, expected_version, &next).await?;
	Ok(next.version)
}

#[cfg(test)]
mod tests;
