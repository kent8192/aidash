//! Durable scope accounting. Authority comes from the Scratch Space port.
use std::sync::Arc;

use aidash_application::egress::{
	ConnectionRecord, DebitRefusal, Direction, EgressScopes, ExternalAdmission,
	ExternalAgentGatewayAdmission, Meter, RefusalTally, RequestTimes, ScopeAuthority,
	ScopeSettings, ServiceRefusal,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::egress::{ScopeId, price::EgressPrices};
use async_trait::async_trait;
use chrono::{NaiveDate, Utc};
use indexmap::IndexSet;
use reinhardt::db::orm::Model;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, IntoValue, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

use crate::apps::execution::capabilities::models::egress::{
	RequestRecord, RunRevocation, ScopeConnection, ScopeDaily, ScopeEvent, ScopeRefusal, ScopeState,
};
use crate::database::native::Transaction;
use crate::{Error, Result, store::Store};

pub(crate) mod accounting;
mod authority;
mod own_task;
use accounting::Traffic;
pub use authority::{RunCredentials, ScratchAuthority};

const INITIALIZED_KEPT: usize = 4096;

/// Debit Web request message bodies using the Run's ordinary Egress prices and Budget scopes.
pub(crate) async fn post_web_traffic(
	store: &Store,
	tenant: &str,
	run: Uuid,
	direction: Direction,
	previous: u64,
	cumulative: u64,
) -> Result<()> {
	let store = store.clone();
	let tenant = tenant.to_owned();
	let now = Utc::now();
	let traffic = Traffic {
		prices: store.egress_prices,
		direction,
		previous: i64::try_from(previous)
			.map_err(|_| Error::Internal("the traffic counter is out of range".into()))?,
		cumulative: i64::try_from(cumulative)
			.map_err(|_| Error::Internal("the traffic counter is out of range".into()))?,
		day: now.date_naive(),
	};
	// Called while `web_request::send` holds `&mut OutsideTx` on the parent task.
	let (posted, traffic) =
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let posted = scoped_timed(outside, &store.pool, &tenant, async |tx| {
					traffic
						.post_for_tenant(&store, tx, &tenant, Some(run))
						.await
				})
				.await?;
				if posted.paused {
					store.run_control_committed(run, aidash_domain::entities::RunControl::Paused);
				}
				Ok::<_, Error>((posted, traffic))
			})
		})
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
		.value?;
	traffic.observe(Some(run), now);
	if posted.stop {
		return Err(Error::Refused("egress_budget_exhausted".into()));
	}
	Ok(())
}

/// Durable counters composed with live Scratch Space authority.
#[derive(Clone)]
pub struct DurableScopes {
	store: Store,
	authority: Arc<dyn ScopeAuthority>,
	prices: EgressPrices,
	app_api_signing_key: Vec<u8>,
	/// Scopes whose state row this process has made sure of, so that a new
	/// connection writes nothing before it holds a Host connection limit (#845).
	/// A row that is gone again (Node purged) fails the scope's next charge.
	initialized: Arc<std::sync::Mutex<IndexSet<ScopeId>>>,
}
impl DurableScopes {
	pub fn new(store: Store, authority: Arc<dyn ScopeAuthority>) -> Self {
		Self {
			store,
			authority,
			prices: EgressPrices::default(),
			app_api_signing_key: Vec::new(),
			initialized: Arc::default(),
		}
	}

	pub(crate) fn with_prices(mut self, prices: EgressPrices) -> Self {
		self.prices = prices;
		self
	}

	/// The key that signs what a script may ask the App API for.
	pub fn with_app_api_signing_key(mut self, key: Vec<u8>) -> Self {
		self.app_api_signing_key = key;
		self
	}

