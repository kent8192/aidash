use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, AuthorizationBundle, AuthorizationCatalog,
	database_time,
};
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::repositories::catalog_approvals::TenantCatalog;
use crate::apps::identity::repositories::catalog_requests as requests;
use crate::apps::identity::repositories::catalog_review::ReviewScope;
use crate::apps::identity::services::tenant_administration::TenantAdministrations;
use crate::apps::identity::{
	Authorization, Snapshot,
	catalog::Binding,
	identity::{Credential, IssuedCredential},
	policy::{Decision, Evaluation},
};
use crate::authorization::{access::Access, identity::Actor, identity::SubjectIdentity};
use crate::{Error, Result, federation::Federation};
use aidash_application::OutsideTx;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;
use reinhardt::injectable;

use serde_json::Value;

use uuid::Uuid;

type PendingCountKey = (usize, String, String, Uuid, i64);
struct PendingCountCache {
	runtime: std::sync::Weak<tokio::sync::Notify>,
	requests: Vec<(Uuid, i64)>,
	approvals: Vec<(String, String, String, i64)>,
	nodes: std::collections::BTreeSet<aidash_domain::nodes::NodeName>,
	count: u64,
	expires: std::time::Instant,
}
static PENDING_COUNTS: std::sync::LazyLock<
	std::sync::Mutex<std::collections::HashMap<PendingCountKey, PendingCountCache>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn control_service(f: Federation) -> Authorization {
	Authorization {
		pool: f.store.control_pool,
	}
}

use crate::apps::identity::serializers::policies::{
	AuthorizationPage, AuthorizationUpdate, CatalogApprovalInput, CatalogApprovalRequestPage,
	CatalogApprovalRequestView, CatalogImpactQuery, CatalogInput, CatalogMailPreference,
	CatalogPendingCount, CatalogRequestDecline, CatalogRequestInput, CatalogRequestNextAction,
	CatalogRequestPage, CatalogRequestReview, CatalogReviewQuery, CatalogReviewResult,
	CredentialInput, CredentialPage, CredentialRevocation, DecisionPage, PolicyReplacement,
	PolicyWarning,
};
use aidash_application::authorization::catalog::review::{
	ApprovalReview, ApprovalReviewSubmission, ReviewItem,
};
use aidash_application::ports::catalog::CatalogMutation;
use aidash_domain::identity::catalog_request::{
	CATALOG_REQUEST_CREATE, CATALOG_REQUEST_DECLINE, CATALOG_REQUEST_FULFIL,
	CATALOG_REQUEST_WITHDRAW, CatalogApprovalRequest as ApprovalRequest,
	CatalogApprovalRequestState as RequestState, NewCatalogApprovalRequest,
};

/// A Tenant's policy, credentials and Catalog Approvals. A Deployment
/// Administrator manages any Tenant's; a Tenant's own subjects act through a
/// Mapping under its policy actions (#356, #357, #358).
/// Evaluation bodies are simulations of authority, never execution credentials.
#[derive(Clone)]
pub struct PolicyAdministration {
	runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> PolicyAdministration {
	PolicyAdministration { runtime }
}

/// A Tenant route acts only for a subject of the Tenant it names.
fn tenant_subject(actor: Actor, tenant: &str) -> Result<SubjectIdentity> {
	match actor {
		Actor::Subject(identity) if identity.tenant == tenant => Ok(identity),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		)),
	}
}

/// Parse `kind/id@version` or `id@version` from the review query.
fn review_entry(value: &str) -> Result<crate::registry::EntityRef> {
	let value = value.rsplit_once('/').map_or(value, |(_, rest)| rest);
	let (id, version) = value
		.rsplit_once('@')
		.filter(|(id, version)| !id.is_empty() && !version.is_empty())
		.ok_or_else(|| Error::Invalid("an entry is id@version".into()))?;
	Ok(crate::registry::EntityRef {
		id: id.into(),
		version: version.into(),
	})
}

fn request_audit_actor(identity: &SubjectIdentity) -> AdministrationActor {
	AdministrationActor::Subject {
		subject: identity.subject.clone(),
	}
}

async fn record_request_event(
	access: &mut Access,
	actor: &AdministrationActor,
	action: &str,
	tenant: &str,
	subject: &str,
) -> Result<()> {
	actor
		.record(
			&mut *access.tx,
			AdministrationEvent {
				action,
				identity: None,
				registration: None,
				mapping: None,
				tenant: Some(tenant),
				subject: Some(subject),
				invitation: None,
			},
		)
		.await
}

pub(crate) async fn request_review_for(
	access: &mut Access,
	store: &crate::store::Store,
	deployment: &aidash_domain::nodes::DeploymentId,
	node: &aidash_domain::nodes::NodeName,
	root: &crate::registry::EntityRef,
) -> Result<ApprovalReview> {
	access.set_node(node.clone());
	let mut scope = ReviewScope {
		access,
		live_nodes: None,
		include_node_revisions: false,
		node: deployment.node(node.clone()),
		validation: crate::bootstrap::registry_validation_for(store),
	};
	Ok(aidash_application::authorization::catalog::review::review(&mut scope, root).await?)
}

/// Reviews belong to one authority transaction. The pending list, count and
/// App decisions all require the same live closure and visible approval item.
#[derive(Default)]
pub(crate) struct PendingReviews {
	reviews: std::collections::BTreeMap<(String, String, String), ApprovalReview>,
}

impl PendingReviews {
	pub(crate) async fn pending(
		&mut self,
		access: &mut Access,
		f: &Federation,
		request: &ApprovalRequest,
	) -> Result<Option<&ApprovalReview>> {
		Ok(self
			.current(access, f, request)
			.await?
			.filter(|review| !review.ready && review.items.iter().any(ReviewItem::awaits_approver)))
	}

	/// A recorded approval pointer still requires a readable, unchanged
	/// closure and approval authority over a visible item, even after fulfilment.
	pub(crate) async fn pointer_visible(
		&mut self,
		access: &mut Access,
		f: &Federation,
		request: &ApprovalRequest,
	) -> Result<bool> {
		Ok(request.state != RequestState::Stale
			&& self
				.current(access, f, request)
				.await?
				.is_some_and(|review| review.items.iter().any(|item| item.can_approve)))
	}

	async fn current(
		&mut self,
		access: &mut Access,
		f: &Federation,
		request: &ApprovalRequest,
	) -> Result<Option<&ApprovalReview>> {
		let key = (
			request.node.as_str().to_owned(),
			request.root.id.clone(),
			request.root.version.clone(),
		);
		let review = match self.reviews.entry(key) {
			std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
			std::collections::btree_map::Entry::Vacant(entry) => {
				// The caller may be rechecking a Run on another Node.
				let previous = (
					access.node.clone(),
					access.node_address.clone(),
					std::mem::take(&mut access.approved_catalog),
				);
				let current = request_review_for(
					access,
					&f.store,
					&f.config.deployment,
					&request.node,
					&request.root,
				)
				.await;
				(access.node, access.node_address, access.approved_catalog) = previous;
				match current {
					Ok(current) => entry.insert(current),
					Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::Invalid(_)) => {
						return Ok(None);
					}
					Err(error) => return Err(error),
				}
			}
		};
		Ok((request.closure_digest == review.closure_digest).then_some(&*review))
	}
}

/// Record stopping carry as a new revision without changing approval or lineage.
/// Each Node's row needs `catalog.approve` on that Node, as an approval does.
/// It leaves `access` on `node`.
async fn stop_carrying_revision(
	access: &mut Access,
	deployment: &aidash_domain::nodes::DeploymentId,
	node: &aidash_domain::nodes::NodeName,
	binding: &Binding,
	actor: &str,
) -> Result<Binding> {
	use aidash_application::ports::catalog::CatalogApprovalScope;
	access.set_node(node.clone());
	let reference = crate::registry::EntityRef {
		id: binding.entry_id.clone(),
		version: binding.entry_version.clone(),
	};
	let definition = crate::apps::identity::repositories::catalog_approvals::definition(
		&mut access.tx,
		&reference,
	)
	.await?;
	let mut scope = TenantCatalog {
		access,
		node: deployment.node(node.clone()),
		deployment_scope_orchestrated: false,
	};
	scope
		.require(
			&definition,
			aidash_application::authorization::catalog::approvals::CATALOG_APPROVE,
		)
		.await?;
	let updated = scope
		.compare_and_set(
			&binding.tenant,
			node,
			&reference,
			binding.revision,
			binding.enabled,
			aidash_domain::identity::catalog::RestrictionChange::Preserve,
		)
		.await?
		.ok_or_else(|| Error::Conflict("catalog revision changed".into()))?;
	scope.history(&updated, actor, None).await?;
	scope.stop_carrying(&updated).await?;
	Ok(updated)
}

