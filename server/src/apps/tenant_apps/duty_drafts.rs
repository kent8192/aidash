//! Duties from an app version's templates (#1658 decision 31, #1868 decision
//! 15). An app fills in a template's blanks; the dashboard shows the person the
//! Duty it makes, and the person creates it, with its triggers, as themselves.
use super::{
	builtins::{self, BuiltinAppPackage},
	reach::Viewer,
	repository,
	service::{TenantAppsError, TenantAppsResult, package_text, scoped},
};
use crate::{
	Error,
	apps::workspaces::{
		repositories::duties,
		services::{
			duties::Adapter,
			duty_events::{add_trigger, fence_data_changes},
		},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	federation::Federation,
};
use aidash_application::OutsideTx;
use aidash_domain::{
	TaskModel,
	apps::{AppDutyTemplate, AppManifest, DutyDraft},
	nodes::NodeName,
	registry::{EntityRef, rules::digest},
};
use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The blanks an app filled in.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DutyDraftRequest {
	pub template_id: String,
	/// The Node the Duty works in.
	pub node: String,
	#[serde(default)]
	pub params: BTreeMap<String, String>,
}

/// The draft a person confirmed, and whom they staff it with.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateAppDutyRequest {
	pub draft: DutyDraftRequest,
	/// The `digest` of the draft the person was shown. Another draft is
	/// refused, so they never create a Duty they did not read.
	pub digest: String,
	pub agent: EntityRef,
	#[serde(default)]
	pub task_model: Option<TaskModel>,
	/// Optional client-generated key so retries after a lost response return
	/// the Duty already created.
	#[serde(default)]
	pub idempotency_key: Option<String>,
}

/// A draft as a person is shown it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ShownDutyDraft {
	#[serde(flatten)]
	pub draft: DutyDraft,
	/// Names everything the draft says, and the app version that says it.
	pub digest: String,
}

impl ShownDutyDraft {
	fn new(manifest: &AppManifest, draft: DutyDraft) -> Self {
		let digest = digest(&json!([manifest.id, manifest.version, draft]));
		Self { draft, digest }
	}
}

/// The Duty a person created from a template.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreatedAppDuty {
	pub duty_id: Uuid,
	pub thread_id: Uuid,
}

fn invalid(error: impl ToString) -> TenantAppsError {
	TenantAppsError::invalid("INVALID_DUTY_TEMPLATE", error.to_string())
}

/// The manifest an app is served with, and its template's text.
async fn serving_template(
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	app: &str,
	template: &str,
) -> TenantAppsResult<(AppManifest, AppDutyTemplate)> {
	let missing = || {
		TenantAppsError::Server(Error::NotFound(format!(
			"the app has no Duty template '{template}'"
		)))
	};
	let tenant = access.identity.tenant.clone();
	let (manifest, text) = if let Some(package) = builtins::find_builtin(builtins, app) {
		let named = package
			.manifest
			.duty_templates
			.iter()
			.find(|named| named.id == template)
			.ok_or_else(missing)?;
		(package.manifest.clone(), package.read_text(&named.path)?)
	} else {
		let serving = repository::get_serving_version(&mut **access.tx, &tenant, app).await?;
		let version = match serving.and_then(|serving| serving.version) {
			Some(version) => {
				repository::get_app_version(access.tx.native_mut(), &tenant, app, &version).await?
			}
			None => None,
		}
		.filter(|version| version.approved && !version.withdrawn)
		.ok_or_else(|| TenantAppsError::withdrawn("no serving version is selected for this app"))?;
		let named = version
			.manifest
			.duty_templates
			.iter()
			.find(|named| named.id == template)
			.ok_or_else(missing)?;
		let text = package_text(&version.package_files, &named.path).map_err(invalid)?;
		(version.manifest, text)
	};
	let version = manifest
		.duty_templates
		.iter()
		.find(|named| named.id == template)
		.map(|named| named.version.clone())
		.ok_or_else(missing)?;
	let template = AppDutyTemplate::read(&manifest, template, &version, &text).map_err(invalid)?;
	Ok((manifest, template))
}