	async fn live(&self, id: &ScopeId) -> aidash_application::Result<ScopeSettings> {
		let settings = self.authority.current(id).await?;
		if &settings.id != id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(settings)
	}
	async fn initialize(&self, id: &ScopeId) -> Result<()> {
		if self.initialized.lock().unwrap().contains(id) {
			return Ok(());
		}
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					let (sql, values) = Query::insert()
						.into_table(Alias::new("egress_scope_state"))
						.columns(["scope_id", "tenant", "node"].map(Alias::new))
						.values_panic([
							IntoValue::into_value(id.scratch_space),
							IntoValue::into_value(id.tenant.clone()),
							IntoValue::into_value(id.node.clone()),
						])
						.on_conflict(
							OnConflict::column(Alias::new("scope_id"))
								.do_nothing()
								.to_owned(),
						)
						.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values)).await?;
					let _ = locked_state_now(tx, id).await?;
					Ok(())
				})
				.await
			},
		))
		.await?;
		let mut initialized = self.initialized.lock().unwrap();
		initialized.insert(id.clone());
		if initialized.len() > INITIALIZED_KEPT {
			// Evict the oldest half in one pass. Reinitializing an evicted scope
			// reuses its existing state row and leaves its counters intact.
			drop(initialized.drain(..INITIALIZED_KEPT / 2));
		}
		Ok(())
	}
	async fn charge(
		&self,
		settings: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
		service: Option<(&str, aidash_domain::egress::Limits)>,
		request: Option<Uuid>,
	) -> Result<()> {
		// Forwarded bytes have already crossed the gateway, so they are added
		// even when live authority refuses: a deleted Tenant or Node can be
		// restored the same day, and its scope's totals count again. With no
		// live settings there is no budget to compare, and the refusal is the
		// decision returned. A scope whose state is gone, such as one on a
		// purged Node, keeps them only in the request record.
		let (current, refused) = match self.live(&settings.id).await {
			Ok(current) => (Some(current), None),
			Err(error) if DebitRefusal::of(&error) == Some(DebitRefusal::Forbidden) => {
				(None, Some(error))
			}
			Err(error) => return Err(error.into()),
		};
		let id = current.as_ref().map_or(&settings.id, |current| &current.id);
		let target = i64::try_from(bytes)
			.map_err(|_| Error::Internal("the traffic counter is out of range".into()))?;
		let now = Utc::now();
		let (traffic, posted, exhausted) = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					let mut traffic = None;
					let bytes = if let Some(request) = request {
						accounting::hold_run(tx, &id.tenant, settings.run_id).await?;
						use reinhardt::query::ExprTrait as _;
						let mut req_query = reinhardt::query::Query::select();
						req_query
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(reinhardt::query::Alias::new(RequestRecord::table_name()))
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(request)),
							)
							.and_where(
								reinhardt::query::Expr::col("tenant")
									.eq(reinhardt::query::Expr::value(id.tenant.clone())),
							);
						let mut row = crate::database::lock_order::query_optional(
							tx.as_mut(),
							crate::database::lock_order::LockResource::EgressRequests,
							vec![crate::database::lock_order::LockKey::Uuid(request)],
							crate::database::lock_order::LockMode::Update,
							None,
							req_query,
							None,
						)
						.await?
						.map(|row| {
							serde_json::from_value::<RequestRecord>(
								reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner())
									.data,
							)
						})
						.transpose()?
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
						if Some(row.run_id) != settings.run_id {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let charged = match direction {
							Direction::Sent => &mut row.scope_charged_sent,
							Direction::Received => &mut row.scope_charged_received,
						};
						let previous = *charged;
						let bytes = target.saturating_sub(previous).max(0);
						traffic = Some(Traffic {
							prices: self.prices,
							direction,
							previous,
							cumulative: target,
							day,
						});
						if bytes > 0 {
							*charged = target;
							RequestRecord::objects()
								.save_with_executor(&mut **tx, &row)
								.await
								.map_err(reinhardt::core::exception::Error::from)?;
						}
						bytes
					} else {
						target
					};
					let _ = locked_state(tx, id, "debit").await?;
					let mut total = daily(tx, id, day, "").await?;
					let max = current
						.as_ref()
						.map_or(u64::MAX, |current| match direction {
							Direction::Sent => current.budget.sent_bytes,
							Direction::Received => current.budget.received_bytes,
						});
					let mut exhausted = charge_forwarded_row(&mut total, direction, bytes, max);
					let service_row = if let Some((name, limits)) = service {
						let mut row = daily(tx, id, day, name).await?;
						let max = match (&current, direction) {
							(None, _) => u64::MAX,
							(Some(_), Direction::Sent) => limits.sent_bytes,
							(Some(_), Direction::Received) => limits.received_bytes,
						};
						exhausted |= charge_forwarded_row(&mut row, direction, bytes, max);
						Some(row)
					} else {
						None
					};
					ScopeDaily::objects()
						.save_with_executor(&mut **tx, &total)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					if let Some(row) = service_row {
						ScopeDaily::objects()
							.save_with_executor(&mut **tx, &row)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
					}
					let mut posted = accounting::Posted::default();
					if let Some(traffic) = &traffic {
						posted = traffic.post(&self.store, tx, id, settings.run_id).await?;
					}
					Ok((traffic, posted, exhausted))
				})
				.await
			}),
		)
		.await?;

		if let Some(traffic) = &traffic {
			traffic.observe(settings.run_id, now);
		}
		if posted.paused
			&& let Some(run) = settings.run_id
		{
			self.store
				.run_control_committed(run, aidash_domain::entities::RunControl::Paused);
		}
		if let Some(refused) = refused {
			return Err(refused.into());
		}
		if exhausted || posted.stop {
			return Err(Error::Conflict("egress_budget_exhausted".into()));
		}
		Ok(())
	}
	async fn refund_usage(
		&self,
		id: &ScopeId,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
		service: Option<&str>,
	) -> Result<()> {
		let bytes = i64::try_from(bytes)
			.map_err(|_| Error::Internal("the refunded byte count is out of range".into()))?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					let _ = locked_state(tx, id, "refund").await?;
					for name in [Some(""), service].into_iter().flatten() {
						let mut row = daily(tx, id, day, name).await?;
						let counter = match direction {
							Direction::Sent => &mut row.sent_bytes,
							Direction::Received => &mut row.received_bytes,
						};
						*counter = counter.checked_sub(bytes).filter(|v| *v >= 0).ok_or(
							Error::Internal("a refund is larger than the recorded usage".into()),
						)?;
						ScopeDaily::objects()
							.save_with_executor(&mut **tx, &row)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
					}
					Ok(())
				})
				.await
			},
		))
		.await
	}
}

