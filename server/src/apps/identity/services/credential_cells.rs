//! A Subject Credential travels with its non-user subject's Node. The browser
//! Mapping, issuance policy and maximum remain at Tenant home.
use super::{
	access::Access,
	identity::{Actor, SubjectIdentity, digest},
};
use crate::apps::identity::models::{AuthorizationBundle, AuthorizationCredential};
use crate::apps::identity::serializers::identity::Credential;
use crate::authorization::Snapshot;
use crate::database::{
	cells::{
		CellRole, CrossCellCoordinator, CrossCellPlan, CrossCellPrepared, Placement,
		TenantPlacements, placement_changed,
	},
	native::Pool,
};
use crate::{Error, Result, federation::Federation, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::policy::SubjectKind;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use std::collections::BTreeSet;
use uuid::Uuid;

fn node_of<'a>(snapshot: &'a Snapshot, subject: &str) -> Result<Option<&'a str>> {
	let Some(entry) = snapshot.bundle.subjects.get(subject) else {
		return Ok(None);
	};
	if entry.kind == SubjectKind::User {
		return Ok(None);
	}
	Ok(Some(
		entry
			.node
			.as_ref()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?
			.as_str(),
	))
}

fn placement<'a>(
	layout: &'a TenantPlacements,
	snapshot: &Snapshot,
	subject: &str,
) -> Result<Option<(&'a str, &'a Placement)>> {
	if layout.nodes.is_empty() {
		return Ok(None);
	}
	Ok(node_of(snapshot, subject)?
		.and_then(|node| layout.nodes.get_key_value(node))
		.map(|(name, owner)| (name.as_str(), owner)))
}

/// The Cell other than home that owns `subject`. It only says which Cell a plan
/// opens: the policy read here is not locked, and the operation decides again
/// under the lock.
pub(super) fn owner_away<'a>(
	layout: &'a TenantPlacements,
	policy: &Snapshot,
	subject: &str,
) -> Option<&'a str> {
	let (_, owner) = placement(layout, policy, subject).ok()??;
	owner.home.is_some().then_some(owner.cell.as_str())
}

fn candidates(layout: &TenantPlacements) -> BTreeSet<&str> {
	layout
		.nodes
		.values()
		.map(|p| p.cell.as_str())
		.chain([layout.home.as_str()])
		.collect()
}

