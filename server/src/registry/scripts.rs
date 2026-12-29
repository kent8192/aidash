//! A Script call has one durable operation id. Contenders wait outside the
//! transaction; only the first Worker starts the command. A replacement polls
//! that operation and never gets permission for a new one.
use super::*;
use crate::models::{Duties, ScriptCalls, ScriptTools};
use aidash_domain::{
	digest::raw_hex_sha256,
	registry::bindings::QualifiedRef,
	tool::script::{ScriptDependency, ScriptToolConfig},
	workspace::Access,
};
use app::script_tools::{
	self, ScriptAdmission, ScriptArtifact, ScriptCall, ScriptCaller, ScriptOutcome, ScriptPackages,
	ScriptReceipt, ScriptRepository, ScriptStatus, ScriptVersion,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt::db::orm::Model;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU32;

const CALL_SECONDS: NonZeroU32 = NonZeroU32::new(600).unwrap();

/// A dependency's bytes and hash belong to the immutable version. Never
/// consult a package registry during an invocation or on recovery.
#[derive(Serialize, Deserialize)]
struct Pins {
	dependencies: Vec<ScriptDependency>,
	artifacts: Vec<ScriptArtifact>,
	image: Option<String>,
	description: String,
}

pub(super) fn unpack(row: &ScriptTools) -> Result<(ScriptVersion, String)> {
	let [pins]: [Pins; 1] = serde_json::from_value(row.dependencies.clone())?;
	let config = ScriptToolConfig {
		language: row.language.parse()?,
		source: row.source.clone(),
		dependencies: pins.dependencies,
		declared_effects: row
			.effects
			.iter()
			.map(|e| e.parse())
			.collect::<aidash_domain::Result<_>>()?,
		replay: row.replay.parse()?,
		input_schema: row.input_schema.clone(),
		output_schema: row.output_schema.clone(),
		examples: serde_json::from_value(row.tests.clone())?,
		image: pins.image,
	};
	if row.sha256 != raw_hex_sha256(config.source.as_bytes()) {
		return Err(Error::Conflict("Script integrity check failed".into()));
	}
	Ok((
		ScriptVersion {
			id: row.id,
			workspace_id: row.workspace_id.into(),
			reference: QualifiedRef {
				id: row.name.clone(),
				version: row.version.clone(),
			},
			config,
			artifacts: pins.artifacts,
		},
		pins.description,
	))
}

fn view(row: &ScriptTools) -> Result<Value> {
	let (version, description) = unpack(row)?;
	let mut body = serde_json::to_value(&version.config)?;
	body["id"] = json!(row.id);
	body["version"] = json!(row.version);
	body["name"] = json!(row.name);
	body["description"] = json!(description);
	body["created_at"] = json!(row.created_at);
	Ok(body)
}

pub(super) async fn check_caller(tx: &mut Tx, call: &ScriptCall, now: DateTime<Utc>) -> Result<()> {
	let ws = call.workspace_id;
	let actor = match call.caller {
		ScriptCaller::Person(person) => Principal::Person(person),
		ScriptCaller::Run(auth) => Principal::Run(auth),
		ScriptCaller::Duty(id) => {
			let duty = Duties::rows(tx, ws.get())
				.await?
				.into_iter()
				.find(|row| {
					row.id == id.get()
						&& row.status == "enabled"
						&& [row.poll_script_tool_id, row.filter_script_tool_id]
							.contains(&Some(call.script_tool_id))
				})
				.ok_or_else(denied)?;
			Principal::Person(duty.requester_identity_id.ok_or_else(denied)?.into())
		}
	};
	actor.check(tx, ws, now).await?;
	Ok(())
}

pub(super) async fn enabled(
	tx: &mut Tx,
	call: &ScriptCall,
	now: DateTime<Utc>,
) -> Result<ScriptTools> {
	check_caller(tx, call, now).await?;
	ScriptTools::objects()
		.filter(ScriptTools::field_workspace_id().eq(call.workspace_id.get()))
		.filter(ScriptTools::field_id().eq(call.script_tool_id))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|row| row.id == call.script_tool_id && row.enabled)
		.ok_or_else(|| absent("Script version"))
}