/// Runs `work` in a Tenant transaction for Scratch Space egress, recording how
/// long opening it took: the wait for a pooled connection, `BEGIN` and the
/// scope statement (#909).
pub(super) async fn scoped_timed<T>(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	tenant: &str,
	work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T>,
) -> Result<T> {
	let scope = TenancyScope::tenant(tenant)?;
	let elapsed = Elapsed(
		metrics::histogram!("aidash_egress_store_begin_seconds"),
		std::time::Instant::now(),
	);
	pool.scoped_with(outside, &scope, async move |tx| {
		drop(elapsed);
		work(tx).await
	})
	.await
}

/// Records the time since it was made when it is dropped, so that a wait the
/// gateway gives up on is measured too: those are the slow ones (#909).
struct Elapsed(metrics::Histogram, std::time::Instant);
impl Drop for Elapsed {
	fn drop(&mut self) {
		self.0.record(self.1.elapsed().as_secs_f64());
	}
}

/// Locks the Scratch Space's state row, which every debit and refund of that
/// Space waits on in turn; `operation` labels how long it waited (#909).
async fn locked_state(
	tx: &mut Transaction,
	id: &ScopeId,
	operation: &'static str,
) -> Result<ScopeState> {
	let _elapsed = Elapsed(
		metrics::histogram!("aidash_egress_budget_lock_seconds", "operation" => operation),
		std::time::Instant::now(),
	);
	locked_state_now(tx, id).await
}
async fn locked_state_now(tx: &mut Transaction, id: &ScopeId) -> Result<ScopeState> {
	use reinhardt::query::ExprTrait as _;
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(ScopeState::table_name()))
		.and_where(
			reinhardt::query::Expr::col("scope_id")
				.eq(reinhardt::query::Expr::value(id.scratch_space)),
		)
		.and_where(
			reinhardt::query::Expr::col("tenant")
				.eq(reinhardt::query::Expr::value(id.tenant.clone())),
		)
		.and_where(
			reinhardt::query::Expr::col("node").eq(reinhardt::query::Expr::value(id.node.clone())),
		);
	crate::database::lock_order::query_optional(
		tx.as_mut(),
		crate::database::lock_order::LockResource::EgressScopeState,
		vec![crate::database::lock_order::LockKey::Uuid(id.scratch_space)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		None,
	)
	.await?
	.map(|row| {
		serde_json::from_value::<ScopeState>(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)
		.map_err(Error::from)
	})
	.transpose()?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}