/// Read the subject before evaluating expiry or revocation. A retained copy
/// can have the same digest and different validity from the active one.
async fn subject(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	key: SimpleExpr,
) -> Result<Option<String>> {
	let (sql, values) = Query::select()
		.column(Alias::new("subject"))
		.from(Alias::new("authorization_credentials"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(key)
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.map(|row| row.get::<String>("subject"))
		.transpose()
		.map_err(reinhardt::core::exception::Error::from)?)
}

/// Only the HTTP server searches the Directory. A worker's pool-only
/// Authorization stays local. A dead home cannot stall a Node-owned read.
pub(crate) async fn authenticate(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	token: &str,
) -> Result<(Actor, Pool)> {
	let name =
		aidash_domain::identity::credentials::subject_tenant(token).ok_or(Error::Unauthorized)?;
	let tenant = name.as_str();
	let scope = TenancyScope::tenant(tenant)?;
	let layout = store
		.cells
		.tenant_placements(outside, &store.pool, tenant)
		.await
		.map_err(|error| match error {
			Error::NotFound(_) | Error::TenantDeleted => Error::Unauthorized,
			other => other,
		})?;
	if layout.nodes.is_empty() {
		let pool = store.cells.pool(&store.pool, &layout.home).await?;
		let actor = super::Authorization { pool: pool.clone() }
			.authenticate(outside, token)
			.await?;
		return Ok((actor, pool));
	}
	let tasks = candidates(&layout)
		.into_iter()
		.map(|cell| {
			let cell = cell.to_owned();
			let cells = store.cells.clone();
			let directory = store.pool.clone();
			let scope = scope.clone();
			let layout = layout.clone();
			let tenant = tenant.to_owned();
			let token = token.to_owned();
			async move {
				let pool = cells.pool(&directory, &cell).await?;
				let found =
					crate::database::run_owner(crate::database::run_root(async |outside| {
						pool.atomic_with(outside, &scope, async |tx| {
							let Some(id) = subject(
								tx,
								&tenant,
								Expr::col("token_hash").eq(Expr::value(digest(&token))),
							)
							.await?
							else {
								return Ok(None);
							};
							let snapshot =
								AuthorizationBundle::lock_snapshot(tx, &tenant, false).await?;
							if !snapshot.bundle.subjects.contains_key(&id) {
								return Ok(None);
							}
							if let Some((node, owner)) = placement(&layout, &snapshot, &id)? {
								if owner.cell != cell {
									return Ok(None);
								}
								owner.lock_serving(tx, &tenant, node).await?;
							} else if cell != layout.home {
								return Ok(None);
							}
							let (credential_id, issuer, subject) =
								AuthorizationCredential::authenticate(tx, digest(&token)).await?;
							if issuer != tenant || subject != id {
								return Err(Error::Unauthorized);
							}
							Ok(Some(Actor::Subject(SubjectIdentity {
								http_session: None,
								credential_id,
								tenant: issuer,
								subject,
							})))
						})
						.await
					}))
					.await?;
				Ok::<_, Error>(found.map(|actor| (actor, pool)))
			}
		})
		.collect();
	let outcome =
		CrossCellCoordinator::search_cells(tasks, false, |unavailable, result| match result {
			Ok(Some(found)) => std::ops::ControlFlow::Break(Ok(found)),
			Ok(None) | Err(Error::TenantDeleted | Error::Unauthorized) => {
				std::ops::ControlFlow::Continue(())
			}
			Err(error @ (Error::CredentialUnauthorized(_) | Error::CredentialForbidden(_))) => {
				std::ops::ControlFlow::Break(Err(error))
			}
			Err(_) => {
				*unavailable = true;
				std::ops::ControlFlow::Continue(())
			}
		})
		.await?;
	match outcome {
		Ok(result) => result,
		Err(true) => Err(Error::Unavailable(
			"Credential placement could not be confirmed".into(),
		)),
		Err(false) => Err(Error::Unauthorized),
	}
}

/// Both entry points hold the home policy lock until the serving owner commits.
/// Carry the issue parameters across the transaction boundary so no callback
/// has to borrow both transactions.
pub(crate) struct Issuance<'a> {
	pub tenant: &'a str,
	pub subject: &'a str,
	pub token_hash: Vec<u8>,
	pub lifetime: i64,
	pub actor: &'a str,
	pub mapping: Option<Uuid>,
}

impl Issuance<'_> {
	pub(super) async fn issue(self, tx: &mut dyn TransactionExecutor) -> Result<Credential> {
		AuthorizationCredential::issue(
			tx,
			self.tenant,
			self.subject,
			self.token_hash,
			self.lifetime,
			self.actor,
			self.mapping,
		)
		.await
	}

	/// `cells` holds the owner this subject had when the operation was planned.
	/// Its transaction ends here, while the caller still holds the home policy.
	pub(super) async fn on_owner(
		self,
		layout: &TenantPlacements,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		cells: &mut CrossCellPrepared,
	) -> Result<Credential> {
		let Some((node, owner)) = placement(layout, snapshot, self.subject)? else {
			return self.issue(home).await;
		};
		let tenant = snapshot.bundle.tenant.as_str();
		if owner.home.is_none() {
			owner.lock_serving(home, tenant, node).await?;
			return self.issue(home).await;
		}
		let tx = cells.tx(&owner.cell)?;
		let issued = async {
			owner.lock_serving(&mut *tx, tenant, node).await?;
			let local = AuthorizationBundle::lock_snapshot(&mut *tx, tenant, false).await?;
			if local.revision != snapshot.revision {
				return Err(Error::Unavailable("Node policy is catching up".into()));
			}
			super::identity::require_live_subject(&mut *tx, &local, self.subject).await?;
			self.issue(&mut *tx).await
		}
		.await;
		cells.finish(&owner.cell, issued).await
	}
}

