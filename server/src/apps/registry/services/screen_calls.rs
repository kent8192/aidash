//! Calls an app's screen makes to the Script tools of its own package. They run
//! in the App Pod as the viewer (#1658 d22, #1657 d8), so they get no Run.
use super::super::repositories::script_tools::{
	self, Dispatch, Ending, InvocationStatus, NewInvocation, StartInvocationOutcome,
};
use super::script_calls::{Call, check_input, runnable, script_config, visible};
use super::script_deps::ValidatedDependencyLock;
use crate::apps::collections::scope_token;
use crate::apps::execution::repositories::tools::script::{
	command::dependency_files, completion::matches_schema,
};
use crate::apps::tenant_apps::{pod_runtime, trials};
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::OutsideTx;
use aidash_application::ports::app_pods::{AppToolReply, TOOL_SECONDS};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::{AppCallerKind, AppCallerScope, AppTokenClaims, DeclaredEffects};
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::script::ScriptToolConfig;
use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

/// What the tool may do. The screen's request must be allowed all of it, so a
/// page that only reads cannot write through a tool (#1658 d10).
fn effects_within(scope: &AppCallerScope, config: &ScriptToolConfig) -> Result<DeclaredEffects> {
	let wanted = config.effects()?;
	let allowed = scope.declared_effects.as_ref();
	if let Some(missing) = wanted
		.iter()
		.find(|effect| allowed.is_none_or(|allowed| !allowed.contains(effect)))
	{
		return Err(Error::Invalid(format!(
			"the tool needs the effect '{missing}', which this request does not have. A GET request and a trial of the app only read; call the tool while serving a POST"
		)));
	}
	Ok(wanted)
}

/// A new call, ready to run once its transaction committed.
pub(crate) struct ScreenCall {
	pub call: Call,
	config: ScriptToolConfig,
	effects: DeclaredEffects,
	bundles: Vec<(ValidatedDependencyLock, String)>,
}

/// Records the call, or finds the one `key` already names.
pub(crate) async fn start(
	access: &mut Access,
	scope: &AppCallerScope,
	deployment: &str,
	node: &NodeName,
	tool: &EntityRef,
	input: &Value,
	key: Option<&str>,
) -> Result<ScreenCall> {
	scope.require_node(node)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let resource = access.node_resource(node).await?;
	access.require(&resource, NODE_USE).await?;
	access.set_node(node.clone());
	let config =
		script_config(&trials::script_tool(access, scope, deployment, tool, "tool.invoke").await?)?;
	scope.require_bundled_app(config.bundled_app.as_ref())?;
	let effects = effects_within(scope, &config)?;
	check_input(input, &config)?;
	let bundles = runnable(&mut **access.tx, &tenant, tool, &config).await?;
	let started = script_tools::start_invocation(
		&mut **access.tx,
		NewInvocation {
			id: Uuid::new_v4(),
			tenant: &tenant,
			node: node.as_str(),
			tool_id: &tool.id,
			tool_version: &tool.version,
			run_id: None,
			task_id: None,
			duty_id: None,
			caller_kind: script_tools::SCREEN_CALLER,
			caller_subject: &subject,
			parent_invocation_id: None,
			input,
			idempotency_key: key,
			replay: config.replay,
			started_at: Utc::now(),
		},
	)
	.await?;
	let (record, deduplicated) = match started {
		StartInvocationOutcome::Started(record) => (record, false),
		StartInvocationOutcome::Deduplicated(record) => {
			if !visible(access, &record).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
			(record, true)
		}
		StartInvocationOutcome::UncertainConflict(record) => {
			return Err(Error::Conflict(format!(
				"what the earlier call {} with this idempotency_key changed is not known, so it is not repeated",
				record.id
			)));
		}
	};
	Ok(ScreenCall {
		call: Call {
			record,
			deduplicated,
			thread: None,
		},
		config,
		effects,
		bundles,
	})
}

/// Runs a new call in the app's Pod and records how it ended.
pub(crate) async fn run(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	started: ScreenCall,
) -> Result<()> {
	let record = &started.call.record;
	let ran = run_in_pod(outside, f, identity, scope, &started).await;
	let (status, output, error) = match ran {
		Ok(Ok(output)) => match matches_schema(&output, &started.config.output_schema) {
			Ok(()) => (InvocationStatus::Succeeded, Some(output), None),
			Err(reason) => (
				InvocationStatus::Failed,
				None,
				Some(format!(
					"the output does not match the tool's output schema: {reason}"
				)),
			),
		},
		Ok(Err(reason)) => (InvocationStatus::Failed, None, Some(reason)),
		Err(lost) => (lost.status(), None, Some(lost.error.to_string())),
	};
	f.store
		.pool
		.scoped_with(
			outside,
			&TenancyScope::tenant(&record.tenant)?,
			async |tx| {
				script_tools::finish_invocation(
					&mut *tx,
					&record.tenant,
					record.id,
					Ending {
						status,
						output: output.as_ref(),
						error: error.as_deref(),
						image_digest: None,
					},
					Utc::now(),
				)
				.await
			},
		)
		.await?;
	Ok(())
}

