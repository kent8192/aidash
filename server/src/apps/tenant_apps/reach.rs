//! Where, and by whom, an approved app version may be opened (#1658 d9, d27,
//! d28; #1866 d16). Its Catalog Approvals say so, one for each Node. They bound
//! every Placement and are read again on every use, so that a withdrawn or
//! narrowed approval holds at once for whoever has the app open.
use super::{
	builtins::{self, BuiltinAppPackage},
	repository::{self, StoredAppVersion, StoredPlacement},
	service::{
		TenantAppsError, TenantAppsResult, can_view_placement_in_node, manages_placement,
		readable_local_nodes, subject_groups_of,
	},
	trials,
};
use crate::{
	Error, Result,
	apps::{
		collections::{data_flows, service::begin_app_access},
		identity::models::AuthorizationCatalog,
		workspaces::repositories::duties,
	},
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_domain::{
	ForbiddenReason,
	app_api::{
		AppCallerKind, AppCallerScope, PlacementScope,
		flows::{ApprovedFlow, FlowSource},
	},
	apps::{PlacementScopeKind, PlacementSpec, ViewerAccess},
	identity::catalog::CatalogRestriction,
	nodes::NodeName,
};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The Nodes one person may use an app in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reach(BTreeSet<NodeName>);

impl Reach {
	/// Every Node of `readable`: for a version no approval bounds.
	pub(crate) fn without_approval(readable: &BTreeSet<NodeName>) -> Self {
		Self(readable.clone())
	}

	pub(crate) fn contains(&self, node: &NodeName) -> bool {
		self.0.contains(node)
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// The Nodes `scope` leaves of this reach.
	pub(crate) fn within(&self, scope: &PlacementScope) -> Vec<NodeName> {
		self.0
			.iter()
			.filter(|node| scope.allows_node(node))
			.cloned()
			.collect()
	}
}

/// `scope` limited to `nodes`, which it all allows.
pub(crate) fn limited(scope: PlacementScope, nodes: &[NodeName]) -> PlacementScope {
	match scope {
		PlacementScope::Tenant { placement_id, .. } => PlacementScope::Tenant {
			placement_id,
			allowed_nodes: Some(nodes.iter().cloned().collect()),
		},
		node => node,
	}
}

/// The approvals of one app version, or none for a built-in app, which needs none.
#[derive(Debug, Clone)]
pub(crate) struct AppApprovals(Option<BTreeMap<NodeName, CatalogRestriction>>);

impl AppApprovals {
	pub(crate) const BUILT_IN: Self = Self(None);
	/// A trial shows a version no Node may have approved, to the one person who
	/// opened it and read-only (#1658 d44).
	pub(crate) const TRIAL: Self = Self(None);

	/// The Nodes where someone approves `stored` now, and whom each admits.
	pub(crate) async fn of(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		stored: &StoredAppVersion,
	) -> Result<Self> {
		if stored.withdrawn || !stored.approved {
			return Ok(Self(Some(BTreeMap::new())));
		}
		let rows = AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
			.filter(AuthorizationCatalog::field_entry_key().eq(stored.manifest.id.clone()))
			.filter(AuthorizationCatalog::field_entry_version().eq(stored.manifest.version.clone()))
			.filter(AuthorizationCatalog::field_enabled().eq(true))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		let mut nodes = BTreeMap::new();
		for row in rows {
			let node = NodeName::parse(&row.node)?;
			if stored
				.allowed_nodes
				.as_ref()
				.is_some_and(|allowed| !allowed.contains(&node))
			{
				continue;
			}
			let restriction = match row.restriction.map(|value| value.0) {
				Some(value) if !value.is_null() => serde_json::from_value(value)?,
				_ => CatalogRestriction::default(),
			};
			nodes.insert(node, restriction);
		}
		Ok(Self(Some(nodes)))
	}

	/// Whether some of these approvals is for `node`.
	pub(crate) fn covers(&self, node: &NodeName) -> bool {
		self.0.as_ref().is_none_or(|nodes| nodes.contains_key(node))
	}

	/// The Nodes of `readable` where these approvals admit this person.
	pub(crate) fn reach(
		&self,
		viewer: &str,
		groups: &BTreeSet<String>,
		readable: &BTreeSet<NodeName>,
	) -> Reach {
		let Some(nodes) = &self.0 else {
			return Reach::without_approval(readable);
		};
		Reach(
			readable
				.iter()
				.filter(|node| {
					nodes
						.get(*node)
						.is_some_and(|restriction| restriction.allows(viewer, groups))
				})
				.cloned()
				.collect(),
		)
	}

	/// Refuses a Placement that no approval covers, or that names Nodes or
	/// people beyond them. One that names nobody follows the approvals.
	pub(crate) fn bound(&self, spec: &PlacementSpec) -> TenantAppsResult<()> {
		let Some(nodes) = &self.0 else {
			return Ok(());
		};
		let covering: Vec<_> = match (spec.scope, &spec.node, &spec.allowed_nodes) {
			(PlacementScopeKind::Node, node, _) => node
				.as_ref()
				.and_then(|node| nodes.get(node))
				.into_iter()
				.collect(),
			(PlacementScopeKind::Tenant, _, None) => nodes.values().collect(),
			(PlacementScopeKind::Tenant, _, Some(named)) => {
				if !nodes.is_empty()
					&& let Some(node) = named.iter().find(|node| !nodes.contains_key(*node))
				{
					return Err(TenantAppsError::invalid(
						"NODE_NOT_APPROVED",
						format!("app '{}' is not approved on Node '{node}'", spec.app_id),
					));
				}
				named.iter().filter_map(|node| nodes.get(node)).collect()
			}
		};
		if covering.is_empty() {
			return Err(TenantAppsError::conflict(
				"APP_NOT_APPROVED",
				match &spec.node {
					Some(node) => {
						format!("app '{}' is not approved on Node '{node}'", spec.app_id)
					}
					None => format!("app '{}' is not approved", spec.app_id),
				},
			));
		}
		let ViewerAccess::Restricted { subjects, groups } = &spec.viewer_access else {
			return Ok(());
		};
		if covering.iter().any(|approval| approval.is_unrestricted()) {
			return Ok(());
		}
		let admitted = covering
			.into_iter()
			.fold(CatalogRestriction::default(), |all, one| all.union(one));
		if !subjects.is_subset(&admitted.subjects) || !groups.is_subset(&admitted.groups) {
			return Err(TenantAppsError::invalid(
				"VIEWERS_NOT_APPROVED",
				"viewer access cannot widen beyond approval",
			));
		}
		Ok(())
	}
}

/// The person looking at apps in one authority transaction.
pub(crate) struct Viewer {
	pub subject: String,
	groups: BTreeSet<String>,
	readable: BTreeSet<NodeName>,
	/// By app, for the version in service. None when none is.
	serving: BTreeMap<String, Option<Reach>>,
}

impl Viewer {
	pub(crate) async fn of(access: &mut Access) -> Result<Self> {
		let subject = access.identity.subject.clone();
		Ok(Self {
			groups: subject_groups_of(access, &subject),
			subject,
			readable: readable_local_nodes(access).await?.into_iter().collect(),
			serving: BTreeMap::new(),
		})
	}

	pub(crate) fn reach(&self, approvals: &AppApprovals) -> Reach {
		approvals.reach(&self.subject, &self.groups, &self.readable)
	}

	/// Whether the Placement's own limits, apart from any approval, admit this person.
	pub(crate) fn admitted_by(&self, placed: &StoredPlacement, node: Option<&NodeName>) -> bool {
		self.can_view(placed, &Reach::without_approval(&self.readable), node)
	}

	fn can_view(&self, placed: &StoredPlacement, reach: &Reach, node: Option<&NodeName>) -> bool {
		can_view_placement_in_node(placed, &self.subject, &self.groups, reach, node)
	}

	async fn serving(
		&mut self,
		access: &mut Access,
		packages: &[BuiltinAppPackage],
		app_id: &str,
	) -> Result<Option<&Reach>> {
		if !self.serving.contains_key(app_id) {
			let reach = if builtins::find_builtin(packages, app_id).is_some() {
				Some(self.reach(&AppApprovals::BUILT_IN))
			} else {
				let tenant = access.identity.tenant.clone();
				let version = repository::get_serving_version(&mut **access.tx, &tenant, app_id)
					.await?
					.and_then(|serving| serving.version);
				match version {
					Some(version) => {
						let tx = access.tx.native_mut();
						match repository::get_app_version(tx, &tenant, app_id, &version).await? {
							Some(stored) => {
								Some(self.reach(&AppApprovals::of(tx, &tenant, &stored).await?))
							}
							None => Some(Reach::default()),
						}
					}
					None => None,
				}
			};
			self.serving.insert(app_id.to_owned(), reach);
		}
		Ok(self.serving.get(app_id).and_then(Option::as_ref))
	}

	/// Whether this person may open the Placement (in `node`, when one is named)
	/// as its app is served now. With no version in service nothing opens, and
	/// only the Placement's own limits say who learns that.
	pub(crate) async fn opens(
		&mut self,
		access: &mut Access,
		packages: &[BuiltinAppPackage],
		placed: &StoredPlacement,
		node: Option<&NodeName>,
	) -> Result<bool> {
		if !self.admitted_by(placed, node) {
			return Ok(false);
		}
		let Some(reach) = self
			.serving(access, packages, &placed.spec.app_id)
			.await?
			.cloned()
		else {
			return Ok(true);
		};
		Ok(self.can_view(placed, &reach, node))
	}

	/// Whether lists show this person the Placement: they may open it, or they
	/// manage it and have to see that its Node approves the app no longer.
	pub(crate) async fn sees(
		&mut self,
		access: &mut Access,
		packages: &[BuiltinAppPackage],
		placed: &StoredPlacement,
		node: Option<&NodeName>,
	) -> Result<bool> {
		Ok(self.opens(access, packages, placed, node).await?
			|| (self.admitted_by(placed, node)
				&& manages_placement(access, placed.spec.scope, placed.spec.node.as_ref()).await?))
	}
}

/// The configuration of `app`'s Placement `id`, when this person may open it.
/// Nobody else learns that it exists.
pub(crate) async fn spec_shown(
	access: &mut Access,
	app: &str,
	id: Uuid,
) -> Result<Option<PlacementSpec>> {
	let tenant = access.identity.tenant.clone();
	let Some(placed) = repository::get_placement(&mut **access.tx, &tenant, id)
		.await?
		.filter(|placed| placed.spec.app_id == app)
	else {
		return Ok(None);
	};
	let opens = Viewer::of(access)
		.await?
		.opens(access, builtins::shipped()?, &placed, None)
		.await?;
	Ok(opens.then_some(placed.spec))
}

const REFUSED: Error = Error::ForbiddenBecause(ForbiddenReason::PolicyDenied);

/// The Nodes the app holding a Viewer Token reaches as `access` finds the
/// approvals, and never none. `None` for a caller that no approval bounds.
///
/// The Placement or trial the token was minted for must still be there and admit
/// the viewer, also for a built-in app, which only needs no approval. The id
/// of a trial that ended names neither, so its token reaches nothing, even when
/// the version it showed is in service and approved.
async fn nodes_now(access: &mut Access, scope: &AppCallerScope) -> Result<Option<Vec<NodeName>>> {
	if scope.caller_kind != AppCallerKind::ViewerToken {
		return Ok(None);
	}
	let (app, held) = scope
		.app
		.as_ref()
		.zip(scope.placement.as_ref())
		.ok_or(REFUSED)?;
	let id = held.placement_id().ok_or(REFUSED)?;
	let tenant = access.identity.tenant.clone();
	let viewer = Viewer::of(access).await?;
	let placed = repository::get_placement_shared(&mut **access.tx, &tenant, id).await?;
	let (placement, approvals) = match placed {
		Some(placement) => {
			if placement.spec.app_id != app.id || !viewer.admitted_by(&placement, None) {
				return Err(REFUSED);
			}
			let approvals = if builtins::find_builtin(builtins::shipped()?, &app.id).is_some() {
				AppApprovals::BUILT_IN
			} else {
				let tx = access.tx.native_mut();
				let stored = repository::get_app_version(tx, &tenant, &app.id, &app.version)
					.await?
					.ok_or(REFUSED)?;
				AppApprovals::of(tx, &tenant, &stored).await?
			};
			(placement, approvals)
		}
		None => {
			let trial = trials::of_token(access, app, held).await?.ok_or(REFUSED)?;
			(trial.placement, AppApprovals::TRIAL)
		}
	};
	let placed = placement.spec.to_placement_scope()?;
	let mut nodes = viewer.reach(&approvals).within(held);
	nodes.retain(|node| placed.allows_node(node));
	if nodes.is_empty() {
		return Err(REFUSED);
	}
	Ok(Some(nodes))
}

/// What the app holding a Viewer Token reaches now. The token says what the
/// gateway allowed when it minted it; the approvals may have been withdrawn or
/// narrowed since.
pub(crate) async fn current_scope(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	mut scope: AppCallerScope,
) -> Result<AppCallerScope> {
	match scope.caller_kind {
		AppCallerKind::ViewerToken => {}
		// No token carries these, so a withdrawal counts from the next request on.
		AppCallerKind::ScriptRun => {
			let mut access = crate::database::native::Open::with(outside, async |opening| {
				begin_app_access(&opening, store, identity).await
			})
			.await?;
			let flows = data_flows::of_caller(&mut access, &scope).await;
			scope.data_flows = access.finish(flows).await?;
			return Ok(scope);
		}
		AppCallerKind::BrowserSession | AppCallerKind::InlineScript => return Ok(scope),
	}
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		begin_app_access(&opening, store, identity).await
	})
	.await?;
	let nodes = nodes_now(&mut access, &scope).await;
	if let Some(nodes) = access.finish(nodes).await? {
		scope.placement = scope.placement.map(|held| limited(held, &nodes));
	}
	Ok(scope)
}

