//! A Live preview's persistence, Runner dispatch and lifecycle stops (ADR 0070).
//!
//! Persist start and stop state independently of Runner dispatch.
use crate::{
	Error as NativeError, Result as NativeResult,
	apps::execution::capabilities::models::{
		CoreLivePreviews, CorePreviewLimits, LivePreviewState,
	},
	authorization::{access::Access, identity::SubjectIdentity},
	domain::Run,
	store::Store,
};
use aidash_application::preview::live::{self as application, RunFacts, Start, Started, Status};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::preview::live::{Lifecycle, Limits, LivePreview, State, StopReason};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use uuid::Uuid;

type Row = CoreLivePreviews;

pub(crate) fn domain(row: Row) -> NativeResult<LivePreview> {
	let port = u16::try_from(row.port).map_err(|_| NativeError::Invalid("invalid port".into()))?;
	Ok(LivePreview {
		id: row.id,
		tenant: row.tenant,
		run_id: row.run_id,
		port,
		lifecycle: Lifecycle::restore(
			row.state.into(),
			row.stop_reason
				.as_deref()
				.map(StopReason::parse)
				.transpose()?,
		)?,
		limits: Limits {
			idle_seconds: row.idle_seconds,
			absolute_seconds: row.absolute_seconds,
		},
		started_at: row.started_at,
		last_request_at: row.last_request_at,
		expires_at: row.expires_at,
		pod_host: row.pod_host,
		termination_confirmed: row.termination_confirmed,
		unconfirmed_since: row.unconfirmed_since,
	})
}

pub(crate) fn to_row(preview: &LivePreview) -> Row {
	Row::build()
		.id(preview.id)
		.tenant(preview.tenant.clone())
		.run(preview.run_id)
		.port(i32::from(preview.port))
		.state(LivePreviewState::from(preview.state()))
		.stop_reason(
			preview
				.stop_reason()
				.map(|reason| reason.as_str().to_owned()),
		)
		.idle_seconds(preview.limits.idle_seconds)
		.absolute_seconds(preview.limits.absolute_seconds)
		.started_at(preview.started_at)
		.last_request_at(preview.last_request_at)
		.expires_at(preview.expires_at)
		.pod_host(preview.pod_host.clone())
		.termination_confirmed(preview.termination_confirmed)
		.unconfirmed_since(preview.unconfirmed_since)
		.updated_at(Utc::now())
		.finish()
}

/// The application's authority, persistence and Runner boundary.
pub(crate) struct Scope<'a> {
	pub access: &'a mut Access,
	pub store: &'a Store,
	pub run: Run,
	pub domain: Option<String>,
}

impl Scope<'_> {
	async fn load(&mut self, id: Uuid) -> NativeResult<Option<LivePreview>> {
		load_locked(&mut **self.access.tx, id).await
	}
}

