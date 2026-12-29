//! What one Script tool command needs of its Run's authority (#1657 d7, d9).
//! Each step takes the authority, decides in one transaction and gives the
//! authority up again, so nothing is held while the Runner works (ADR 0219).
use super::{Access, CallLease, WorkerAuthority};
use crate::apps::execution::repositories::{operations::pods, subnodes};
use crate::apps::identity::repositories::catalog_approvals;
use crate::apps::registry::repositories::script_tools::{
	self, AGENT_CALLER, InvocationRecord, NewInvocation, StartInvocationOutcome,
};
use crate::apps::registry::services::script_calls::{check_cycle, runnable, script_config};
use crate::apps::registry::services::script_deps::ValidatedDependencyLock;
use crate::database::visibility::VisibilityEpoch;
use crate::{Error, Result, domain::Run, store::Store};
use aidash_application::ports::capabilities::pod_operations::PodContext;
use aidash_application::registry::system::can_admit_without_catalog_approval;
use aidash_domain::{registry::EntityRef, tool::script::ScriptToolConfig};
use serde_json::Value;
use uuid::Uuid;

/// Whose Script tool call a Run executes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ScriptCall<'a> {
	/// The Run exists only for this invocation.
	Own(Uuid),
	/// The Run's Agent called a tool of its own.
	Bound {
		/// The journaled tool call, so a repeated step finds the same invocation.
		key: &'a str,
		tool: &'a EntityRef,
		input: &'a Value,
	},
}

/// A command that may start now.
pub(crate) struct Admitted {
	pub config: ScriptToolConfig,
	/// Each lock with the digest of its stored bundle.
	pub bundles: Vec<(ValidatedDependencyLock, String)>,
	pub pod: PodContext,
}

impl WorkerAuthority {
	/// The Run's authority as it is now. The caller ends it with `CallLease::end`.
	async fn hold_for_script(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<(CallLease, VisibilityEpoch)> {
		if self.remote().is_some() || !run.is_local(store.deployment.as_str()) {
			return Err(Error::Invalid(
				"a Script tool runs only on the Deployment that owns its Run".into(),
			));
		}
		let visibility = VisibilityEpoch::begin_for(outside, store, "tool").await?;
		let mut call = self.call(outside).await?;
		if let Err(error) = Self::remember_file_catalog(call.access_mut()?, run, None).await {
			return call.end(Err(error)).await;
		}
		Ok((call, visibility))
	}

	/// The invocation `call` stands for, made now for an Agent's own call.
	/// `UncertainConflict` is a call nobody may repeat.
	pub(crate) async fn script_invocation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		call: ScriptCall<'_>,
	) -> Result<StartInvocationOutcome> {
		let (lease, _visibility) = self.hold_for_script(outside, store, run).await?;
		let result = async {
			let mut access = Access::under_lease(lease.access()?).await?;
			let result = find(&mut access, run, call).await;
			access.finish(result).await
		}
		.await;
		lease.end(result).await
	}

	/// Checks that `record` may run now and places its Task Pod.
	pub(crate) async fn admit_script(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		record: &InvocationRecord,
	) -> Result<Admitted> {
		if !store.capabilities.0.admission {
			return Err(Error::Refused("CAPABILITIES_DISABLED".into()));
		}
		aidash_application::usage::require(
			store.admission.as_ref(),
			&record.tenant,
			aidash_application::usage::Work::SandboxedTool,
		)
		.await?;
		pods::require_app_writable_storage(outside, store, &record.tenant, run.task_id).await?;
		let (mut lease, _visibility) = self.hold_for_script(outside, store, run).await?;
		let result = async {
			// A refused call places no Pod.
			checked(lease.access()?, run, record).await?;
			let pod = self
				.task_pod(outside, store, &mut lease, run)
				.await?
				.ok_or_else(|| {
					Error::Invalid("this Deployment has no Runner for Script tools".into())
				})?;
			// The Pod is placed with the authority released (ADR 0255), so what
			// allows the call is read again under the refreshed one.
			let (config, bundles) = checked(lease.access()?, run, record).await?;
			Ok(Admitted {
				config,
				bundles,
				pod,
			})
		}
		.await;
		lease.end(result).await
	}
}