fn ending(row: &ScriptCalls) -> Result<ScriptOutcome> {
	let reason = || {
		row.error
			.clone()
			.ok_or_else(|| Error::Internal("missing Script failure".into()))
	};
	let status = match row.status.as_str() {
		"refused" => return Ok(ScriptOutcome::Refused(reason()?)),
		"uncertain" => return Ok(ScriptOutcome::Unknown(reason()?)),
		"succeeded" => ScriptStatus::Completed,
		"cancelled" => ScriptStatus::Cancelled,
		"failed" if row.logs[0]["status"] == "timed_out" => ScriptStatus::TimedOut,
		"failed" => ScriptStatus::Failed,
		_ => return Err(Error::Internal("invalid Script ending".into())),
	};
	let receipt = ScriptReceipt {
		operation_id: row.id,
		status,
		ok: status == ScriptStatus::Completed,
		// A stored JSON null and a missing SQL value may have the same ORM
		// representation. The successful status guarantees an output.
		output: (status == ScriptStatus::Completed)
			.then(|| row.output.clone().unwrap_or(Value::Null)),
		error: row.error.clone(),
		image_digest: row.image_digest.clone(),
		termination_confirmed: true,
	};
	receipt.check(row.id).map_err(invalid)?;
	Ok(ScriptOutcome::Ended(receipt))
}

pub(super) async fn find_call(
	tx: &mut Tx,
	call: &ScriptCall,
	digest: &str,
) -> Result<Option<ScriptCalls>> {
	let row = ScriptCalls::objects()
		.filter(ScriptCalls::field_workspace_id().eq(call.workspace_id.get()))
		.filter(ScriptCalls::field_script_tool_id().eq(call.script_tool_id))
		.filter(ScriptCalls::field_idempotency_key().eq(call.idempotency_key.clone()))
		.all_with_executor(tx)
		.await?
		.pop();
	if row.as_ref().is_some_and(|r| r.request_sha256 != digest) {
		return Err(Error::Conflict("Script call key already used".into()));
	}
	Ok(row)
}

async fn admit(
	tx: &mut Tx,
	call: &ScriptCall,
	digest: &str,
	now: DateTime<Utc>,
) -> Result<Option<ScriptAdmission>> {
	let tool = enabled(tx, call, now).await?;
	let seconds = CALL_SECONDS;
	if let Some(mut current) = find_call(tx, call, digest).await? {
		if current.ended_at.is_some() {
			return Ok(Some(ScriptAdmission::Settled(ending(&current)?)));
		}
		let held: DateTime<Utc> = current.logs[0]
			.get("resumed_at")
			.cloned()
			.map(serde_json::from_value)
			.transpose()?
			.unwrap_or(current.started_at);
		if now < held + chrono::Duration::seconds(i64::from(seconds.get()) + 60) {
			return Ok(None);
		}
		current.logs = json!([{"resumed_at":now}]);
		current.put(tx).await?;
		return Ok(Some(ScriptAdmission::Execute {
			operation_id: current.id,
			resumed: true,
			seconds,
		}));
	}
	let (caller_identity_id, run_id, duty_id) = match call.caller {
		ScriptCaller::Person(person) => (Some(person.get()), None, None),
		ScriptCaller::Run(auth) => (None, Some(auth.run_id.get()), None),
		ScriptCaller::Duty(duty) => (None, None, Some(duty.get())),
	};
	let logs = match call.caller {
		ScriptCaller::Run(authority) => {
			let connections = sdk::connections(tx, &tool, now).await?;
			json!([{"authority":authority,"connections":connections}])
		}
		ScriptCaller::Duty(id) => {
			let requester = Duties::rows(tx, call.workspace_id.get())
				.await?
				.into_iter()
				.find(|d| d.id == id.get())
				.and_then(|d| d.requester_identity_id)
				.ok_or_else(denied)?;
			json!([{"requester":requester}])
		}
		ScriptCaller::Person(_) => json!([]),
	};
	let operation_id = Uuid::now_v7();
	ScriptCalls {
		id: operation_id,
		workspace_id: call.workspace_id.get(),
		script_tool_id: call.script_tool_id,
		caller_identity_id,
		run_id,
		duty_id,
		idempotency_key: Some(call.idempotency_key.clone()),
		request_sha256: digest.into(),
		input: call.input.clone(),
		output: None,
		error: None,
		logs,
		image_digest: None,
		status: "running".into(),
		started_at: now,
		ended_at: None,
	}
	.add(tx)
	.await?;
	Ok(Some(ScriptAdmission::Execute {
		operation_id,
		resumed: false,
		seconds,
	}))
}