#[async_trait]
impl application::Scope for Scope<'_> {
	fn domain(&self) -> Option<&str> {
		self.domain.as_deref()
	}
	fn ceilings(&self) -> Limits {
		self.store.preview_limits.clone()
	}
	async fn tenant_limits(&mut self, tenant: &str) -> aidash_application::Result<Option<Limits>> {
		let row = CorePreviewLimits::objects()
			.filter(CorePreviewLimits::field_tenant().eq(tenant))
			.all_with_executor(&mut **self.access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(NativeError::from)?
			.pop();
		Ok(row.map(|row| Limits {
			idle_seconds: row.idle_seconds,
			absolute_seconds: row.absolute_seconds,
		}))
	}
	async fn run(&mut self) -> aidash_application::Result<RunFacts> {
		aidash_application::capabilities::sessions::for_run(
			&mut crate::bootstrap::session_scope(None, self.access),
			&self.run.metadata(),
		)
		.await
		.map_err(|error| {
			let message = error.to_string();
			let native = NativeError::from(error);
			if native.is_database() {
				native
			} else {
				NativeError::Internal(message)
			}
		})?;
		Ok(RunFacts {
			id: self.run.id,
			tenant: self.access.identity.tenant.clone(),
		})
	}
	async fn current(&mut self, run: Uuid) -> aidash_application::Result<Option<LivePreview>> {
		let rows = Row::objects()
			.filter(Row::field_run_id().eq(run))
			.all_with_executor(&mut **self.access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(NativeError::from)?;
		let row = rows.into_iter().max_by_key(|row| row.started_at);
		row.map(domain).transpose().map_err(Into::into)
	}
	async fn by_id(&mut self, id: Uuid) -> aidash_application::Result<Option<LivePreview>> {
		self.load(id).await.map_err(Into::into)
	}
	async fn insert(&mut self, preview: &LivePreview) -> aidash_application::Result<()> {
		Row::objects()
			.insert_with_executor(&mut **self.access.tx, &to_row(preview))
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(NativeError::from)?;
		Ok(())
	}
	async fn save(&mut self, preview: &LivePreview) -> aidash_application::Result<()> {
		Row::objects()
			.save_with_executor(&mut **self.access.tx, &to_row(preview))
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(NativeError::from)?;
		Ok(())
	}
	async fn unsettled(&mut self) -> aidash_application::Result<Vec<LivePreview>> {
		let mut query = reinhardt::query::Query::select();
		query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(Row::table_name()))
			.and_where(
				reinhardt::query::Expr::col("id").ne(reinhardt::query::Expr::value(Uuid::nil())),
			)
			.order_by(
				reinhardt::query::Alias::new("id"),
				reinhardt::query::Order::Asc,
			);
		let rows = crate::database::lock_order::queries::query_all_models::<Row>(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::CoreLivePreviews,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
			Some("id"),
		)
		.await?;
		rows.into_iter()
			.map(domain)
			.filter(|row| {
				row.as_ref().is_ok_and(|preview| {
					!preview.state().is_stopped() || preview.needs_termination()
				})
			})
			.collect::<NativeResult<Vec<_>>>()
			.map_err(Into::into)
	}
}

/// The start row, before the Runner is dispatched.
pub(crate) async fn prepare(
	store: &Store,
	access: &mut Access,
	run: &Run,
	domain: Option<String>,
	input: Start,
) -> NativeResult<LivePreview> {
	let mut scope = Scope {
		access,
		store,
		run: run.clone(),
		domain,
	};
	application::start(&mut scope, &input)
		.await
		.map_err(Into::into)
}

/// The outcome of attempting to start a Live preview.
pub(crate) enum Dispatch {
	NotDispatched,
	Failed,
	Serving {
		pod_host: String,
		started_at: DateTime<Utc>,
	},
}

/// Record the start outcome while accounting for uncertain dispatch.
pub(crate) async fn finish_start(
	store: &Store,
	access: &mut Access,
	run: &Run,
	domain: Option<String>,
	id: Uuid,
	dispatched: Dispatch,
) -> NativeResult<Started> {
	let mut scope = Scope {
		access,
		store,
		run: run.clone(),
		domain,
	};
	// Preserve a stop that committed while the Runner was starting.
	let mut current = load_locked(&mut **scope.access.tx, id)
		.await?
		.ok_or_else(|| NativeError::NotFound("live preview".into()))?;
	if current.state().is_stopped() {
		if current.termination_confirmed && !matches!(dispatched, Dispatch::NotDispatched) {
			// Dispatch may have reached the Runner after the earlier termination
			// proof. Re-arm the row for the sweep.
			current.late_dispatch();
			application::Scope::save(&mut scope, &current).await?;
		}
		return Ok(Started {
			status: Status::of(&current),
			startup_log: String::new(),
		});
	}
	match dispatched {
		Dispatch::Serving {
			pod_host,
			started_at,
		} => application::serving(&mut scope, current, pod_host, "", started_at)
			.await
			.map_err(Into::into),
		Dispatch::NotDispatched => {
			application::failed(&mut scope, current, StopReason::StartFailed, "")
				.await
				.map_err(Into::into)
		}
		Dispatch::Failed => {
			current.stopping(StopReason::StartFailed);
			application::Scope::save(&mut scope, &current).await?;
			Ok(Started {
				status: Status::of(&current),
				startup_log: String::new(),
			})
		}
	}
}