/// [`allowed`] in a transaction of its own under the Run's lease.
async fn checked(
	outer: &Access,
	run: &Run,
	record: &InvocationRecord,
) -> Result<(ScriptToolConfig, Vec<(ValidatedDependencyLock, String)>)> {
	let mut access = Access::under_lease(outer).await?;
	let result = allowed(&mut access, run, record).await;
	access.finish(result).await
}

async fn find(
	access: &mut Access,
	run: &Run,
	call: ScriptCall<'_>,
) -> Result<StartInvocationOutcome> {
	let tenant = access.identity.tenant.clone();
	let (key, tool, input) = match call {
		ScriptCall::Own(id) => {
			let record = script_tools::get_invocation(&mut **access.tx, &tenant, id)
				.await?
				.filter(|record| {
					record.run_id == Some(run.id) && record.task_id == Some(run.task_id)
				})
				.ok_or_else(|| {
					Error::Invalid("this Run was not made for its Script tool call".into())
				})?;
			return Ok(StartInvocationOutcome::Deduplicated(record));
		}
		ScriptCall::Bound { key, tool, input } => (key, tool, input),
	};
	// App API requests of the script act for the person above the whole chain.
	let subject = access
		.subjects
		.first()
		.cloned()
		.unwrap_or_else(|| access.identity.subject.clone());
	let node = access.catalog_node().await?;
	// An Agent a script started works under that script's call (#1657 d22).
	let parent = script_tools::call_of_task(&mut **access.tx, &tenant, run.task_id).await?;
	let above = script_tools::calls_above(&mut **access.tx, &tenant, parent).await?;
	check_cycle(&above, tool)?;
	let config = script_config(&catalog_approvals::definition(&mut access.tx, tool).await?)?;
	script_tools::start_invocation(
		&mut **access.tx,
		NewInvocation {
			id: Uuid::new_v4(),
			tenant: &tenant,
			node: node.as_str(),
			tool_id: &tool.id,
			tool_version: &tool.version,
			run_id: Some(run.id),
			task_id: Some(run.task_id),
			duty_id: None,
			caller_kind: AGENT_CALLER,
			caller_subject: &subject,
			parent_invocation_id: parent,
			input,
			idempotency_key: Some(key),
			replay: config.replay,
			started_at: chrono::Utc::now(),
		},
	)
	.await
}

/// The tool `record` calls with its stored bundles, if it may run now.
async fn allowed(
	access: &mut Access,
	run: &Run,
	record: &InvocationRecord,
) -> Result<(ScriptToolConfig, Vec<(ValidatedDependencyLock, String)>)> {
	let metadata = run.metadata();
	if metadata.phase.is_terminal() || run.control != aidash_domain::RunControl::Active {
		return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
	}
	subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
	let tool = EntityRef {
		id: record.tool_id.clone(),
		version: record.tool_version.clone(),
	};
	let node = access.catalog_node().await?;
	if node.as_str() != record.node {
		return Err(Error::Invalid(
			"this Script tool call belongs to another Node".into(),
		));
	}
	let approved =
		catalog_approvals::require_current(&mut access.tx, &record.tenant, &node, &tool).await;
	let definition = catalog_approvals::definition(&mut access.tx, &tool).await?;
	match approved {
		Ok(()) => {}
		// A built-in app's tool needs no approval, so it has none to hold.
		Err(error) if error.is_forbidden() => {
			if !can_admit_without_catalog_approval(&definition) {
				return Err(Error::Invalid(format!(
					"{}@{} is no longer approved on this Node",
					tool.id, tool.version
				)));
			}
		}
		Err(error) => return Err(error),
	}
	let config = script_config(&definition)?;
	let bundles = runnable(&mut **access.tx, &record.tenant, &tool, &config).await?;
	Ok((config, bundles))
}