async fn save_version(
	store: &Store,
	by: Access,
	version: &ScriptVersion,
	description: &str,
) -> app::Result<()> {
	let ws = version.workspace_id;
	by.within(ws)?;
	version.reference.validate()?;
	let config = &version.config;
	config.validate()?;
	let pins = Pins {
		dependencies: config.dependencies.clone(),
		artifacts: version.artifacts.clone(),
		image: config.image.clone(),
		description: description.into(),
	};
	let mut row = ScriptTools {
		id: version.id,
		workspace_id: ws.get(),
		name: version.reference.id.clone(),
		version: version.reference.version.clone(),
		language: config.language.to_string(),
		source: config.source.clone(),
		sha256: raw_hex_sha256(config.source.as_bytes()),
		input_schema: config.input_schema.clone(),
		output_schema: config.output_schema.clone(),
		effects: config
			.declared_effects
			.iter()
			.map(ToString::to_string)
			.collect(),
		replay: config.replay.to_string(),
		dependencies: json!([pins]),
		tests: json!(config.examples),
		enabled: true,
		saved_by: Some(by.identity_id().get()),
		created_at: Utc::now(),
		updated_at: Utc::now(),
	};
	independent(store, ws, move |tx, now| {
		Box::pin(async move {
			Principal::Person(by.identity_id())
				.check(tx, ws, now)
				.await?;
			if ScriptTools::rows(tx, ws.get())
				.await?
				.iter()
				.any(|r| r.name == row.name && r.version == row.version)
			{
				return Err(Error::Conflict("Script version already exists".into()));
			}
			row.created_at = now;
			row.updated_at = now;
			row.add(tx).await?;
			Ok(())
		})
	})
	.await
}

#[async_trait]
impl ScriptRepository for Store {
	async fn save(&self, by: Access, version: &ScriptVersion) -> app::Result<()> {
		save_version(self, by, version, "").await
	}
	async fn list(&self, by: Access) -> app::Result<Vec<QualifiedRef>> {
		let ws = by.workspace_id();
		independent(self, ws, move |tx, now| {
			Box::pin(async move {
				Principal::Person(by.identity_id())
					.check(tx, ws, now)
					.await?;
				Ok(ScriptTools::rows(tx, ws.get())
					.await?
					.into_iter()
					.filter(|r| r.enabled)
					.map(|r| QualifiedRef {
						id: r.name,
						version: r.version,
					})
					.collect())
			})
		})
		.await
	}
	async fn version(&self, call: &ScriptCall) -> app::Result<ScriptVersion> {
		let call = call.clone();
		independent(self, call.workspace_id, move |tx, now| {
			Box::pin(async move { Ok(unpack(&enabled(tx, &call, now).await?)?.0) })
		})
		.await
	}
	async fn reserve(
		&self,
		call: &ScriptCall,
		request_sha256: &str,
	) -> app::Result<ScriptAdmission> {
		if call.request_sha256()? != request_sha256 {
			return Err(app::Error::Conflict(
				"Script request digest mismatch".into(),
			));
		}
		let mut delay = std::time::Duration::from_millis(25);
		loop {
			let call = call.clone();
			let digest = request_sha256.to_owned();
			let result = independent(self, call.workspace_id, move |tx, now| {
				Box::pin(async move { admit(tx, &call, &digest, now).await })
			})
			.await?;
			if let Some(ready) = result {
				return Ok(ready);
			}
			tokio::time::sleep(delay).await;
			delay = (delay * 2).min(std::time::Duration::from_secs(2));
		}
	}
	async fn settle(
		&self,
		call: &ScriptCall,
		operation_id: Uuid,
		outcome: ScriptOutcome,
	) -> app::Result<ScriptOutcome> {
		let digest = call.request_sha256()?;
		let call = call.clone();
		independent(self, call.workspace_id, move |tx, now| {
			Box::pin(async move {
				check_caller(tx, &call, now).await?;
				let mut row = find_call(tx, &call, &digest)
					.await?
					.filter(|r| r.id == operation_id)
					.ok_or_else(|| absent("Script call"))?;
				if row.ended_at.is_some() {
					return ending(&row);
				}
				match &outcome {
					ScriptOutcome::Ended(receipt) => {
						receipt.check(operation_id).map_err(invalid)?;
						row.status = match receipt.status {
							ScriptStatus::Completed => "succeeded",
							ScriptStatus::Cancelled => "cancelled",
							ScriptStatus::Failed | ScriptStatus::TimedOut => "failed",
							ScriptStatus::Running => return Err(invalid("Script still running")),
						}
						.into();
						row.output = receipt.output.clone();
						row.error = receipt.error.clone();
						row.image_digest = receipt.image_digest.clone();
						row.logs = json!([{"status":receipt.status}]);
					}
					ScriptOutcome::Unknown(reason) => {
						row.status = "uncertain".into();
						row.error = Some(reason.clone());
					}
					ScriptOutcome::Refused(reason) => {
						row.status = "refused".into();
						row.error = Some(reason.clone());
					}
				}
				row.ended_at = Some(now);
				row.put(tx).await?;
				Ok(outcome)
			})
		})
		.await
	}
}