async fn locked_connection(
	tx: &mut Transaction,
	settings: &ScopeSettings,
	connection: Uuid,
) -> Result<ScopeConnection> {
	use reinhardt::query::ExprTrait as _;
	let id = &settings.id;
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(ScopeConnection::table_name()))
		.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(connection)))
		.and_where(
			reinhardt::query::Expr::col("tenant")
				.eq(reinhardt::query::Expr::value(id.tenant.clone())),
		)
		.and_where(
			reinhardt::query::Expr::col("node").eq(reinhardt::query::Expr::value(id.node.clone())),
		)
		.and_where(
			reinhardt::query::Expr::col("scope_id")
				.eq(reinhardt::query::Expr::value(id.scratch_space)),
		);
	let row = crate::database::lock_order::query_optional(
		tx.as_mut(),
		crate::database::lock_order::LockResource::EgressScopeConnections,
		vec![crate::database::lock_order::LockKey::Uuid(connection)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		None,
	)
	.await?
	.map(|row| {
		serde_json::from_value::<ScopeConnection>(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)
	})
	.transpose()?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if row.run_id != settings.run_id {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(row)
}

/// The day's counter row, if one exists. Reads only, so that admission, which
/// does not take the state lock, never races another writer to create it.
async fn existing_daily(
	tx: &mut Transaction,
	id: &ScopeId,
	day: NaiveDate,
	service: &str,
) -> Result<Option<ScopeDaily>> {
	Ok(ScopeDaily::objects()
		.filter(ScopeDaily::field_scope_id().eq(id.scratch_space))
		.filter(ScopeDaily::field_tenant().eq(id.tenant.clone()))
		.filter(ScopeDaily::field_node().eq(id.node.clone()))
		.filter(ScopeDaily::field_day().eq(day.to_string()))
		.filter(ScopeDaily::field_service().eq(service.to_owned()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop())
}
fn empty_daily(id: &ScopeId, day: NaiveDate, service: &str) -> ScopeDaily {
	ScopeDaily::build()
		.id(Uuid::new_v4())
		.tenant(id.tenant.clone())
		.node(id.node.clone())
		.scope(id.scratch_space)
		.day(day.to_string())
		.service(service.to_owned())
		.sent_bytes(0)
		.received_bytes(0)
		.finish()
}
/// The day's counter row, created at zero when missing. Callers hold the
/// scope's state lock, which serializes the creation.
async fn daily(
	tx: &mut Transaction,
	id: &ScopeId,
	day: NaiveDate,
	service: &str,
) -> Result<ScopeDaily> {
	if let Some(row) = existing_daily(tx, id, day, service).await? {
		return Ok(row);
	}
	let row = empty_daily(id, day, service);
	ScopeDaily::objects()
		.insert_with_executor(&mut **tx, &row)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(row)
}
fn add(row: &mut ScopeDaily, direction: Direction, bytes: i64, max: u64) -> Result<()> {
	let max = max.min(i64::MAX as u64);
	let counter = match direction {
		Direction::Sent => &mut row.sent_bytes,
		Direction::Received => &mut row.received_bytes,
	};
	let next = counter
		.checked_add(bytes)
		.filter(|v| *v >= 0 && (*v as u64) <= max)
		.ok_or_else(|| Error::Conflict("egress_budget_exhausted".into()))?;
	*counter = next;
	Ok(())
}
fn charge_forwarded_row(row: &mut ScopeDaily, direction: Direction, bytes: i64, max: u64) -> bool {
	let counter = match direction {
		Direction::Sent => &mut row.sent_bytes,
		Direction::Received => &mut row.received_bytes,
	};
	*counter = counter.saturating_add(bytes);
	(*counter as u64) >= max.min(i64::MAX as u64)
}
// PostgreSQL counters are signed; reaching their maximum must fail closed even
// if a future authority supplies a larger unsigned budget.
fn budget_available(row: &ScopeDaily, sent: u64, received: u64) -> Result<()> {
	if row.sent_bytes as u64 >= sent.min(i64::MAX as u64)
		|| row.received_bytes as u64 >= received.min(i64::MAX as u64)
	{
		return Err(Error::Conflict("egress_budget_exhausted".into()));
	}
	Ok(())
}
/// Refuses with `egress_budget_exhausted` once the scope's daily allowance, or
/// `service`'s own daily share, is spent. External service admission runs it
/// in the transaction that writes the request record.
pub(super) async fn check_budget(
	tx: &mut Transaction,
	settings: &ScopeSettings,
	service: Option<(&str, aidash_domain::egress::Limits)>,
) -> Result<()> {
	// Admission takes no state lock (#845), so it reads the counters without
	// creating them: a missing row is a day with nothing charged yet.
	let day = Utc::now().date_naive();
	if settings.budget.sent_bytes != u64::MAX || settings.budget.received_bytes != u64::MAX {
		let total = existing_daily(tx, &settings.id, day, "")
			.await?
			.unwrap_or_else(|| empty_daily(&settings.id, day, ""));
		budget_available(
			&total,
			settings.budget.sent_bytes,
			settings.budget.received_bytes,
		)?;
	}
	if let Some((name, limits)) = service {
		let row = existing_daily(tx, &settings.id, day, name)
			.await?
			.unwrap_or_else(|| empty_daily(&settings.id, day, name));
		budget_available(&row, limits.sent_bytes, limits.received_bytes)?;
	}
	Ok(())
}
fn application_error(error: Error) -> aidash_application::Error {
	match error {
		Error::Conflict(code) if code == "egress_budget_exhausted" => {
			aidash_application::Error::Refused(code)
		}
		other => other.into(),
	}
}

/// [`DurableScopes`] on the task that calls it. Only `own_task` uses it.
struct CallerTask(DurableScopes);

impl std::ops::Deref for CallerTask {
	type Target = DurableScopes;

	fn deref(&self) -> &DurableScopes {
		&self.0
	}
}

#[async_trait]
impl EgressScopes for CallerTask {
	async fn resolve(&self, credential: &str) -> aidash_application::Result<ScopeSettings> {
		let scope = self.authority.authenticate(credential).await?;
		self.initialize(&scope.id)
			.await
			.map_err(application_error)?;
		let mut current = self.live(&scope.id).await?;
		current.run_id = scope.run_id;
		// The Space's own settings carry no Run; the Home's hosts and the credential's
		// all-hosts choice (the Agent Browser's, ADR 0163) come from the credential.
		current.allowed_hosts.home_ceiling = scope.allowed_hosts.home_ceiling;
		current.services = scope.services;
		if authority::decides_hosts(credential) {
			current.allowed_hosts.allow_all = scope.allowed_hosts.allow_all;
			current.allowed_hosts.hosts = scope.allowed_hosts.hosts;
		}
		Ok(current)
	}
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		method: &str,
		path: &str,
		digest: &str,
	) -> aidash_application::Result<ExternalAdmission> {
		let settings = self.resolve(credential).await?;
		let settings = self.check_active(&settings, credential).await?;
		if !settings.permits_service(service) {
			return Ok(ExternalAdmission::Refused(ServiceRefusal {
				code: aidash_domain::egress::SERVICE_NOT_DECLARED,
				available: vec![],
			}));
		}
		let mut admission = match self
			.authority
			.admit_external(&settings, service, method, path, digest)
			.await?
		{
			ExternalAdmission::Admitted(admission) => *admission,
			refused @ (ExternalAdmission::Refused(_) | ExternalAdmission::Reconnect { .. }) => {
				return Ok(refused);
			}
		};
		if admission.service != service {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		// The authority refuses a spent daily allowance or service share before
		// it writes the request record (#738), so no check here can leave that
		// record unfinished.
		let limits = admission.definition.limits;
		let request = admission.request;
		admission.meter = Arc::new(
			ScopedMeter::new(self.0.clone(), settings, service, limits, admission.meter)
				.with_request(request),
		);
		Ok(ExternalAdmission::Admitted(Box::new(admission)))
	}
	async fn admit_connection(&self, settings: &ScopeSettings) -> aidash_application::Result<()> {
		let current = self.live(&settings.id).await?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &current.id.tenant, async |tx| {
					// A revoked Run's credential opens no Host connection (ADR 0136).
					if let Some(run_id) = settings.run_id {
						let revoked = RunRevocation::objects()
							.filter(RunRevocation::field_tenant().eq(settings.id.tenant.clone()))
							.filter(RunRevocation::field_run_id().eq(run_id))
							.all_with_executor(&mut **tx)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						if !revoked.is_empty() {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						}
						if accounting::refused(tx, &settings.id, run_id).await? {
							return Err(Error::Conflict("egress_budget_exhausted".into()));
						}
					}
					check_budget(tx, &current, None).await
				})
				.await
			},
		))
		.await
		.map_err(application_error)
	}
	async fn check_active(
		&self,
		settings: &ScopeSettings,
		credential: &str,
	) -> aidash_application::Result<ScopeSettings> {
		let authenticated = self.authority.authenticate(credential).await?;
		if authenticated.id != settings.id || authenticated.run_id != settings.run_id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if let Some(run) = settings.run_id {
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					scoped_timed(outside, &self.store.pool, &settings.id.tenant, async |tx| {
						if accounting::refused(tx, &settings.id, run).await? {
							return Err(Error::Conflict("egress_budget_exhausted".into()));
						}
						Ok(())
					})
					.await
				},
			))
			.await
			.map_err(application_error)?;
		}
		let mut current = self.live(&settings.id).await?;
		current.run_id = authenticated.run_id;
		// Re-read on every check, so the 5 s tunnel monitor also ends a connection the Home's
		// hosts no longer name, as far as the admission has seen the change.
		current.allowed_hosts.home_ceiling = authenticated.allowed_hosts.home_ceiling;
		current.services = authenticated.services;
		if authority::decides_hosts(credential) {
			current.allowed_hosts.allow_all = authenticated.allowed_hosts.allow_all;
			current.allowed_hosts.hosts = authenticated.allowed_hosts.hosts;
		}
		Ok(current)
	}
	async fn debit(
		&self,
		settings: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	) -> aidash_application::Result<()> {
		let current = self.live(&settings.id).await?;
		let id = &current.id;
		let target = i64::try_from(cumulative)
			.map_err(|_| Error::Internal("the traffic counter is out of range".into()))?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					let mut row = locked_connection(tx, settings, connection).await?;
					let _ = locked_state(tx, id, "debit").await?;
					let charged = match direction {
						Direction::Sent => &mut row.charged_sent,
						Direction::Received => &mut row.charged_received,
					};
					if target <= *charged {
						return Ok(());
					}
					let bytes = target - *charged;
					*charged = target;
					let mut total = daily(tx, id, day, "").await?;
					let max = match direction {
						Direction::Sent => current.budget.sent_bytes,
						Direction::Received => current.budget.received_bytes,
					};
					add(&mut total, direction, bytes, max)?;
					ScopeDaily::objects()
						.save_with_executor(&mut **tx, &total)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					ScopeConnection::objects()
						.save_with_executor(&mut **tx, &row)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					Ok(())
				})
				.await
			},
		))
		.await
		.map_err(application_error)
	}
	async fn report_forwarded(
		&self,
		settings: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	) -> aidash_application::Result<()> {
		let id = &settings.id;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					accounting::hold_run(tx, &id.tenant, settings.run_id).await?;
					let mut row = locked_connection(tx, settings, connection).await?;
					let stored = match direction {
						Direction::Sent => &mut row.sent_bytes,
						Direction::Received => &mut row.received_bytes,
					};
					let actual = i64::try_from(cumulative).map_err(|_| {
						Error::Internal("the traffic counter is out of range".into())
					})?;
					let charged = match direction {
						Direction::Sent => row.charged_sent,
						Direction::Received => row.charged_received,
					};
					if actual > charged {
						return Err(Error::Internal(
							"more bytes were reported than were charged".into(),
						));
					}
					let traffic = Traffic {
						prices: self.prices,
						direction,
						previous: *stored,
						cumulative: actual,
						day,
					};
					let posted = traffic.post(&self.store, tx, id, row.run_id).await?;
					if actual > *stored {
						*stored = actual;
						ScopeConnection::objects()
							.save_with_executor(&mut **tx, &row)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
					}
					Ok((row, posted, traffic))
				})
				.await
			},
		))
		.await
		.map(|(row, posted, traffic)| {
			traffic.observe(row.run_id, Utc::now());
			if posted.paused
				&& let Some(run) = row.run_id
			{
				self.store
					.run_control_committed(run, aidash_domain::entities::RunControl::Paused);
			}
			if posted.stop {
				return Err(Error::Conflict("egress_budget_exhausted".into()));
			}
			Ok(())
		})
		.and_then(|inner| inner)
		.map_err(application_error)
	}

	async fn refund(
		&self,
		settings: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	) -> aidash_application::Result<()> {
		self.refund_usage(&settings.id, direction, bytes, day, None)
			.await
			.map_err(application_error)
	}

	async fn record(&self, record: ConnectionRecord) -> aidash_application::Result<()> {
		let result: Result<()> = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				let tenant = record.scope.tenant.clone();
				let (observed, sent, row, now, posted) =
					scoped_timed(outside, &self.store.pool, &tenant, async |tx| {
						use reinhardt::query::ExprTrait as _;
						if record.outcome != "unsettled" {
							accounting::hold_run(tx, &record.scope.tenant, record.run_id).await?;
						}
						let mut query = reinhardt::query::Query::select();
						query
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(reinhardt::query::Alias::new(ScopeConnection::table_name()))
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(record.id)),
							);
						let existing = crate::database::lock_order::query_optional(
							tx.as_mut(),
							crate::database::lock_order::LockResource::EgressScopeConnections,
							vec![crate::database::lock_order::LockKey::Uuid(record.id)],
							crate::database::lock_order::LockMode::Update,
							None,
							query,
							None,
						)
						.await?
						.map(|row| {
							serde_json::from_value::<ScopeConnection>(
								reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner())
									.data,
							)
						})
						.transpose()?;
						if existing.as_ref().is_some_and(|row| {
							row.tenant != record.scope.tenant
								|| row.node != record.scope.node
								|| row.scope_id != record.scope.scratch_space
								|| row.run_id != record.run_id
						}) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let now = Utc::now();
						let totals = [
							(
								Direction::Sent,
								record.sent_bytes,
								existing.as_ref().map_or(0, |row| row.sent_bytes),
							),
							(
								Direction::Received,
								record.received_bytes,
								existing.as_ref().map_or(0, |row| row.received_bytes),
							),
						]
						.map(|(direction, bytes, previous)| -> Result<Traffic> {
							Ok(Traffic {
								prices: self.prices,
								direction,
								previous,
								cumulative: i64::try_from(bytes)
									.map_err(|_| {
										Error::Internal(
											"the traffic counter is out of range".into(),
										)
									})?
									.max(previous),
								day: now.date_naive(),
							})
						});
						let [sent, received] = totals;
						let (sent, received) = (sent?, received?);
						let mut posted = accounting::Posted::default();
						let observed = existing
							.as_ref()
							.is_some_and(|row| row.outcome == "unsettled")
							&& record.outcome != "unsettled";
						if observed {
							posted |= sent
								.post(&self.store, tx, &record.scope, record.run_id)
								.await?;
							// If both totals were reported, sent already checked this
							// Run and scope. A closing connection ignores the stop flag.
							if sent.cumulative > sent.previous
								|| received.cumulative > received.previous
							{
								posted |= received
									.post(&self.store, tx, &record.scope, record.run_id)
									.await?;
							}
						}

						let row = ScopeConnection::build()
							.id(record.id)
							.charged_sent(existing.as_ref().map_or(0, |row| row.charged_sent))
							.charged_received(
								existing.as_ref().map_or(0, |row| row.charged_received),
							)
							.tenant(record.scope.tenant)
							.node(record.scope.node)
							.scope(record.scope.scratch_space)
							.run_id(record.run_id)
							.admission_ms(
								record
									.admission_ms
									.map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
							)
							.settle_ms(
								record
									.settle_ms
									.map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
							)
							.host(record.host)
							.port(i32::from(record.port))
							.sent_bytes(sent.cumulative)
							.received_bytes(received.cumulative)
							.duration_ms(i64::try_from(record.duration_ms).map_err(|_| {
								Error::Internal("the connection duration is out of range".into())
							})?)
							.outcome(record.outcome)
							.error(record.error)
							.wait_ms(record.wait_ms.map(i64::try_from).transpose().map_err(
								|_| Error::Internal("the connection wait is out of range".into()),
							)?)
							.created_at(
								existing
									.as_ref()
									.map_or_else(Utc::now, |row| row.created_at),
							)
							.finish();
						if existing.is_some() {
							ScopeConnection::objects()
								.save_with_executor(&mut **tx, &row)
								.await
								.map_err(reinhardt::core::exception::Error::from)?;
						} else {
							ScopeConnection::objects()
								.insert_with_executor(&mut **tx, &row)
								.await
								.map_err(reinhardt::core::exception::Error::from)?;
						}
						Ok((observed, sent, row, now, posted))
					})
					.await?;

				if observed {
					sent.observe(row.run_id, now);
					accounting::observe_transfer(outside, &self.store.pool, &row, now).await;
				}
				if posted.paused
					&& let Some(run) = row.run_id
				{
					self.store
						.run_control_committed(run, aidash_domain::entities::RunControl::Paused);
				}
				Ok(())
			}),
		)
		.await;
		result.map_err(application_error)
	}
	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> aidash_application::Result<()> {
		let mut by_tenant = std::collections::BTreeMap::<String, Vec<RefusalTally>>::new();
		for tally in tallies {
			by_tenant
				.entry(tally.scope.tenant.clone())
				.or_default()
				.push(tally);
		}
		// Each Tenant is written on its own, so that one Tenant's failure (such
		// as a scope whose Node was purged meanwhile) loses only its own counts.
		let mut failed = None;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				for (tenant, tallies) in by_tenant {
					let result = scoped_timed(outside, &self.store.pool, &tenant, async |tx| {
						for tally in tallies {
							let row = ScopeRefusal::build()
								.id(Uuid::new_v4())
								.tenant(tally.scope.tenant)
								.node(tally.scope.node)
								.scope(tally.scope.scratch_space)
								.minute(tally.minute)
								.host(tally.host)
								.reason(tally.reason)
								.count(i64::try_from(tally.count).unwrap_or(i64::MAX))
								.finish();
							ScopeRefusal::objects()
								.insert_with_executor(&mut **tx, &row)
								.await
								.map_err(reinhardt::core::exception::Error::from)?;
						}
						Ok(())
					})
					.await;
					if let Err(error) = result {
						failed.get_or_insert(application_error(error));
						if !outside.is_usable() {
							break;
						}
					}
				}
			},
		))
		.await;
		failed.map_or(Ok(()), Err)
	}
	async fn notify_many_hosts(
		&self,
		id: &ScopeId,
		hosts: usize,
	) -> aidash_application::Result<()> {
		tracing::warn!(tenant = %id.tenant, node = %id.node, scope = %id.scratch_space, hosts, "an Egress scope that may reach any host reached many hosts in a minute");
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scoped_timed(outside, &self.store.pool, &id.tenant, async |tx| {
					let event = ScopeEvent::build()
						.id(Uuid::new_v4())
						.tenant(id.tenant.clone())
						.node(id.node.clone())
						.scope(id.scratch_space)
						.kind("many_hosts".to_owned())
						.created_at(Utc::now())
						.delivered_at(None)
						.finish();
					ScopeEvent::objects()
						.insert_with_executor(&mut **tx, &event)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					Ok(())
				})
				.await
			},
		))
		.await
		.map_err(application_error)
	}
	async fn admit_external_agent_gateway(
		&self,
		operation_id: Uuid,
		token: &str,
		method: &str,
		path: &str,
	) -> aidash_application::Result<ExternalAgentGatewayAdmission> {
		super::egress::admit_external_agent_gateway(&self.store, operation_id, token, method, path)
			.await
	}
	async fn external_agent_gateway_active(
		&self,
		operation_id: Uuid,
		tenant: &str,
	) -> aidash_application::Result<()> {
		super::egress::external_agent_gateway_active(&self.store, operation_id, tenant).await
	}
	async fn admit_app_api(
		&self,
		credential: &str,
		method: &str,
		path: &str,
	) -> aidash_application::Result<aidash_application::egress::AppApiAdmission> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				super::tools::script::admit_app_api(
					outside,
					&self.store,
					&self.app_api_signing_key,
					credential,
					method,
					path,
				)
				.await
			},
		))
		.await
		.map_err(application_error)
	}
	async fn app_api_active(&self, credential: &str) -> aidash_application::Result<()> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				super::tools::script::app_api_active(
					outside,
					&self.store,
					&self.app_api_signing_key,
					credential,
				)
				.await
			},
		))
		.await
		.map_err(application_error)
	}
}
/// What one side of a debit has taken ahead of a charge both sides have
/// acknowledged.
#[derive(Default)]
struct Taken {
	/// Bytes this side committed on an earlier attempt of the charge.
	bytes: u64,
	/// The decision it answered them with, which a later attempt still owes the
	/// caller.
	stop: Option<aidash_application::Error>,
}

