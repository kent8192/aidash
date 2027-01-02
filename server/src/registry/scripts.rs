//! A Script call has one durable operation id. Contenders wait outside the
//! transaction; only the first Worker starts the command. A replacement polls
//! that operation and never gets permission for a new one.
use super::*;
use crate::models::{Duties, ScriptCalls, TenantScriptTools};
use aidash_domain::{
	digest::raw_hex_sha256, registry::bindings::QualifiedRef, tool::script::ScriptToolConfig,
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

/// Everything of a version but its source, which has a column of its own. A dependency's bytes and
/// hash belong to the immutable version. Never consult a package registry during an invocation or
/// on recovery.
#[derive(Serialize, Deserialize)]
struct Definition {
	config: Value,
	artifacts: Vec<ScriptArtifact>,
}

pub(crate) fn script_version(row: &TenantScriptTools) -> Result<ScriptVersion> {
	let Definition {
		mut config,
		artifacts,
	} = serde_json::from_value(row.definition.clone())?;
	config["source"] = json!(row.source_code);
	let config: ScriptToolConfig = serde_json::from_value(config)?;
	if row.sha256 != raw_hex_sha256(config.source.as_bytes()) {
		return Err(Error::Conflict("Script integrity check failed".into()));
	}
	Ok(ScriptVersion {
		tenant_id: row.tenant_id.into(),
		id: row.id,
		reference: QualifiedRef {
			id: row.name.clone(),
			version: row.version.clone(),
		},
		description: row.description.clone(),
		config,
		artifacts,
	})
}

fn pack(
	by: TenantAccess,
	version: &ScriptVersion,
	now: DateTime<Utc>,
) -> Result<TenantScriptTools> {
	let mut config = serde_json::to_value(&version.config)?;
	if let Some(fields) = config.as_object_mut() {
		fields.remove("source");
	}
	Ok(TenantScriptTools {
		id: version.id,
		tenant_id: version.tenant_id.get(),
		name: version.reference.id.clone(),
		version: version.reference.version.clone(),
		description: version.description.clone(),
		definition: serde_json::to_value(Definition {
			config,
			artifacts: version.artifacts.clone(),
		})?,
		source_code: version.config.source.clone(),
		sha256: raw_hex_sha256(version.config.source.as_bytes()),
		enabled: true,
		created_by: by.identity_id().get(),
		created_at: now,
	})
}

fn view(row: &TenantScriptTools) -> Result<Value> {
	let mut body = serde_json::to_value(&script_version(row)?.config)?;
	body["id"] = json!(row.id);
	body["version"] = json!(row.version);
	body["name"] = json!(row.name);
	body["description"] = json!(row.description);
	body["created_at"] = json!(row.created_at);
	Ok(body)
}

fn views(mut rows: Vec<TenantScriptTools>) -> Result<Value> {
	rows.sort_by_key(|row| (row.created_at, row.id));
	Ok(Value::Array(rows.iter().map(view).collect::<Result<_>>()?))
}

pub(super) async fn check_caller(tx: &mut Tx, call: &ScriptCall, now: DateTime<Utc>) -> Result<()> {
	let ws = call.workspace_id;
	let by = match call.caller {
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
	participant(tx, ws, by, now).await?;
	Ok(())
}

pub(super) async fn enabled(
	tx: &mut Tx,
	call: &ScriptCall,
	now: DateTime<Utc>,
) -> Result<TenantScriptTools> {
	check_caller(tx, call, now).await?;
	let tenant = tenants::workspace_tenant(tx, call.workspace_id).await?;
	let row = TenantScriptTools::objects()
		.filter(TenantScriptTools::field_tenant_id().eq(tenant.get()))
		.filter(TenantScriptTools::field_id().eq(call.script_tool_id))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|row| row.id == call.script_tool_id && row.enabled)
		.ok_or_else(|| absent("Script version"))?;
	// Enforce current dependency policy on every invocation (`PO.md`).
	if let Ok(version) = script_version(&row)
		&& !version.config.dependencies.is_empty()
	{
		let tenant_model = tenants::read_tenant(tx, tenant).await?;
		let reg = crate::store::registry::load(tx, &tenant_model).await?;
		let stored = crate::models::DependencyEvidence::objects()
			.filter(crate::models::DependencyEvidence::field_tenant_id().eq(tenant.get()))
			.filter(
				crate::models::DependencyEvidence::field_subject().eq("runtime_package".to_owned()),
			)
			.filter(crate::models::DependencyEvidence::field_sha256().eq(row.sha256.clone()))
			.all_with_executor(tx)
			.await?
			.pop();
		let evidence = stored
			.and_then(|r| {
				serde_json::from_value::<aidash_domain::dependency_policy::Evidence>(r.evidence)
					.ok()
			})
			.unwrap_or_else(|| script_evidence(&version.config, &row.sha256, now));
		use aidash_domain::agent_result::Explain as _;
		reg.dependencies
			.require(
				&evidence,
				aidash_domain::dependency_policy::EvalContext {
					workspace: Some(call.workspace_id),
					now,
				},
			)
			.map_err(|refusal| {
				Error::Application(Box::new(app::Error::Refused(
					refusal.explain().code().as_str().into(),
				)))
			})?;
	}
	Ok(row)
}

fn script_dep_source(ecosystem: &str) -> &'static str {
	match ecosystem {
		"pypi" => "https://pypi.org",
		"npm" => "https://registry.npmjs.org",
		"jsr" => "https://npm.jsr.io",
		_ => "https://pypi.org",
	}
}

