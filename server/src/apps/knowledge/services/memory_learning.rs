//! Enrollment and dispatch authority for Built-in Memory learning.
pub(crate) mod dreaming;
mod provider;
use crate::{
	Error, Result, apps::identity::repositories::approval_preferences::is_person,
	authorization::access::Access, federation::Federation,
};
use aidash_domain::{
	memory::learning_roles::openrouter_roles, nodes::NodeName, registry::EntityRef,
};
pub(super) use provider::provider as duty_provider;

pub(crate) async fn provision_requested_role(
	access: &mut Access,
	runtime: &Federation,
	node: &NodeName,
	agent: &EntityRef,
) -> Result<()> {
	let Some(role) = openrouter_roles()
		.into_iter()
		.find(|role| role.agent.id == agent.id && role.agent.version == agent.version)
	else {
		return Ok(());
	};
	if !is_person(&access.snapshot.bundle, &access.identity.subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	access.use_node(node.clone()).await?;
	// Register this fixed declaration even on a Deployment whose Secret
	// Store is absent. Admission still checks the Deployment and the Tenant's
	// live Provider Credential before the definition can be used.
	let validation = runtime
		.registry
		.validation()
		.with_provider_credentials(true);
	for entry in [&role.model, &role.agent] {
		crate::apps::registry::repositories::register_in(
			&mut access.tx,
			entry,
			runtime.config.deployment.as_str(),
			&validation,
		)
		.await?;
	}
	Ok(())
}

use super::super::repositories::{
	engine_jobs,
	memory_enrollment::{self, Enrollment},
};
use crate::{
	apps::{
		identity::{repositories as identity, services::catalog},
		workspaces::{repositories::duties as duties_repo, services::duties::Adapter},
	},
	authorization::identity::Actor,
	store::Store,
};
use aidash_application::duties::{self as duties, DutyScope};
use aidash_domain::{
	duties::{Definition, Duty, Patch},
	memory::enrollment::{Payer, Route, Selection},
	model::ModelConfig,
	provider_credentials::Provider,
};
use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnrollmentUpdate {
	dreaming: Option<dreaming::Update>,
	pub(crate) expected_revision: i64,
	pub(crate) selection: Option<Selection>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Awaiting {
	CatalogApproval { root: EntityRef },
	InferenceRoute,
	DutyBudget,
	DutyPaused,
	ExternalConnection { root: EntityRef },
	PayerAuthorization,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct EnrollmentView {
	dreaming: dreaming::View,
	pub(crate) node: NodeName,
	pub(crate) revision: i64,
	pub(crate) selection: Option<Selection>,
	pub(crate) duty_id: Option<Uuid>,
	pub(crate) awaiting: Vec<Awaiting>,
}

fn view(node: &NodeName, enrollment: Enrollment, awaiting: Vec<Awaiting>) -> EnrollmentView {
	EnrollmentView {
		dreaming: Default::default(),
		node: node.clone(),
		revision: enrollment.revision,
		selection: enrollment.selection,
		duty_id: enrollment.duty,
		awaiting,
	}
}

/// The provider question an OpenRouter route rests on: whether these models,
/// reached through this Provider Credential, support structured output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteProbe {
	credential: Uuid,
	model_ids: Vec<String>,
}

/// The provider's answer for exactly this question. An answer about another
/// credential or other models says nothing about this one.
fn answered(probed: &[(RouteProbe, bool)], needed: &RouteProbe) -> Option<bool> {
	probed
		.iter()
		.find(|(asked, _)| asked == needed)
		.map(|(_, available)| *available)
}

/// How often an enrollment asks the provider before it gives up on a selection,
/// credential or model that keeps changing.
const ROUTE_PROBES: usize = 3;

/// An authenticated user may inspect or change their enrollment on this Thread's Node.
///
/// The change commits in one transaction or not at all. The provider is asked
/// outside it (ADR 0224): a transaction that lacks the answer rolls back, and
/// the enrollment starts again with the answer, checking everything afresh.
pub(crate) async fn enrollment(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	thread: Uuid,
	update: Option<EnrollmentUpdate>,
) -> Result<EnrollmentView> {
	let Actor::Subject(person) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	let store = &runtime.store;
	// The enrollment and the Dreaming policy can each rest on a route of their own.
	let mut probed: Vec<(RouteProbe, bool)> = Vec::new();
	for _ in 0..=ROUTE_PROBES {
		let mut needed = None;
		let outcome = Access::scoped(outside, store, &person, async |access| {
			let mut response = enroll(
				runtime,
				access,
				thread,
				update.as_ref(),
				&probed,
				&mut needed,
			)
			.await?;
			if update.is_some() {
				let current = memory_enrollment::read(access, &response.node).await?;
				dreaming::ensure(access, store, &response.node, &current).await?;
			}
			response.dreaming = dreaming::view(access, &response.node, store).await?;
			if update
				.as_ref()
				.is_some_and(|update| update.dreaming.is_some())
			{
				let tenant = access.identity.tenant.clone();
				engine_jobs::retry_refused(access.tx.as_mut(), &tenant).await?;
			}
			Ok(response)
		})
		.await;
		let probe = match (outcome, needed) {
			(Err(error), Some(_)) if !outside.is_usable() => return Err(error),
			(_, Some(probe)) => probe,
			(outcome, None) => return outcome,
		};
		let available = route_available(outside, store, &person.tenant, &probe).await;
		probed.push((probe, available));
	}
	Err(Error::Conflict(
		"the memory learning route changed while it was checked; try again".into(),
	))
}

/// Ask OpenRouter about `probe` with no transaction open.
async fn route_available(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	probe: &RouteProbe,
) -> bool {
	use aidash_application::provider_access::{Context, MaintenancePurpose};
	let provider_access = identity::provider_credentials::AdmittedAccess {
		store: store.clone(),
	};
	let context = Context {
		tenant: tenant.to_owned(),
		provider_credential_id: Some(probe.credential),
		maintenance: Some(MaintenancePurpose::MemoryRetention),
		..Context::default()
	};
	for model_id in &probe.model_ids {
		let available = aidash_integrations::openrouter::structured_output_available(
			outside,
			&store.provider_clients,
			&provider_access,
			&context,
			model_id,
		)
		.await;
		if !matches!(available, Ok(true)) {
			return false;
		}
	}
	true
}

/// Read or change the enrollment inside the caller's transaction. When it needs
/// a provider answer that `probed` does not hold, it sets `needed` and fails, so
/// that the transaction rolls back.
async fn enroll(
	runtime: &Federation,
	access: &mut Access,
	thread: Uuid,
	update: Option<&EnrollmentUpdate>,
	probed: &[(RouteProbe, bool)],
	needed: &mut Option<RouteProbe>,
) -> Result<EnrollmentView> {
	let update_is_requested = update.is_some();
	let tenant = access.identity.tenant.clone();
	if !is_person(&access.snapshot.bundle, &access.identity.subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	access.require_thread(thread, "thread.read").await?;
	let node = access.thread_node(thread).await?;
	access.use_node(node.clone()).await?;
	if let Some(settings) = update.as_ref().and_then(|u| u.dreaming.as_ref()) {
		dreaming::configure(access, &runtime.store, &node, settings, probed, needed).await?;
	}
	let current = if let Some(update) = update {
		memory_enrollment::configure(
			access,
			&node,
			update.expected_revision,
			update.selection.clone(),
		)
		.await?
	} else {
		memory_enrollment::read(access, &node).await?
	};
	let Some(selected) = &current.selection else {
		return Ok(view(&node, current, vec![]));
	};
	let roots = [&selected.extraction_agent, &selected.consolidation_agent];
	let mut awaiting = Vec::new();
	let mut roles = Vec::new();
	for (index, root) in roots.into_iter().enumerate() {
		if index == 1 && root == &selected.extraction_agent {
			continue;
		}
		if update_is_requested {
			provision_requested_role(access, runtime, &node, root).await?;
		}
		match approved_model(access, &node, root).await? {
			Some(role) => roles.push(role),
			None => awaiting.push(Awaiting::CatalogApproval { root: root.clone() }),
		}
	}
	for scope in &selected.external_scopes {
		if !identity::catalog_approvals::approved(&mut access.tx, &tenant, &node, &scope.tool)
			.await?
		{
			awaiting.push(Awaiting::CatalogApproval {
				root: scope.tool.clone(),
			});
			continue;
		}
		match super::super::repositories::external_memory::require_scope(access, scope).await {
			Ok(()) => {}
			Err(Error::ForbiddenBecause(_) | Error::AuthorityRefused(_) | Error::NotFound(_)) => {
				awaiting.push(Awaiting::ExternalConnection {
					root: scope.tool.clone(),
				});
			}
			Err(error) => return Err(error),
		}
	}
	if !awaiting.is_empty() {
		return Ok(view(&node, current, awaiting));
	}
	let payer = probed_payer(access, &runtime.store, selected, &roles, probed, needed).await?;
	let Some(payer) = payer else {
		return Ok(view(&node, current, vec![Awaiting::InferenceRoute]));
	};
	if current
		.payer
		.as_ref()
		.is_some_and(|pinned| *pinned != payer)
	{
		return Ok(view(&node, current, vec![Awaiting::PayerAuthorization]));
	}
	let existing = match current.duty {
		Some(duty) => {
			duties_repo::load(&mut *access.tx, &tenant, duty, update_is_requested).await?
		}
		None => None,
	};
	let duty = match (update_is_requested, existing) {
		(true, existing) => ensure_duty(runtime, access, thread, selected, existing).await?,
		(false, Some(duty)) => duty,
		(false, None) => return Ok(view(&node, current, vec![Awaiting::PayerAuthorization])),
	};
	let budget_available = match &payer {
		Payer::OpenRouter { .. } => has_duty_budget(access, &node, duty.id).await?,
		_ => true,
	};
	if duty.halt.is_some() {
		awaiting.push(Awaiting::DutyPaused);
	}
	if !budget_available {
		awaiting.push(Awaiting::DutyBudget);
	}
	let permitted = awaiting.is_empty();
	if permitted && current.payer.is_none() {
		awaiting.push(Awaiting::PayerAuthorization);
	}
	// A read can report missing prerequisites but cannot register or activate a Duty.
	if !update_is_requested {
		return Ok(view(&node, current, awaiting));
	}
	memory_enrollment::attach(
		access,
		&node,
		&current,
		duty.id,
		if permitted {
			Some(payer)
		} else {
			current.payer.clone()
		},
	)
	.await?;
	if permitted {
		awaiting.clear();
	}
	Ok(view(
		&node,
		memory_enrollment::read(access, &node).await?,
		awaiting,
	))
}

async fn approved_model(
	access: &mut Access,
	node: &NodeName,
	root: &EntityRef,
) -> Result<Option<aidash_domain::registry::Entry>> {
	let tenant = access.identity.tenant.clone();
	if !identity::catalog_approvals::approved(&mut access.tx, &tenant, node, root).await? {
		return Ok(None);
	}
	let result = async {
		let agent = catalog::entry(access, root, "agent.execute").await?;
		if agent.kind != "agent" {
			return Err(Error::Invalid("memory Duty requires an Agent".into()));
		}
		let model: EntityRef = serde_json::from_value(agent.config["model"].clone())
			.map_err(|_| Error::Invalid("memory Duty Agent requires a pinned Model".into()))?;
		let address = access.catalog_address().await?;
		let subjects = access.subjects.clone();
		access.subjects.push(aidash_domain::qualified_agent(
			&address,
			&root.id,
			&root.version,
		));
		let entry = catalog::entry(access, &model, "model.infer").await;
		access.subjects = subjects;
		let entry = entry?;
		if entry.kind != "model" {
			return Err(Error::Invalid("memory Duty requires a Model".into()));
		}
		Ok(entry)
	}
	.await;
	match result {
		Ok(model) => Ok(Some(model)),
		Err(Error::ForbiddenBecause(_) | Error::AuthorityRefused(_) | Error::NotFound(_)) => {
			Ok(None)
		}
		Err(error) => Err(error),
	}
}

enum PreparedPayer {
	Unavailable,
	Ready(Payer),
	/// The payer if the provider answers yes.
	ProbeOpenRouter(RouteProbe),
}

async fn prepare_payer(
	access: &mut Access,
	store: &Store,
	selected: &Selection,
	entries: &[aidash_domain::registry::Entry],
) -> Result<PreparedPayer> {
	let models = entries
		.iter()
		.map(|entry| ModelConfig::from_stored(entry.config.clone()))
		.collect::<aidash_domain::Result<Vec<_>>>()?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	for model in &models {
		let route = match selected.route {
			Route::ChatGptPlan => model.plan_connection.as_deref() == Some("chatgpt"),
			Route::OpenRouter => model.provider_credential.as_deref() == Some("openrouter"),
			Route::DeploymentHosted => {
				model.provider_credential.is_none()
					&& model.plan_connection.is_none()
					&& matches!(
						store.keyless.data_protection_destination(&model.endpoint),
						Ok(aidash_domain::data_protection::Destination::DeploymentHosted)
					)
			}
		};
		if !route {
			return Ok(PreparedPayer::Unavailable);
		}
		match identity::provider_credentials::check_task_route(
			&mut *access.tx,
			store,
			&tenant,
			&subject,
			model,
			model.reasoning_effort,
			false,
		)
		.await
		{
			Ok(()) => {}
			Err(Error::Invalid(_) | Error::ForbiddenBecause(_) | Error::Plan(_)) => {
				return Ok(PreparedPayer::Unavailable);
			}
			Err(error) => return Err(error),
		}
	}
	Ok(match selected.route {
		Route::ChatGptPlan => {
			match identity::plan_connections::held(
				&mut *access.tx,
				&tenant,
				&subject,
				Provider::Chatgpt,
			)
			.await?
			{
				Some(plan) => PreparedPayer::Ready(Payer::ChatGptPlan {
					connection: plan.id,
					identity: plan.identity_id,
				}),
				None => PreparedPayer::Unavailable,
			}
		}
		Route::OpenRouter => {
			let credential = identity::provider_credentials::bound_credential_id(
				&mut *access.tx,
				&tenant,
				Provider::Openrouter.id(),
			)
			.await?;
			PreparedPayer::ProbeOpenRouter(RouteProbe {
				credential,
				model_ids: models.into_iter().map(|model| model.model_id).collect(),
			})
		}
		Route::DeploymentHosted => PreparedPayer::Ready(Payer::DeploymentHosted),
	})
}

/// The payer that the provider confirmed. Without its answer this sets `needed`
/// and fails, so that the caller asks outside the transaction.
async fn probed_payer(
	access: &mut Access,
	store: &Store,
	selected: &Selection,
	entries: &[aidash_domain::registry::Entry],
	probed: &[(RouteProbe, bool)],
	needed: &mut Option<RouteProbe>,
) -> Result<Option<Payer>> {
	Ok(
		match prepare_payer(access, store, selected, entries).await? {
			PreparedPayer::Unavailable => None,
			PreparedPayer::Ready(payer) => Some(payer),
			PreparedPayer::ProbeOpenRouter(probe) => match answered(probed, &probe) {
				Some(available) => available.then_some(Payer::OpenRouter {
					credential: probe.credential,
				}),
				None => {
					*needed = Some(probe);
					return Err(Error::Conflict(
						"the memory learning route has not been checked".into(),
					));
				}
			},
		},
	)
}

/// The payer as far as Aidash can tell without the provider. An enrollment
/// asked the provider before it pinned a payer. This runs inside a dispatch or
/// read transaction, so it rechecks only what Aidash holds (ADR 0224); the
/// provider answers for itself when the model is called.
async fn current_payer(
	access: &mut Access,
	store: &Store,
	selected: &Selection,
	entries: &[aidash_domain::registry::Entry],
) -> Result<Option<Payer>> {
	Ok(
		match prepare_payer(access, store, selected, entries).await? {
			PreparedPayer::Unavailable => None,
			PreparedPayer::Ready(payer) => Some(payer),
			PreparedPayer::ProbeOpenRouter(probe) => Some(Payer::OpenRouter {
				credential: probe.credential,
			}),
		},
	)
}

async fn has_duty_budget(access: &mut Access, node: &NodeName, duty: Uuid) -> Result<bool> {
	use aidash_domain::budgets::{Gate, Scope};
	let charge = identity::budgets::Charge {
		tenant: access.identity.tenant.clone(),
		node: node.as_str().to_owned(),
		root_subject: access.identity.subject.clone(),
		duty,
	};
	let (gate, budgets) = identity::budgets::gate_for(&mut *access.tx, &charge, Utc::now()).await?;
	Ok(matches!(gate, Gate::Open)
		&& budgets.iter().any(
			|budget| matches!(budget.definition.scope, Scope::Duty { duty_id } if duty_id == duty),
		))
}

async fn ensure_duty(
	runtime: &Federation,
	access: &mut Access,
	thread: Uuid,
	selection: &Selection,
	existing: Option<Duty>,
) -> Result<Duty> {
	let mut scope = Adapter {
		access,
		store: &runtime.store,
		scratch_policy: &runtime.config.scratch_policy,
		now: Utc::now(),
	};
	let agent = selection.extraction_agent.clone();
	if let Some(duty) = existing {
		if duty.requester != scope.subject() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if duty.definition.agent.as_ref() != Some(&agent) {
			return Ok(duties::update(
				&mut scope,
				duty.id,
				Patch {
					agent: Some(agent),
					..Default::default()
				},
			)
			.await?);
		}
		return Ok(duty);
	}
	Ok(duties::register(
		&mut scope,
		thread,
		Definition {
			task_model: None,
			playbook: None,
			title: "Built-in Memory learning".into(),
			mission:
				"Learn durable facts from authorized Node sources and maintain the memory bank."
					.into(),
			procedure: String::new(),
			goal: None,
			agent: Some(agent),
			conductor: false,
			trigger: None,
			approval_mode: None,
			max_lateness_seconds: aidash_domain::duties::DEFAULT_MAX_LATENESS_SECONDS,
			pause_after_failures: aidash_domain::duties::DEFAULT_PAUSE_AFTER_FAILURES,
			router: None,
			watcher: None,
			router_tool: None,
			watcher_tool: None,
			allowed_script_tools: vec![],
			scratch_space_id: None,
			completion_review: None,
		},
		duties::Origin::Person,
	)
	.await?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LearningStage {
	Extraction,
	Consolidation,
}

/// Stable authority carried by a claimed source job. The worker looks it up
/// using the Requester's credential recorded by the Duty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DutyPin {
	pub duty: Uuid,
	pub revision: i64,
	pub stage: LearningStage,
}

#[derive(Clone)]
pub(crate) struct AuthorizedDuty {
	pub allowance: Option<dreaming::Allowance>,
	pub external_scopes: Vec<aidash_domain::memory::enrollment::ExternalScope>,
	pub payer: Payer,
	pub model: aidash_domain::registry::Entry,
	pub charge: identity::budgets::Charge,
}

/// Check both authority and budget before admitting new work.
pub(crate) async fn authorize_duty(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	pin: &DutyPin,
) -> Result<AuthorizedDuty> {
	let duty = duty_authority(store, access, node, pin).await?;
	let (gate, covering) =
		identity::budgets::gate_for(&mut *access.tx, &duty.charge, Utc::now()).await?;
	identity::budgets::admit(gate)?;
	if matches!(&duty.payer, Payer::OpenRouter { .. })
		&& !covering.iter().any(|budget| {
			matches!(
				budget.definition.scope,
				aidash_domain::budgets::Scope::Duty { duty_id } if duty_id == pin.duty
			)
		}) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	Ok(duty)
}

/// Publication rechecks live authority even if the completed call spent the
/// remaining Budget. Models::admit_reserved gates each subsequent dispatch.
/// Recheck one enrollment under a shared lock held through dispatch and fact
/// admission. A settings update takes an exclusive lock and expires old jobs.
pub(crate) async fn duty_authority(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	pin: &DutyPin,
) -> Result<AuthorizedDuty> {
	if !is_person(&access.snapshot.bundle, &access.identity.subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	access.use_node(node.clone()).await?;
	let current = memory_enrollment::read_for_dispatch(access, node).await?;
	if current.revision != pin.revision || current.duty != Some(pin.duty) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let selection = current.selection.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let payer = current.payer.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let tenant = access.identity.tenant.clone();
	let requester = access.identity.subject.clone();
	let duty = duties_repo::load(&mut *access.tx, &tenant, pin.duty, false)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if duty.halt.is_some()
		|| duty.requester != requester
		|| duty.credential_id != access.identity.credential_id
		|| access.thread_node(duty.thread_id).await? != *node
		|| duty.definition.agent.as_ref() != Some(&selection.extraction_agent)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let root = match pin.stage {
		LearningStage::Extraction => &selection.extraction_agent,
		LearningStage::Consolidation => &selection.consolidation_agent,
	};
	let model = approved_model(access, node, root)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let current = current_payer(access, store, &selection, std::slice::from_ref(&model)).await?;
	if current.as_ref() != Some(&payer) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let charge = identity::budgets::Charge {
		tenant,
		node: node.as_str().to_owned(),
		root_subject: requester,
		duty: pin.duty,
	};
	Ok(AuthorizedDuty {
		allowance: None,
		external_scopes: selection.external_scopes,
		payer,
		model,
		charge,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Another request can change the selection or the credential while the
	/// provider is asked. The answer must not enable the new choice.
	#[test]
	fn a_provider_answer_covers_only_the_route_it_was_asked_about() {
		let asked = RouteProbe {
			credential: Uuid::from_u128(1),
			model_ids: vec!["a".into()],
		};
		let probed = [(asked.clone(), true)];
		assert_eq!(answered(&probed, &asked), Some(true));
		for changed in [
			RouteProbe {
				credential: Uuid::from_u128(2),
				..asked.clone()
			},
			RouteProbe {
				model_ids: vec!["b".into()],
				..asked.clone()
			},
		] {
			assert_eq!(answered(&probed, &changed), None);
		}
		assert_eq!(answered(&[], &asked), None);
		// A request can need two routes: its enrollment's and its Dreaming policy's.
		let second = RouteProbe {
			credential: Uuid::from_u128(3),
			..asked.clone()
		};
		let probed = [(asked.clone(), true), (second.clone(), false)];
		assert_eq!(answered(&probed, &asked), Some(true));
		assert_eq!(answered(&probed, &second), Some(false));
	}
}