/// Apply a selected approval on every Node in its scope under one policy lease.
async fn approve_scoped(
	access: &mut Access,
	deployment: &aidash_domain::nodes::DeploymentId,
	source: &aidash_domain::nodes::NodeName,
	approvals: &[aidash_application::authorization::catalog::approvals::Approval],
	satisfied: &std::collections::BTreeSet<(String, String)>,
	satisfied_other_nodes: &std::collections::BTreeSet<(String, String)>,
	extra_subjects: &std::collections::BTreeSet<String>,
) -> Result<Vec<Binding>> {
	use aidash_domain::identity::catalog::ApprovalScope;
	let tenant = access.identity.tenant.clone();
	let mut models = std::collections::BTreeSet::new();
	let mut resolved = approvals.to_vec();
	for item in &mut resolved {
		let entry = crate::apps::identity::repositories::catalog_approvals::definition(
			&mut access.tx,
			&item.entry,
		)
		.await?;
		if entry.kind == "model" {
			models.insert((item.entry.id.clone(), item.entry.version.clone()));
			item.scope = ApprovalScope::Deployment;
		}
	}
	let approvals = resolved.as_slice();
	let all_nodes = approvals
		.iter()
		.any(|item| item.scope == ApprovalScope::Deployment);
	let nodes = if all_nodes {
		crate::apps::identity::repositories::nodes::lock_tenant_late(&mut **access.tx, &tenant)
			.await?;
		crate::apps::identity::repositories::nodes::list_live(&mut **access.tx, &tenant)
			.await?
			.into_iter()
			.map(|node| node.name)
			.collect::<Vec<_>>()
	} else {
		vec![]
	};
	access.set_node(source.clone());
	let source_address = deployment.node(source.clone());
	let source_bindings =
		aidash_application::authorization::catalog::approvals::approve_reviewed_with_satisfied(
			&mut TenantCatalog {
				access,
				node: source_address.clone(),
				deployment_scope_orchestrated: all_nodes,
			},
			approvals,
			satisfied,
			extra_subjects,
		)
		.await?;
	for node in nodes.into_iter().filter(|node| node != source) {
		let address = deployment.node(node.clone());
		let old_prefix = format!("{source_address}/agents/");
		let new_prefix = format!("{address}/agents/");
		let translate = |subject: &String| {
			subject
				.strip_prefix(&old_prefix)
				.map_or_else(|| subject.clone(), |rest| format!("{new_prefix}{rest}"))
		};
		let mut selected = Vec::new();
		for item in approvals
			.iter()
			.filter(|item| item.scope == ApprovalScope::Deployment)
		{
			let mut item = item.clone();
			if item.enabled {
				if let Some(revision) = item.expected_node_revisions.get(node.as_str()) {
					item.expected_revision = *revision;
				} else {
					// The approver never saw this Node's state: create the
					// approval where there is none, and leave an existing one
					// as it is rather than overwrite it unseen. The
					// Deployment-wide scope still needs `catalog.approve` on
					// every current Node (decision 10 of #873).
					if let Some(row) =
						catalog_row(&mut **access.tx, &tenant, &node, &item.entry).await?
					{
						if models.contains(&(item.entry.id.clone(), item.entry.version.clone()))
							&& (!row.enabled || row.scope != "deployment")
						{
							return Err(Error::Conflict(
								"Review the current model approval revisions on every Node".into(),
							));
						}
						use aidash_application::ports::catalog::CatalogApprovalScope;
						access.set_node(node.clone());
						let definition =
							crate::apps::identity::repositories::catalog_approvals::definition(
								&mut access.tx,
								&item.entry,
							)
							.await?;
						TenantCatalog {
							access,
							node: address.clone(),
							deployment_scope_orchestrated: true,
						}
						.require(
							&definition,
							aidash_application::authorization::catalog::approvals::CATALOG_APPROVE,
						)
						.await?;
						continue;
					}
					item.expected_revision = 0;
				}
				// Groups are chosen when an Agent's subject is created. A Node
				// that already has the subject keeps its groups.
				if item.groups.is_some()
					&& access.snapshot.bundle.subjects.contains_key(
						&aidash_domain::qualified_agent(
							&address,
							&item.entry.id,
							&item.entry.version,
						),
					) {
					item.groups = None;
				}
			} else {
				// A withdrawal reaches every Node that still holds the same
				// Deployment-scoped approval. Withdrawing never widens use, so
				// it takes each Node's current revision instead of failing
				// on a change made there since the dialog opened.
				let Some(row) = catalog_row(&mut **access.tx, &tenant, &node, &item.entry).await?
				else {
					continue;
				};
				if !row.enabled || row.scope != "deployment" {
					continue;
				}
				item.expected_revision = row.revision;
			}
			if let Some(restriction) = &mut item.restriction {
				restriction.subjects = restriction.subjects.iter().map(&translate).collect();
			}
			selected.push(item);
		}
		if selected.is_empty() {
			continue;
		}
		let subjects = extra_subjects.iter().map(&translate).collect();
		access.set_node(node);
		aidash_application::authorization::catalog::approvals::approve_reviewed_with_satisfied(
			&mut TenantCatalog {
				access,
				node: address,
				deployment_scope_orchestrated: true,
			},
			&selected,
			satisfied_other_nodes,
			&subjects,
		)
		.await?;
	}
	access.set_node(source.clone());
	// "This Node only" takes a withdrawn row out of its Deployment scope, so
	// the other Nodes keep the approval and new Nodes copy theirs.
	for (binding, item) in source_bindings.iter().zip(approvals) {
		if !item.enabled && item.scope == ApprovalScope::Node {
			crate::apps::identity::repositories::catalog_mutation::set_scope(
				&mut access.tx,
				binding,
				ApprovalScope::Node,
			)
			.await?;
		}
	}
	settle_apps(access, deployment, source, approvals).await?;
	Ok(source_bindings)
}

/// What decided approvals mean for apps: an app version among them is served or
/// not, and an app may lose an Agent it asks.
async fn settle_apps(
	access: &mut Access,
	deployment: &aidash_domain::nodes::DeploymentId,
	node: &aidash_domain::nodes::NodeName,
	approvals: &[aidash_application::authorization::catalog::approvals::Approval],
) -> Result<()> {
	use crate::apps::tenant_apps::agents;
	agents::settle_approvals(access, deployment, node, approvals).await?;
	let withdrawn: Vec<_> = approvals
		.iter()
		.filter(|approval| !approval.enabled)
		.map(|approval| approval.entry.clone())
		.collect();
	if withdrawn.is_empty() {
		return Ok(());
	}
	agents::tell_about_lost_agents(access, node, &withdrawn).await
}

/// Complete a Marketplace model activation under the same policy transaction.
pub(crate) async fn finish_installed_model_approval(
	access: &mut Access,
	entry: &crate::registry::Entry,
) -> Result<()> {
	if entry.kind != "model" {
		return Ok(());
	}
	let address = access.catalog_address().await?;
	let tenant = access.identity.tenant.clone();
	let reference = crate::registry::EntityRef {
		id: entry.id.clone(),
		version: entry.version.clone(),
	};
	let row = catalog_row(&mut **access.tx, &tenant, &address.node, &reference)
		.await?
		.ok_or_else(|| Error::Conflict("activated model approval disappeared".into()))?;
	let nodes =
		&crate::apps::identity::repositories::nodes::list_live(&mut **access.tx, &tenant).await?;
	let mut revisions = std::collections::BTreeMap::new();
	for node in nodes {
		if node.name != address.node
			&& let Some(previous) =
				catalog_row(&mut **access.tx, &tenant, &node.name, &reference).await?
		{
			revisions.insert(node.name.to_string(), previous.revision);
		}
	}
	let approval = aidash_application::authorization::catalog::approvals::Approval {
		expected_node_revisions: revisions,
		carry_over: row.carry_over,
		scope: aidash_domain::identity::catalog::ApprovalScope::Deployment,
		entry: reference,
		enabled: row.enabled,
		expected_revision: row.revision,
		provider_warning_acknowledged: false,
		groups: None,
		restriction: row
			.restriction
			.map(|value| serde_json::from_value(value.0))
			.transpose()?,
		agents: Default::default(),
	};
	approve_scoped(
		access,
		&address.deployment,
		&address.node,
		&[approval],
		&Default::default(),
		&Default::default(),
		&Default::default(),
	)
	.await?;
	Ok(())
}