/// What an operation of a credential's holder needs besides home and the Cell
/// of that credential.
pub(crate) enum Beside<'a> {
	Nothing,
	/// The owner of this subject, to issue a credential for it.
	Subject(&'a str),
	/// The original database, which keeps the uploads.
	Directory,
}

/// The authority of a credential's holder: policy at home, the credential on
/// the Node that owns it.
pub(crate) struct Issuer {
	pub access: Access,
	pub cells: CrossCellPrepared,
	credential_cell: Option<String>,
}

impl Issuer {
	/// The transaction that holds the caller's credential.
	pub(crate) fn credential(&mut self) -> Result<&mut dyn TransactionExecutor> {
		match &self.credential_cell {
			Some(cell) => self.cells.tx(cell),
			None => Ok(&mut **self.access.tx),
		}
	}

	pub(crate) async fn issue(
		&mut self,
		routes: &Routes<'_>,
		issuance: Issuance<'_>,
	) -> Result<Credential> {
		routes
			.issue(
				&mut self.cells,
				&mut **self.access.tx,
				&self.access.snapshot,
				issuance,
			)
			.await
	}

	/// End the credential's Cell first and home last.
	pub(crate) async fn finish<T>(mut self, result: Result<T>) -> Result<T> {
		let result = match &self.credential_cell {
			Some(cell) => self.cells.finish(cell, result).await,
			None => result,
		};
		self.access.finish(result).await
	}
}

/// A credential found on a Node away from home, before anything is locked.
pub(crate) struct Located {
	subject: String,
	cell: String,
}

pub(crate) struct Routes<'a> {
	pub home: Federation,
	directory: &'a Federation,
	layout: TenantPlacements,
}

impl<'a> Routes<'a> {
	pub async fn load(
		outside: &mut aidash_application::OutsideTx,
		directory: &'a Federation,
		actor: &Actor,
		tenant: &str,
	) -> Result<Self> {
		if !matches!(actor, Actor::Subject(identity) if identity.tenant == tenant) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let layout = directory
			.store
			.cells
			.tenant_placements(outside, &directory.store.control_pool, tenant)
			.await?;
		let home = directory.in_cell(&layout.home).await?;
		Ok(Self {
			home,
			directory,
			layout,
		})
	}

	pub(crate) fn home_is_default(&self) -> bool {
		self.layout.home == "default"
	}

