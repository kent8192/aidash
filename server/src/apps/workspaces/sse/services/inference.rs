//! Run-scoped Inference Progress stream.
//!
//! Delivery reuses the event stream's connection control: a Visibility Epoch
//! per frame, the run-scoped event authority before every frame, backpressure,
//! the authority monitor and the HTTP connection slot. Progress rows are read
//! from their own table without the event journal's advisory lock.
use super::*;
use crate::apps::execution::repositories::inference::{ProgressRow, RunTarget, TEXT, TOOL_CALL};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::provider::progress::FLUSH_INTERVAL;
use serde_json::json;

/// Rows read per page; each row is at most 16 KiB of item data.
const PAGE: u64 = 100;
const CLOUD_EVENT_TYPE: &str = "aidash.inference.progress.v1";

pub(crate) struct RunStreamRequest {
	pub actor: Actor,
	pub browser: Option<BrowserOrigin>,
	pub headers: HeaderMap,
	pub run: Uuid,
	/// Last delivered `progress_seq`; `None` starts at the latest attempt.
	pub cursor: Option<i64>,
	pub lease: Option<crate::http::SseLeaseHandle>,
}

/// A stored progress row, or a range already removed by retention before it.
pub(crate) enum Delivery {
	Row(ProgressRow),
	Gap {
		attempt_id: Uuid,
		outcome: Option<String>,
		from: i64,
		to: i64,
	},
}

#[derive(Clone)]
struct RunContext {
	base: Context,
	run: Arc<RunTarget>,
	/// The scope of every read of the Run's progress.
	tenancy: Arc<TenancyScope>,
}

impl RunContext {
	/// The run-scoped event every frame is authorized as, using the same
	/// thread rule as the Run's own journal events.
	fn probe(&self) -> Event {
		let node = self.base.f.store.deployment.as_str();
		Event {
			sequence: 0,
			id: Uuid::nil(),
			node: aidash_domain::nodes::NodeName::parse(&self.run.node).ok(),
			thread_id: self.run.is_local(node).then_some(self.run.thread_id),
			kind: "inference.progress".into(),
			data: json!({
				"run_id": self.run.id,
				"task_id": self.run.task_id,
				"thread_id": self.run.thread_id,
			}),
			created_at: chrono::Utc::now(),
		}
	}

	async fn visible(&self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		self.base.scope.can_emit(outside, &self.probe()).await
	}

	/// The same decision when the stream is opened. A Node that did not answer
	/// is `503 node_unreachable`, which the Web retries; a refusal stays `false`
	/// and is answered `403` (#751).
	async fn visible_on_open(&self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		self.base
			.scope
			.can_emit_naming_silence(outside, &self.probe())
			.await
	}

	fn render(&self, delivery: &Delivery) -> Frame {
		match delivery {
			Delivery::Row(row) => {
				let event = match row.kind.as_str() {
					TEXT => "inference.delta",
					TOOL_CALL => "inference.tool_call",
					// `started` rows report a pending outcome.
					_ => "inference.outcome",
				};
				let envelope = json!({
					"specversion": "1.0",
					"id": format!("{}:{}", self.run.id, row.seq),
					"source": self.base.f.store.deployment,
					"type": CLOUD_EVENT_TYPE,
					"subject": self.run.id,
					"time": row.created_at,
					"datacontenttype": "application/json",
					"data": {
						"attempt_id": row.attempt_id,
						"seq": row.seq,
						"kind": row.kind,
						"item": row.item,
					},
				});
				Frame::default()
					.id(row.seq.to_string())
					.event(event)
					.data(envelope.to_string())
			}
			Delivery::Gap {
				attempt_id,
				outcome,
				from,
				to,
			} => Frame::default().event("gap").data(
				json!({"attempt_id": attempt_id, "outcome": outcome, "from": from, "to": to})
					.to_string(),
			),
		}
	}
}

#[async_trait::async_trait]
impl Watch<Delivery> for RunContext {
	fn service(&self) -> &Service {
		&self.base.service
	}
	fn drains(&self) -> Drains {
		Watch::<Event>::drains(&self.base)
	}
	async fn idle_authority(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.base.authority(outside, StreamCheck::Idle).await
	}
	async fn periodic_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> std::result::Result<(), Closed> {
		if !self
			.base
			.browser_authorized(
				outside,
				aidash_application::ports::accounts::Recheck::WithinT,
			)
			.await
		{
			return Err(Closed::Browser);
		}
		// Run-read and source revocation close an idle stream, not only the next frame.
		// A pending atomic transaction skips this tick; the next frame or tick
		// rechecks under a fresh Visibility Epoch.
		let mut visibility =
			match VisibilityEpoch::begin_for(outside, &self.base.f.store, "sse").await {
				Ok(visibility) => visibility,
				Err(Error::TransactionPending) => return Ok(()),
				Err(_) => return Err(Closed::Database),
			};
		let visible = self.visible(outside).await;
		// A commit during the check skips this tick (ADR 0153).
		if matches!(
			visibility.resume(outside, &self.base.f.store).await,
			Err(Error::StaleInference)
		) {
			return Ok(());
		}
		match visible {
			Ok(true) => Ok(()),
			_ => Err(Closed::Authority),
		}
	}
	async fn frame(
		&self,
		outside: &mut aidash_application::OutsideTx,
		delivery: &Delivery,
		control: &Control<Delivery>,
	) -> std::result::Result<Option<Frame>, Closed> {
		loop {
			self.base.service.gate_check();
			match VisibilityEpoch::begin_for(outside, &self.base.f.store, "sse").await {
				Ok(mut visibility) => {
					control.waiting_for_gate(&self.base.service, false);
					let outcome = async {
						if !self
							.base
							.browser_authorized(
								outside,
								aidash_application::ports::accounts::Recheck::WithinT,
							)
							.await
						{
							return Err(Closed::Browser);
						}
						if !self.visible(outside).await.map_err(|_| Closed::Authority)? {
							return Err(Closed::Authority);
						}
						Ok(())
					}
					.await;
					// A commit during the frame may have refused one of its checks:
					// decide again from fresh state instead of closing (ADR 0153).
					if matches!(
						visibility.resume(outside, &self.base.f.store).await,
						Err(Error::StaleInference)
					) {
						continue;
					}
					drop(visibility);
					outcome?;
					return Ok(Some(self.render(delivery)));
				}
				Err(Error::TransactionPending) => {
					control.waiting_for_gate(&self.base.service, true);
					tokio::time::sleep(AUTH_INTERVAL).await;
				}
				Err(_) => return Err(Closed::Database),
			}
		}
	}
}