fn script_evidence(
	config: &ScriptToolConfig,
	sha256: &str,
	now: DateTime<Utc>,
) -> aidash_domain::dependency_policy::Evidence {
	let components = config
		.dependencies
		.iter()
		.map(|dep| aidash_domain::dependency_policy::Component {
			ecosystem: dep.ecosystem.clone(),
			name: dep.name.clone(),
			version: dep.version.clone(),
			purl: None,
			source: Some(script_dep_source(&dep.ecosystem).into()),
			licenses: std::collections::BTreeSet::from([
				aidash_domain::dependency_policy::UNKNOWN_LICENSE.into(),
			]),
		})
		.collect();
	aidash_domain::dependency_policy::Evidence {
		subject: aidash_domain::dependency_policy::Subject::RuntimePackage,
		sha256: sha256.to_owned(),
		inventory: aidash_domain::dependency_policy::Inventory {
			components,
			complete: true,
		},
		matches: Vec::new(),
		malware: false,
		scan: None,
		evaluated_at: now,
		recalled: None,
	}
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
		if let Some(entry) = current
			.logs
			.as_array_mut()
			.and_then(|arr| arr.first_mut())
			.and_then(Value::as_object_mut)
		{
			entry.insert("resumed_at".into(), json!(now));
		} else {
			current.logs = json!([{"resumed_at": now}]);
		}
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
			let connections = sdk::connections(tx, &tool, call.workspace_id, now).await?;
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
		tenant_id: tool.tenant_id,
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

#[async_trait]
impl ScriptRepository for Store {
	async fn save(&self, by: TenantAccess, version: &ScriptVersion) -> app::Result<()> {
		by.require_administrator(version.tenant_id)?;
		let row = pack(by, version, Utc::now())?;
		let store = self.clone();
		try_isolated_root(move |outside| {
			Box::pin(async move {
				administrate(&store, outside, by, async move |tx, now| {
					if TenantScriptTools::rows(tx, row.tenant_id)
						.await?
						.iter()
						.any(|r| r.name == row.name && r.version == row.version)
					{
						return Err(Error::Conflict("Script version already exists".into()));
					}
					TenantScriptTools {
						created_at: now,
						..row
					}
					.add(tx)
					.await
				})
				.await
			})
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	}
	async fn list(&self, by: TenantAccess) -> app::Result<Vec<ScriptVersion>> {
		let store = self.clone();
		try_isolated_root(move |outside| {
			Box::pin(async move {
				Reader::Tenant(by)
					.read(&store, outside, async |tx, tenant| {
						TenantScriptTools::rows(tx, tenant.get())
							.await?
							.iter()
							.filter(|row| row.enabled)
							.map(|row| {
								let mut version = script_version(row)?;
								version.artifacts.clear();
								Ok(version)
							})
							.collect()
					})
					.await
			})
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	}
	async fn version(&self, call: &ScriptCall) -> app::Result<(TenantId, ScriptVersion)> {
		let call = call.clone();
		independent(self, call.workspace_id, move |tx, now| {
			Box::pin(async move {
				let version = script_version(&enabled(tx, &call, now).await?)?;
				let tenant = tenants::workspace_tenant(tx, call.workspace_id).await?;
				Ok((tenant, version))
			})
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

async fn dependencies(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	config: &ScriptToolConfig,
) -> Result<Vec<ScriptArtifact>> {
	if !config.dependencies.is_empty() {
		// Prescreen declared dependencies against Tenant/Deployment policy BEFORE downloading bytes (`PO.md`).
		let policy = store
			.read_tenant(outside, tenant, |state, _| {
				Ok(state.registry.dependencies.clone())
			})
			.await?;
		for dep in &config.dependencies {
			let findings = policy.prescreen(
				&dep.ecosystem,
				&dep.name,
				Some(&dep.version),
				script_dep_source(&dep.ecosystem),
			);
			if !findings.is_empty() {
				use aidash_domain::agent_result::Explain as _;
				return Err(Error::Application(Box::new(app::Error::Refused(
					aidash_domain::dependency_policy::DependencyRefusal::Blocked
						.explain()
						.code()
						.as_str()
						.into(),
				))));
			}
		}
	}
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
		if let Some(inspector) = &store.inspector {
			let sha = raw_hex_sha256(&file.bytes);
			let scanned = inspector
				.inspect_file(outside, &sha, file.bytes.clone())
				.await?;
			let ev = aidash_domain::dependency_policy::Evidence {
				subject: aidash_domain::dependency_policy::Subject::RuntimePackage,
				sha256: sha,
				inventory: aidash_domain::dependency_policy::Inventory {
					components: if scanned.components.is_empty() {
						vec![aidash_domain::dependency_policy::Component {
							ecosystem: dep.ecosystem.clone(),
							name: dep.name.clone(),
							version: dep.version.clone(),
							purl: None,
							source: Some(script_dep_source(&dep.ecosystem).into()),
							licenses: std::collections::BTreeSet::from([
								aidash_domain::dependency_policy::UNKNOWN_LICENSE.into(),
							]),
						}]
					} else {
						scanned.components
					},
					complete: true,
				},
				matches: scanned.matches,
				malware: matches!(
					scanned.scan.verdict,
					aidash_domain::dependency_policy::FileVerdict::Malware { .. }
				),
				scan: Some(scanned.scan),
				evaluated_at: Utc::now(),
				recalled: None,
			};
			let eval =
				crate::inspection::evaluate_and_record_evidence(store, outside, tenant, None, &ev)
					.await?;
			if eval.decision != aidash_domain::dependency_policy::Decision::Allow {
				use aidash_domain::agent_result::Explain as _;
				return Err(Error::Application(Box::new(app::Error::Refused(
					match eval.decision {
						aidash_domain::dependency_policy::Decision::RejectMalware => {
							aidash_domain::dependency_policy::DependencyRefusal::Malware
						}
						aidash_domain::dependency_policy::Decision::ApprovalRequired => {
							aidash_domain::dependency_policy::DependencyRefusal::ApprovalRequired
						}
						_ => aidash_domain::dependency_policy::DependencyRefusal::Blocked,
					}
					.explain()
					.code()
					.as_str()
					.into(),
				))));
			}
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

/// The next whole version of `name`, which nobody has used yet.
fn next_version(rows: &[TenantScriptTools], name: &str) -> Result<String> {
	let major = rows
		.iter()
		.filter(|row| row.name == name)
		.filter_map(|row| semver::Version::parse(&row.version).ok())
		.map(|version| version.major)
		.max()
		.unwrap_or_default()
		.checked_add(1)
		.ok_or_else(|| invalid("Script versions exhausted"))?;
	Ok(format!("{major}.0.0"))
}

/// Test and pin a version. `body` holds the whole configuration beside `name` and `description`.
async fn register(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	mut body: Value,
) -> Result<Value> {
	let tenant = by.tenant_id();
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
		None => next_version(&all(store, outside, by).await?, &name)?,
	};
	let reference = QualifiedRef { id: name, version };
	reference.validate()?;
	let config: ScriptToolConfig = serde_json::from_value(body)?;
	config.validate()?;
	let version = ScriptVersion {
		tenant_id: tenant,
		id: Uuid::now_v7(),
		reference,
		description,
		artifacts: dependencies(store, outside, tenant, &config).await?,
		config,
	};
	if !version.config.dependencies.is_empty() {
		let ev = script_evidence(
			&version.config,
			&raw_hex_sha256(version.config.source.as_bytes()),
			Utc::now(),
		);
		let eval =
			crate::inspection::evaluate_and_record_evidence(store, outside, tenant, None, &ev)
				.await?;
		if eval.decision != aidash_domain::dependency_policy::Decision::Allow {
			use aidash_domain::agent_result::Explain as _;
			return Err(Error::Application(Box::new(app::Error::Refused(
				aidash_domain::dependency_policy::DependencyRefusal::Blocked
					.explain()
					.code()
					.as_str()
					.into(),
			))));
		}
	}
	script_tools::register(outside, store, store, by, &version).await?;
	view(&find(store, outside, by, version.id).await?)
}

async fn all(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
) -> Result<Vec<TenantScriptTools>> {
	Ok(Reader::Tenant(by)
		.read(store, outside, async |tx, tenant| {
			TenantScriptTools::rows(tx, tenant.get()).await
		})
		.await?)
}

async fn find(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	id: Uuid,
) -> Result<TenantScriptTools> {
	all(store, outside, by)
		.await?
		.into_iter()
		.find(|row| row.id == id && row.enabled)
		.ok_or_else(|| absent("Script"))
}

/// No new call can start any version of this name. The rows stay for the calls that name them.
async fn retire(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	name: &str,
) -> Result<()> {
	Ok(administrate(store, outside, by, async |tx, _| {
		for mut row in TenantScriptTools::rows(tx, by.tenant_id().get()).await? {
			if row.name == name && row.enabled {
				row.enabled = false;
				row.put(tx).await?;
			}
		}
		Ok(())
	})
	.await?)
}

/// What the Registry offers under each name: its latest version. A Duty keeps the one it names.
fn latest(rows: &[TenantScriptTools]) -> std::collections::BTreeSet<Uuid> {
	let mut names = std::collections::BTreeMap::new();
	for row in rows.iter().filter(|row| row.enabled) {
		let newest = names.entry(row.name.as_str()).or_insert(row);
		if (newest.created_at, newest.id) < (row.created_at, row.id) {
			*newest = row;
		}
	}
	names.into_values().map(|row| row.id).collect()
}

pub(super) async fn registry(
	store: &Store,
	outside: &mut OutsideTx,
	by: TenantAccess,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match (req.method.as_str(), path) {
		("GET", ["scripts"]) => {
			let mut rows = all(store, outside, by).await?;
			let offered = latest(&rows);
			rows.retain(|row| offered.contains(&row.id));
			Reply::json(views(rows)?)
		}
		("POST", ["scripts"]) => Reply::json(register(store, outside, by, req.json()?).await?),
		("PATCH", ["scripts", script]) => {
			let old = find(store, outside, by, id(script)?).await?;
			let mut body = view(&old)?;
			let patch: serde_json::Map<String, Value> = serde_json::from_value(req.json()?)?;
			let fields = body
				.as_object_mut()
				.ok_or_else(|| Error::Internal("Expected a Script".into()))?;
			for name in ["id", "version", "created_at"] {
				fields.remove(name);
				if patch.contains_key(name) {
					return Err(invalid("The version of a Script is assigned"));
				}
			}
			fields.extend(patch);
			// A pinned version never changes, so the edit is the next one and takes its place in the
			// list. Whatever names the old version goes on with it, unless the name went away.
			let new = register(store, outside, by, body).await?;
			if new["name"] != old.name {
				retire(store, outside, by, &old.name).await?;
			}
			Reply::json(new)
		}
		("DELETE", ["scripts", script]) => {
			let row = find(store, outside, by, id(script)?).await?;
			retire(store, outside, by, &row.name).await?;
			Ok(Reply::empty(http::StatusCode::NO_CONTENT))
		}
		_ => Err(absent("route")),
	}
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
	by: Principal,
	parent: Option<Uuid>,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	let find = async |tx: &mut Tx, now| {
		participant(tx, ws, by, now).await?;
		if let Some(parent) = parent {
			super::sdk::active(tx, ws, parent, "scripts:invoke", now).await?;
		}
		let tenant = tenants::workspace_tenant(tx, ws).await?;
		let pinned = Duties::rows(tx, ws.get())
			.await?
			.into_iter()
			.flat_map(|duty| [duty.filter_script_tool_id, duty.poll_script_tool_id])
			.flatten()
			.collect::<std::collections::BTreeSet<_>>();
		Ok::<_, Error>((TenantScriptTools::rows(tx, tenant.get()).await?, pinned))
	};
	let (rows, pinned) = if req.method == "GET" {
		store.look(outside, ws, find).await?
	} else {
		store
			.workspace_tx(outside, ws, async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				find(tx, now).await
			})
			.await?
	};
	match (req.method.as_str(), path) {
		("GET", ["scripts"]) => {
			// A Duty here may still name a version that the Registry no longer offers.
			let offered = latest(&rows);
			let mut rows = rows;
			rows.retain(|row| offered.contains(&row.id) || pinned.contains(&row.id));
			views(rows)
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
				Principal::Person(person) => ScriptCaller::Person(person),
				Principal::Run(authority) => ScriptCaller::Run(authority),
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

#[cfg(test)]
mod tests;