/// Bind the HTTP description to this registration without changing the
/// execution contract or injecting it into the Script's source.
struct Registration<'a> {
	store: &'a Store,
	description: String,
}

#[async_trait]
impl ScriptRepository for Registration<'_> {
	async fn save(&self, by: Access, version: &ScriptVersion) -> app::Result<()> {
		save_version(self.store, by, version, &self.description).await
	}
	async fn list(&self, by: Access) -> app::Result<Vec<QualifiedRef>> {
		ScriptRepository::list(self.store, by).await
	}
	async fn version(&self, call: &ScriptCall) -> app::Result<ScriptVersion> {
		self.store.version(call).await
	}
	async fn reserve(&self, call: &ScriptCall, digest: &str) -> app::Result<ScriptAdmission> {
		self.store.reserve(call, digest).await
	}
	async fn settle(
		&self,
		call: &ScriptCall,
		operation: Uuid,
		result: ScriptOutcome,
	) -> app::Result<ScriptOutcome> {
		self.store.settle(call, operation, result).await
	}
}

async fn dependencies(
	outside: &mut OutsideTx,
	config: &ScriptToolConfig,
) -> Result<Vec<ScriptArtifact>> {
	let mut remaining = 16usize * 1024 * 1024;
	let mut artifacts = vec![];
	for dep in &config.dependencies {
		let file = outside
			.exclusive(async || {
				aidash_integrations::script_packages::PublicScriptPackages
					.fetch(dep, remaining)
					.await
			})
			.await?;
		if file.native
			|| file.entries.iter().any(|name| {
				name.starts_with('/')
					|| name.contains('\\')
					|| name.split('/').any(|part| part == "..")
			}) {
			return Err(invalid("unsafe Script dependency"));
		}
		remaining = remaining
			.checked_sub(file.bytes.len())
			.ok_or_else(|| invalid("Script dependency limit"))?;
		artifacts.push(ScriptArtifact {
			ecosystem: dep.ecosystem.clone(),
			name: dep.name.clone(),
			version: dep.version.clone(),
			filename: file.filename,
			size: file.bytes.len() as u64,
			digest: raw_hex_sha256(&file.bytes),
			data: STANDARD.encode(file.bytes),
		});
	}
	Ok(artifacts)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
	version: String,
	idempotency_key: String,
	input: Value,
}