/// The Run's Live preview with staleness resolved.
pub(crate) async fn status(
	store: &Store,
	access: &mut Access,
	run: &Run,
	domain: Option<String>,
) -> NativeResult<Option<Status>> {
	let mut scope = Scope {
		access,
		store,
		run: run.clone(),
		domain,
	};
	application::status(&mut scope, run.id)
		.await
		.map_err(Into::into)
}

/// Lock the row of a Live preview for the rest of the caller's transaction.
pub(crate) async fn lock(access: &mut Access, id: Uuid) -> NativeResult<()> {
	load_locked(&mut **access.tx, id).await.map(drop)
}

/// Begin a stop in the caller's transaction.
pub(crate) async fn request_stop(
	store: &Store,
	access: &mut Access,
	run: &Run,
	domain: Option<String>,
	id: Uuid,
	reason: StopReason,
) -> NativeResult<LivePreview> {
	let mut scope = Scope {
		access,
		store,
		run: run.clone(),
		domain,
	};
	application::stop(&mut scope, id, reason)
		.await
		.map_err(Into::into)
}

/// Settle a stopped row and release its holds after the Pod proof.
pub(crate) async fn settle(
	store: &Store,
	access: &mut Access,
	run: &Run,
	domain: Option<String>,
	id: Uuid,
) -> NativeResult<Option<LivePreview>> {
	let mut scope = Scope {
		access,
		store,
		run: run.clone(),
		domain,
	};
	application::settled(&mut scope, id)
		.await
		.map_err(Into::into)
}

/// Ask the Runner to stop the Pod and wait for its termination proof.
pub(crate) async fn terminate(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	preview: &LivePreview,
) -> NativeResult<bool> {
	// A Live preview is a Background process of its Run in the Execution Pod (#745).
	super::operations::pods::stop_preview(outside, store, preview.id).await
}

/// Mark every unsettled Live preview of `run` as stopping inside the caller's
/// transaction. A cancellation hook calls this so no Pod outlives the Run.
pub(crate) async fn mark_stopped_for_run(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	reason: StopReason,
) -> NativeResult<()> {
	use reinhardt::query::{Alias, Expr};
	mark_stopped(
		tx,
		reason,
		Expr::col(Alias::new("run_id")).eq(Expr::value(run)),
	)
	.await
}

/// Mark every unsettled Live preview of `tenant` as stopping.
pub(crate) async fn mark_stopped_for_tenant(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	reason: StopReason,
) -> NativeResult<()> {
	use reinhardt::query::{Alias, Expr};
	mark_stopped(
		tx,
		reason,
		Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.to_owned())),
	)
	.await
}

/// Mark every unsettled Live preview matching `filter` as stopping. The
/// sweep then asks the Runner and settles each row only on its proof.
pub(crate) async fn mark_stopped(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	reason: StopReason,
	filter: reinhardt::query::SimpleExpr,
) -> NativeResult<()> {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	// Every eligible (non-stopped) row has the same transition. Keep
	// the predicate and write atomic for concurrent Run and Tenant stops.
	let (next, confirmed) = Lifecycle::request_stop(reason);
	let (sql, values) = Query::update()
		.table(Alias::new("core_live_previews"))
		.value_expr(Alias::new("state"), Expr::value(next.state().as_str()))
		.value_expr(
			Alias::new("stop_reason"),
			Expr::value(next.reason().map(|r| r.as_str())),
		)
		.value_expr(Alias::new("termination_confirmed"), Expr::value(confirmed))
		.value_expr(Alias::new("updated_at"), Expr::cust("CURRENT_TIMESTAMP"))
		.and_where(Expr::col(Alias::new("state")).ne(State::Stopped.as_str()))
		.and_where(filter)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await
		.map_err(NativeError::from)?;
	Ok(())
}