/// Every approval row of one definition on one Node.
async fn entry_rows(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	id: &str,
) -> Result<Vec<AuthorizationCatalog>> {
	Ok(AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
		.filter(AuthorizationCatalog::field_entry_key().eq(id.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?)
}

fn lineage_edges(rows: &[AuthorizationCatalog]) -> Vec<(String, Option<String>)> {
	rows.iter()
		.map(|row| (row.entry_version.clone(), row.carried_from_version.clone()))
		.collect()
}

/// `root` and the versions carried from it on one Node, directly or through
/// another carried version. `rows` pairs each version with its source.
fn carried_lineage(
	rows: &[(String, Option<String>)],
	root: &str,
) -> std::collections::BTreeSet<String> {
	let mut versions = std::collections::BTreeSet::from([root.to_owned()]);
	loop {
		let before = versions.len();
		for (version, source) in rows {
			if source
				.as_ref()
				.is_some_and(|source| versions.contains(source))
			{
				versions.insert(version.clone());
			}
		}
		if before == versions.len() {
			return versions;
		}
	}
}

/// [`refresh_requests_on_node`] on `node` and, after a Deployment-wide write,
/// on every other live Node it may have changed, so a request fulfilled there
/// stays fulfilled. It leaves `access` on `node`.
async fn refresh_requests_on_nodes(
	access: &mut Access,
	store: &crate::store::Store,
	deployment: &aidash_domain::nodes::DeploymentId,
	identity: &SubjectIdentity,
	node: &aidash_domain::nodes::NodeName,
	everywhere: bool,
) -> Result<()> {
	refresh_requests_on_node(access, store, deployment, identity, node).await?;
	if everywhere {
		let others: Vec<_> = crate::apps::identity::repositories::nodes::list_live(
			&mut **access.tx,
			&identity.tenant,
		)
		.await?
		.into_iter()
		.map(|other| other.name)
		.filter(|other| other != node)
		.collect();
		for other in others {
			refresh_requests_on_node(access, store, deployment, identity, &other).await?;
		}
	}
	access.set_node(node.clone());
	Ok(())
}

pub(crate) async fn catalog_row(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	entry: &crate::registry::EntityRef,
) -> Result<Option<AuthorizationCatalog>> {
	Ok(AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
		.filter(AuthorizationCatalog::field_entry_key().eq(entry.id.clone()))
		.filter(AuthorizationCatalog::field_entry_version().eq(entry.version.clone()))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.next())
}

/// Resolve real people with active Mappings and verify their current review authority.
async fn request_mail_recipients(
	outside: &mut OutsideTx,
	f: &crate::federation::Federation,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	root: &crate::registry::EntityRef,
	digest: &str,
) -> Result<std::collections::BTreeSet<String>> {
	use crate::apps::identity::models::{DashboardIdentity, DashboardMapping};
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let candidates = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let mappings = DashboardMapping::objects()
				.filter(DashboardMapping::field_tenant().eq(tenant.to_owned()))
				.filter(DashboardMapping::field_enabled().eq(true))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?;
			let mut candidates = Vec::new();
			for mapping in mappings {
				if let Some(person) = DashboardIdentity::objects()
					.filter(DashboardIdentity::field_id().eq(mapping.identity_id()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(FrameworkError::from)?
					.pop() && person.disabled_at.is_none()
					&& person.approval_request_mail
					&& let Some(email) = person.verified_email
				{
					candidates.push((mapping.subject.clone(), mapping.credential_id(), email));
				}
			}
			Ok::<_, Error>(candidates)
		})
		.await?;
	let mut recipients = std::collections::BTreeSet::new();
	for (subject, credential_id, email) in candidates {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id,
			tenant: tenant.to_owned(),
			subject,
		};
		let eligible = match Access::scoped_proof(outside, &f.store, &identity, async |access| {
			Ok(
				match request_review_for(access, &f.store, &f.config.deployment, node, root).await {
					Ok(review) => {
						review.closure_digest == digest
							&& !review.ready && review.items.iter().any(ReviewItem::awaits_approver)
					}
					Err(_) => false,
				},
			)
		})
		.await
		{
			Ok(eligible) => eligible,
			Err(error) if !outside.is_usable() => return Err(error),
			Err(_) => continue,
		};
		if eligible {
			recipients.insert(email);
		}
	}
	Ok(recipients)
}

fn request_review_summary(review: &ApprovalReview) -> CatalogRequestReview {
	CatalogRequestReview {
		ready: review.ready,
		hidden: review.hidden as u64,
		total: review.items.len() as u64,
		approvable: review.items.iter().filter(|item| item.can_approve).count() as u64,
	}
}

fn request_view(
	request: &ApprovalRequest,
	review: Option<&ApprovalReview>,
) -> CatalogApprovalRequestView {
	// A read derives the effective state from the current review without
	// writing: a stale closure reads as stale and a ready review as fulfilled.
	// Only an exclusive write path persists those derived states.
	let state = if request.state.is_open() {
		match review {
			Some(review) if review.closure_digest != request.closure_digest => RequestState::Stale,
			Some(review) if review.ready => RequestState::Fulfilled,
			_ => request.state,
		}
	} else {
		request.state
	};
	let next_action = match state {
		RequestState::Fulfilled => CatalogRequestNextAction::Fulfilled,
		RequestState::Declined => CatalogRequestNextAction::Declined,
		RequestState::Stale => CatalogRequestNextAction::Stale,
		RequestState::Withdrawn => CatalogRequestNextAction::Withdrawn,
		RequestState::Open if review.is_some_and(|review| review.ready) => {
			CatalogRequestNextAction::Ready
		}
		RequestState::Open => CatalogRequestNextAction::WaitingForApprover,
	};
	CatalogApprovalRequestView {
		id: request.id,
		node: request.node.clone(),
		root: request.root.clone(),
		requester: request.requester.clone(),
		reason: request.reason.clone(),
		state,
		decline_reason: (state == RequestState::Declined)
			.then(|| request.decline_reason.clone())
			.flatten(),
		closure_digest: request.closure_digest.clone(),
		created_at: request.created_at,
		updated_at: request.updated_at,
		revision: request.revision,
		next_action,
		review: review.map(request_review_summary),
	}
}

async fn refresh_requests_for_review(
	access: &mut Access,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	root: &crate::registry::EntityRef,
	current: &ApprovalReview,
	actor: &AdministrationActor,
) -> Result<()> {
	let now = database_time(&mut *access.tx).await?;
	for mut request in requests::open_by_root(&mut access.tx, tenant, node, root).await? {
		if request.closure_digest != current.closure_digest {
			request.stale(now)?;
			requests::save(&mut access.tx, &request).await?;
		} else if current.ready {
			request.fulfil(&actor.decision_actor(), now)?;
			requests::save(&mut access.tx, &request).await?;
			record_request_event(
				access,
				actor,
				CATALOG_REQUEST_FULFIL,
				tenant,
				&request.requester,
			)
			.await?;
		}
	}
	Ok(())
}

/// Persist the outcome of every open request on `node` after an approval write
/// that is not a review submission, so a request completed through the single,
/// batch or Marketplace approval endpoint stays fulfilled instead of tracking
/// current readiness. A root this approver cannot review keeps its derived
/// read state until a later write path can see it. A root whose review is
/// itself invalid (for example a closure past the review limit) is skipped the
/// same way, so one unreviewable request never rolls back an unrelated
/// approval; storage and transaction failures still propagate.
pub(crate) async fn refresh_requests_on_node(
	access: &mut Access,
	store: &crate::store::Store,
	deployment: &aidash_domain::nodes::DeploymentId,
	identity: &SubjectIdentity,
	node: &aidash_domain::nodes::NodeName,
) -> Result<()> {
	const BATCH: u64 = 256;
	let mut roots = std::collections::BTreeSet::new();
	let mut offset = 0u64;
	loop {
		let rows = requests::open_page(&mut access.tx, &identity.tenant, Some(node), offset, BATCH)
			.await?;
		let count = rows.len() as u64;
		roots.extend(
			rows.into_iter()
				.map(|request| (request.root.id, request.root.version)),
		);
		offset += count;
		if count < BATCH {
			break;
		}
	}
	let actor = request_audit_actor(identity);
	for (id, version) in roots {
		let root = crate::registry::EntityRef { id, version };
		let current = match request_review_for(access, store, deployment, node, &root).await {
			Ok(current) => current,
			Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::Invalid(_)) => continue,
			Err(error) => return Err(error),
		};
		refresh_requests_for_review(access, &identity.tenant, node, &root, &current, &actor)
			.await?;
	}
	Ok(())
}

fn actor_principal(actor: &Actor) -> aidash_domain::identity::Principal {
	match actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	}
}

impl PolicyAdministration {
	fn administrations(&self) -> TenantAdministrations {
		TenantAdministrations {
			runtime: self.runtime.clone(),
		}
	}