pub(super) async fn route(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	by: Actor<'_>,
	parent: Option<Uuid>,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	let actor = Principal::of(by, ws)?;
	let mut rows = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			actor.check(tx, ws, now).await?;
			if let Some(parent) = parent {
				super::sdk::active(tx, ws, parent, "scripts:invoke", now).await?;
			}
			let mut versions = ScriptTools::rows(tx, ws.get()).await?;
			if req.method == "GET" && path == ["scripts"] {
				let pinned = Duties::rows(tx, ws.get())
					.await?
					.into_iter()
					.flat_map(|d| [d.filter_script_tool_id, d.poll_script_tool_id])
					.flatten()
					.collect::<std::collections::BTreeSet<_>>();
				versions.retain(|r| r.enabled || pinned.contains(&r.id));
			}
			Ok(versions)
		})
		.await?;
	match (req.method.as_str(), path) {
		("GET", ["scripts"]) => {
			rows.sort_by_key(|r| (r.created_at, r.id));
			Ok(Value::Array(rows.iter().map(view).collect::<Result<_>>()?))
		}
		("POST", ["scripts"]) if parent.is_none() => {
			let Actor::Person(person) = by else {
				return Err(denied());
			};
			let mut body = req.json()?;
			let object = body
				.as_object_mut()
				.ok_or_else(|| invalid("expected a Script"))?;
			let name: String = serde_json::from_value(
				object
					.remove("name")
					.ok_or_else(|| invalid("missing Script name"))?,
			)?;
			let description: String =
				serde_json::from_value(object.remove("description").unwrap_or(json!("")))?;
			let version = match object.remove("version") {
				Some(version) => serde_json::from_value(version)?,
				None => {
					let major = rows
						.iter()
						.filter(|r| r.name == name)
						.filter_map(|r| semver::Version::parse(&r.version).ok())
						.map(|v| v.major)
						.max()
						.unwrap_or_default()
						.checked_add(1)
						.ok_or_else(|| invalid("Script versions exhausted"))?;
					format!("{major}.0.0")
				}
			};
			let reference = QualifiedRef { id: name, version };
			reference.validate()?;
			let config: ScriptToolConfig = serde_json::from_value(body)?;
			config.validate()?;
			let version = ScriptVersion {
				workspace_id: ws,
				id: Uuid::now_v7(),
				reference,
				artifacts: dependencies(outside, &config).await?,
				config,
			};
			let registration = Registration { store, description };
			script_tools::register(outside, &registration, store, person, &version).await?;
			store
				.pool
				.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
					let now = crate::lock_workspace(tx, ws).await?;
					actor.check(tx, ws, now).await?;
					let row = ScriptTools::rows(tx, ws.get())
						.await?
						.into_iter()
						.find(|row| row.id == version.id)
						.ok_or_else(|| absent("Script"))?;
					view(&row)
				})
				.await
		}
		("POST", ["scripts", script, "invoke"]) => {
			let id = id(script)?;
			let input: Invocation = serde_json::from_value(req.json()?)?;
			let row = rows
				.iter()
				.find(|r| r.enabled && r.id == id)
				.ok_or_else(|| absent("Script"))?;
			if row.version != input.version {
				return Err(Error::Conflict("Script version changed".into()));
			}
			let caller = match by {
				Actor::Person(access) => ScriptCaller::Person(access.identity_id()),
				Actor::Run(_, authority) => ScriptCaller::Run(*authority),
			};
			let call = ScriptCall {
				workspace_id: ws,
				caller,
				script_tool_id: id,
				idempotency_key: input.idempotency_key,
				input: input.input,
			};
			match script_tools::invoke(outside, store, store, &call).await? {
				ScriptOutcome::Ended(receipt) if receipt.ok => Ok(json!({"output":receipt.output})),
				ScriptOutcome::Ended(receipt) => Err(Error::Invalid(
					receipt.error.unwrap_or_else(|| "Script failed".into()),
				)),
				ScriptOutcome::Refused(reason) => Err(Error::Invalid(reason)),
				ScriptOutcome::Unknown(_) => {
					Err(Error::Conflict("Script outcome uncertain".into()))
				}
			}
		}
		_ => Err(absent("route")),
	}
}