async fn draft_in(
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	placement: Uuid,
	request: DutyDraftRequest,
) -> TenantAppsResult<(NodeName, ShownDutyDraft)> {
	let tenant = access.identity.tenant.clone();
	let node = NodeName::parse(&request.node).map_err(Error::from)?;
	let placement = repository::get_placement(&mut **access.tx, &tenant, placement)
		.await?
		.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
	// The app reaches only the Nodes its approval, its Placement and the viewer allow.
	if !Viewer::of(access)
		.await?
		.opens(access, builtins, &placement, Some(&node))
		.await?
	{
		return Err(TenantAppsError::Server(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		)));
	}
	let (manifest, template) = serving_template(
		access,
		builtins,
		&placement.spec.app_id,
		&request.template_id,
	)
	.await?;
	let draft = template
		.render(&manifest, &node, request.params)
		.map_err(invalid)?;
	Ok((node, ShownDutyDraft::new(&manifest, draft)))
}

/// The Duty a template makes with these blanks. Nothing is stored.
pub async fn draft(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement: Uuid,
	request: DutyDraftRequest,
) -> TenantAppsResult<ShownDutyDraft> {
	scoped(outside, f, identity, async |access| {
		Ok(draft_in(access, builtins, placement, request).await?.1)
	})
	.await
}

/// Creates the Duty and every trigger of its template, or nothing.
pub async fn create(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement: Uuid,
	request: CreateAppDutyRequest,
) -> TenantAppsResult<CreatedAppDuty> {
	let created = scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let key = request
			.idempotency_key
			.as_deref()
			.map(str::trim)
			.filter(|raw| !raw.is_empty())
			.map(|raw| {
				let req_digest = digest(&json!([
					"app-duty",
					placement,
					request.draft.template_id,
					request.draft.node,
					request.draft.params,
					request.digest,
					request.agent,
					request.task_model,
				]));
				let id = Uuid::new_v5(
					&Uuid::NAMESPACE_OID,
					format!(
						"app-duty:{tenant}:{}:{placement}:{raw}",
						access.identity.subject
					)
					.as_bytes(),
				);
				crate::apps::collections::repository::request_keys::RequestKey {
					id,
					digest: req_digest,
				}
			});
		if let Some(ref req_key) = key {
			use crate::apps::collections::repository::request_keys::{self, Claim};
			match request_keys::claim(
				&mut *access.tx,
				&tenant,
				&request.draft.node,
				req_key,
			)
			.await?
			{
				Claim::New => {}
				Claim::Repeated(Some(saved)) => {
					let created: CreatedAppDuty =
						serde_json::from_value(saved).map_err(Error::from)?;
					return Ok(created);
				}
				Claim::Repeated(None) => {
					return Err(TenantAppsError::conflict(
						"IDEMPOTENCY_CONFLICT",
						"this Duty creation key is already in use",
					));
				}
			}
		}
		let (node, shown) = draft_in(access, builtins, placement, request.draft).await?;
		if shown.digest != request.digest {
			return Err(TenantAppsError::conflict(
				"DUTY_TEMPLATE_CHANGED",
				"the app was updated; read the Duty again before creating it",
			));
		}
		let draft = shown.draft;
		let mut definition = draft.definition;
		definition.agent = Some(request.agent);
		definition.task_model = request.task_model;
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now: Utc::now(),
		};
		// Registering takes this lock too, and it ranks before the fences (ADR 0256).
		let tenant = scope.access.identity.tenant.clone();
		duties::lock_registrations(&mut *scope.access.tx, &tenant).await?;
		fence_data_changes(&mut scope, &draft.triggers).await?;
		let duty = aidash_application::duties::register_in(&mut scope, &node, definition)
			.await
			.map_err(Error::from)?;
		duties::bind_placement(&mut *scope.access.tx, &tenant, (duty.id, placement)).await?;
		for trigger in draft.triggers {
			add_trigger(&mut scope, &duty, trigger).await?;
		}
		let created = CreatedAppDuty {
			duty_id: duty.id,
			thread_id: duty.thread_id,
		};
		if let Some(ref req_key) = key {
			crate::apps::collections::repository::request_keys::keep(
				&mut *scope.access.tx,
				&tenant,
				req_key.id,
				serde_json::to_value(&created).map_err(Error::from)?,
			)
			.await?;
		}
		Ok(created)
	})
	.await?;
	f.notify.notify_waiters();
	Ok(created)
}