/// The Live previews a Read Recheck covers.
pub(crate) async fn serving(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> NativeResult<Vec<Uuid>> {
	let scope = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
	);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			#[derive(serde::Deserialize)]
			struct Candidate {
				id: Uuid,
				state: State,
			}

			let rows = Row::objects()
				.filter(
					Row::field_state().is_in([LivePreviewState::Running, LivePreviewState::Stale]),
				)
				.values(&["id", "state"])
				.rows_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)?;
			// Check running previews before legacy stale ones, as in the separate scans.
			let mut ids = Vec::with_capacity(rows.len());
			let mut stale = Vec::new();
			for row in rows {
				let Candidate { id, state } = serde_json::from_value(row.data)?;
				if state == State::Running {
					ids.push(id);
				} else {
					stale.push(id);
				}
			}
			ids.extend(stale);
			Ok(ids)
		})
		.await
}

async fn load_for_maintenance(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
) -> NativeResult<Option<LivePreview>> {
	let scope = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
	);
	let row = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			Ok(Row::objects()
				.filter(Row::field_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)?
				.pop())
		})
		.await?;
	row.map(domain).transpose()
}

async fn load_locked(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> NativeResult<Option<LivePreview>> {
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(Row::table_name()))
		.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(id)));
	let row = crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::CoreLivePreviews,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		None,
	)
	.await?
	.map(|row| {
		serde_json::from_value::<Row>(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)
		.map_err(NativeError::from)
	})
	.transpose()?;
	row.map(domain).transpose()
}

/// The Read Recheck of a serving Live preview, for everyone on its Run's chain
/// (ADR 0070, ADR 0116). A Run that has finished stays covered: its grant remains.
pub(crate) async fn read_recheck(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
) -> NativeResult<bool> {
	use aidash_application::ports::authorization::ExecutionGrantRepository as _;
	let Some(preview) = load_for_maintenance(outside, store, id).await? else {
		return Ok(true);
	};
	let grant = crate::bootstrap::execution_grants(store)
		.grant(outside, preview.run_id)
		.await?;
	let (identity, subjects, remote) = match grant {
		Some(grant) => (
			SubjectIdentity {
				http_session: None,
				credential_id: grant.credential_id,
				tenant: grant.tenant,
				subject: grant.root_subject,
			},
			Some(grant.subject_chain),
			false,
		),
		// A Remote Grant Run has an admission instead of a local grant. It names
		// the credential and the subject chain that hold the preview.
		None => {
			let scope = TenancyScope::tenant(&preview.tenant)?;
			let admission = store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					crate::apps::federation::peer::repositories::admissions::for_run(
						&mut **tx,
						preview.run_id,
					)
					.await
				})
				.await?;
			let Some(admission) = admission else {
				return Ok(false);
			};
			let subjects = admission.subject_chain;
			let Some(root) = subjects.first().cloned() else {
				return Ok(false);
			};
			let identity = SubjectIdentity {
				http_session: None,
				credential_id: admission.credential_id,
				tenant: admission.tenant,
				subject: root,
			};
			(identity, Some(subjects), true)
		}
	};
	Access::scoped_saved(outside, store, &identity, async |access| {
		if let Some(subjects) = subjects {
			access.subjects = subjects;
		}
		if remote {
			// Skip only the local Thread step (#904): the Run itself is still
			// checked, through its admission (expiry, Peer Mapping, the chain's
			// read policies), and then what it has read.
			let mut check = access.rechecking(preview.run_id);
			match crate::apps::execution::models::Run::read_in(
				check.tx.as_mut(),
				preview.run_id,
				None,
			)
			.await
			{
				Ok(Some(run)) => match check.run_visible(&run).await {
					// A list change acts like a withdrawal (ADR 0139): a preview the Run's lists
					// no longer let it start stops at this recheck.
					Ok(true) => {
						match super::operations::remote_tools::withdrawn(
							check.tx.as_mut(),
							run.id,
							"live_preview_start",
						)
						.await
						{
							Ok(false) => Ok(()),
							Ok(true) => Err(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::ReadRecheckFailed,
							)),
							Err(error) => Err(error),
						}
					}
					Ok(false) => Err(NativeError::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ReadRecheckFailed,
					)),
					Err(error) => Err(error),
				},
				Ok(None) => Err(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				)),
				Err(error) => Err(error),
			}
		} else {
			// A Subnode member's preview answers to the lists of the Run that created its Subnode.
			match access.recheck_run_reads(preview.run_id).await {
				Ok(run) => match super::operations::remote_tools::withdrawn(
					access.tx.as_mut(),
					run.id,
					"live_preview_start",
				)
				.await
				{
					Ok(false) => Ok(()),
					Ok(true) => Err(NativeError::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ReadRecheckFailed,
					)),
					Err(error) => Err(error),
				},
				Err(error) => Err(error),
			}
		}
	})
	.await
	.map(|()| true)
}

