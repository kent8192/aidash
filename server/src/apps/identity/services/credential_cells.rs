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
		CellRole, CrossCellBudget, CrossCellCoordinator, CrossCellPlan, CrossCellPrepared,
		Placement, TenantPlacements,
	},
	native::{Pool, Transaction},
};
use crate::{Error, Result, federation::Federation, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::policy::SubjectKind;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{AtomicTransaction, execution::convert_values};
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
	Ok(Some(entry.node.as_ref().ok_or(Error::Forbidden)?.as_str()))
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
pub(crate) async fn authenticate(store: &Store, token: &str) -> Result<(Actor, Pool)> {
	let name =
		aidash_domain::identity::credentials::subject_tenant(token).ok_or(Error::Unauthorized)?;
	let tenant = name.as_str();
	let scope = TenancyScope::tenant(tenant)?;
	let layout = store
		.cells
		.tenant_placements(&store.pool, tenant)
		.await
		.map_err(|error| match error {
			Error::NotFound(_) | Error::TenantDeleted => Error::Unauthorized,
			other => other,
		})?;
	if layout.nodes.is_empty() {
		let pool = store.cells.pool(&store.pool, &layout.home).await?;
		let actor = super::Authorization { pool: pool.clone() }
			.authenticate(token)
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
				let found = pool
					.atomic(&scope, async |tx| {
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

pub(super) enum Connection<'a, 'b> {
	Host(&'a super::subject_credential_command::Host<'b>),
	Directory(&'a Federation),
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

	pub(super) async fn on_owner(
		self,
		layout: &TenantPlacements,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		connect: Connection<'_, '_>,
	) -> Result<Credential> {
		let Some((node, owner)) = placement(layout, snapshot, self.subject)? else {
			return self.issue(home).await;
		};
		let tenant = snapshot.bundle.tenant.as_str();
		if owner.home.is_none() {
			owner.lock_serving(home, tenant, node).await?;
			return self.issue(home).await;
		}
		let pool = match connect {
			Connection::Host(host) => host.connect(&owner.cell).await?,
			Connection::Directory(directory) => {
				directory.in_cell(&owner.cell).await?.store.pool.clone()
			}
		};
		CrossCellCoordinator::atomic_on_cell(
			&owner.cell,
			&pool,
			&TenancyScope::tenant(tenant)?,
			async |tx| {
				owner.lock_serving(tx, tenant, node).await?;
				let local = AuthorizationBundle::lock_snapshot(tx, tenant, false).await?;
				if local.revision != snapshot.revision {
					return Err(Error::Unavailable("Node policy is catching up".into()));
				}
				super::identity::require_live_subject(tx, &local, self.subject).await?;
				self.issue(tx).await
			},
		)
		.await
	}
}

pub(crate) struct Routes<'a> {
	pub home: Federation,
	directory: &'a Federation,
	layout: TenantPlacements,
}

impl<'a> Routes<'a> {
	pub async fn load(directory: &'a Federation, actor: &Actor, tenant: &str) -> Result<Self> {
		if !matches!(actor, Actor::Subject(identity) if identity.tenant == tenant) {
			return Err(Error::Forbidden);
		}
		let layout = directory
			.store
			.cells
			.tenant_placements(&directory.store.control_pool, tenant)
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

	/// A move takes the Directory claim before the source policy. We already
	/// hold the home policy, so refuse a concurrent move instead of waiting
	/// for its claim. Include original placements with no local receipt.
	pub async fn lock_maximum_placement(
		&self,
		home: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<CrossCellPrepared> {
		use crate::database::native;
		use reinhardt::query::{LockBehavior, LockType};
		let mut prepared = if self.home_is_default() {
			CrossCellPrepared::empty()
		} else {
			let plan = CrossCellPlan::new()
				.with_held_anchor(self.layout.home.clone(), CellRole::Home)
				.require("default", CellRole::Directory, 1);
			CrossCellCoordinator::begin_planned(
				&plan,
				&[("default", &self.directory.store.control_pool)],
				&[(self.layout.home.as_str(), &self.home.store.pool, 1)],
				&TenancyScope::tenant(tenant)?,
			)
			.await?
		};
		let directory: &mut dyn TransactionExecutor = match prepared.guards_mut().first_mut() {
			Some(tx) => &mut ***tx,
			None => home,
		};
		let owners = Query::select()
			.columns(["name", "cell", "cell_generation"].map(Alias::new))
			.from(Alias::new("node_names"))
			.and_where(Expr::col("tenant").eq(tenant))
			.lock(LockType::Share)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let changed = || Error::Conflict("Credential placement changed".into());
		let busy = |error: Error| {
			if error.has_database_code("55P03") {
				changed()
			} else {
				error
			}
		};
		for row in native::query(&owners)
			.fetch_all(&mut *directory)
			.await
			.map_err(busy)?
		{
			let name: String = row.try_get("name")?;
			let owner = self.layout.nodes.get(&name);
			if owner.map_or(&self.layout.home, |p| &p.cell) != &row.try_get::<String>("cell")?
				|| owner.is_some_and(|p| p.moved) != (row.try_get::<i64>("cell_generation")? != 0)
			{
				return Err(changed());
			}
		}
		let placement = Query::select()
			.column(Alias::new("home_cell"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant))
			.lock(LockType::Share)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let row = native::query(&placement)
			.fetch_one(directory)
			.await
			.map_err(busy)?;
		if row.try_get::<String>("home_cell")? != self.layout.home {
			return Err(changed());
		}
		Ok(prepared)
	}

	/// Prepare all reductions before committing any Cell. Each subject belongs
	/// to exactly one owner, so neither selection nor locking touches retired
	/// credentials. Check receipts even when a Cell has no live credentials.
	pub async fn prepare_maximum(
		&self,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		seconds: i64,
	) -> Result<CrossCellPrepared> {
		let tenant = snapshot.bundle.tenant.as_str();
		if self.layout.nodes.is_empty() {
			AuthorizationCredential::shorten_lifetime(home, tenant, seconds, |_| Ok(true)).await?;
			return Ok(CrossCellPrepared::empty());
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
		let mut plan =
			CrossCellPlan::new().with_held_anchor(self.layout.home.clone(), CellRole::Home);
		for cell in candidates(&self.layout) {
			if cell != self.layout.home {
				plan = plan.require(cell, CellRole::NodeOwner, 1);
			}
		}
		let mut runtimes = Vec::new();
		for (cell, _, _) in plan.lock_order() {
			runtimes.push((cell.to_owned(), self.directory.in_cell(cell).await?));
		}
		let pool_refs: Vec<(&str, &Pool)> = runtimes
			.iter()
			.map(|(cell, runtime)| (cell.as_str(), &runtime.store.control_pool))
			.collect();
		let mut prepared = CrossCellCoordinator::begin_planned(
			&plan,
			&pool_refs,
			&[(self.layout.home.as_str(), &self.home.store.pool, 1)],
			&TenancyScope::tenant(tenant)?,
		)
		.await?;
		for guard in prepared.guards_mut() {
			let cell = guard.cell().to_owned();
			let waiting = crate::database::authority_change::raise(&mut ***guard, tenant).await?;
			let held = prepare_cell(&mut ***guard, &cell).await;
			waiting.settle(&mut ***guard, held).await?;
		}
		Ok(prepared)
	}

	/// Retain the caller's credential lease on its Node for the operation.
	/// Policy, Mapping and maximum checks run at home.
	pub async fn issuer(
		&self,
		identity: &SubjectIdentity,
	) -> Result<(Access, Option<Transaction>)> {
		let store = &self.home.store;
		let scope = identity.tenancy()?;
		if self.layout.nodes.is_empty() {
			identity.check_binding(&store.pool).await?;
			let (tx, _none, snapshot) =
				CrossCellCoordinator::begin_home_and_owner(&store.pool, &scope, async |home_tx| {
					let snapshot = identity.lock_with_mode(home_tx, false).await?;
					Ok((snapshot, None))
				})
				.await?;
			return Ok((
				Access::from_transaction(
					tx,
					&store.pool,
					store.deployment.as_str(),
					Some(crate::apps::federation::remote::services::wire::Wire::of_store(store)),
					identity,
					snapshot,
				),
				None,
			));
		}
		let (mut tx, mut lease, (snapshot, owner)) =
			CrossCellCoordinator::begin_home_and_owner(&store.pool, &scope, async |home_tx| {
				let snapshot =
					AuthorizationBundle::lock_snapshot(&mut **home_tx, &identity.tenant, false)
						.await?;
				let owner = placement(&self.layout, &snapshot, &identity.subject)?
					.map(|(node, owner)| (node.to_owned(), owner.clone()));
				let remote_pool = if let Some((_, ref owner)) = owner
					&& owner.home.is_some()
				{
					let runtime = self.directory.in_cell(&owner.cell).await?;
					Some((owner.cell.clone(), runtime.store.pool.clone()))
				} else {
					None
				};
				Ok(((snapshot, owner), remote_pool))
			})
			.await?;
		let policy = store.pool.dashboard_policy();
		if let Some((ref node, ref owner)) = owner {
			owner
				.lock_serving(
					&mut **lease.as_mut().unwrap_or(&mut tx),
					&identity.tenant,
					node,
				)
				.await?;
		}
		let snapshot = identity
			.lock_holder(
				&mut **lease.as_mut().unwrap_or(&mut tx),
				snapshot,
				policy.as_ref(),
			)
			.await?;
		Ok((
			Access::from_transaction(
				tx,
				&store.pool,
				store.deployment.as_str(),
				None,
				identity,
				snapshot,
			),
			lease,
		))
	}

	pub async fn issue(
		&self,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		issuance: Issuance<'_>,
	) -> Result<Credential> {
		issuance
			.on_owner(
				&self.layout,
				home,
				snapshot,
				Connection::Directory(self.directory),
			)
			.await
	}

	pub async fn remote_credential<'b>(
		&'b self,
		home: &mut dyn TransactionExecutor,
		snapshot: &Snapshot,
		id: Uuid,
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
					let name = CrossCellCoordinator::atomic_on_cell(
						&cell,
						&runtime.store.control_pool,
						&TenancyScope::tenant(&tenant)?,
						async |tx| subject(tx, &tenant, Expr::col("id").eq(Expr::value(id))).await,
					)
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
			Ok(name) => Ok(placement(&self.layout, snapshot, &name)?),
			Err((true, _)) => Err(Error::Unavailable(
				"Credential placement could not be confirmed".into(),
			)),
			Err((false, _)) => Ok(None),
		}
	}

	pub fn on_node(&self, snapshot: &Snapshot, subject: &str, node: &str) -> Result<bool> {
		Ok(placement(&self.layout, snapshot, subject)?.is_some_and(|(name, _)| name == node))
	}

	pub async fn control(&self, owner: &Placement) -> Result<Pool> {
		Ok(self
			.directory
			.in_cell(&owner.cell)
			.await?
			.store
			.control_pool)
	}

	/// A single page must be ordered across all active owners. Filter retired
	/// rows before applying the global offset, even when a page is all stale.
	pub async fn page(
		&self,
		home: &mut AtomicTransaction,
		snapshot: &Snapshot,
		mapping: Option<Uuid>,
		offset: u64,
		active: bool,
	) -> Result<Vec<Credential>> {
		let tenant = snapshot.bundle.tenant.as_str();
		let cells = candidates(&self.layout);
		if mapping.is_some() || self.layout.nodes.is_empty() {
			return AuthorizationCredential::visible_page(home, tenant, mapping, offset, active)
				.await;
		}
		let read = async |tx: &mut AtomicTransaction, cell: &str| -> Result<Vec<Credential>> {
			let mut checked = BTreeSet::new();
			let mut records = Vec::new();
			let mut start = 0;
			loop {
				let page =
					AuthorizationCredential::visible_page(tx, tenant, mapping, start, active)
						.await?;
				let last = page.len() < 200;
				for row in page {
					if let Some((node, owner)) = placement(&self.layout, snapshot, &row.subject)? {
						if owner.cell != cell {
							continue;
						}
						if checked.insert(node) {
							owner.lock_serving(tx, tenant, node).await?;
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
		for cell in cells {
			if cell != self.layout.home {
				let runtime = self.directory.in_cell(cell).await?;
				CrossCellBudget::check(&[
					(self.layout.home.as_str(), &self.home.store.pool, 1),
					(cell, &runtime.store.pool, 1),
				])?;
				rows.extend(
					CrossCellCoordinator::atomic_on_cell(
						cell,
						&runtime.store.pool,
						&TenancyScope::tenant(tenant)?,
						async |tx| read(tx, cell).await,
					)
					.await?,
				);
			}
		}
		rows.sort_by_key(|row| (std::cmp::Reverse(row.created_at), row.id));
		Ok(rows.into_iter().skip(offset as usize).take(200).collect())
	}
}