/// The flows a Duty may use out of `flows`. A Duty that was made from an app's
/// Placement reads no further than that Placement lets this person see now, and
/// nowhere once it is gone.
pub(crate) async fn within_placement(
	access: &mut Access,
	duty: Uuid,
	flows: Vec<ApprovedFlow>,
) -> Result<Vec<ApprovedFlow>> {
	let tenant = access.identity.tenant.clone();
	let Some(id) = duties::placement_of(&mut **access.tx, &tenant, duty).await? else {
		return Ok(flows);
	};
	let Some(placed) = repository::get_placement_shared(&mut **access.tx, &tenant, id).await?
	else {
		return Ok(Vec::new());
	};
	let mut viewer = Viewer::of(access).await?;
	let mut kept = Vec::new();
	for flow in flows {
		let covered = match &flow.source {
			FlowSource::Node(node) => {
				viewer
					.opens(access, builtins::shipped()?, &placed, Some(node))
					.await?
			}
			// Data of no Node is behind the whole Tenant only.
			FlowSource::Tenant => {
				placed.spec.scope == PlacementScopeKind::Tenant
					&& placed.spec.allowed_nodes.is_none()
					&& viewer
						.opens(access, builtins::shipped()?, &placed, None)
						.await?
			}
		};
		if covered {
			kept.push(flow);
		}
	}
	Ok(kept)
}