/// Withhold a serving Live preview's responses while its Read Recheck cannot
/// be confirmed, or serve again once it is (ADR 0129). Returns since when it
/// has been withheld, which survives a restart of the recheck loop.
pub(crate) async fn set_unconfirmed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
	unconfirmed: bool,
) -> NativeResult<Option<DateTime<Utc>>> {
	// Only the Tenant is taken from this unlocked read: it never changes.
	let Some(preview) = load_for_maintenance(outside, store, id).await? else {
		return Ok(None);
	};
	let scope = TenancyScope::tenant(&preview.tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// Decide on the locked row and write it in the same transaction, as the
			// gateway does, so a stop or a gateway update committed after the read
			// above is never written back over.
			let Some(mut preview) = load_locked(&mut **tx, id).await? else {
				return Ok(None);
			};
			if !matches!(preview.state(), State::Running | State::Stale) {
				return Ok(None);
			}
			if preview.unconfirmed_since.is_some() != unconfirmed {
				preview.unconfirmed_since = unconfirmed.then(Utc::now);
				Row::objects()
					.save_with_executor(&mut **tx, &to_row(&preview))
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(NativeError::from)?;
			}
			Ok(preview.unconfirmed_since)
		})
		.await
}

/// Stop a serving Live preview for a Read Recheck's reason. As in the sweep, the
/// row settles when the Runner proves the Pod is gone, here or on a later pass.
pub(crate) async fn stop_serving(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
	reason: StopReason,
) -> NativeResult<()> {
	let Some(tenant) = load_for_maintenance(outside, store, id)
		.await?
		.map(|preview| preview.tenant)
	else {
		return Ok(());
	};
	let scope = TenancyScope::tenant(&tenant)?;
	let Some(preview) = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// The gateway and other stops can commit after the maintenance lookup.
			// Decide from the locked row and save before releasing the lock.
			let Some(mut preview) = load_locked(&mut **tx, id).await? else {
				return Ok(None);
			};
			if !preview.running() {
				return Ok(None);
			}
			preview.stopping(reason);
			Row::objects()
				.save_with_executor(&mut **tx, &to_row(&preview))
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)?;
			Ok(Some(preview))
		})
		.await?
	else {
		return Ok(());
	};
	if terminate(outside, store, &preview).await.unwrap_or(false) {
		settle_row(outside, store, &tenant, preview.id).await?;
	}
	Ok(())
}

/// Stop previews at the idle, absolute and start limits.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> NativeResult<()> {
	let now = Utc::now();
	let maintenance = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
	);
	let rows = store
		.pool
		.scoped_with(outside, &maintenance, async |tx| {
			Row::objects()
				.filter(Row::field_id().ne(Uuid::nil()))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)
		})
		.await?;
	for stored in rows {
		let tenant = stored.tenant.clone();
		let id = stored.id;
		let candidate = match domain(stored) {
			Ok(preview) => preview,
			Err(error) => {
				tracing::warn!(%id,%error,"invalid Live preview left unsettled");
				continue;
			}
		};
		if candidate.timeout(now).is_none() {
			continue;
		}
		let scope = TenancyScope::tenant(&tenant)?;
		let Some(preview) = store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let Some(mut preview) = load_locked(&mut **tx, candidate.id).await? else {
					return Ok(None);
				};
				if !preview.tick(now) {
					return Ok(None);
				}
				Row::objects()
					.save_with_executor(&mut **tx, &to_row(&preview))
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(NativeError::from)?;
				Ok(Some(preview))
			})
			.await?
		else {
			continue;
		};
		if terminate(outside, store, &preview).await.unwrap_or(false) {
			settle_row(outside, store, &tenant, preview.id).await?;
		}
	}
	// Rows whose Pod proof arrived late, and stops a cancellation hook asked for.
	sweep_stopping(outside, store).await
}

