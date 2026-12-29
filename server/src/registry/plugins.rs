//! Pinned package bytes and per-Agent data are independent. Testing updates
//! only a report. Enabling and keeping data require a person's explicit edit.
use super::*;
use crate::models::{Artifacts, PluginData as Data, Plugins};
use aidash_domain::{
	Artifact, ArtifactVersionRef, PluginData, PluginSource, WorkspacePlugin,
	agent_plugin::{self, AgentPluginRef, CheckReport, PluginFile, check::Required},
	ids::PluginId,
	workspace::Access,
};
use aidash_integrations::marketplace::{self, ArtifactFiles};
use app::plugins::{self, DataKey, Package, PluginRepository};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
	path: String,
	content_base64: String,
}

fn decode(files: Vec<File>) -> Result<Vec<PluginFile>> {
	files
		.into_iter()
		.map(|f| {
			Ok(PluginFile {
				path: f.path,
				bytes: STANDARD
					.decode(&f.content_base64)
					.map_err(|_| invalid("invalid Plugin file encoding"))?,
			})
		})
		.collect()
}

fn unpack(row: &Plugins) -> Result<WorkspacePlugin> {
	let package: AgentPluginRef = serde_json::from_value(row.manifest["package"].clone())?;
	if package.digest != row.package_sha256 || package.source.to_string() != row.source_ref {
		return Err(Error::Conflict("Plugin digest or source changed".into()));
	}
	package.validate()?;
	Ok(WorkspacePlugin {
		id: row.id.into(),
		workspace_id: row.workspace_id.into(),
		package,
		saved_by: row.saved_by.map(Into::into),
		enabled: row.enabled,
		keeps_data: row.keeps_data,
		last_check: row
			.validation_report
			.clone()
			.map(serde_json::from_value)
			.transpose()?,
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

fn validate(plugin: &WorkspacePlugin, files: &[PluginFile]) -> Result<()> {
	let loaded = agent_plugin::load(files).map_err(aidash_domain::Error::from)?;
	if AgentPluginRef::of(&loaded, &plugin.package.source) != plugin.package {
		return Err(Error::Conflict("Plugin package changed".into()));
	}
	Ok(())
}

async fn pinned(tx: &mut Tx, ws: WorkspaceId, id: PluginId) -> Result<Plugins> {
	Plugins::objects()
		.filter(Plugins::field_workspace_id().eq(ws.get()))
		.filter(Plugins::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| absent("Plugin"))
}

async fn current_data(
	tx: &mut Tx,
	actor: Principal,
	key: DataKey<'_>,
	now: DateTime<Utc>,
) -> Result<Option<PluginData>> {
	let ws = key.workspace_id;
	let owner = actor.check(tx, ws, now).await?;
	let plugin = pinned(tx, ws, key.plugin_id).await?;
	if !plugin.enabled
		|| !plugin.keeps_data
		|| plugin.saved_by.is_none()
		|| key.agent_id.is_empty()
		|| matches!(actor, Principal::Run(_)) && owner != key.agent_id
	{
		return Err(denied());
	}
	Ok(Data::objects()
		.filter(Data::field_workspace_id().eq(ws.get()))
		.filter(Data::field_plugin_id().eq(key.plugin_id.get()))
		.filter(Data::field_agent_id().eq(key.agent_id.to_owned()))
		.all_with_executor(tx)
		.await?
		.pop()
		.map(|r| PluginData {
			workspace_id: ws,
			agent_id: r.agent_id,
			plugin_id: key.plugin_id,
			version: r.version,
			payload: r.payload,
			payload_sha256: r.payload_sha256,
			updated_at: r.updated_at,
		}))
}

#[derive(Deserialize)]
struct Distribution {
	endpoint: String,
	connection_id: Uuid,
	owner_account_id: Uuid,
	workspace_id: WorkspaceId,
	personal_owner: Option<IdentityId>,
	secret_file: PathBuf,
}

async fn marketplace(workspace: WorkspaceId) -> app::Result<marketplace::Client> {
	let unavailable = || app::Error::Unavailable("Marketplace is not connected".into());
	let settings = std::env::var_os("AIDASH_MARKETPLACE_SETTINGS").ok_or_else(unavailable)?;
	let bytes = tokio::fs::read(settings).await.map_err(|_| unavailable())?;
	let rows: Vec<Distribution> = serde_json::from_slice(&bytes)?;
	let row = rows
		.into_iter()
		.find(|r| r.workspace_id == workspace)
		.ok_or_else(unavailable)?;
	marketplace::Client::new(
		&row.endpoint,
		marketplace::Connection {
			connection_id: row.connection_id,
			owner_account_id: row.owner_account_id,
			workspace_id: workspace,
			personal_owner: row.personal_owner,
			secret_file: row.secret_file,
		},
	)
}

// Read regular files in memory. Never extract an untrusted entry onto disk.
fn archive(bytes: &[u8]) -> Result<Vec<PluginFile>> {
	let input: Box<dyn Read + '_> = if bytes.starts_with(&[31, 139]) {
		Box::new(flate2::read::GzDecoder::new(bytes))
	} else {
		Box::new(bytes)
	};
	let damaged = |_: std::io::Error| invalid("invalid Plugin tar archive");
	let mut tar = tar::Archive::new(input.take(16 * 1024 * 1024));
	let mut remaining = 8 * 1024 * 1024_u64;
	let mut files = vec![];
	for (index, entry) in tar.entries().map_err(damaged)?.enumerate() {
		let mut entry = entry.map_err(damaged)?;
		let kind = entry.header().entry_type();
		if index >= 1024 || !(kind.is_file() || kind.is_dir()) || entry.size() > remaining {
			return Err(invalid("unacceptable Plugin entry or package size"));
		}
		if kind.is_dir() {
			continue;
		}
		if files.len() >= 512 {
			return Err(invalid("too many Plugin files"));
		}
		let path = entry
			.path()
			.map_err(damaged)?
			.to_str()
			.ok_or_else(|| invalid("invalid Plugin path"))?
			.trim_start_matches("./")
			.to_owned();
		remaining -= entry.size();
		let mut bytes = Vec::new();
		entry.read_to_end(&mut bytes).map_err(damaged)?;
		files.push(PluginFile { path, bytes });
	}
	Ok(files)
}

#[async_trait]
impl ArtifactFiles for Store {
	async fn published(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Actor<'_>,
		version: ArtifactVersionRef,
	) -> app::Result<(Artifact, Vec<PluginFile>)> {
		let actor = Principal::of(by, workspace)?;
		let artifact = self
			.transact(outside, workspace, move |state, now| {
				match actor {
					Principal::Person(person) => {
						state.access(person)?;
					}
					Principal::Run(auth) => {
						state.participant(auth, now)?;
					}
				}
				state
					.tasks
					.values()
					.filter(|task| !task.withdrawn.contains(&version))
					.flat_map(|task| &task.artifacts)
					.find(|item| item.reference() == version && item.workspace_id == workspace)
					.cloned()
					.ok_or_else(|| app::Error::NotFound("Artifact version".into()))
			})
			.await?;
		let bytes = crate::tasks::content(self, outside, &artifact).await?;
		let files = archive(&bytes)?;
		PluginSource::of_artifact(workspace, &artifact, &files)?;
		Ok((artifact, files))
	}
}

#[async_trait]
impl PluginRepository for Store {
	async fn package(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		by: Actor<'_>,
		source: &PluginSource,
	) -> app::Result<Package> {
		let actor = Principal::of(by, ws)?;
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				actor.check(tx, ws, now).await?;
				Ok(())
			})
			.await?;
		let marketplace = if matches!(source, PluginSource::Marketplace { .. }) {
			Some(marketplace(ws).await?)
		} else {
			None
		};
		marketplace::Sources {
			marketplace,
			artifacts: Arc::new(self.clone()),
		}
		.package(outside, ws, by, source)
		.await
	}

	async fn insert(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		files: &[PluginFile],
	) -> app::Result<WorkspacePlugin> {
		let ws = plugin.workspace_id;
		let actor = Principal::of(by, ws)?;
		validate(plugin, files)?;
		let package = &plugin.package;
		let (kind, artifact_id, artifact_version) = match &package.source {
			PluginSource::Marketplace { .. } => ("marketplace", None, None),
			PluginSource::Github { .. } => ("github", None, None),
			PluginSource::Artifact {
				artifact_id,
				version,
			} => ("artifact", Some(artifact_id.get()), Some(*version)),
		};
		let files = files
			.iter()
			.map(|f| json!({"path":f.path,"content_base64":STANDARD.encode(&f.bytes)}))
			.collect::<Vec<_>>();
		let manifest = json!({"package":package,"files":files});
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				actor.check(tx, ws, now).await?;
				if let (Some(id), Some(version)) = (artifact_id, artifact_version)
					&& !Artifacts::objects()
						.filter(Artifacts::field_workspace_id().eq(ws.get()))
						.filter(Artifacts::field_id().eq(id))
						.filter(Artifacts::field_version().eq(version))
						.all_with_executor(tx)
						.await?
						.iter()
						.any(|a| a.withdrawn_at.is_none())
				{
					return Err(absent("Artifact version"));
				}
				if let Some(row) = Plugins::objects()
					.filter(Plugins::field_workspace_id().eq(ws.get()))
					.filter(Plugins::field_package_sha256().eq(package.digest.clone()))
					.all_with_executor(tx)
					.await?
					.pop()
				{
					let current = unpack(&row)?;
					if current.package != *package {
						return Err(Error::Conflict("Plugin source changed".into()));
					}
					return Ok(current);
				}
				let row = Plugins {
					id: plugin.id.get(),
					workspace_id: ws.get(),
					name: package.name.as_str().into(),
					version: package.version.clone(),
					source_kind: kind.into(),
					source_ref: package.source.to_string(),
					artifact_id,
					artifact_version,
					package_sha256: package.digest.clone(),
					manifest,
					validation_report: None,
					validated_at: None,
					enabled: false,
					keeps_data: false,
					saved_by: None,
					created_at: now,
					updated_at: now,
				};
				row.add(tx).await?;
				unpack(&row)
			})
			.await
			.map_err(Into::into)
	}

	async fn get(
		&self,
		ws: WorkspaceId,
		by: Actor<'_>,
		id: PluginId,
	) -> app::Result<WorkspacePlugin> {
		let actor = Principal::of(by, ws)?;
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				actor.check(tx, ws, now).await?;
				unpack(&pinned(tx, ws, id).await?)
			})
		})
		.await
	}

	async fn list(&self, ws: WorkspaceId, by: Actor<'_>) -> app::Result<Vec<WorkspacePlugin>> {
		let actor = Principal::of(by, ws)?;
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				actor.check(tx, ws, now).await?;
				Plugins::rows(tx, ws.get())
					.await?
					.iter()
					.map(unpack)
					.collect()
			})
		})
		.await
	}

	async fn pinned_files(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
	) -> app::Result<Vec<PluginFile>> {
		let ws = plugin.workspace_id;
		let actor = Principal::of(by, ws)?;
		let row = self
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				actor.check(tx, ws, now).await?;
				pinned(tx, ws, plugin.id).await
			})
			.await?;
		if unpack(&row)?.package != plugin.package {
			return Err(denied().into());
		}
		let files = decode(serde_json::from_value(row.manifest["files"].clone())?)?;
		validate(plugin, &files)?;
		Ok(files)
	}

	async fn record_check(
		&self,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		report: &CheckReport,
	) -> app::Result<()> {
		let ws = plugin.workspace_id;
		let actor = Principal::of(by, ws)?;
		let (id, report) = (plugin.id, report.clone());
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				actor.check(tx, ws, now).await?;
				let mut row = pinned(tx, ws, id).await?;
				if row.package_sha256 != report.digest {
					return Err(denied());
				}
				if row
					.validated_at
					.is_none_or(|date| date <= report.checked_at)
				{
					row.validation_report = Some(json!(report));
					row.validated_at = Some(crate::database::postgres_timestamp(report.checked_at));
					row.updated_at = now;
					row.put(tx).await?;
				}
				Ok(())
			})
		})
		.await
	}

	async fn settings(&self, by: Access, plugin: &WorkspacePlugin) -> app::Result<()> {
		let ws = plugin.workspace_id;
		by.within(ws)?;
		let plugin = plugin.clone();
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				Principal::Person(by.identity_id())
					.check(tx, ws, now)
					.await?;
				let mut row = pinned(tx, ws, plugin.id).await?;
				if unpack(&row)?.package != plugin.package {
					return Err(denied());
				}
				if plugin.enabled {
					row.saved_by.get_or_insert(by.identity_id().get());
				}
				row.enabled = plugin.enabled;
				row.keeps_data = plugin.keeps_data;
				row.updated_at = now;
				row.put(tx).await
			})
		})
		.await
	}

	async fn data(
		&self,
		by: Actor<'_>,
		plugin: &WorkspacePlugin,
		agent_id: &str,
	) -> app::Result<Option<PluginData>> {
		let ws = plugin.workspace_id;
		let actor = Principal::of(by, ws)?;
		let (agent_id, plugin_id) = (agent_id.to_owned(), plugin.id);
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				current_data(
					tx,
					actor,
					DataKey {
						workspace_id: ws,
						plugin_id,
						agent_id: &agent_id,
					},
					now,
				)
				.await
			})
		})
		.await
	}

	async fn compare_and_save(
		&self,
		by: Actor<'_>,
		expected: i64,
		data: &PluginData,
	) -> app::Result<()> {
		let ws = data.workspace_id;
		let actor = Principal::of(by, ws)?;
		if data.files().is_none() || expected.checked_add(1) != Some(data.version) {
			return Err(app::Error::Invalid("invalid Plugin data".into()));
		}
		let next = data.clone();
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				let key = DataKey {
					workspace_id: ws,
					plugin_id: next.plugin_id,
					agent_id: &next.agent_id,
				};
				let current = current_data(tx, actor, key, now)
					.await?
					.map_or(0, |d| d.version);
				if expected != current {
					return Err(Error::Conflict(format!(
						"current Plugin data version is {current}"
					)));
				}
				let row = Data {
					workspace_id: ws.get(),
					agent_id: next.agent_id,
					plugin_id: next.plugin_id.get(),
					version: next.version,
					payload: next.payload,
					payload_sha256: next.payload_sha256,
					updated_at: now,
				};
				if current == 0 {
					row.add(tx).await
				} else {
					row.put(tx).await
				}
			})
		})
		.await
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
	source: PluginSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enable {
	keeps_data: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
	expected_version: i64,
	files: Vec<File>,
}