/// Refuses work under a scope that [`current_scope`] narrowed, when the app has
/// lost one of its Nodes since. The caller asks again and gets what is left.
pub(crate) async fn confirm(access: &mut Access, scope: &AppCallerScope) -> Result<()> {
	if scope.caller_kind == AppCallerKind::ScriptRun {
		if !scope.data_flows.is_empty() {
			let current = data_flows::of_caller(access, scope).await?;
			if !scope.data_flows.iter().all(|flow| current.contains(flow)) {
				return Err(REFUSED);
			}
		}
		return Ok(());
	}
	let Some(now) = nodes_now(access, scope).await? else {
		return Ok(());
	};
	let holds = match &scope.placement {
		Some(PlacementScope::Node { node, .. }) => now.contains(node),
		Some(PlacementScope::Tenant {
			allowed_nodes: Some(nodes),
			..
		}) => nodes.iter().all(|node| now.contains(node)),
		_ => false,
	};
	if holds { Ok(()) } else { Err(REFUSED) }
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	const A: &str = "calm-river-abcd1234";
	const B: &str = "warm-stone-abcd1234";

	fn node(name: &str) -> NodeName {
		NodeName::parse(name).unwrap()
	}

	fn names(values: &[&str]) -> BTreeSet<String> {
		values.iter().map(|value| (*value).to_owned()).collect()
	}

	fn only(subjects: &[&str], groups: &[&str]) -> CatalogRestriction {
		CatalogRestriction {
			subjects: names(subjects),
			groups: names(groups),
		}
	}

	fn approvals(nodes: &[(&str, CatalogRestriction)]) -> AppApprovals {
		AppApprovals(Some(
			nodes
				.iter()
				.map(|(name, restriction)| (node(name), restriction.clone()))
				.collect(),
		))
	}

	fn spec(place: Option<&str>, allowed: Option<&[&str]>, viewers: ViewerAccess) -> PlacementSpec {
		PlacementSpec {
			id: Uuid::nil(),
			tenant: "acme".into(),
			app_id: "acme.board".into(),
			scope: match place {
				Some(_) => PlacementScopeKind::Node,
				None => PlacementScopeKind::Tenant,
			},
			node: place.map(node),
			name: "Board".into(),
			pinned: false,
			always_on: false,
			settings: serde_json::json!({}),
			viewer_access: viewers,
			allowed_nodes: allowed.map(|nodes| nodes.iter().map(|name| node(name)).collect()),
		}
	}

	#[rstest]
	#[case::in_the_group("alice", &["finance"], &[A, B])]
	#[case::outside_it("bob", &[], &[B])]
	fn each_node_admits_whom_its_own_approval_names(
		#[case] viewer: &str,
		#[case] groups: &[&str],
		#[case] reached: &[&str],
	) {
		let approved = approvals(&[
			(A, only(&[], &["finance"])),
			(B, CatalogRestriction::default()),
		]);
		let readable = BTreeSet::from([node(A), node(B)]);
		let expected = reached.iter().map(|name| node(name)).collect();
		assert_eq!(
			approved.reach(viewer, &names(groups), &readable),
			Reach(expected)
		);
	}

	#[rstest]
	#[case::approved_node(spec(Some(A), None, ViewerAccess::AllMembers), true)]
	#[case::other_node(spec(Some(B), None, ViewerAccess::AllMembers), false)]
	#[case::whole_tenant(spec(None, None, ViewerAccess::AllMembers), true)]
	#[case::named_nodes(spec(None, Some(&[A]), ViewerAccess::AllMembers), true)]
	#[case::one_node_too_many(spec(None, Some(&[A, B]), ViewerAccess::AllMembers), false)]
	#[case::fewer_people(
		spec(Some(A), None, ViewerAccess::Restricted { subjects: names(&["alice"]), groups: names(&[]) }),
		true
	)]
	#[case::more_people(
		spec(Some(A), None, ViewerAccess::Restricted { subjects: names(&["bob"]), groups: names(&[]) }),
		false
	)]
	fn a_placement_stays_within_the_approvals(#[case] spec: PlacementSpec, #[case] allowed: bool) {
		let approved = approvals(&[(A, only(&["alice"], &[]))]);
		assert_eq!(approved.bound(&spec).is_ok(), allowed);
		assert!(approvals(&[]).bound(&spec).is_err());
		assert!(AppApprovals::BUILT_IN.bound(&spec).is_ok());
	}
}