async fn sweep_stopping(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> NativeResult<()> {
	let maintenance = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
	);
	let rows = store
		.pool
		.scoped_with(outside, &maintenance, async |tx| {
			Row::objects()
				.filter(Row::field_state().eq(LivePreviewState::Stopped))
				.filter(Row::field_termination_confirmed().eq(false))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)
		})
		.await?;
	for stored in rows {
		let tenant = stored.tenant.clone();
		let Ok(preview) = domain(stored) else {
			continue;
		};
		if !terminate(outside, store, &preview).await.unwrap_or(false) {
			continue;
		}
		settle_row(outside, store, &tenant, preview.id).await?;
	}
	Ok(())
}

async fn settle_row(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(mut preview) = load_locked(&mut **tx, id).await? else {
				return Ok(());
			};
			if !preview.needs_termination() {
				return Ok(());
			}
			preview.confirm_termination();
			Row::objects()
				.save_with_executor(&mut **tx, &to_row(&preview))
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(NativeError::from)?;
			Ok(())
		})
		.await
}

#[cfg(test)]
mod database_failure_tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};

	#[rstest::rstest]
	#[tokio::test]
	async fn live_preview_repository_preserves_real_pool_timeout(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let driver = sqlx::postgres::PgPoolOptions::new()
			.max_connections(8)
			.acquire_timeout(std::time::Duration::from_secs(2))
			.connect(&database.url)
			.await
			.unwrap();
		let store = Store::from_pool(
			driver.clone(),
			aidash_domain::nodes::DeploymentId::parse("aidash://preview-test").unwrap(),
		)
		.await
		.unwrap();
		let mut connections = Vec::new();
		for _ in 0..8 {
			connections.push(driver.acquire().await.unwrap());
		}
		assert!(matches!(
			driver.acquire().await.err(),
			Some(sqlx::Error::PoolTimedOut)
		));
		let error = crate::database::run_owner(crate::database::run_root(async |outside| {
			serving(outside, &store).await
		}))
		.await
		.unwrap_err();
		assert!(matches!(
			crate::apps::execution::repositories::worker::classify_failure(&error),
			aidash_application::recovery::ExecutionFailure::DatabaseUnavailable
		));
		let application = aidash_application::Error::from(error);
		assert!(matches!(
			application,
			aidash_application::Error::TemporaryDatabase(_)
		));
		let response = NativeError::from(application).http_response();
		assert_eq!(response.status.as_u16(), 503);
		assert_eq!(response.headers[http::header::RETRY_AFTER], "1");
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn live_preview_repository_preserves_orm_statement_timeout(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let options: sqlx::postgres::PgConnectOptions = database.url.parse().unwrap();
		let driver = sqlx::postgres::PgPoolOptions::new()
			.max_connections(8)
			.connect_with(options.options([("statement_timeout", "2s")]))
			.await
			.unwrap();
		let store = Store::from_pool(
			driver,
			aidash_domain::nodes::DeploymentId::parse("aidash://preview-test").unwrap(),
		)
		.await
		.unwrap();
		let owner = sqlx::PgPool::connect(&database.owner_url).await.unwrap();
		let mut lock = owner.begin().await.unwrap();
		sqlx::query("LOCK TABLE core_live_previews IN ACCESS EXCLUSIVE MODE")
			.execute(&mut *lock)
			.await
			.unwrap();
		let error = crate::database::run_owner(crate::database::run_root(async |outside| {
			serving(outside, &store).await
		}))
		.await
		.unwrap_err();
		assert!(error.has_database_code("57014"), "{error:?}");
		assert!(error.is_transient_database(), "{error:?}");
		assert!(matches!(
			aidash_application::Error::from(error),
			aidash_application::Error::TemporaryDatabase(_)
		));
		lock.rollback().await.unwrap();
	}
}