/// Sequences are dense per Run, so a jump means retention removed the rows in
/// between; they belong to the attempt whose outcome row follows.
fn deliveries(mut cursor: i64, rows: Vec<ProgressRow>) -> (Vec<Delivery>, i64) {
	let mut items = Vec::with_capacity(rows.len());
	for row in rows {
		if row.seq > cursor + 1 {
			items.push(Delivery::Gap {
				attempt_id: row.attempt_id,
				outcome: row.outcome.clone(),
				from: cursor + 1,
				to: row.seq - 1,
			});
		}
		cursor = row.seq;
		items.push(Delivery::Row(row));
	}
	(items, cursor)
}

impl Service {
	pub(crate) async fn open_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: Federation,
		request: RunStreamRequest,
	) -> Result<EventStream<Delivery>> {
		let RunStreamRequest {
			actor,
			browser,
			headers,
			run,
			cursor,
			lease,
		} = request;
		// Subjects cannot distinguish a missing Run from one they may not read,
		// matching the subject run-detail read.
		// A subject reads within its own Tenant. Inference Progress is Tenant
		// content: an administrator reads none (#484).
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let tenancy = identity.tenancy()?;
		let target = match f.store.inference_run(outside, &tenancy, run).await {
			Err(Error::NotFound(_)) => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			target => target?,
		};
		// Register before validation and the initial read; marker events wake it.
		let observation = self.register(Some(target.thread_id));
		let scope = Threads {
			store: f.store.clone(),
			identity,
		};
		let mut context = RunContext {
			base: Context {
				f,
				scope,
				browser,
				headers,
				thread: None,
				service: self.clone(),
			},
			run: Arc::new(target),
			tenancy: Arc::new(tenancy),
		};
		context.base.authority(outside, StreamCheck::Open).await?;
		let cursor = {
			let _visibility =
				VisibilityEpoch::begin_for(outside, &context.base.f.store, "sse").await?;
			if !context.visible_on_open(outside).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			match cursor {
				Some(cursor) if cursor >= 0 => cursor,
				_ => context
					.base
					.f
					.store
					.inference_bounds(outside, &context.tenancy, run)
					.await?
					.0
					.map_or(0, |first| first - 1),
			}
		};
		context.base.admitted();
		let control = Arc::new(Control::new(lease));
		let (sender, pages) = mpsc::channel::<()>(1);
		stream(
			context.clone(),
			control.clone(),
			move |outside| {
				Box::pin(read_run(
					outside,
					context,
					control,
					observation,
					cursor,
					sender,
				))
			},
			pages,
		)
	}
}

/// Poll at the flush interval while an attempt is pending; otherwise wait for
/// a marker wakeup or the reconciliation fallback.
async fn read_run(
	outside: &mut aidash_application::OutsideTx,
	context: RunContext,
	control: Arc<Control<Delivery>>,
	mut observation: Observation,
	mut cursor: i64,
	sender: mpsc::Sender<()>,
) -> Result<()> {
	let service = context.base.service.clone();
	let store = context.base.f.store.clone();
	let interval = service.inner.settings.reconcile_interval;
	loop {
		observation.take_changes();
		service.gate_check();
		let visibility = match VisibilityEpoch::begin_for(outside, &store, "sse").await {
			Ok(visibility) => visibility,
			Err(Error::TransactionPending) => {
				control.waiting_for_gate(&service, true);
				tokio::time::sleep(AUTH_INTERVAL).await;
				continue;
			}
			Err(error) => return Err(error),
		};
		control.waiting_for_gate(&service, false);
		let page = async {
			let rows = store
				.inference_page(outside, &context.tenancy, context.run.id, cursor, PAGE)
				.await?;
			let pending = store
				.inference_pending(outside, &context.tenancy, context.run.id)
				.await?;
			Ok::<_, Error>((rows, pending))
		}
		.await;
		drop(visibility);
		let (rows, pending) = match page {
			// A commit during the page: read it again from the same cursor (ADR 0153).
			Err(Error::StaleInference) => continue,
			page => page?,
		};
		let more = rows.len() as u64 == PAGE;
		let (items, scanned) = deliveries(cursor, rows);
		if !items.is_empty() && !control.deliver(items, &sender).await {
			return Ok(());
		}
		cursor = scanned;
		if more {
			tokio::task::yield_now().await;
			continue;
		}
		let wait = if pending { FLUSH_INTERVAL } else { interval };
		if matches!(
			tokio::time::timeout(wait, observation.receiver.changed()).await,
			Ok(Err(_))
		) {
			return Ok(());
		}
	}
}