	/// The one plan of an operation at home that also works in `cells`.
	async fn open<'c>(
		&self,
		home: &Pool,
		tenant: &str,
		cells: impl IntoIterator<Item = &'c str>,
		pool: fn(&Store) -> &Pool,
	) -> Result<CrossCellPrepared> {
		self.plan(home, cells, pool)
			.await?
			.open(&TenancyScope::tenant(tenant)?)
			.await
	}

	async fn plan<'c>(
		&self,
		home: &Pool,
		cells: impl IntoIterator<Item = &'c str>,
		pool: fn(&Store) -> &Pool,
	) -> Result<CrossCellPlan> {
		let mut plan = CrossCellPlan::at_home(&self.layout.home, home);
		for cell in cells {
			if cell != self.layout.home {
				let owner = self.directory.in_cell(cell).await?;
				plan = plan.with(cell, CellRole::NodeOwner, pool(&owner.store));
			}
		}
		Ok(plan)
	}

	/// Open the Directory and every owner a new maximum reaches. A Directory
	/// that owns Nodes itself uses one transaction for both.
	pub async fn open_maximum(&self, tenant: &str) -> Result<CrossCellPrepared> {
		let owners = if self.layout.nodes.is_empty() {
			BTreeSet::new()
		} else {
			candidates(&self.layout)
		};
		let mut plan = self
			.plan(&self.home.store.pool, owners, |store| &store.control_pool)
			.await?;
		if !self.home_is_default() {
			plan = plan.with(
				"default",
				CellRole::Directory,
				&self.directory.store.control_pool,
			);
		}
		plan.open(&TenancyScope::tenant(tenant)?).await
	}

	/// A move takes the Directory claim before the source policy. We already
	/// hold the home policy, so refuse a concurrent move instead of waiting
	/// for its claim. Include original placements with no local receipt.
	/// The Directory's transaction in `cells` keeps the placement locked.
	pub async fn lock_maximum_placement(
		&self,
		cells: &mut CrossCellPrepared,
		home: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<()> {
		// The worker has no Directory pool. Under its exclusive policy lock,
		// require PostgreSQL proof that this database is the Tenant's sole
		// authoritative home Cell with all Nodes local and no replica or move
		// state (ADR 0198, #2285).
		if !self.directory.store.cells.is_directory() {
			crate::database::cells::Cells::require_local_tenant_home(&mut *home, tenant).await?;
			return Ok(());
		}
		let directory: &mut dyn TransactionExecutor = if self.home_is_default() {
			home
		} else {
			cells.tx("default")?
		};
		let busy = |error: Error| {
			if error.has_database_code("55P03") {
				placement_changed()
			} else {
				error
			}
		};
		// Lock Tenants (160) before NodeNames (170) to match ADR 0256.
		let row = crate::database::lock_order::query_one(
			&mut *directory,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text(
				tenant.to_owned(),
			)],
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column(Alias::new("home_cell"))
				.from(Alias::new("tenants"))
				.and_where(Expr::col("name").eq(tenant))
				.to_owned(),
		)
		.await
		.map_err(busy)?;
		if row.try_get::<String>("home_cell")? != self.layout.home {
			return Err(placement_changed());
		}
		for row in crate::database::lock_order::query_all(
			&mut *directory,
			crate::database::lock_order::LockResource::NodeNames,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.columns(["name", "cell", "cell_generation"].map(Alias::new))
				.from(Alias::new("node_names"))
				.and_where(Expr::col("tenant").eq(tenant))
				.order_by(Alias::new("name"), reinhardt::query::Order::Asc)
				.to_owned(),
			None,
			None,
		)
		.await
		.map_err(busy)?
		{
			let name: String = row.try_get("name")?;
			let owner = self.layout.nodes.get(&name);
			if owner.map_or(&self.layout.home, |p| &p.cell) != &row.try_get::<String>("cell")?
				|| owner.is_some_and(|p| p.moved) != (row.try_get::<i64>("cell_generation")? != 0)
			{
				return Err(placement_changed());
			}
		}
		Ok(())
	}

	/// Prepare all reductions before committing any Cell. Each subject belongs
	/// to exactly one owner, so neither selection nor locking touches retired
	/// credentials. Check receipts even when a Cell has no live credentials.
	pub async fn prepare_maximum(
		&self,
		cells: &mut CrossCellPrepared,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		seconds: i64,
	) -> Result<()> {
		let tenant = snapshot.bundle.tenant.as_str();
		if self.layout.nodes.is_empty() {
			return AuthorizationCredential::shorten_lifetime(home, tenant, seconds, |_| Ok(true))
				.await;
		}
		let prepare_cell = async |tx: &mut dyn TransactionExecutor, cell: &str| -> Result<()> {
			for (node, owner) in &self.layout.nodes {
				if owner.cell == cell {
					owner.lock_serving(tx, tenant, node).await?;
				}
			}
			AuthorizationCredential::shorten_lifetime(tx, tenant, seconds, |subject| {
				// Removing a subject from policy does not revoke its bearer.
				// Do not claim success if its owner cannot be established.
				if !snapshot.bundle.subjects.contains_key(subject) {
					return Err(Error::Conflict(
						"Credential subject has no current placement".into(),
					));
				}
				let owner = placement(&self.layout, snapshot, subject)?
					.map_or(self.layout.home.as_str(), |(_, owner)| owner.cell.as_str());
				Ok(owner == cell)
			})
			.await
		};
		prepare_cell(home, &self.layout.home).await?;
		for cell in candidates(&self.layout) {
			if cell == self.layout.home {
				continue;
			}
			let tx = cells.tx(cell)?;
			let waiting = crate::database::authority_change::raise(&mut *tx, tenant).await?;
			let held = prepare_cell(&mut *tx, cell).await;
			waiting.settle(&mut *tx, held).await?;
		}
		Ok(())
	}

	/// Retain the caller's credential lease on its Node for the operation.
	/// Policy, Mapping and maximum checks run at home. Every Cell is open before
	/// the home policy is locked, so read the policy once to name them and
	/// refuse when the locked policy names another.
	pub async fn issuer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		identity: &SubjectIdentity,
		beside: Beside<'_>,
	) -> Result<Issuer> {
		let store = &self.home.store;
		let tenant = identity.tenant.as_str();
		let mut wanted = BTreeSet::new();
		if matches!(beside, Beside::Directory) {
			wanted.insert("default");
		}
		// This can ask the identity provider, so nothing is open yet.
		let expected = identity.checked_source(outside, &store.pool).await?;
		if self.layout.nodes.is_empty() {
			let (mut tx, cells) = self
				.plan(&store.pool, wanted, |store| &store.pool)
				.await?
				.open_with_home(&identity.tenancy()?)
				.await?;
			tx.checked_actor = expected;
			let snapshot = match identity.lock_with_mode(&mut tx, false).await {
				Ok(snapshot) => snapshot,
				Err(error) => return Err(tx.abandon(error).await),
			};
			return Ok(Issuer {
				access: Access::from_transaction(
					tx,
					&store.pool,
					store.deployment.as_str(),
					Some(crate::apps::federation::remote::services::wire::Wire::of_store(store)),
					identity,
					snapshot,
				),
				cells,
				credential_cell: None,
			});
		}
		let policy = super::Authorization {
			pool: store.pool.clone(),
		}
		.snapshot(outside, tenant)
		.await?;
		wanted.extend(owner_away(&self.layout, &policy, &identity.subject));
		if let Beside::Subject(subject) = beside {
			wanted.extend(owner_away(&self.layout, &policy, subject));
		}
		let (mut tx, mut cells) = self
			.plan(&store.pool, wanted, |store| &store.pool)
			.await?
			.open_with_home(&identity.tenancy()?)
			.await?;
		let accounts = store.pool.dashboard_policy();
		let locked = async {
			let snapshot = AuthorizationBundle::lock_snapshot(&mut *tx, tenant, false).await?;
			let owner = placement(&self.layout, &snapshot, &identity.subject)?;
			let away = owner
				.filter(|(_, owner)| owner.home.is_some())
				.map(|(_, owner)| owner.cell.clone());
			let holder: &mut dyn TransactionExecutor = match &away {
				Some(cell) => cells.tx(cell)?,
				None => &mut *tx,
			};
			if let Some((node, owner)) = owner {
				owner.lock_serving(&mut *holder, tenant, node).await?;
			}
			let snapshot = identity
				.lock_holder(expected, holder, snapshot, accounts.as_ref())
				.await?;
			Ok::<_, Error>((snapshot, away))
		}
		.await;
		let (snapshot, credential_cell) = match locked {
			Ok(locked) => locked,
			Err(error) => return Err(tx.abandon(error).await),
		};
		Ok(Issuer {
			access: Access::from_transaction(
				tx,
				&store.pool,
				store.deployment.as_str(),
				None,
				identity,
				snapshot,
			),
			cells,
			credential_cell,
		})
	}

	/// Open the owner of `subject` before the caller locks the home policy.
	pub async fn open_issue(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		subject: &str,
	) -> Result<CrossCellPrepared> {
		if self.layout.nodes.is_empty() {
			return Ok(CrossCellPrepared::empty());
		}
		let home = &self.home.store.pool;
		let policy = super::Authorization { pool: home.clone() }
			.snapshot(outside, tenant)
			.await?;
		let owner = owner_away(&self.layout, &policy, subject);
		self.open(home, tenant, owner, |store| &store.pool).await
	}

	pub async fn issue(
		&self,
		cells: &mut CrossCellPrepared,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		issuance: Issuance<'_>,
	) -> Result<Credential> {
		issuance.on_owner(&self.layout, home, snapshot, cells).await
	}

	/// Find where credential `id` is served and open that Cell, before the
	/// caller locks anything. A credential created on a Node after its move has
	/// no row at home; only a revoker of any credential makes the search for it.
	pub async fn open_revocation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
		search: bool,
	) -> Result<(CrossCellPrepared, Option<Located>)> {
		if self.layout.nodes.is_empty() {
			return Ok((CrossCellPrepared::empty(), None));
		}
		let home = &self.home.store.control_pool;
		let policy = super::Authorization { pool: home.clone() }
			.snapshot(outside, tenant)
			.await?;
		let at_home = home
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				subject(tx, tenant, Expr::col("id").eq(Expr::value(id))).await
			})
			.await?;
		let name = match at_home {
			Some(name) => Some(name),
			None if search => self.search_owners(&policy, id).await?,
			None => None,
		};
		let located = name.and_then(|subject| {
			let cell = owner_away(&self.layout, &policy, &subject)?.to_owned();
			Some(Located { subject, cell })
		});
		let cells = self
			.open(
				home,
				tenant,
				located.as_ref().map(|located| located.cell.as_str()),
				|store| &store.control_pool,
			)
			.await?;
		Ok((cells, located))
	}

	/// Where credential `id` is served, under the home policy lock. `located` is
	/// the Cell its operation has open.
	pub async fn remote_credential<'b>(
		&'b self,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		id: Uuid,
		located: Option<&Located>,
	) -> Result<Option<(&'b str, &'b Placement)>> {
		if self.layout.nodes.is_empty() {
			return Ok(None);
		}
		let tenant = snapshot.bundle.tenant.as_str();
		if let Some(name) = subject(home, tenant, Expr::col("id").eq(Expr::value(id))).await? {
			let Some((node, owner)) = placement(&self.layout, snapshot, &name)? else {
				return Ok(None);
			};
			if owner.home.is_none() {
				owner.lock_serving(home, tenant, node).await?;
				return Ok(None);
			}
			return Ok(Some((node, owner)));
		}
		let Some(located) = located else {
			return Ok(None);
		};
		match placement(&self.layout, snapshot, &located.subject)? {
			Some((node, owner)) if owner.cell == located.cell => Ok(Some((node, owner))),
			_ => Err(placement_changed()),
		}
	}

	/// The subject of credential `id`, from the Cell that owns it.
	async fn search_owners(&self, snapshot: &Snapshot, id: Uuid) -> Result<Option<String>> {
		let tenant = snapshot.bundle.tenant.as_str();
		// Credentials created after cutover have no row at home. A failure
		// elsewhere in the Tenant must not delay revocation on a live owner.
		let mut owners = std::collections::BTreeMap::<String, String>::new();
		for name in snapshot.bundle.subjects.keys() {
			if let Some((_, owner)) = placement(&self.layout, snapshot, name)? {
				owners.insert(name.clone(), owner.cell.clone());
			}
		}
		let tasks = candidates(&self.layout)
			.into_iter()
			.filter(|cell| *cell != self.layout.home)
			.map(|cell| {
				let cell = cell.to_owned();
				let directory = self.directory.clone();
				let tenant = tenant.to_owned();
				async move {
					let runtime = directory.in_cell(&cell).await?;
					let name =
						crate::database::run_owner(crate::database::run_root(async |outside| {
							runtime
								.store
								.control_pool
								.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
									subject(tx, &tenant, Expr::col("id").eq(Expr::value(id))).await
								})
								.await
						}))
						.await?;
					Ok::<_, Error>((cell, name))
				}
			})
			.collect();
		let outcome = CrossCellCoordinator::search_cells(
			tasks,
			(false, owners),
			|(unavailable, owners), result| match result {
				Ok((cell, Some(name))) => {
					if owners
						.get(&name)
						.is_some_and(|owner_cell| owner_cell == &cell)
					{
						std::ops::ControlFlow::Break(name)
					} else {
						std::ops::ControlFlow::Continue(())
					}
				}
				Ok((_, None)) => std::ops::ControlFlow::Continue(()),
				Err(_) => {
					*unavailable = true;
					std::ops::ControlFlow::Continue(())
				}
			},
		)
		.await?;
		match outcome {
			Ok(name) => Ok(Some(name)),
			Err((true, _)) => Err(Error::Unavailable(
				"Credential placement could not be confirmed".into(),
			)),
			Err((false, _)) => Ok(None),
		}
	}

	pub fn on_node(&self, snapshot: &Snapshot, subject: &str, node: &str) -> Result<bool> {
		Ok(placement(&self.layout, snapshot, subject)?.is_some_and(|(name, _)| name == node))
	}

	/// Open every owner a page reads.
	pub async fn open_page(&self, tenant: &str) -> Result<CrossCellPrepared> {
		if self.layout.nodes.is_empty() {
			return Ok(CrossCellPrepared::empty());
		}
		let owners = candidates(&self.layout);
		self.open(&self.home.store.pool, tenant, owners, |store| &store.pool)
			.await
	}

	/// A single page must be ordered across all active owners. Filter retired
	/// rows before applying the global offset, even when a page is all stale.
	pub async fn page(
		&self,
		cells: &mut CrossCellPrepared,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		mapping: Option<Uuid>,
		offset: u64,
		active: bool,
	) -> Result<Vec<Credential>> {
		let tenant = snapshot.bundle.tenant.as_str();
		if mapping.is_some() || self.layout.nodes.is_empty() {
			return AuthorizationCredential::visible_page(home, tenant, mapping, offset, active)
				.await;
		}
		let read = async |tx: &mut dyn TransactionExecutor,
		                  cell: &str|
		       -> Result<Vec<Credential>> {
			let mut checked = BTreeSet::new();
			let mut records = Vec::new();
			let mut start = 0;
			loop {
				let page =
					AuthorizationCredential::visible_page(&mut *tx, tenant, mapping, start, active)
						.await?;
				let last = page.len() < 200;
				for row in page {
					if let Some((node, owner)) = placement(&self.layout, snapshot, &row.subject)? {
						if owner.cell != cell {
							continue;
						}
						if checked.insert(node) {
							owner.lock_serving(&mut *tx, tenant, node).await?;
						}
					} else if cell != self.layout.home {
						continue;
					}
					records.push(row);
				}
				if last || records.len() as u64 >= offset.saturating_add(200) {
					break;
				}
				start += 200;
			}
			Ok(records)
		};
		let mut rows = read(home, &self.layout.home).await?;
		for cell in candidates(&self.layout) {
			if cell != self.layout.home {
				let page = read(cells.tx(cell)?, cell).await;
				rows.extend(cells.finish(cell, page).await?);
			}
		}
		rows.sort_by_key(|row| (std::cmp::Reverse(row.created_at), row.id));
		Ok(rows.into_iter().skip(offset as usize).take(200).collect())
	}
}