/// The Pod gave no answer.
struct Lost {
	/// The tool may have run.
	sent: bool,
	error: Error,
}

impl Lost {
	/// As for a call in a Run: whether a sent one may be repeated is its replay
	/// class's to say, not the status's.
	fn status(&self) -> InvocationStatus {
		if self.sent {
			InvocationStatus::Uncertain
		} else {
			InvocationStatus::Refused
		}
	}
}

/// The output, or why the tool failed.
async fn run_in_pod(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	started: &ScreenCall,
) -> std::result::Result<std::result::Result<Value, String>, Lost> {
	let unsent = |error: Error| Lost { sent: false, error };
	let sent = |error: Error| Lost { sent: true, error };
	let record = &started.call.record;
	let app = scope.app.as_ref().ok_or_else(|| {
		unsent(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	})?;
	let (package, always_on) =
		pod_runtime::load(outside, &f.store, &record.tenant, &app.id, &app.version)
			.await
			.map_err(unsent)?
			.ok_or_else(|| unsent(Error::Conflict("APP_WITHDRAWN".into())))?;
	pod_runtime::ready(outside, &f.store, &package, always_on)
		.await
		.map_err(unsent)?;
	let dependencies = dependency_files(outside, &f.store, &record.tenant, &started.bundles)
		.await
		.map_err(unsent)?;
	let token = scope_token::mint(
		f,
		&AppTokenClaims {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: scope.app_version_id,
			app: scope.app.clone(),
			placement: scope.placement.clone(),
			placement_settings: scope.placement_settings.clone(),
			node: None,
			declared_effects: started.effects.clone(),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: Utc::now().timestamp() + i64::from(TOOL_SECONDS) + 10,
		},
	)
	.map_err(unsent)?;
	let tenant = TenancyScope::tenant(&record.tenant).map_err(|error| unsent(error.into()))?;
	let dispatch = f
		.store
		.pool
		.scoped_with(outside, &tenant, async |tx| {
			script_tools::mark_dispatched(&mut *tx, &record.tenant, record.id, Utc::now()).await
		})
		.await
		.map_err(unsent)?;
	match dispatch {
		Dispatch::First => {}
		// Only the request that made the call runs it, once.
		Dispatch::Repeated => {
			return Err(sent(Error::Conflict("the call was already sent".into())));
		}
		Dispatch::Ended(_) => {
			return Err(unsent(Error::Conflict("the call already ended".into())));
		}
	}
	// The package names its tools without the app's prefix.
	let name = record
		.tool_id
		.strip_prefix(&format!("{}.", app.id))
		.unwrap_or(&record.tool_id);
	let reply = pod_runtime::call_tool(
		outside,
		&f.store,
		&package,
		(name, &record.input),
		(token, &record.node),
		dependencies,
	)
	.await
	.map_err(sent)?;
	Ok(match reply {
		AppToolReply::Succeeded { output } => Ok(output),
		AppToolReply::Failed { message, .. } => Err(message),
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::app_api::DeclaredEffect;
	use rstest::rstest;
	use serde_json::json;

	fn config(effects: &[&str]) -> ScriptToolConfig {
		serde_json::from_value(json!({
			"language": "python", "source": "print(1)", "replay": "idempotent",
			"input_schema": {}, "output_schema": {}, "declared_effects": effects,
			"examples": [],
		}))
		.unwrap()
	}

	#[rstest]
	#[case::pure(&[], true)]
	#[case::reads(&["records:read"], true)]
	#[case::writes(&["records:read", "records:write"], false)]
	#[case::notifies(&["notify"], false)]
	fn a_page_that_only_reads_calls_only_tools_that_read(
		#[case] effects: &[&str],
		#[case] allowed: bool,
	) {
		let app = DeclaredEffects::new([
			DeclaredEffect::RecordsRead,
			DeclaredEffect::RecordsWrite,
			DeclaredEffect::Notify,
		]);
		let scope = |effects| AppCallerScope {
			caller_kind: AppCallerKind::ViewerToken,
			declared_effects: Some(effects),
			..AppCallerScope::browser_session()
		};
		let get = crate::apps::tenant_apps::service::narrow_effects_for_method(&app, true);
		assert_eq!(
			effects_within(&scope(get), &config(effects)).is_ok(),
			allowed
		);
		assert!(effects_within(&scope(app), &config(effects)).is_ok());
	}

	#[rstest]
	#[case::never_sent(false, InvocationStatus::Refused)]
	#[case::no_answer(true, InvocationStatus::Uncertain)]
	fn a_lost_call_was_refused_or_its_end_is_not_known(
		#[case] sent: bool,
		#[case] status: InvocationStatus,
	) {
		let error = Error::Unavailable("gone".into());
		assert_eq!(Lost { sent, error }.status(), status);
	}
}
