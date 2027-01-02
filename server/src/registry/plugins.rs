//! Pinned package bytes and per-Agent data are independent. Testing updates
//! only a report. Enabling and keeping data require a person's explicit edit.
use super::*;
use crate::models::{PluginData as Data, TenantPlugins as Plugins};
use aidash_domain::{
	Artifact, ArtifactVersionRef, PluginData, PluginSource, TenantPlugin,
	agent_plugin::{self, AgentPluginRef, CheckReport, PluginFile, check::Required},
	ids::PluginId,
};
use aidash_integrations::marketplace;
use app::plugins::{self, DataKey, Needs, PluginRepository, StoredData};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt::db::orm::Model;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf};

#[derive(Serialize, Deserialize)]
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

fn unpack(row: &Plugins) -> Result<TenantPlugin> {
	let package: AgentPluginRef = serde_json::from_value(row.manifest["package"].clone())?;
	if package.digest != row.digest || json!(package.source) != row.source {
		return Err(Error::Conflict("Plugin digest or source changed".into()));
	}
	package.validate()?;
	Ok(TenantPlugin {
		id: row.id.into(),
		tenant_id: row.tenant_id.into(),
		package,
		saved_by: row.saved_by.map(Into::into),
		enabled: row.enabled,
		keeps_data: row.keeps_data,
		last_check: row
			.check_report
			.clone()
			.map(serde_json::from_value)
			.transpose()?,
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

fn validate(plugin: &TenantPlugin, files: &[PluginFile]) -> Result<()> {
	let loaded = agent_plugin::load(files).map_err(aidash_domain::Error::from)?;
	if AgentPluginRef::of(&loaded, &plugin.package.source) != plugin.package {
		return Err(Error::Conflict("Plugin package changed".into()));
	}
	Ok(())
}

async fn pinned(tx: &mut Tx, tenant: TenantId, id: PluginId) -> Result<Plugins> {
	Plugins::objects()
		.filter(Plugins::field_tenant_id().eq(tenant.get()))
		.filter(Plugins::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| absent("Plugin"))
}

/// The Plugin, the Workspace and what the Agent's Runs keep there, while `by` may use it.
async fn stored(
	tx: &mut Tx,
	by: Principal,
	key: DataKey<'_>,
	now: DateTime<Utc>,
) -> Result<StoredData> {
	let ws = key.workspace_id;
	let by = participant(tx, ws, by, now).await?;
	let workspace = tenants::read_workspace(tx, ws).await?;
	let plugin = unpack(&pinned(tx, workspace.tenant_id, key.plugin_id).await?)?;
	if key.agent_id.is_empty()
		|| matches!(&by, Current::Run(run, _) if run.agent_id != key.agent_id)
	{
		return Err(denied());
	}
	let data = Data::objects()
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
		});
	Ok(StoredData {
		by,
		workspace,
		plugin,
		data,
	})
}

#[derive(Deserialize)]
struct Distribution {
	endpoint: String,
	connection_id: Uuid,
	owner_account_id: Uuid,
	tenant_id: TenantId,
	personal_owner: Option<IdentityId>,
	secret_file: PathBuf,
}

pub(crate) async fn marketplace_client(tenant: TenantId) -> app::Result<marketplace::Client> {
	marketplace(tenant).await
}

async fn marketplace(tenant: TenantId) -> app::Result<marketplace::Client> {
	let unavailable = || app::Error::Unavailable("Marketplace is not connected".into());
	let settings = std::env::var_os("AIDASH_MARKETPLACE_SETTINGS").ok_or_else(unavailable)?;
	let bytes = tokio::fs::read(settings).await.map_err(|_| unavailable())?;
	let rows: Vec<Distribution> = serde_json::from_slice(&bytes)?;
	let row = rows
		.into_iter()
		.find(|r| r.tenant_id == tenant)
		.ok_or_else(unavailable)?;
	marketplace::Client::new(
		&row.endpoint,
		marketplace::Connection {
			connection_id: row.connection_id,
			owner_account_id: row.owner_account_id,
			tenant_id: tenant,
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

/// Do `work` in a task of its own, for the ports that have no OutsideTx to lend.
async fn alone<T: Send + 'static>(
	store: &Store,
	work: impl for<'a> FnOnce(Store, &'a mut OutsideTx) -> BoxFuture<'a, app::Result<T>>
	+ Send
	+ 'static,
) -> app::Result<T> {
	let store = store.clone();
	try_isolated_root(move |outside| work(store, outside))
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
}

/// The bytes that are kept for a pinned copy. They belong to the Registry, so that the Workspace an
/// Artifact came from can go.
fn pack(files: &[PluginFile]) -> Result<Vec<u8>> {
	let files: Vec<_> = files
		.iter()
		.map(|file| File {
			path: file.path.clone(),
			content_base64: STANDARD.encode(&file.bytes),
		})
		.collect();
	Ok(serde_json::to_vec(&files)?)
}

#[async_trait]
impl PluginRepository for Store {
	async fn package(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		source: &PluginSource,
	) -> app::Result<Vec<PluginFile>> {
		administrate(self, outside, by, async |_, _| Ok(())).await?;
		let marketplace = if matches!(source, PluginSource::Marketplace { .. }) {
			Some(marketplace(by.tenant_id()).await?)
		} else {
			None
		};
		marketplace::Sources { marketplace }
			.package(outside, by, source)
			.await
	}

	async fn admit(&self, outside: &mut OutsideTx, run: RunAuthority) -> app::Result<()> {
		self.read_workspace(outside, run.workspace_id, move |state, now| {
			state.reader(run, now).map(drop)
		})
		.await
	}

	async fn artifact(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Principal,
		version: ArtifactVersionRef,
	) -> app::Result<(Artifact, Vec<PluginFile>)> {
		let (artifact, bytes) =
			crate::tasks::read_version(self, outside, workspace, by, version).await?;
		let files = archive(&bytes)?;
		PluginSource::of_artifact(workspace, &artifact, &files)?;
		Ok((artifact, files))
	}

	async fn insert(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		plugin: &TenantPlugin,
		files: &[PluginFile],
	) -> app::Result<TenantPlugin> {
		by.within(plugin.tenant_id)?;
		validate(plugin, files)?;
		// Extract lockfile inventory, optionally scan via inspector, and gate against DependencyPolicy
		// before storing the package in the Registry (`PO.md`).
		let loaded = agent_plugin::load(files).map_err(aidash_domain::Error::from)?;
		let inventory = aidash_domain::dependency_policy::plugin_inventory(
			&loaded,
			files,
			&plugin.package.source,
		);
		let bytes = pack(files)?;
		let mut matches = Vec::new();
		let mut scan = None;
		let mut malware = false;
		if let Some(inspector) = &self.inspector {
			let sha = aidash_domain::digest::raw_hex_sha256(&bytes);
			if let Ok(file_res) = inspector.inspect_file(outside, &sha, bytes.clone()).await {
				matches = file_res.matches;
				malware = matches!(
					file_res.scan.verdict,
					aidash_domain::dependency_policy::FileVerdict::Malware { .. }
				);
				scan = Some(file_res.scan);
			}
		}
		let subject = if matches!(
			&plugin.package.source,
			aidash_domain::agent_plugin::PluginSource::Marketplace { .. }
		) {
			aidash_domain::dependency_policy::Subject::Marketplace
		} else {
			aidash_domain::dependency_policy::Subject::AgentPlugin
		};
		let bare_digest = plugin
			.package
			.digest
			.strip_prefix("sha256:")
			.unwrap_or(&plugin.package.digest)
			.to_owned();
		let evidence = aidash_domain::dependency_policy::Evidence {
			subject,
			sha256: bare_digest,
			inventory,
			matches,
			malware,
			scan,
			evaluated_at: Utc::now(),
			recalled: None,
		};
		let eval = crate::inspection::evaluate_and_record_evidence(
			self,
			outside,
			plugin.tenant_id,
			None,
			&evidence,
		)
		.await?;
		use aidash_domain::agent_result::Explain as _;
		match eval.decision {
			aidash_domain::dependency_policy::Decision::RejectMalware => {
				return Err(app::Error::Refused(
					aidash_domain::dependency_policy::DependencyRefusal::Malware
						.explain()
						.code()
						.as_str()
						.into(),
				));
			}
			aidash_domain::dependency_policy::Decision::Block => {
				return Err(app::Error::Refused(
					aidash_domain::dependency_policy::DependencyRefusal::Blocked
						.explain()
						.code()
						.as_str()
						.into(),
				));
			}
			aidash_domain::dependency_policy::Decision::ApprovalRequired => {
				return Err(app::Error::Refused(
					aidash_domain::dependency_policy::DependencyRefusal::ApprovalRequired
						.explain()
						.code()
						.as_str()
						.into(),
				));
			}
			aidash_domain::dependency_policy::Decision::Allow => {}
		}
		let kept = outside
			.exclusive(async || {
				self.blobs
					.put_stream(
						crate::store::registry::files_of(plugin.tenant_id),
						Box::pin(std::io::Cursor::new(bytes)),
					)
					.await
			})
			.await?;
		let package = &plugin.package;
		administrate(self, outside, by, async |tx, now| {
			if let Some(row) = Plugins::objects()
				.filter(Plugins::field_tenant_id().eq(plugin.tenant_id.get()))
				.filter(Plugins::field_digest().eq(package.digest.clone()))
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
				tenant_id: plugin.tenant_id.get(),
				name: package.name.as_str().into(),
				// The manifest says whether it has one. The column only takes a word.
				version: package
					.version
					.clone()
					.unwrap_or_else(|| "unversioned".into()),
				source: json!(package.source),
				digest: package.digest.clone(),
				package_blob_key: Some(kept.digest.to_string()),
				manifest: json!({"package":package}),
				check_report: None,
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
	}

	async fn get(&self, by: By, id: PluginId) -> app::Result<TenantPlugin> {
		let reader = Reader::from(by);
		alone(self, move |store, outside| {
			Box::pin(async move {
				reader
					.read(&store, outside, async |tx, tenant| {
						unpack(&pinned(tx, tenant, id).await?)
					})
					.await
			})
		})
		.await
	}

	async fn list(&self, by: By) -> app::Result<Vec<TenantPlugin>> {
		let reader = Reader::from(by);
		alone(self, move |store, outside| {
			Box::pin(async move {
				reader
					.read(&store, outside, async |tx, tenant| {
						Plugins::rows(tx, tenant.get())
							.await?
							.iter()
							.map(unpack)
							.collect()
					})
					.await
			})
		})
		.await
	}

	async fn pinned_files(
		&self,
		outside: &mut OutsideTx,
		by: By,
		plugin: &TenantPlugin,
	) -> app::Result<Vec<PluginFile>> {
		let row = Reader::from(by)
			.read(self, outside, async |tx, tenant| {
				if tenant != plugin.tenant_id {
					return Err(denied());
				}
				pinned(tx, tenant, plugin.id).await
			})
			.await?;
		if unpack(&row)?.package != plugin.package {
			return Err(denied().into());
		}
		let damaged = || app::Error::Conflict("Plugin package is damaged".into());
		let key: aidash_domain::capabilities::Digest = row
			.package_blob_key
			.as_deref()
			.and_then(|key| key.parse().ok())
			.ok_or_else(damaged)?;
		let bytes = outside
			.exclusive(async || {
				let mut kept = self
					.blobs
					.get(
						crate::store::registry::files_of(plugin.tenant_id),
						key,
						None,
					)
					.await?
					.ok_or_else(damaged)?;
				let mut bytes = Vec::new();
				tokio::io::AsyncReadExt::read_to_end(&mut kept, &mut bytes)
					.await
					.map_err(|_| damaged())?;
				Ok::<_, app::Error>(bytes)
			})
			.await?;
		let files = decode(serde_json::from_slice(&bytes)?)?;
		validate(plugin, &files)?;
		Ok(files)
	}

	async fn record_check(
		&self,
		by: TenantAccess,
		plugin: &TenantPlugin,
		report: &CheckReport,
	) -> app::Result<()> {
		by.within(plugin.tenant_id)?;
		let (id, report) = (plugin.id, report.clone());
		alone(self, move |store, outside| {
			Box::pin(async move {
				administrate(&store, outside, by, async |tx, now| {
					let mut row = pinned(tx, by.tenant_id(), id).await?;
					if row.digest != report.digest {
						return Err(denied());
					}
					if unpack(&row)?
						.last_check
						.is_none_or(|last| last.checked_at <= report.checked_at)
					{
						row.check_report = Some(json!(report));
						row.updated_at = now;
						row.put(tx).await?;
					}
					Ok(())
				})
				.await
			})
		})
		.await
	}

	async fn settings(&self, by: TenantAccess, plugin: &TenantPlugin) -> app::Result<()> {
		by.within(plugin.tenant_id)?;
		let plugin = plugin.clone();
		alone(self, move |store, outside| {
			Box::pin(async move {
				administrate(&store, outside, by, async |tx, now| {
					let mut row = pinned(tx, by.tenant_id(), plugin.id).await?;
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
				.await
			})
		})
		.await
	}

	async fn data(&self, by: Principal, key: DataKey<'_>) -> app::Result<StoredData> {
		let ws = key.workspace_id;
		let (agent_id, plugin_id) = (key.agent_id.to_owned(), key.plugin_id);
		alone(self, move |store, outside| {
			Box::pin(async move {
				let key = DataKey {
					workspace_id: ws,
					plugin_id,
					agent_id: &agent_id,
				};
				Ok(store
					.look(outside, ws, async |tx, now| stored(tx, by, key, now).await)
					.await?)
			})
		})
		.await
	}

	async fn compare_and_save(
		&self,
		by: Principal,
		expected: i64,
		data: &PluginData,
	) -> app::Result<()> {
		let ws = data.workspace_id;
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
				let StoredData { plugin, data, .. } = stored(tx, by, key, now).await?;
				if !plugin.enabled || !plugin.keeps_data || plugin.saved_by.is_none() {
					return Err(denied());
				}
				let current = data.map_or(0, |data| data.version);
				if expected != current {
					return Err(Error::Conflict(format!(
						"current Plugin data version is {current}"
					)));
				}
				let row = Data {
					workspace_id: ws.get(),
					tenant_id: plugin.tenant_id.get(),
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
	/// Where the Artifact is that becomes a Plugin.
	workspace_id: Option<WorkspaceId>,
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

/// The oldest first.
fn offered(mut plugins: Vec<TenantPlugin>) -> Vec<TenantPlugin> {
	plugins.sort_by_key(|plugin| (plugin.created_at, plugin.id));
	plugins
}

pub(super) async fn registry(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let caller = By::Tenant(by);
	match (req.method.as_str(), path) {
		("GET", ["plugins"]) => Reply::json(offered(PluginRepository::list(store, caller).await?)),
		("POST", ["plugins"]) => {
			let body: New = serde_json::from_value(req.json()?)?;
			let from = match (&body.source, body.workspace_id) {
				(PluginSource::Artifact { .. }, Some(workspace)) => {
					if store.scope(outside, workspace).await?.tenant() != Some(by.tenant_id().get())
					{
						return Err(absent("Workspace"));
					}
					let access = store
						.workspace_tx(outside, workspace, async |tx| {
							tenants::access(tx, workspace, by.identity_id()).await
						})
						.await?;
					Some(access)
				}
				(PluginSource::Artifact { .. }, None) => {
					return Err(invalid("An Artifact needs the Workspace that it is in"));
				}
				_ => None,
			};
			Reply::json(plugins::pin(outside, store, by, body.source, from).await?)
		}
		("POST", ["plugins", plugin, "enable"]) => {
			let body: Enable = serde_json::from_value(req.json()?)?;
			let id = id(plugin)?.into();
			plugins::save_and_enable(store, by, id, Some(body.keeps_data)).await?;
			Reply::json(PluginRepository::get(store, caller, id).await?)
		}
		("POST", ["plugins", plugin, "disable"]) => {
			let id = id(plugin)?.into();
			plugins::disable(store, by, id).await?;
			// A Run may not go on with what an administrator just turned off.
			store.settle_tenant(outside, by.tenant_id()).await?;
			Reply::json(PluginRepository::get(store, caller, id).await?)
		}
		("POST", ["plugins", plugin, "test"]) => {
			let required: Required = serde_json::from_value(req.json()?)?;
			let host = super::trial::host(store)?;
			let id = id(plugin)?.into();
			let needs = Needs::Exactly(required);
			Reply::json(plugins::test(outside, store, &host, by, id, needs).await?)
		}
		_ => Err(absent("route")),
	}
}

pub(super) async fn route(
	store: &Store,
	ws: WorkspaceId,
	by: Principal,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("GET", ["plugins"]) => {
			let mut plugins = PluginRepository::list(store, By::Workspace(ws, by)).await?;
			plugins.retain(|plugin| plugin.enabled);
			Ok(json!(offered(plugins)))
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
			let current = store.data(by, key).await?.data;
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

#[cfg(test)]
mod tests;
