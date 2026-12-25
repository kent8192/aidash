//! What the end of a Thread asks of the Duties its document holds (#1659, ADR
//! 0264): a Duty Seat ends with its open work, and a standing Duty that asked
//! for it gets the team's result as an event.
use super::duty_events;
use crate::apps::workspaces::models::duty_seats::DutySeat;
use crate::apps::workspaces::repositories::{
	duties as duty_repository, duty_events as event_repository, duty_scripts,
	duty_seats as repository, goals,
};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	RunControlAction,
	duties::{Duty, Halt, TickStatus},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use uuid::Uuid;

/// Seats settled per scheduler pass; the rest wait for the next.
const BATCH: usize = 100;

/// Settles what ended since the last pass. A seat that fails, or whose work is
/// still stopping, stays due. Paging past it tries each seat at most once per
/// pass, so a few of them cannot hold back the rest of the Deployment.
pub(super) async fn settle_all(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut settled = 0;
	let mut after = None;
	loop {
		let page = repository::due(&f.store.pool, after, BATCH as u64).await?;
		let last_page = page.len() < BATCH;
		for (tenant, seat, created_at) in page {
			after = Some((created_at, seat));
			match settle(outside, f, &tenant, seat, now).await {
				Ok(true) => settled += 1,
				Ok(false) => {}
				Err(error) => {
					tracing::warn!(%error, %seat, "a Duty of an ended Thread could not be settled");
					outside.continue_after(error)?;
				}
			}
			if settled >= BATCH {
				return Ok(());
			}
		}
		if last_page {
			return Ok(());
		}
	}
}

/// Whether nothing is left to do for the seat.

async fn settle(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let scope = TenancyScope::tenant(tenant)?;
	let working = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(seat) = repository::unsettled(&mut *tx, tenant, id).await? else {
				return Ok(Vec::new());
			};
			// The Duty's row comes before its seats and its events.
			let duty = duty_repository::load(&mut *tx, tenant, seat.duty_id, true).await?;
			if seat.standing {
				if repository::settle(&mut *tx, id, now).await?
					&& seat.ended_at.is_none()
					&& let Some(duty) = duty
				{
					send_result(&mut *tx, &seat, &duty, now).await?;
				}
				return Ok(Vec::new());
			}
			if let Some(duty) = duty {
				end(&mut *tx, &seat, duty, now).await?;
			}
			let working = repository::working(&mut *tx, tenant, seat.duty_id).await?;
			if working.is_empty() {
				repository::settle(&mut *tx, id, now).await?;
			}
			Ok(working)
		})
		.await?;
	// Each stop is its own transaction, as when a person stops a flow. The seat
	// stays due until none is left, so a stop that fails is tried again.
	let settled = working.is_empty();
	for run in working {
		f.store
			.control(&scope, run, RunControlAction::Cancel)
			.await?;
	}
	Ok(settled)
}

/// Ends a Duty Seat for good. It starts nothing from here on.
async fn end(
	tx: &mut dyn TransactionExecutor,
	seat: &DutySeat,
	mut duty: Duty,
	now: DateTime<Utc>,
) -> Result<()> {
	if Halt::ThreadEnded.replaces(duty.halt) {
		duty.stop(Halt::ThreadEnded, now);
		duty.updated_at = now;
		duty_repository::save(&mut *tx, &seat.tenant, &duty).await?;
	}
	duty_scripts::cancel_open(tx, &seat.tenant, seat.duty_id).await
}

/// Tells a standing Duty what the team that names it reached. A Duty learns
/// about its own Task without this, so it never takes the result of one.
async fn send_result(
	tx: &mut dyn TransactionExecutor,
	seat: &DutySeat,
	duty: &Duty,
	now: DateTime<Utc>,
) -> Result<()> {
	if !seat.send_result {
		return Ok(());
	}
	let task = match goals::task(&mut *tx, seat.task_id, false).await {
		Ok(task) => task,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(error) => return Err(error),
	};
	let Some(status) = TickStatus::of_task(task.status) else {
		return Ok(());
	};
	let cause = event_repository::resolve_cause(&mut *tx, &seat.tenant, seat.root_task_id).await?;
	if cause.cause_duty_id == Some(seat.duty_id) {
		return Ok(());
	}
	duty_events::enqueue_thread_result(tx, &seat.tenant, duty, &task, status, &cause, now).await
}