	/// The Tenant's Catalog Approvals, under `registry.read`. A Deployment
	/// Administrator reads none (ADR 0029).
	pub(crate) async fn catalog(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		node: aidash_domain::nodes::NodeName,
	) -> Result<Vec<Binding>> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			let resource = access.resource(
				"registry",
				aidash_domain::identity::tenant_administration::COLLECTION,
				serde_json::json!({}),
			);
			access.require(&resource, "registry.read").await?;
			crate::apps::identity::repositories::nodes::get(
				&mut *access.tx,
				&tenant,
				node.as_str(),
			)
			.await?;
			Ok(AuthorizationCatalog::objects()
				.filter(AuthorizationCatalog::field_tenant().eq(identity.tenant.clone()))
				.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
				.order_by(&["entry_id", "entry_version"])
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(FrameworkError::from)?
				.into_iter()
				.map(|row| Binding {
					tenant: row.tenant,
					node: node.clone(),
					entry_id: row.entry_key,
					entry_version: row.entry_version,
					enabled: row.enabled,
					revision: row.revision,
					restriction: row
						.restriction
						.and_then(|value| serde_json::from_value(value.0).ok()),
				})
				.collect())
		})
		.await
	}
	/// The reviewed closure of one root on one Node.
	pub(crate) async fn review(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		query: CatalogReviewQuery,
	) -> Result<ApprovalReview> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			let node = query.node;
			crate::apps::identity::repositories::nodes::get(
				&mut **access.tx,
				&tenant,
				node.as_str(),
			)
			.await?;
			access.set_node(node.clone());
			let root = review_entry(&query.entry)?;
			let mut scope = ReviewScope {
				access,
				live_nodes: None,
				include_node_revisions: true,
				node: f.config.deployment.node(node),
				validation: crate::bootstrap::registry_validation_for(&f.store),
			};
			Ok(
				aidash_application::authorization::catalog::review::review(&mut scope, &root)
					.await?,
			)
		})
		.await
	}

	/// What withdrawing one approved version affects on one Node. Reading it
	/// needs the right to withdraw it; the withdrawal itself is never blocked.
	pub(crate) async fn withdrawal_impact(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		query: CatalogImpactQuery,
	) -> Result<aidash_application::authorization::catalog::withdrawal::WithdrawalImpact> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			let node = query.node;
			crate::apps::identity::repositories::nodes::get(
				&mut **access.tx,
				&tenant,
				node.as_str(),
			)
			.await?;
			access.set_node(node.clone());
			let reference = crate::registry::EntityRef {
				id: query.id,
				version: query.version,
			};
			let mut scope =
				crate::apps::identity::repositories::catalog_withdrawal::WithdrawalScope {
					access,
					node: f.config.deployment.node(node),
				};
			Ok(
				aidash_application::authorization::catalog::withdrawal::impact(
					&mut scope, &reference,
				)
				.await?,
			)
		})
		.await
	}

	/// Decide the reviewed subset and activate its Marketplace copies in the
	/// same transaction. The closure is recomputed before any write.
	pub(crate) async fn submit_review(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		input: ApprovalReviewSubmission,
	) -> Result<CatalogReviewResult> {
		let f = self.runtime.clone();
		let principal = actor_principal(&actor);
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped_change(
			outside,
			&f.store,
			&identity,
			&[aidash_application::authorization::catalog::approvals::CATALOG_APPROVE],
			async |access| {
				let node = input.node.clone();
				crate::apps::identity::repositories::nodes::get(
					&mut **access.tx,
					&tenant,
					node.as_str(),
				)
				.await?;
				access.set_node(node.clone());
				let node_address = f.config.deployment.node(node.clone());
				if !input.installations.is_empty() {
					// The activation needs this lock, which ranks before the Registry
					// rows that the review reads (ADR 0256).
					crate::apps::marketplace::services::storage::lock(&mut access.tx, true).await?;
				}
				let current = {
					let mut scope = ReviewScope {
						access,
						live_nodes: None,
						include_node_revisions: false,
						node: node_address.clone(),
						validation: crate::bootstrap::registry_validation_for(&f.store),
					};
					aidash_application::authorization::catalog::review::review(
						&mut scope,
						&input.root,
					)
					.await?
				};
				if let Some(request_id) = input.request {
					let request = requests::by_id(&mut access.tx, &tenant, request_id)
						.await?
						.ok_or_else(|| Error::Conflict("APPROVAL_REQUEST_STALE".into()))?;
					if !request.state.is_open()
						|| request.closure_digest != current.closure_digest
						|| request.root != input.root
						|| request.node != input.node
					{
						return Err(Error::Conflict("APPROVAL_REQUEST_STALE".into()));
					}
				}
				let plan =
					aidash_application::authorization::catalog::review::plan(&current, &input)?;
				let mut extra_subjects = std::collections::BTreeSet::new();
				// A dependency restriction may name the reviewed agent root before
				// that root is approved: the review's secure default proposes it, and
				// the root's approval may need the dependency first. Naming it only
				// passes restriction validation; the agent becomes a policy subject
				// when its own approval succeeds.
				if current
					.items
					.iter()
					.any(|item| item.reference == input.root && item.kind == "agent")
				{
					extra_subjects.insert(aidash_domain::qualified_agent(
						&node_address,
						&input.root.id,
						&input.root.version,
					));
				}
				// The same holds for the closure agents the review names as an item's
				// consumers: a delegated agent's dependency may be approved first,
				// with the proposed restriction naming that agent (ADR 0095).
				for item in &current.items {
					extra_subjects.extend(item.consumers.iter().cloned());
				}
				for approval in &plan.approvals {
					if let Some(item) = current
						.items
						.iter()
						.find(|item| item.reference == approval.entry)
						&& item.kind == "agent"
					{
						extra_subjects.insert(aidash_domain::qualified_agent(
							&node_address,
							&item.reference.id,
							&item.reference.version,
						));
					}
				}
				for activation in &plan.installations {
					if let Some(item) = current.items.iter().find(|item| {
						item.installation.as_ref().is_some_and(|installed| {
							installed.installation == activation.installation
								&& installed.revision == activation.revision
						})
					}) && item.kind == "agent"
					{
						extra_subjects.insert(aidash_domain::qualified_agent(
							&node_address,
							&item.reference.id,
							&item.reference.version,
						));
					}
				}
				for activation in plan.installations.iter().chain(&plan.restrictions) {
					let Some(restriction) = &activation.restriction else {
						continue;
					};
					restriction.validate()?;
					for subject in &restriction.subjects {
						if !access.snapshot.bundle.subjects.contains_key(subject)
							&& !extra_subjects.contains(subject)
						{
							return Err(Error::Invalid(format!(
								"CATALOG_RESTRICTION_UNKNOWN_SUBJECT: {subject}"
							)));
						}
					}
					for group in &restriction.groups {
						if !access
							.snapshot
							.bundle
							.groups
							.get(group)
							.is_some_and(|group| group.assignable)
						{
							return Err(Error::Invalid(format!(
								"CATALOG_RESTRICTION_NOT_ASSIGNABLE: {group}"
							)));
						}
					}
				}
				// A local Deployment-wide approval may depend on an installation in this
				// submission only if that installation is also approved on every Node.
				let deployment_activations = plan
					.installations
					.iter()
					.filter_map(|activation| {
						current.items.iter().find(|item| {
							item.installation.as_ref().is_some_and(|installed| {
								installed.installation == activation.installation
									&& installed.revision == activation.revision
							}) && activation.scope.or(item.scope).unwrap_or(
								aidash_domain::identity::catalog::ApprovalScope::Deployment,
							) == aidash_domain::identity::catalog::ApprovalScope::Deployment
						})
					})
					.map(|item| (item.reference.id.clone(), item.reference.version.clone()))
					.collect();
				// An activation-only submission has no local approval to decide.
				let bindings = if plan.approvals.is_empty() {
					vec![]
				} else {
					approve_scoped(
						access,
						&f.config.deployment,
						&node,
						&plan.approvals,
						&plan.satisfied_by_activation,
						&deployment_activations,
						&extra_subjects,
					)
					.await?
				};
				// Restriction-only edits never activate, so a newer staged revision
				// does not block editing the active one (#590).
				if !plan.restrictions.is_empty() {
					let set = aidash_application::authorization::catalog::review::restriction_set(
						&tenant, &node, &current, &plan,
					)?;
					aidash_application::marketplace::operations::restriction::restrict_reviewed(
						&mut crate::bootstrap::marketplace_tenant_activation_scope_at(
							&f.store,
							&mut access.tx,
							principal.clone(),
							tenant.clone(),
							node.clone(),
						),
						&set,
					)
					.await?;
				}
				let mut installations = vec![];
				if !plan.installations.is_empty() {
					let set = aidash_application::authorization::catalog::review::approval_set(
						&tenant, &node, &current, &plan,
					)?;
					installations =
						aidash_application::marketplace::operations::approval_set::activate_reviewed(
							&mut crate::bootstrap::marketplace_tenant_activation_scope_at(
								&f.store,
								&mut access.tx,
								principal,
								tenant.clone(),
								node.clone(),
							),
							&crate::bootstrap::registry_validation_for(&f.store),
							&set,
							f.store.deployment.as_str(),
						)
						.await?;
					let mut entries = vec![];
					for activation in &plan.installations {
						if let Some(item) = current.items.iter().find(|item| {
							item.installation.as_ref().is_some_and(|installed| {
								installed.installation == activation.installation
									&& installed.revision == activation.revision
							})
						}) && item.kind == "agent"
						{
							entries.push(
								crate::apps::registry::models::Definition::read_in(
									&mut *access.tx,
									&item.reference.id,
									&item.reference.version,
								)
								.await?,
							);
						}
					}
					crate::apps::identity::repositories::catalog_approvals::admit_agents(
						access,
						&node_address,
						&entries,
					)
					.await?;
					let mut scoped = Vec::new();
					for activation in &plan.installations {
						let item = current
							.items
							.iter()
							.find(|item| {
								item.installation.as_ref().is_some_and(|installed| {
									installed.installation == activation.installation
										&& installed.revision == activation.revision
								})
							})
							.ok_or_else(|| {
								Error::Conflict("reviewed installation disappeared".into())
							})?;
						let row = AuthorizationCatalog::objects()
							.filter(AuthorizationCatalog::field_tenant().eq(tenant.clone()))
							.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
							.filter(
								AuthorizationCatalog::field_entry_key()
									.eq(item.reference.id.clone()),
							)
							.filter(
								AuthorizationCatalog::field_entry_version()
									.eq(item.reference.version.clone()),
							)
							.all_with_executor(&mut **access.tx)
							.await
							.map_err(FrameworkError::from)?
							.pop()
							.ok_or_else(|| {
								Error::Conflict("activated approval disappeared".into())
							})?;
						scoped.push(
							aidash_application::authorization::catalog::approvals::Approval {
								expected_node_revisions: activation.expected_node_revisions.clone(),
								entry: item.reference.clone(),
								enabled: true,
								expected_revision: row.revision,
								carry_over: activation
									.carry_over
									.or(item.carry_over)
									.unwrap_or(true),
								scope: activation.scope.or(item.scope).unwrap_or(
									aidash_domain::identity::catalog::ApprovalScope::Deployment,
								),
								provider_warning_acknowledged: activation
									.provider_warning_acknowledged,
								groups: None,
								restriction: row
									.restriction
									.map(|value| serde_json::from_value(value.0))
									.transpose()?,
								agents: Default::default(),
							},
						);
					}
					approve_scoped(
						access,
						&f.config.deployment,
						&node,
						&scoped,
						&plan.satisfied_by_activation,
						&deployment_activations,
						&extra_subjects,
					)
					.await?;
				}
				let after = {
					let mut scope = ReviewScope {
						access,
						live_nodes: None,
						include_node_revisions: false,
						node: node_address.clone(),
						validation: crate::bootstrap::registry_validation_for(&f.store),
					};
					aidash_application::authorization::catalog::review::review(
						&mut scope,
						&input.root,
					)
					.await?
				};
				refresh_requests_for_review(
					access,
					&tenant,
					&node,
					&input.root,
					&after,
					&request_audit_actor(&identity),
				)
				.await?;
				// A Deployment-wide approval may have fulfilled requests on the
				// other Nodes too; this Node's were refreshed above.
				let deployment_wide = plan.approvals.iter().any(|approval| {
					approval.scope == aidash_domain::identity::catalog::ApprovalScope::Deployment
				}) || !deployment_activations.is_empty();
				if deployment_wide {
					let others: Vec<_> = crate::apps::identity::repositories::nodes::list_live(
						&mut **access.tx,
						&tenant,
					)
					.await?
					.into_iter()
					.map(|other| other.name)
					.filter(|other| other != &node)
					.collect();
					for other in others {
						refresh_requests_on_node(
							access,
							&f.store,
							&f.config.deployment,
							&identity,
							&other,
						)
						.await?;
					}
					access.set_node(node.clone());
				}
				Ok(CatalogReviewResult {
					bindings,
					installations,
				})
			},
		)
		.await
	}

	/// Ask an approver to review one root. A request grants nothing and one
	/// open request per requester, root and Node is idempotent.
	pub(crate) async fn create_request(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		input: CatalogRequestInput,
	) -> Result<CatalogApprovalRequestView> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		let requester = identity.subject.clone();
		// A request changes no policy, and `requests::lock` serializes requests,
		// so any member can make one without holding up the Tenant's work.
		let (view, created) = Access::scoped(outside, &f.store, &identity, async |access| {
			crate::apps::identity::repositories::nodes::get(
				&mut **access.tx,
				&tenant,
				input.node.as_str(),
			)
			.await?;
			crate::apps::knowledge::services::memory_learning::provision_requested_role(
				access,
				&f,
				&input.node,
				&input.root,
			)
			.await?;
			let current = request_review_for(
				access,
				&f.store,
				&f.config.deployment,
				&input.node,
				&input.root,
			)
			.await?;
			if current.ready {
				return Err(Error::Conflict("CATALOG_APPROVAL_REQUEST_READY".into()));
			}
			requests::lock(&mut access.tx, &tenant).await?;
			if let Some(mut existing) = requests::open_for(
				&mut access.tx,
				&tenant,
				&requester,
				&input.root,
				&input.node,
			)
			.await?
			{
				if existing.closure_digest == current.closure_digest {
					return Ok((request_view(&existing, Some(&current)), false));
				}
				let now = database_time(&mut *access.tx).await?;
				existing.stale(now)?;
				requests::save(&mut access.tx, &existing).await?;
			}
			let now = database_time(&mut *access.tx).await?;
			let request = ApprovalRequest::new(NewCatalogApprovalRequest {
				id: Uuid::new_v4(),
				tenant: tenant.clone(),
				node: input.node.clone(),
				root: input.root.clone(),
				requester: requester.clone(),
				reason: input.reason,
				closure_digest: current.closure_digest.clone(),
				now,
			})?;
			requests::insert(&mut access.tx, &request).await?;
			record_request_event(
				access,
				&request_audit_actor(&identity),
				CATALOG_REQUEST_CREATE,
				&tenant,
				&request.requester,
			)
			.await?;
			Ok((request_view(&request, Some(&current)), true))
		})
		.await?;
		if created
			&& f.config
				.smtp
				.as_ref()
				.is_some_and(|smtp| !smtp.host.trim().is_empty())
		{
			let mail_node = view.node.clone();
			let mail_root = view.root.clone();
			let mail_digest = view.closure_digest.clone();
			let mail_reason = view.reason.clone();
			let mail_id = view.id;
			let _ = crate::database::provider_io::spawn_detached_under(
				f.store.run_drains.service_slot("policy_request_mail"),
				async move {
					use aidash_application::ports::catalog_mail::{
						CatalogRequestMailer, CatalogRequestNotice,
					};
					let recipients = crate::database::provider_io::run_owner(
						crate::database::provider_io::run_root(async |outside| {
							request_mail_recipients(
								outside,
								&f,
								&tenant,
								&mail_node,
								&mail_root,
								&mail_digest,
							)
							.await
						}),
					)
					.await;
					match recipients {
						Ok(recipients) => {
							if let Ok(mut link) = reqwest::Url::parse(&f.config.dashboard_origin) {
								link.set_path("/settings");
								link.query_pairs_mut()
									.append_pair("view", "registry")
									.append_pair("tenant", &tenant)
									.append_pair("node", mail_node.as_str())
									.append_pair("request", &mail_id.to_string());
								let notice = CatalogRequestNotice {
									definition: mail_root.clone(),
									node: mail_node.clone(),
									reason: mail_reason.clone(),
									review_link: link.to_string(),
								};
								let mailer = crate::apps::identity::services::catalog_mail::CatalogMailer::configured(f.config.smtp.as_ref());
								for recipient in recipients {
									if let Err(error) = mailer.send(&recipient, &notice).await {
										tracing::warn!(%error, "catalog request mail delivery failed");
									}
								}
							} else {
								tracing::warn!(
									"catalog request mail has an invalid dashboard origin"
								);
							}
						}

						Err(error) => {
							tracing::warn!(%error, "catalog request mail recipient lookup failed")
						}
					}
				},
			);
		}
		Ok(view)
	}

	/// Withdraw one's own open request.
	pub(crate) async fn withdraw_request(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
	) -> Result<CatalogApprovalRequestView> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			requests::lock(&mut access.tx, &tenant).await?;
			let mut request = requests::by_id(&mut access.tx, &tenant, id)
				.await?
				.ok_or_else(|| Error::NotFound("catalog approval request".into()))?;
			if request.requester != identity.subject {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			let now = database_time(&mut *access.tx).await?;
			request.withdraw(&identity.subject, now)?;
			requests::save(&mut access.tx, &request).await?;
			record_request_event(
				access,
				&request_audit_actor(&identity),
				CATALOG_REQUEST_WITHDRAW,
				&tenant,
				&request.requester,
			)
			.await?;
			Ok(request_view(&request, None))
		})
		.await
	}

	/// Decline an open request as someone who could approve at least one item
	/// of its current review.
	pub(crate) async fn decline_request(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
		input: CatalogRequestDecline,
	) -> Result<CatalogApprovalRequestView> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			requests::lock(&mut access.tx, &tenant).await?;
			let mut request = requests::by_id(&mut access.tx, &tenant, id)
				.await?
				.ok_or_else(|| Error::NotFound("catalog approval request".into()))?;
			if !request.state.is_open() {
				return Err(Error::Conflict(
					"catalog approval request is already final".into(),
				));
			}
			let current = match request_review_for(
				access,
				&f.store,
				&f.config.deployment,
				&request.node,
				&request.root,
			)
			.await
			{
				Ok(current) => current,
				Err(Error::NotFound(_)) => {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				Err(error) => return Err(error),
			};
			if current.ready {
				return Err(Error::Conflict("CATALOG_APPROVAL_REQUEST_READY".into()));
			}
			if request.closure_digest != current.closure_digest {
				// Reads derive stale without writing. Returning the conflict
				// keeps this transaction atomic; persisting stale here would be
				// rolled back with the error.
				return Err(Error::Conflict("CATALOG_APPROVAL_REQUEST_STALE".into()));
			}
			if !current.items.iter().any(ReviewItem::awaits_approver) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
			let now = database_time(&mut *access.tx).await?;
			request.decline(&identity.subject, &input.reason, now)?;
			requests::save(&mut access.tx, &request).await?;
			record_request_event(
				access,
				&request_audit_actor(&identity),
				CATALOG_REQUEST_DECLINE,
				&tenant,
				&request.requester,
			)
			.await?;
			Ok(request_view(&request, Some(&current)))
		})
		.await
	}

	/// The requester's own requests. Reads derive stale/fulfilled without writing.
	pub(crate) async fn mine_requests(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		page: CatalogRequestPage,
	) -> Result<CatalogApprovalRequestPage> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		let requester = identity.subject.clone();
		let limit = page.limit.clamp(1, 100);
		Access::scoped(outside, &f.store, &identity, async |access| {
			let rows = requests::mine(
				&mut access.tx,
				&tenant,
				&requester,
				page.node.as_ref(),
				page.offset,
				limit + 1,
			)
			.await?;
			let more = rows.len() as u64 > limit;
			let mut views = vec![];
			for request in rows.into_iter().take(limit as usize) {
				// A read never writes. It derives stale/fulfilled for display;
				// the next exclusive write path persists that state.
				let review = if request.state.is_open() {
					match request_review_for(
						access,
						&f.store,
						&f.config.deployment,
						&request.node,
						&request.root,
					)
					.await
					{
						Ok(current) => Some(current),
						// An unreviewable root still lists, without a review.
						Err(
							Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::Invalid(_),
						) => None,
						Err(error) => return Err(error),
					}
				} else {
					None
				};
				views.push(request_view(&request, review.as_ref()));
			}
			Ok(CatalogApprovalRequestPage {
				requests: views,
				next_offset: more.then_some(page.offset + limit),
			})
		})
		.await
	}

	/// Open requests where this principal can approve at least one visible
	/// item. Hidden items contribute only to the count.
	pub(crate) async fn pending_requests(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		page: CatalogRequestPage,
	) -> Result<CatalogApprovalRequestPage> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		let limit = page.limit.clamp(1, 100);
		Access::scoped(outside, &f.store, &identity, async |access| {
			// The pending filter is in memory, so scan open requests in pages
			// until the requested window is filled or the rows are exhausted.
			// This keeps pagination correct past any fixed batch size.
			const BATCH: u64 = 256;
			let mut offset = 0u64;
			let mut matched = 0u64;
			let mut views = vec![];
			let mut reviews = PendingReviews::default();
			loop {
				let rows =
					requests::open_page(&mut access.tx, &tenant, page.node.as_ref(), offset, BATCH)
						.await?;
				let count = rows.len() as u64;
				for request in rows {
					if let Some(current) = reviews.pending(access, &f, &request).await? {
						if matched >= page.offset {
							views.push(request_view(&request, Some(current)));
						}
						matched += 1;
						if views.len() as u64 > limit {
							break;
						}
					}
				}
				offset += count;
				if views.len() as u64 > limit || count < BATCH {
					break;
				}
			}
			let more = views.len() as u64 > limit;
			let requests = views.into_iter().take(limit as usize).collect();
			Ok(CatalogApprovalRequestPage {
				requests,
				next_offset: more.then_some(page.offset + limit),
			})
		})
		.await
	}

	/// Count all eligible pending requests across the Tenant's Nodes.
	pub(crate) async fn pending_request_count(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<CatalogPendingCount> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		Access::scoped(outside, &f.store, &identity, async |access| {
			const BATCH: u64 = 256;
			let live_nodes =
				crate::apps::identity::repositories::nodes::list_live(&mut **access.tx, &tenant)
					.await?
					.into_iter()
					.map(|node| node.name)
					.collect::<std::collections::BTreeSet<_>>();
			let request_revisions = requests::open_revisions(&mut access.tx, &tenant).await?;
			if request_revisions.is_empty() {
				return Ok(CatalogPendingCount { count: 0 });
			}
			let approval_revisions = requests::approval_revisions(&mut access.tx, &tenant).await?;
			let cache_key = (
				std::sync::Arc::as_ptr(&f.notify) as usize,
				tenant.clone(),
				identity.subject.clone(),
				identity.credential_id,
				access.snapshot.revision,
			);
			{
				let cache = PENDING_COUNTS
					.lock()
					.unwrap_or_else(|error| error.into_inner());
				if let Some(entry) = cache.get(&cache_key)
					&& entry.expires > std::time::Instant::now()
					&& entry
						.runtime
						.upgrade()
						.is_some_and(|runtime| std::sync::Arc::ptr_eq(&runtime, &f.notify))
					&& entry.requests == request_revisions
					&& entry.approvals == approval_revisions
					&& entry.nodes == live_nodes
				{
					return Ok(CatalogPendingCount { count: entry.count });
				}
			}
			let mut offset = 0;
			let mut count = 0;
			let mut reviews = PendingReviews::default();
			loop {
				let rows =
					requests::open_page(&mut access.tx, &tenant, None, offset, BATCH).await?;
				let len = rows.len() as u64;
				for request in rows {
					if !live_nodes.contains(&request.node) {
						continue;
					}
					if reviews.pending(access, &f, &request).await?.is_some() {
						count += 1;
					}
				}
				offset += len;
				if len < BATCH {
					break;
				}
			}
			{
				let mut cache = PENDING_COUNTS
					.lock()
					.unwrap_or_else(|error| error.into_inner());
				if cache.len() >= 1024 {
					cache.clear();
				}
				cache.insert(
					cache_key,
					PendingCountCache {
						runtime: std::sync::Arc::downgrade(&f.notify),
						requests: request_revisions,
						approvals: approval_revisions,
						nodes: live_nodes,
						count,
						expires: std::time::Instant::now() + std::time::Duration::from_secs(60),
					},
				);
			}
			Ok(CatalogPendingCount { count })
		})
		.await
	}

	pub(crate) async fn catalog_mail_preference(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		change: Option<CatalogMailPreference>,
	) -> Result<CatalogMailPreference> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		let person = identity
			.http_session
			.as_ref()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			))?
			.identity_id;
		Access::scoped(outside, &f.store, &identity, async |access| {
			use crate::apps::identity::models::DashboardIdentity;
			let mut person = DashboardIdentity::objects()
				.filter(DashboardIdentity::field_id().eq(person))
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))?;
			if let Some(change) = change {
				person.approval_request_mail = change.enabled;
				use reinhardt::query::{
					Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
				};
				let query = Query::update()
					.table(Alias::new("dashboard_identities"))
					.value(Alias::new("approval_request_mail"), change.enabled)
					.and_where(Expr::col(Alias::new("id")).eq(person.id.to_string()))
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&query)
					.execute(&mut **access.tx)
					.await?;
			}
			Ok(CatalogMailPreference {
				enabled: person.approval_request_mail,
			})
		})
		.await
	}

	pub(crate) async fn set_catalog(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		input: CatalogInput,
	) -> Result<Binding> {
		let withdraw_carried = input.withdraw_carried;
		let stop_carrying = input.stop_carrying;
		let options = (input.carry_over, input.scope);
		if input.enabled && withdraw_carried {
			return Err(Error::Invalid(
				"withdrawal options require a withdrawal".into(),
			));
		}
		let approval = aidash_application::authorization::catalog::approvals::Approval {
			expected_node_revisions: input.expected_node_revisions,
			carry_over: input.carry_over.unwrap_or(true),
			scope: input
				.scope
				.unwrap_or(aidash_domain::identity::catalog::ApprovalScope::Deployment),
			entry: input.entry,
			enabled: input.enabled,
			expected_revision: input.expected_revision,
			groups: input.groups,
			provider_warning_acknowledged: input.provider_warning_acknowledged,
			restriction: input.restriction,
			agents: input.agents,
		};
		Ok(self
			.approve_with_withdrawal(
				outside,
				actor,
				tenant,
				input.node,
				vec![approval],
				(withdraw_carried, stop_carrying),
				Some(vec![options]),
			)
			.await?
			.remove(0))
	}
	/// Approvals of one dependency closure in one transaction.
	pub(crate) async fn approve(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		node: aidash_domain::nodes::NodeName,
		inputs: Vec<CatalogApprovalInput>,
	) -> Result<Vec<Binding>> {
		let options = inputs
			.iter()
			.map(|item| (item.carry_over, item.scope))
			.collect();
		let approvals = inputs
			.into_iter()
			.map(
				|item| aidash_application::authorization::catalog::approvals::Approval {
					expected_node_revisions: item.expected_node_revisions,
					entry: item.entry,
					enabled: item.enabled,
					expected_revision: item.expected_revision,
					carry_over: item.carry_over.unwrap_or(true),
					scope: item
						.scope
						.unwrap_or(aidash_domain::identity::catalog::ApprovalScope::Deployment),
					provider_warning_acknowledged: item.provider_warning_acknowledged,
					groups: item.groups,
					restriction: item.restriction,
					agents: item.agents,
				},
			)
			.collect();
		self.approve_with_withdrawal(
			outside,
			actor,
			tenant,
			node,
			approvals,
			(false, false),
			Some(options),
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn approve_with_withdrawal(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		tenant: String,
		node: aidash_domain::nodes::NodeName,
		mut approvals: Vec<aidash_application::authorization::catalog::approvals::Approval>,
		(withdraw_carried, stop_carrying): (bool, bool),
		options: Option<
			Vec<(
				Option<bool>,
				Option<aidash_domain::identity::catalog::ApprovalScope>,
			)>,
		>,
	) -> Result<Vec<Binding>> {
		let f = self.runtime.clone();
		let identity = tenant_subject(actor, &tenant)?;
		// A withdrawn or disabled approval deletes the Subnodes its Agent
		// version created on that Node, once the change commits (#1012).
		let withdraws = withdraw_carried || approvals.iter().any(|approval| !approval.enabled);
		let bindings = Access::scoped_change(
			outside,
			&f.store,
			&identity,
			&[aidash_application::authorization::catalog::approvals::CATALOG_APPROVE],
			async |access| {
				crate::apps::identity::repositories::nodes::get(
					&mut **access.tx,
					&tenant,
					node.as_str(),
				)
				.await?;
				aidash_application::authorization::catalog::approvals::validate_direct_count(
					approvals.len(),
				)?;
				if let Some(options) = options {
					for (first, (carry, scope)) in approvals.iter_mut().zip(options) {
						let row = AuthorizationCatalog::objects()
							.filter(AuthorizationCatalog::field_tenant().eq(tenant.clone()))
							.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
							.filter(
								AuthorizationCatalog::field_entry_key().eq(first.entry.id.clone()),
							)
							.filter(
								AuthorizationCatalog::field_entry_version()
									.eq(first.entry.version.clone()),
							)
							.all_with_executor(&mut **access.tx)
							.await
							.map_err(FrameworkError::from)?
							.into_iter()
							.next();
						first.carry_over =
							carry.unwrap_or_else(|| row.as_ref().is_none_or(|r| r.carry_over));
						first.scope =
							scope.unwrap_or_else(|| match row.as_ref().map(|r| r.scope.as_str()) {
								Some("node") => {
									aidash_domain::identity::catalog::ApprovalScope::Node
								}
								_ => aidash_domain::identity::catalog::ApprovalScope::Deployment,
							});
					}
				}
				let mut stop_descendants = Vec::new();
				if withdraw_carried || stop_carrying {
					let root = approvals
						.first()
						.cloned()
						.ok_or_else(|| Error::Invalid("missing withdrawal".into()))?;
					let rows = entry_rows(&mut **access.tx, &tenant, &node, &root.entry.id).await?;
					let lineage = carried_lineage(&lineage_edges(&rows), &root.entry.version);
					for row in rows.into_iter().filter(|row| {
						row.entry_version != root.entry.version
							&& lineage.contains(&row.entry_version)
					}) {
						if stop_carrying {
							stop_descendants.push(Binding {
								tenant: tenant.clone(),
								node: node.clone(),
								entry_id: row.entry_key.clone(),
								entry_version: row.entry_version.clone(),
								enabled: row.enabled,
								revision: row.revision,
								restriction: None,
							});
						}
						if !withdraw_carried || !row.enabled {
							continue;
						}
						approvals.push(
							aidash_application::authorization::catalog::approvals::Approval {
								expected_node_revisions: Default::default(),
								entry: crate::registry::EntityRef {
									id: row.entry_key,
									version: row.entry_version,
								},
								enabled: false,
								expected_revision: row.revision,
								carry_over: false,
								scope: root.scope,
								provider_warning_acknowledged: false,
								groups: None,
								restriction: None,
								agents: Default::default(),
							},
						);
					}
				}
				let mut bindings = Vec::new();
				if stop_carrying
					&& !withdraw_carried
					&& approvals.len() == 1
					&& approvals[0].enabled
					&& approvals[0].groups.is_none()
					&& approvals[0].restriction.is_none()
				{
					use aidash_application::ports::catalog::CatalogApprovalScope;
					let decision = &approvals[0];
					access.set_node(node.clone());
					let definition =
						crate::apps::identity::repositories::catalog_approvals::definition(
							&mut access.tx,
							&decision.entry,
						)
						.await?;
					TenantCatalog {
						access,
						node: f.config.deployment.node(node.clone()),
						deployment_scope_orchestrated: false,
					}
					.require(&definition, "catalog.approve")
					.await?;
					let row = AuthorizationCatalog::objects()
						.filter(AuthorizationCatalog::field_tenant().eq(tenant.clone()))
						.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
						.filter(
							AuthorizationCatalog::field_entry_key().eq(decision.entry.id.clone()),
						)
						.filter(
							AuthorizationCatalog::field_entry_version()
								.eq(decision.entry.version.clone()),
						)
						.all_with_executor(&mut **access.tx)
						.await
						.map_err(FrameworkError::from)?
						.into_iter()
						.next()
						.filter(|row| row.enabled && row.revision == decision.expected_revision)
						.ok_or_else(|| Error::Conflict("catalog revision changed".into()))?;
					// Stopping only changes carry-over, so the stored scope decides
					// where: a Deployment-wide approval stops on every Node, or a
					// later version would still carry on the others and be copied
					// to new Nodes.
					approvals[0].scope = if row.scope == "deployment" {
						aidash_domain::identity::catalog::ApprovalScope::Deployment
					} else {
						aidash_domain::identity::catalog::ApprovalScope::Node
					};
					bindings.push(Binding {
						tenant: tenant.clone(),
						node: node.clone(),
						entry_id: row.entry_key,
						entry_version: row.entry_version,
						enabled: row.enabled,
						revision: row.revision,
						restriction: row
							.restriction
							.map(|value| serde_json::from_value(value.0))
							.transpose()?,
					});
				} else if withdraw_carried {
					for chunk in approvals.chunks(128) {
						bindings.extend(
							approve_scoped(
								access,
								&f.config.deployment,
								&node,
								chunk,
								&std::collections::BTreeSet::new(),
								&std::collections::BTreeSet::new(),
								&std::collections::BTreeSet::new(),
							)
							.await?,
						);
					}
				} else {
					bindings = approve_scoped(
						access,
						&f.config.deployment,
						&node,
						&approvals,
						&std::collections::BTreeSet::new(),
						&std::collections::BTreeSet::new(),
						&std::collections::BTreeSet::new(),
					)
					.await?;
				}

				if stop_carrying {
					let binding = bindings
						.first()
						.cloned()
						.ok_or_else(|| Error::Invalid("missing withdrawal".into()))?;
					bindings[0] = stop_carrying_revision(
						access,
						&f.config.deployment,
						&node,
						&binding,
						&identity.subject,
					)
					.await?;
					for descendant in &mut stop_descendants {
						if let Some(updated) = bindings.iter().find(|b| {
							b.entry_id == descendant.entry_id
								&& b.entry_version == descendant.entry_version
						}) {
							// Stop carrying on the withdrawn revision; the state read
							// before the withdrawal would re-enable the version.
							descendant.revision = updated.revision;
							descendant.enabled = updated.enabled;
						}
						*descendant = stop_carrying_revision(
							access,
							&f.config.deployment,
							&node,
							descendant,
							&identity.subject,
						)
						.await?;
					}
				}
				let root = approvals
					.first()
					.cloned()
					.ok_or_else(|| Error::Invalid("missing withdrawal".into()))?;
				// A Deployment-wide withdrawal or stop reaches each other Node that
				// holds the version Deployment-wide, with the lineage of that Node:
				// a carry that succeeded on only some Nodes wrote Node-scoped rows
				// there, which no Deployment-scoped write reaches (decisions 6 and
				// 18 of #873). Each Node's rows need `catalog.approve` on that Node.
				let everywhere =
					root.scope == aidash_domain::identity::catalog::ApprovalScope::Deployment;
				if everywhere && (withdraw_carried || stop_carrying) {
					let others: Vec<_> = crate::apps::identity::repositories::nodes::list_live(
						&mut **access.tx,
						&tenant,
					)
					.await?
					.into_iter()
					.map(|other| other.name)
					.filter(|other| other != &node)
					.collect();
					for other in others {
						let rows =
							entry_rows(&mut **access.tx, &tenant, &other, &root.entry.id).await?;
						if !rows.iter().any(|row| {
							row.entry_version == root.entry.version && row.scope == "deployment"
						}) {
							continue;
						}
						let lineage = carried_lineage(&lineage_edges(&rows), &root.entry.version);
						if withdraw_carried {
							let withdrawals: Vec<_> = rows
								.iter()
								.filter(|row| {
									row.enabled
										&& row.entry_version != root.entry.version
										&& lineage.contains(&row.entry_version)
								})
								.map(|row| {
									aidash_application::authorization::catalog::approvals::Approval {
										expected_node_revisions: Default::default(),
										entry: crate::registry::EntityRef {
											id: row.entry_key.clone(),
											version: row.entry_version.clone(),
										},
										enabled: false,
										expected_revision: row.revision,
										carry_over: false,
										scope: root.scope,
										provider_warning_acknowledged: false,
										groups: None,
										restriction: None,
										agents: Default::default(),
									}
								})
								.collect();
							for chunk in withdrawals.chunks(128) {
								access.set_node(other.clone());
								aidash_application::authorization::catalog::approvals::approve_reviewed_with_satisfied(
									&mut TenantCatalog {
										access,
										node: f.config.deployment.node(other.clone()),
										deployment_scope_orchestrated: true,
									},
									chunk,
									&std::collections::BTreeSet::new(),
									&std::collections::BTreeSet::new(),
								)
								.await?;
								settle_apps(access, &f.config.deployment, &other, chunk).await?;
							}
						}
						if stop_carrying {
							for row in entry_rows(&mut **access.tx, &tenant, &other, &root.entry.id)
								.await?
								.into_iter()
								.filter(|row| {
									row.carry_over && lineage.contains(&row.entry_version)
								}) {
								stop_carrying_revision(
									access,
									&f.config.deployment,
									&other,
									&Binding {
										tenant: tenant.clone(),
										node: other.clone(),
										entry_id: row.entry_key,
										entry_version: row.entry_version,
										enabled: row.enabled,
										revision: row.revision,
										restriction: None,
									},
									&identity.subject,
								)
								.await?;
							}
						}
					}
					access.set_node(node.clone());
				}
				refresh_requests_on_nodes(
					access,
					&f.store,
					&f.config.deployment,
					&identity,
					&node,
					everywhere
						|| approvals.iter().any(|approval| {
							approval.scope
								== aidash_domain::identity::catalog::ApprovalScope::Deployment
						}),
				)
				.await?;
				Ok(bindings)
			},
		)
		.await?;
		if withdraws {
			super::creator_removal::sweep(outside, &f.store, &tenant).await;
		}
		Ok(bindings)
	}
	pub(crate) async fn issue_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: CredentialInput,
	) -> Result<IssuedCredential> {
		let routes =
			super::credential_cells::Routes::load(outside, &self.runtime, &actor, &tenant).await?;
		let f = &routes.home;
		if input.child {
			if origin.is_some() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let identity = tenant_subject(actor, &tenant)?;
			if identity.subject != input.subject || identity.http_session.is_some() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let mut issuer = routes
				.issuer(outside, &identity, super::credential_cells::Beside::Nothing)
				.await?;
			let result = async {
				let name = aidash_domain::tenancy::TenantName::new(&tenant)?;
				let token = aidash_domain::identity::credentials::subject_token(&name);
				let credential =
					crate::apps::identity::models::AuthorizationCredential::issue_child(
						issuer.credential()?,
						identity.credential_id,
						&tenant,
						&identity.subject,
						crate::authorization::identity::digest(&token),
						input.expires_in_seconds,
					)
					.await?;
				Ok(IssuedCredential { credential, token })
			}
			.await;
			return issuer.finish(result).await;
		}
		if origin.is_none() {
			let identity = tenant_subject(actor, &tenant)?;
			if identity.http_session.is_some() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let mut issuer = routes
				.issuer(
					outside,
					&identity,
					super::credential_cells::Beside::Subject(&input.subject),
				)
				.await?;
			let result = async {
				use crate::apps::identity::models::{
					AuthorizationCredential, DashboardMapping, Tenant,
				};
				use aidash_domain::policy::SubjectKind;
				let held = AuthorizationCredential::objects()
					.filter(AuthorizationCredential::field_id().eq(identity.credential_id))
					.all_with_executor(issuer.credential()?)
					.await
					.map_err(FrameworkError::from)?
					.pop()
					.ok_or(Error::Unauthorized)?;
				let access = &mut issuer.access;
				let issuer_kind = access
					.snapshot
					.bundle
					.subjects
					.get(&identity.subject)
					.map(|s| s.kind.clone());
				if held.mapping_id.is_some()
					|| held.parent_id.is_some()
					|| held.issued_by == "dashboard-oidc"
					|| !matches!(issuer_kind, Some(SubjectKind::Service | SubjectKind::Agent))
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
				if !DashboardMapping::objects()
					.filter(DashboardMapping::field_tenant().eq(tenant.clone()))
					.filter(DashboardMapping::field_subject().eq(identity.subject.clone()))
					.all_with_executor(&mut **access.tx)
					.await
					.map_err(FrameworkError::from)?
					.is_empty()
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
				let kind = access
					.snapshot
					.bundle
					.subjects
					.get(&input.subject)
					.map(|s| s.kind.clone());
				let resource =
					access.resource("subject", &input.subject, serde_json::json!({"kind": kind}));
				access
					.require(
						&resource,
						aidash_domain::identity::tenant_administration::CREDENTIAL_ISSUE,
					)
					.await?;
				if !matches!(kind, Some(SubjectKind::Service | SubjectKind::Agent)) {
					return Err(Error::Invalid(
						"credentials may only be issued for service or agent subjects".into(),
					));
				}
				let previously_mapped = !DashboardMapping::objects()
					.filter(DashboardMapping::field_tenant().eq(tenant.clone()))
					.filter(DashboardMapping::field_subject().eq(input.subject.clone()))
					.all_with_executor(&mut **access.tx)
					.await
					.map_err(FrameworkError::from)?
					.is_empty();
				if previously_mapped {
					return Err(Error::Invalid("a person was mapped to this subject".into()));
				}
				crate::authorization::identity::require_live_subject(
					&mut **access.tx,
					&access.snapshot,
					&input.subject,
				)
				.await?;
				let maximum = Tenant::credential_maximum(
					&mut **access.tx,
					&tenant,
					f.config.credential_max_seconds,
					false,
				)
				.await?;
				aidash_domain::identity::credentials::validate_tenant_lifetime(
					input.expires_in_seconds,
					maximum,
				)?;
				let name = aidash_domain::tenancy::TenantName::new(&tenant)?;
				let token = aidash_domain::identity::credentials::subject_token(&name);
				let credential = issuer
					.issue(
						&routes,
						super::credential_cells::Issuance {
							tenant: &tenant,
							subject: &input.subject,
							token_hash: crate::authorization::identity::digest(&token),
							lifetime: input.expires_in_seconds,
							actor: &format!("subject:{}", identity.subject),
							mapping: None,
						},
					)
					.await?;
				Ok(IssuedCredential { credential, token })
			}
			.await;
			return issuer.finish(result).await;
		}
		TenantAdministrations { runtime: f.clone() }
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator
						.issue_credential(
							outside,
							&routes,
							&input.subject,
							input.expires_in_seconds,
							f.config.credential_max_seconds,
						)
						.await
				},
			)
			.await
	}
	pub(crate) async fn credentials(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		page: CredentialPage,
	) -> Result<Vec<Credential>> {
		let routes =
			super::credential_cells::Routes::load(outside, &self.runtime, &actor, &tenant).await?;
		let f = &routes.home;
		TenantAdministrations { runtime: f.clone() }
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator
						.credentials(outside, &routes, page.offset, page.mine, page.active)
						.await
				},
			)
			.await
	}
	pub(crate) async fn revoke_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		(tenant, id): (String, Uuid),
	) -> Result<(reinhardt::StatusCode, CredentialRevocation)> {
		let routes =
			super::credential_cells::Routes::load(outside, &self.runtime, &actor, &tenant).await?;
		let f = &routes.home;
		let credential = TenantAdministrations { runtime: f.clone() }
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					// Revocation keeps its own pool so a busy API pool cannot delay it.
					administrator.revoke_credential(outside, &routes, id).await
				},
			)
			.await?;
		let pending_transactions =
			crate::transactions::authority::pending(outside, f, &tenant, Some(id)).await?;
		let status = if pending_transactions.is_empty() {
			reinhardt::StatusCode::OK
		} else {
			reinhardt::StatusCode::ACCEPTED
		};
		Ok((
			status,
			CredentialRevocation {
				credential,
				pending_transactions,
			},
		))
	}
	pub(crate) async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<Snapshot> {
		let f = self.runtime.clone();
		if matches!(actor, Actor::DeploymentAdministrator) {
			return control_service(f).snapshot(outside, &tenant).await;
		}
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator.policy_snapshot(outside, &f.store.pool).await
				},
			)
			.await
	}
	pub(crate) async fn replace(
		&self,
		outside: &mut OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: AuthorizationUpdate,
	) -> Result<(reinhardt::StatusCode, PolicyReplacement)> {
		let f = self.runtime.clone();
		// The replacement itself refuses a deleted Tenant too, but its error
		// crosses the authorization port as a plain refusal.
		let deleted = f
			.store
			.pool
			.atomic_with(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(&tenant)?,
				async |tx| {
					crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, &tenant)
						.await
				},
			)
			.await?;
		if deleted {
			return Err(crate::Error::TenantDeleted);
		}
		let warnings = PolicyWarning::for_bundle(&input.bundle);
		let snapshot = if matches!(actor, Actor::DeploymentAdministrator) {
			let origin = crate::dashboard_auth::required_origin(origin.as_ref())?;
			let revision_actor = format!("deployment_administrator:oidc:{}", origin.identity_id);
			aidash_application::authorization::validate_replacement(
				&tenant,
				input.expected_revision,
				&input.bundle,
				&revision_actor,
			)?;
			// A Tenant without a root record is refused with 404: only the Tenant
			// creation API makes Tenants (ADR 0050).
			let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
			let bundle = input.bundle;
			let expected_revision = input.expected_revision;
			let revision = f
				.store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					let refusal = crate::apps::identity::repositories::lock_replaced_policy(
						tx.as_mut(),
						&tenant,
						expected_revision,
					)
					.await?;
					origin.require_deployment_administrator(tx, true).await?;
					if let Some(refusal) = refusal {
						return Err(refusal);
					}
					crate::apps::identity::repositories::replace_policy_in(
						tx.as_mut(),
						&tenant,
						expected_revision,
						&bundle,
						&revision_actor,
					)
					.await
				})
				.await?;
			Snapshot { revision, bundle }
		} else {
			self.administrations()
				.run(
					outside,
					actor,
					origin,
					&tenant,
					async |outside, administrator| {
						administrator
							.replace_policy(
								outside,
								&f.store.control_pool,
								&AdministrationActor::TenantAdministrator(administrator.clone()),
								input.expected_revision,
								&input.bundle,
							)
							.await
					},
				)
				.await?
		};
		// A saved policy may disable an Agent subject, which deletes the
		// Subnodes that Agent version created (#1012).
		super::creator_removal::sweep(outside, &f.store, &tenant).await;
		let pending_transactions =
			crate::transactions::authority::pending(outside, &f, &tenant, None).await?;
		let status = if pending_transactions.is_empty() {
			reinhardt::StatusCode::OK
		} else {
			reinhardt::StatusCode::ACCEPTED
		};
		Ok((
			status,
			PolicyReplacement {
				snapshot,
				pending_transactions,
				warnings,
			},
		))
	}
	pub async fn transaction_revocations(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: String,
	) -> Result<Vec<Uuid>> {
		crate::transactions::authority::pending(outside, &self.runtime, &tenant, None).await
	}
	pub async fn evaluate(
		&self,
		outside: &mut OutsideTx,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: Evaluation,
	) -> Result<Decision> {
		let f = self.runtime.clone();
		let origin = crate::dashboard_auth::required_origin(origin)?;
		let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
		f.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				// The policy before the administrator's identity (ADR 0256).
				AuthorizationBundle::lock_snapshot(tx.as_mut(), &tenant, false).await?;
				origin.require_deployment_administrator(tx, true).await?;
				let mut policy_scope =
					crate::apps::identity::repositories::NativePolicyScope(tx.as_mut());
				aidash_application::authorization::Authorization::evaluate_in(
					&mut policy_scope,
					&tenant,
					&input,
				)
				.await
				.map_err(Error::from)
			})
			.await
	}
	pub(crate) async fn simulate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: Evaluation,
	) -> Result<Decision> {
		let f = self.runtime.clone();
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator.simulate(outside, &f.store.pool, &input).await
				},
			)
			.await
	}
	pub(crate) async fn revisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		page: AuthorizationPage,
	) -> Result<Vec<Value>> {
		let f = self.runtime.clone();
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator
						.policy_revisions(outside, &f.store.pool, page.after, page.limit)
						.await
				},
			)
			.await
	}
	pub(crate) async fn decisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		page: DecisionPage,
	) -> Result<Vec<Value>> {
		let f = self.runtime.clone();
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator
						.decisions(
							outside,
							&f.store.pool,
							page.after,
							page.limit,
							page.include_counts,
						)
						.await
				},
			)
			.await
	}
	/// Safety Stops of the Tenant's Runs (ADR 0101), for holders of
	/// `decision.read`. A Deployment Administrator's receipt grants no access to
	/// the Tenant's audit history, so an administrator is refused.
	pub(crate) async fn safety_stops(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		page: crate::apps::execution::serializers::history::HistoryPage,
	) -> Result<Vec<aidash_domain::safety_stop::Record>> {
		let f = self.runtime.clone();
		if matches!(actor, Actor::DeploymentAdministrator) {
			// A deleted Tenant answers 410 to everyone before any other refusal.
			f.store
				.pool
				.atomic_with(
					outside,
					&aidash_application::tenancy::TenancyScope::tenant(&tenant)?,
					async |tx| {
						crate::authorization::remote::deployment_administrator::tenant(tx, &tenant)
							.await
					},
				)
				.await?;
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					administrator
						.safety_stops(outside, &f.store.pool, page.offset, page.limit)
						.await
				},
			)
			.await
	}
}

#[cfg(test)]
mod lineage_tests {
	use super::carried_lineage;

	#[test]
	fn lineage_follows_carried_versions_transitively_and_nothing_else() {
		let rows = [
			("1.0.0".to_owned(), None),
			("1.1.0".to_owned(), Some("1.0.0".to_owned())),
			("1.2.0".to_owned(), Some("1.1.0".to_owned())),
			("2.0.0".to_owned(), None),
			("2.1.0".to_owned(), Some("2.0.0".to_owned())),
		];
		assert_eq!(
			carried_lineage(&rows, "1.0.0"),
			["1.0.0", "1.1.0", "1.2.0"]
				.map(str::to_owned)
				.into_iter()
				.collect()
		);
		assert_eq!(
			carried_lineage(&rows, "1.1.0"),
			["1.1.0", "1.2.0"].map(str::to_owned).into_iter().collect()
		);
	}
}