/// Both sides of one direction's debit.
#[derive(Default)]
struct Ahead {
	scope: Taken,
	audit: Taken,
}

/// Charges the daily scope budget, then the request's own meter. The gateway
/// charges the whole amount again after any error that is not a decision, so
/// each side remembers what it has already committed and takes only the rest.
struct ScopedMeter {
	durable: DurableScopes,
	settings: ScopeSettings,
	service: String,
	limits: Option<aidash_domain::egress::Limits>,
	inner: Arc<dyn Meter>,
	request: Option<Uuid>,
	sent: tokio::sync::Mutex<Ahead>,
	received: tokio::sync::Mutex<Ahead>,
}
impl ScopedMeter {
	fn new(
		durable: DurableScopes,
		settings: ScopeSettings,
		service: &str,
		limits: Option<aidash_domain::egress::Limits>,
		inner: Arc<dyn Meter>,
	) -> Self {
		Self {
			durable,
			settings,
			service: service.to_owned(),
			limits,
			inner,
			request: None,
			sent: Default::default(),
			received: Default::default(),
		}
	}
	fn with_request(mut self, request: Uuid) -> Self {
		self.request = Some(request);
		self
	}
	async fn charge_scope(
		&self,
		direction: Direction,
		bytes: u64,
		request: Option<Uuid>,
	) -> aidash_application::Result<()> {
		let durable = self.durable.clone();
		let settings = self.settings.clone();
		let service = self.limits.map(|limits| (self.service.clone(), limits));
		own_task::on_own_task(async move {
			durable
				.charge(
					&settings,
					direction,
					bytes,
					Utc::now().date_naive(),
					service
						.as_ref()
						.map(|(service, limits)| (service.as_str(), *limits)),
					request,
				)
				.await
				.map_err(application_error)
		})
		.await
	}
}
/// A request and its response are metered on one task, so each side of a debit
/// runs on its own (see `own_task`).
#[async_trait]
impl Meter for ScopedMeter {
	async fn check_active(&self) -> aidash_application::Result<()> {
		let inner = self.inner.clone();
		own_task::on_own_task(async move { inner.check_active().await }).await
	}
	async fn charge(&self, direction: Direction, bytes: usize) -> aidash_application::Result<()> {
		let bytes = bytes as u64;
		// Held to the end, so that charges in one direction never read each
		// other's partial progress. A caller that gives up drops it.
		let mut ahead = match direction {
			Direction::Sent => &self.sent,
			Direction::Received => &self.received,
		}
		.lock()
		.await;
		// What a side still owes. An empty charge still asks both sides: it is
		// how a stream rechecks.
		let still_owed = |taken: &Taken| {
			if bytes == 0 || taken.bytes < bytes {
				Some(bytes - taken.bytes.min(bytes))
			} else {
				None
			}
		};
		let mut unavailable = None;
		// Each side's progress is recorded as soon as it answers, before the
		// other is asked, so that a caller whose timeout cancels this call
		// between the two still charges each side once.
		if let Some(owed) = still_owed(&ahead.scope) {
			match self.charge_scope(direction, owed, None).await {
				Ok(()) => ahead.scope.bytes += owed,
				Err(error) if DebitRefusal::of(&error).is_some() => {
					ahead.scope.bytes += owed;
					ahead.scope.stop = Some(error);
				}
				Err(error) => unavailable = Some(error),
			}
		}
		if let Some(owed) = still_owed(&ahead.audit) {
			let inner = self.inner.clone();
			let charged =
				own_task::on_own_task(async move { inner.charge(direction, owed as usize).await });
			match charged.await {
				Ok(()) => ahead.audit.bytes += owed,
				Err(error) if DebitRefusal::of(&error).is_some() => {
					ahead.audit.bytes += owed;
					ahead.audit.stop = Some(error);
				}
				Err(error) => unavailable = unavailable.or(Some(error)),
			}
		}
		if let Some(error) = unavailable {
			return Err(error);
		}
		// Both sides have answered, so the caller's charge is acknowledged.
		ahead.scope.bytes = ahead.scope.bytes.saturating_sub(bytes);
		ahead.audit.bytes = ahead.audit.bytes.saturating_sub(bytes);
		match ahead.scope.stop.take().or(ahead.audit.stop.take()) {
			Some(stop) => Err(stop),
			None => Ok(()),
		}
	}
	async fn charge_cumulative(
		&self,
		direction: Direction,
		pending: usize,
		cumulative: u64,
	) -> aidash_application::Result<()> {
		let scope = self.charge_scope(direction, cumulative, self.request).await;
		// Always settle both sides, even when the Space vanished. A retry
		// presents the same target to both durable checkpoints.
		let inner = self.inner.clone();
		let audit = own_task::on_own_task(async move {
			inner
				.charge_cumulative(direction, pending, cumulative)
				.await
		})
		.await;
		if scope
			.as_ref()
			.is_err_and(|error| DebitRefusal::of(error).is_none())
		{
			return scope;
		}
		if audit
			.as_ref()
			.is_err_and(|error| DebitRefusal::of(error).is_none())
		{
			return audit;
		}
		scope.and(audit)
	}

	async fn finish(
		&self,
		status: u16,
		times: RequestTimes,
		error: Option<&str>,
	) -> aidash_application::Result<()> {
		let (inner, error) = (self.inner.clone(), error.map(str::to_owned));
		own_task::on_own_task(async move { inner.finish(status, times, error.as_deref()).await })
			.await
	}
}

#[cfg(test)]
mod tests;
