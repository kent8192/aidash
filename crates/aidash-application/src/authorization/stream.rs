//! Current idle authority, bounded replay and per-frame authorization share policy rules.
use super::projection::{EVENT_SCAN_LIMIT, EventRead};
use crate::{
	Error, Result,
	authorization::Snapshot,
	ports::authorization::{
		stream::{StreamAuthorityStore, StreamSession},
		visibility::RunVerdicts,
	},
};
use aidash_domain::{
	Event,
	identity::authority::{DashboardStatusFailure, dashboard_status, enabled},
	policy::{Evaluation, Resource},
	unconfirmed::{Kind, Tally},
};
use serde_json::json;
use uuid::Uuid;
pub async fn authority(scope: &dyn StreamAuthorityStore, thread: Option<Uuid>) -> Result<()> {
	let current = scope.current(thread).await?.ok_or(Error::Unauthorized)?;
	if current.mapping_id.is_some() {
		if current.mapping_enabled != Some(true) {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		dashboard_status(
			current
				.issuer
				.map(|issuer| (issuer, current.last_valid_at, current.disabled_at)),
			scope.now(),
			|issuer| scope.reports_status(issuer),
		)
		.map_err(|reason| match reason {
			DashboardStatusFailure::Forbidden => {
				Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
			}
			DashboardStatusFailure::Unavailable => Error::IdentityStatusUnavailable,
		})?;
	}
	let snapshot = Snapshot {
		revision: current.revision,
		bundle: serde_json::from_value(current.document)?,
	};
	if !enabled(&snapshot.bundle, scope.subject()) {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	if let Some(id) = thread {
		let owner = crate::ports::authorization::threads::ThreadOwner {
			owner: current.owner_subject.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?,
			duty_id: current.duty_id,
			conducted: current.conducted,
		};
		let environment = json!({"node_id":scope.node_id(),"transport":"api"});
		for action in ["thread.read", "thread.events"] {
			let input = Evaluation {
				subject: scope.subject().into(),
				action: action.into(),
				resource: Resource {
					tenant: scope.tenant().into(),
					kind: "thread".into(),
					id: id.to_string(),
					attributes: super::threads::attributes(id, &owner),
				},
				environment: environment.clone(),
			};
			let decision = snapshot.bundle.evaluate(&input);
			let member_only = owner.conducted && owner.owner != scope.subject();
			if decision.allowed && !member_only {
				continue;
			}
			// A stream is a person's view, so a Node administrator reads the
			// Thread's events as a read of the Thread would (#1008, ADR 0140).
			let node = current.node.as_ref().ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
			let mut check = super::threads::node_administer(
				scope.subject().into(),
				node.clone(),
				environment.clone(),
			);
			if current.conducted {
				check.action = "node.use".into();
			}
			let administers = (decision.allowed
				|| super::threads::node_administrator_reads(action, &decision, true))
				&& snapshot.bundle.evaluate(&check).allowed;
			if !administers {
				return Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
		}
	}
	Ok(())
}
pub async fn stream_page<F>(
	scope: &mut dyn StreamSession,
	after: i64,
	thread: Option<Uuid>,
	on_query: F,
) -> Result<(Vec<Event>, i64, bool)>
where
	F: FnOnce(),
{
	let visible = scope.event_threads(thread).await?;
	if thread.is_some() && visible.is_empty() {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	on_query();
	let batch = scope.stream_rows(after, thread, &visible).await?;
	let more = batch.len() == 100;
	let scanned = batch.last().map_or(after, |event| event.sequence);
	let mut events = vec![];
	let mut runs = RunVerdicts::default();
	for event in batch {
		if scope.event_visible(&event, &mut runs).await? {
			events.push(event);
		}
	}
	Ok((events, scanned, more))
}
pub async fn read_events(
	scope: &mut dyn StreamSession,
	after: i64,
	thread: Option<Uuid>,
	limit: i64,
) -> Result<EventRead> {
	let visible = if let Some(id) = thread {
		scope.require_thread(id, "thread.read").await?;
		scope.require_thread(id, "thread.events").await?;
		vec![id]
	} else {
		let mut visible = vec![];
		for id in scope.visible("thread.read").await? {
			if scope.allowed(id, "thread.events").await? {
				visible.push(id);
			}
		}
		visible
	};
	let limit = limit.clamp(1, 1000) as usize;
	let mut cursor = after.max(0);
	let mut partial = false;
	let mut result = vec![];
	let mut unconfirmed = Tally::new();
	let mut scanned = 0;
	let mut runs = RunVerdicts::default();
	while scanned < EVENT_SCAN_LIMIT {
		let page_size = (EVENT_SCAN_LIMIT - scanned).min(500);
		let batch = scope.read_rows(cursor, thread, &visible, page_size).await?;
		let exhausted = batch.len() < page_size;
		scanned += batch.len();
		let mut batch = batch.into_iter().peekable();
		while let Some(event) = batch.next() {
			cursor = event.sequence;
			scope.begin_row();
			let visible = scope.event_visible(&event, &mut runs).await?;
			let silence = scope.take_row_silence();
			if unconfirmed.settle_in(silence, Kind::Event, event.thread_id, visible) {
				result.push(event);
			}
			if result.len() == limit {
				partial = batch.peek().is_some();
				break;
			}
		}
		if exhausted {
			break;
		}
		if result.len() == limit || scanned == EVENT_SCAN_LIMIT {
			partial = partial
				|| !scope
					.read_rows(cursor, thread, &visible, 1)
					.await?
					.is_empty();
			break;
		}
	}
	Ok(EventRead {
		events: result,
		cursor,
		partial,
		unconfirmed,
	})
}

pub async fn can_emit(scope: &mut dyn StreamSession, event: &Event) -> Result<bool> {
	if event.thread_id.is_none()
		&& (event.kind.starts_with("provider_credential.")
			|| event.kind.starts_with("provider_credential_binding."))
	{
		return scope
			.event_visible(event, &mut RunVerdicts::default())
			.await;
	}
	let Some(id) = event.thread_id else {
		return Ok(false);
	};
	Ok(!scope.event_threads(Some(id)).await?.is_empty()
		&& scope
			.event_visible(event, &mut RunVerdicts::default())
			.await?)
}
#[cfg(test)]
mod tests;