pub(super) async fn route(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	by: Actor<'_>,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("GET", ["plugins"]) => Ok(json!(PluginRepository::list(store, ws, by).await?)),
		("POST", ["plugins"]) => {
			let body: New = serde_json::from_value(req.json()?)?;
			Ok(json!(
				plugins::pin(outside, store, ws, by, body.source).await?
			))
		}
		("POST", ["plugins", plugin, "enable"]) => {
			let Actor::Person(person) = by else {
				return Err(denied());
			};
			let body: Enable = serde_json::from_value(req.json()?)?;
			let plugin_id = id(plugin)?.into();
			plugins::save_and_enable(store, person, plugin_id, body.keeps_data).await?;
			Ok(json!(
				PluginRepository::get(store, ws, by, plugin_id).await?
			))
		}
		("POST", ["plugins", plugin, "test"]) => {
			let required: Required = serde_json::from_value(req.json()?)?;
			let host = super::trial::host(store, &required)?;
			Ok(json!(
				plugins::test(outside, store, &host, ws, by, id(plugin)?.into(), &required).await?
			))
		}
		(method @ ("GET" | "PUT"), ["plugin-data", agent_id, plugin]) => {
			let key = DataKey {
				workspace_id: ws,
				agent_id,
				plugin_id: id(plugin)?.into(),
			};
			if method == "PUT" {
				let input: Write = serde_json::from_value(req.json()?)?;
				plugins::save_data(
					store,
					by,
					key,
					input.expected_version,
					&decode(input.files)?,
				)
				.await?;
			}
			let pin = PluginRepository::get(store, ws, by, key.plugin_id).await?;
			let current = store.data(by, &pin, agent_id).await?;
			let updated_at = current.as_ref().map(|d| d.updated_at);
			let version = current.as_ref().map_or(0, |d| d.version);
			let files = match current {
				Some(data) => data
					.files()
					.ok_or_else(|| Error::Conflict("Plugin data is damaged".into()))?,
				None => vec![],
			};
			let summary = files
				.iter()
				.map(|file| json!({"path":file.path,"size_bytes":file.bytes.len()}))
				.collect::<Vec<_>>();
			Ok(
				json!({"agent_id":agent_id,"plugin_id":key.plugin_id,"version":version,"files":summary,"updated_at":updated_at}),
			)
		}
		_ => Err(absent("route")),
	}
}
