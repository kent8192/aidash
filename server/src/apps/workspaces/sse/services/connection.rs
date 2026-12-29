use super::*;
use crate::{
	authorization::{
		identity::Actor,
		thread::{StreamCheck, Threads},
	},
	dashboard_auth::BrowserOrigin,
	database::{provider_io, visibility::VisibilityEpoch},
	domain::Event,
	federation::Federation,
};
use futures_util::{Stream, StreamExt, stream::BoxStream};
use http::{HeaderMap, Method};
use std::{
	convert::Infallible,
	future::Future,
	pin::Pin,
	task::{Context as TaskContext, Poll},
};
use tokio::{
	sync::{mpsc, oneshot},
	task::JoinHandle,
	time::{Instant, MissedTickBehavior},
};

#[path = "inference.rs"]
pub(crate) mod inference;

const AUTH_INTERVAL: Duration = Duration::from_millis(250);
const BROWSER_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
enum Closed {
	Authority,
	Browser,
	Database,
	Backpressure,
	Shutdown,
	Disconnected,
}
impl Closed {
	fn label(self) -> &'static str {
		match self {
			Self::Authority => "authority",
			Self::Browser => "browser",
			Self::Database => "database",
			Self::Backpressure => "backpressure",
			Self::Shutdown => "shutdown",
			Self::Disconnected => "disconnected",
		}
	}
}

struct Control<T = Event> {
	closed: watch::Sender<Option<Closed>>,
	pending: watch::Sender<Option<Instant>>,
	buffer: Mutex<Option<Page<T>>>,
	gate_wait: Mutex<Option<GateWait>>,
	_lease: Option<crate::http::SseLeaseHandle>,
}
impl<T> Control<T> {
	fn new(lease: Option<crate::http::SseLeaseHandle>) -> Self {
		Self {
			closed: watch::channel(None).0,
			pending: watch::channel(None).0,
			buffer: Mutex::new(None),
			gate_wait: Mutex::new(None),
			_lease: lease,
		}
	}
	fn close(&self, reason: Closed) {
		let changed = self.closed.send_if_modified(|value| {
			if value.is_some() {
				false
			} else {
				*value = Some(reason);
				true
			}
		});
		if changed {
			self.gate_wait.lock().expect("SSE gate wait").take();
			// Release raw queued events even if the HTTP body is never polled again.
			if let Some(page) = self.buffer.lock().expect("SSE pending page").take() {
				metrics::gauge!("aidash_sse_pending_pages").decrement(1.0);
				metrics::gauge!("aidash_sse_pending_events").decrement(page.events.len() as f64);
			}
			metrics::counter!("aidash_sse_closed_total", "reason" => reason.label()).increment(1);
		}
	}
	fn progress(&self, pending: bool) {
		self.pending.send_replace(pending.then(Instant::now));
	}
	fn waiting_for_gate(&self, service: &Service, waiting: bool) {
		let mut state = self.gate_wait.lock().expect("SSE gate wait");
		if waiting && self.closed.borrow().is_none() {
			state.get_or_insert_with(|| service.wait_for_gate());
		} else {
			state.take();
		}
	}
	/// Hand one nonempty page to the body and wait until it is consumed.
	/// Returns false when the connection ended.
	async fn deliver(&self, items: Vec<T>, sender: &mpsc::Sender<()>) -> bool {
		let (consumed, receipt) = oneshot::channel();
		{
			let mut buffer = self.buffer.lock().expect("SSE pending page");
			if self.closed.borrow().is_some() {
				return false;
			}
			metrics::gauge!("aidash_sse_pending_pages").increment(1.0);
			metrics::gauge!("aidash_sse_pending_events").increment(items.len() as f64);
			*buffer = Some(Page {
				events: items.into(),
				consumed,
			});
		}
		self.progress(true);
		sender.send(()).await.is_ok() && receipt.await.is_ok()
	}
}

/// What a stream connection checks while it is open and before each frame.
#[async_trait::async_trait]
trait Watch<T: Send + Sync + 'static>: Clone + Send + Sync + 'static {
	fn service(&self) -> &Service;
	/// The slot every task of a connection is registered with, so shutdown
	/// waits for their transactions (ADR 0234).
	fn drains(&self) -> Drains;
	/// Unlocked current authority, checked every `AUTH_INTERVAL`.
	async fn idle_authority(&self, outside: &mut aidash_application::OutsideTx) -> Result<()>;
	/// Browser session and slower resource checks, every `BROWSER_INTERVAL`.
	async fn periodic_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> std::result::Result<(), Closed>;
	/// Authorize and render one item under a Visibility Epoch.
	async fn frame(
		&self,
		outside: &mut aidash_application::OutsideTx,
		item: &T,
		control: &Control<T>,
	) -> std::result::Result<Option<Frame>, Closed>;
}

type Drains = Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>;

/// A registered task that stops when this is dropped.
struct Stopped(JoinHandle<()>);
impl Drop for Stopped {
	fn drop(&mut self) {
		self.0.abort();
	}
}

struct Tasks<T = Event> {
	control: Arc<Control<T>>,
	_reader: Stopped,
	_monitor: Stopped,
}
impl<T> Drop for Tasks<T> {
	fn drop(&mut self) {
		self.control.close(Closed::Disconnected);
	}
}

/// The task guard exists before the body is ever polled, so an unread response
/// still cancels its reader, authority monitor and registration on Drop.
pub struct EventStream<T = Event> {
	inner: BoxStream<'static, std::result::Result<Frame, Infallible>>,
	tasks: Tasks<T>,
	ended: bool,
}
impl<T> Stream for EventStream<T> {
	type Item = std::result::Result<Frame, Infallible>;
	fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
		if self.ended {
			return Poll::Ready(None);
		}
		let result = if self.tasks.control.closed.borrow().is_none() {
			self.inner.as_mut().poll_next(cx)
		} else {
			Poll::Ready(None)
		};
		// A close can happen inside the body or while its await was pending.
		// Emit at most one terminal error, and never hand off a buffered frame
		// after observing the close.
		let closed = *self.tasks.control.closed.borrow();
		if let Some(reason) = closed {
			self.ended = true;
			return match reason {
				Closed::Database | Closed::Authority => Poll::Ready(Some(Ok(Frame::default()
					.event("error")
					.data("event stream interrupted")))),
				_ => Poll::Ready(None),
			};
		}
		result
	}
}

#[derive(Clone)]
struct Context {
	f: Federation,
	scope: Threads,
	browser: Option<BrowserOrigin>,
	headers: HeaderMap,
	thread: Option<Uuid>,
	service: Service,
}
impl Context {
	fn admitted(&mut self) {
		if let Some(session) = &mut self.scope.identity.http_session {
			session.recheck = aidash_application::ports::accounts::Recheck::WithinT;
		}
	}
	async fn browser_authorized(
		&self,
		outside: &mut aidash_application::OutsideTx,
		recheck: aidash_application::ports::accounts::Recheck,
	) -> bool {
		let Some(origin) = &self.browser else {
			return true;
		};
		metrics::counter!("aidash_sse_browser_checks_total").increment(1);
		let result = match recheck {
			aidash_application::ports::accounts::Recheck::Online => {
				crate::dashboard_auth::actor_from_headers(
					outside,
					&self.f,
					&self.headers,
					&Method::GET,
				)
				.await
			}
			aidash_application::ports::accounts::Recheck::WithinT => {
				crate::dashboard_auth::stream_actor_from_headers(
					outside,
					&self.f,
					&self.headers,
					&Method::GET,
				)
				.await
			}
		};
		match result {
			Ok((actor, current)) => {
				current.identity_id == origin.identity_id
					&& current.mapping_id == origin.mapping_id
					&& matches!(actor, Actor::Subject(_))
			}
			Err(_) => false,
		}
	}
	async fn authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		check: StreamCheck,
	) -> Result<()> {
		self.service
			.inner
			.counts
			.checks
			.fetch_add(1, Ordering::Relaxed);
		metrics::counter!("aidash_sse_authority_checks_total").increment(1);
		self.scope
			.stream_authority(outside, self.thread, check)
			.await?;
		if check == StreamCheck::Open
			&& !self
				.browser_authorized(
					outside,
					aidash_application::ports::accounts::Recheck::Online,
				)
				.await
		{
			return Err(Error::Unauthorized);
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl Watch<Event> for Context {
	fn service(&self) -> &Service {
		&self.service
	}
	fn drains(&self) -> Drains {
		self.f.store.run_drains.service_slot("sse")
	}
	async fn idle_authority(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.authority(outside, StreamCheck::Idle).await
	}
	async fn periodic_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> std::result::Result<(), Closed> {
		if self
			.browser_authorized(
				outside,
				aidash_application::ports::accounts::Recheck::WithinT,
			)
			.await
		{
			Ok(())
		} else {
			Err(Closed::Browser)
		}
	}
	async fn frame(
		&self,
		outside: &mut aidash_application::OutsideTx,
		event: &Event,
		control: &Control,
	) -> std::result::Result<Option<Frame>, Closed> {
		loop {
			self.service.gate_check();
			match VisibilityEpoch::begin_for(outside, &self.f.store, "sse").await {
				Ok(mut visibility) => {
					control.waiting_for_gate(&self.service, false);
					let outcome = async {
						if !self
							.browser_authorized(
								outside,
								aidash_application::ports::accounts::Recheck::WithinT,
							)
							.await
						{
							return Err(Closed::Browser);
						}
						let scope = &self.scope;
						if event.kind.starts_with("marketplace.") {
							// The Marketplace boundary serializes and queues the frame
							// while distribution and browser-session leases are held.
							crate::marketplace::events::frame(&scope.store, &scope.identity, event)
								.await
								.map_err(|_| Closed::Authority)
						} else {
							Ok(scope
								.can_emit_listing(outside, event)
								.await
								.map_err(|_| Closed::Authority)?
								.then(|| {
									event
										.cloud_event(self.f.store.deployment.as_str())
										.to_string()
								}))
						}
					}
					.await;
					// A commit during the frame may have refused one of its checks:
					// decide again from fresh state instead of closing (ADR 0153).
					if matches!(
						visibility.resume(outside, &self.f.store).await,
						Err(Error::StaleInference)
					) {
						continue;
					}
					drop(visibility);
					return Ok(outcome?.map(|payload| {
						Frame::default()
							.id(event.sequence.to_string())
							.event("mesh")
							.data(payload)
					}));
				}
				Err(Error::TransactionPending) => {
					control.waiting_for_gate(&self.service, true);
					tokio::time::sleep(AUTH_INTERVAL).await;
				}
				Err(_) => return Err(Closed::Database),
			}
		}
	}
}

struct Page<T = Event> {
	events: std::collections::VecDeque<T>,
	consumed: oneshot::Sender<()>,
}

pub(crate) struct StreamRequest {
	pub actor: Actor,
	pub browser: Option<BrowserOrigin>,
	pub headers: HeaderMap,
	pub cursor: i64,
	pub thread: Option<Uuid>,
	pub lease: Option<crate::http::SseLeaseHandle>,
}

impl Service {
	pub(crate) async fn open(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: Federation,
		request: StreamRequest,
	) -> Result<EventStream> {
		let StreamRequest {
			actor,
			browser,
			headers,
			mut cursor,
			thread,
			lease,
		} = request;
		// Register before validation/high-water lookup/initial read.
		let observation = self.register(thread);
		// The event stream is Tenant content: an administrator reads none (#484).
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let tenancy = identity.tenancy()?;
		let scope = Threads {
			store: f.store.clone(),
			identity,
		};
		let mut context = Context {
			f,
			scope,
			browser,
			headers,
			thread,
			service: self.clone(),
		};
		context.authority(outside, StreamCheck::Open).await?;
		context.admitted();
		if cursor < 0 {
			let _visibility = VisibilityEpoch::begin_for(outside, &context.f.store, "sse").await?;
			self.record_read(Reasons::INITIAL);
			cursor = crate::database::native::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::Expr::cust("coalesce(max(sequence),0)"))
					.from(reinhardt::query::Alias::new("events"))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_one(context.f.store.pool.in_scope_with(outside, &tenancy))
			.await?;
		}
		let control = Arc::new(Control::new(lease));
		let (sender, pages) = mpsc::channel::<()>(1);
		stream(
			context.clone(),
			control.clone(),
			move |outside| Box::pin(read(outside, context, control, observation, cursor, sender)),
			pages,
		)
	}
}

/// Run the reader and authority monitor beside a body that authorizes each
/// frame immediately before handing it to the response. Without its monitor a
/// connection would outlive its authority and the shutdown, so a connection
/// that cannot register both tasks is refused.
fn stream<T, C>(
	context: C,
	control: Arc<Control<T>>,
	reader: impl for<'a> FnOnce(
		&'a mut aidash_application::OutsideTx,
	) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
	+ Send
	+ 'static,
	mut pages: mpsc::Receiver<()>,
) -> Result<EventStream<T>>
where
	T: Send + Sync + 'static,
	C: Watch<T>,
{
	let drains = context.drains();
	let refused = |_| Error::Unavailable("node is draining".into());
	let reader_control = control.clone();
	let reader = provider_io::spawn_detached_root_under(drains.clone(), move |outside| {
		Box::pin(async move {
			let mut closed = reader_control.closed.subscribe();
			let mut group = aidash_application::TaskGroup::new();
			group.spawn(outside, async move {
				let _ = closed.wait_for(|state| state.is_some()).await;
				Ok(())
			});
			group.spawn_root(outside, move |child| {
				Box::pin(crate::database::disposal::run_owner(reader(child)))
			});
			if group.join_first().await.value.is_err() {
				reader_control.close(Closed::Database);
			}
		})
	})
	.map(Stopped)
	.map_err(refused)?;
	let monitor = provider_io::spawn_detached_under(
		drains.clone(),
		monitor(context.clone(), control.clone()),
	)
	.map(Stopped)
	.map_err(refused)?;
	let body_control = control.clone();
	let stream = async_stream::stream! {
		let mut closed = body_control.closed.subscribe();
		loop {
			// allow-same-task-mux: pure SSE delivery channel wait racing close watch; no DB tx, provider, or Runner work
			tokio::select! {
				biased;
				_ = closed.wait_for(|state| state.is_some()) => return,
				page = pages.recv() => if page.is_none() { return; },
			};
			loop {
				let (event, consumed) = {
					let mut buffer = body_control.buffer.lock().expect("SSE pending page");
					let Some(page) = buffer.as_mut() else { break; };
					let event = page.events.pop_front().expect("nonempty pending page");
					metrics::gauge!("aidash_sse_pending_events").decrement(1.0);
					let consumed = page.events.is_empty().then(|| buffer.take().expect("pending page").consumed);
					if consumed.is_some() { metrics::gauge!("aidash_sse_pending_pages").decrement(1.0); }
					(event, consumed)
				};
				let last = consumed.is_some();
				// Database/visibility waits are server work, not a slow reader.
				body_control.progress(false);
				let event = Arc::new(event);
				let frame = loop {
					let (answer, answered) = oneshot::channel();
					let (check_context, check_control, check_event) =
						(context.clone(), body_control.clone(), event.clone());
					let checking = provider_io::spawn_detached_root_under(
						drains.clone(),
						move |outside| Box::pin(async move {
							let frame = check_context.frame(outside, &check_event, &check_control).await;
							let _ = answer.send((frame, Instant::now()));
						}),
					);
					let Ok(_checking) = checking.map(Stopped) else {
						body_control.close(Closed::Shutdown);
						return;
					};
					// allow-same-task-mux: pure SSE frame channel wait racing close watch; the frame's DB work runs on its own registered task
					let answered = tokio::select! {
						biased;
						_ = closed.wait_for(|state| state.is_some()) => return,
						answered = answered => answered,
					};
					match answered {
						// The body was not polled for a while: what the check found may
						// no longer hold, so decide again.
						Ok((Ok(_), checked)) if checked.elapsed() > AUTH_INTERVAL => continue,
						Ok((Ok(frame), _)) => break frame,
						Ok((Err(reason), _)) => {
							body_control.close(reason);
							return;
						}
						// The process is stopping, so the check was aborted.
						Err(_) => {
							body_control.close(Closed::Shutdown);
							return;
						}
					}
				};
				body_control.progress(!last);
				if let Some(frame) = frame {
					drop(event);
					// No await between the last frame's final check and handoff.
					if let Some(consumed) = consumed { let _ = consumed.send(()); }
					context.service().inner.counts.frames.fetch_add(1, Ordering::Relaxed);
					metrics::counter!("aidash_sse_frames_total").increment(1);
					yield Ok(frame);
				} else if let Some(consumed) = consumed {
					let _ = consumed.send(());
				}
				if last { break; }
			}
		}
	}
	.boxed();
	Ok(EventStream {
		inner: stream,
		tasks: Tasks {
			control,
			_reader: reader,
			_monitor: monitor,
		},
		ended: false,
	})
}

async fn read(
	outside: &mut aidash_application::OutsideTx,
	context: Context,
	control: Arc<Control>,
	mut observation: Observation,
	mut cursor: i64,
	sender: mpsc::Sender<()>,
) -> Result<()> {
	let interval = context.service.inner.settings.reconcile_interval;
	let mut deadline = Instant::now() + interval;
	let mut reasons = Reasons::INITIAL;
	loop {
		reasons.add(observation.take_changes());
		if Instant::now() >= deadline {
			reasons.add(Reasons::FALLBACK);
		}
		context.service.gate_check();
		// The next page is new work: it waits behind an Authority Change, holding
		// nothing, and the stream stays open (ADR 0121). The periodic authority
		// checks do not wait, since their time limit closes the stream.
		crate::database::authority_change::enter(
			&context.f.store.pool,
			&context.scope.identity.tenant,
		)
		.await;
		let visibility = match VisibilityEpoch::begin_for(outside, &context.f.store, "sse").await {
			Ok(visibility) => visibility,
			Err(Error::TransactionPending) => {
				control.waiting_for_gate(&context.service, true);
				reasons.add(Reasons::GATE);
				tokio::time::sleep(AUTH_INTERVAL).await;
				continue;
			}
			Err(error) => return Err(error),
		};
		control.waiting_for_gate(&context.service, false);
		let page = context
			.scope
			.stream_page(outside, cursor, context.thread, || {
				context.service.record_read(reasons)
			})
			.await;
		drop(visibility);
		let (events, scanned, more) = match page {
			// A commit during the page: read it again from the same cursor (ADR 0153).
			Err(Error::StaleInference) => continue,
			page => page?,
		};
		context.service.reconciled();
		// Reads can satisfy a due reconciliation but hints cannot postpone it.
		if Instant::now() >= deadline {
			deadline = Instant::now() + interval;
		}
		if !events.is_empty() && !control.deliver(events, &sender).await {
			return Ok(());
		}
		cursor = scanned;
		if more {
			reasons = Reasons::BACKLOG;
			tokio::task::yield_now().await;
			continue;
		}
		reasons = match tokio::time::timeout_at(deadline, observation.receiver.changed()).await {
			Ok(Ok(())) => Reasons(0),
			Ok(Err(_)) => return Ok(()),
			Err(_) => Reasons::FALLBACK,
		};
	}
}

async fn monitor<T: Send + Sync + 'static, C: Watch<T>>(context: C, control: Arc<Control<T>>) {
	// Independent isolated tasks keep a stalled authority query from extending
	// the output deadline, and keep an idle/unpolled body from skipping revocation.
	let _ = provider_io::try_isolated_root(move |child| {
		Box::pin(async move {
			let mut closed = control.closed.subscribe();
			let mut stopping = context.service().inner.stopping.subscribe();
			let shutdown_control = Arc::clone(&control);
			let auth_context = context.clone();
			let auth_control = Arc::clone(&control);
			let out_context = context.clone();
			let out_control = Arc::clone(&control);
			let mut group = aidash_application::TaskGroup::new();
			group.spawn(child, async move {
				let _ = closed.wait_for(|state| state.is_some()).await;
			});
			group.spawn(child, async move {
				crate::lifecycle::stopped(&mut stopping).await;
				shutdown_control.close(Closed::Shutdown);
			});
			group.spawn_root(child, move |outside| {
				Box::pin(crate::database::disposal::run_owner(async move {
					let reason = authority_monitor(outside, &auth_context).await;
					auth_control.close(reason);
				}))
			});
			group.spawn(child, async move {
				output_monitor(out_context.service(), &out_control).await;
				out_context
					.service()
					.inner
					.counts
					.backpressure
					.fetch_add(1, Ordering::Relaxed);
				out_control.close(Closed::Backpressure);
			});
			let _ = group.join_first().await;
		})
	})
	.await;
}

async fn authority_monitor<T: Send + Sync + 'static, C: Watch<T>>(
	outside: &mut aidash_application::OutsideTx,
	context: &C,
) -> Closed {
	let mut ticks = tokio::time::interval(AUTH_INTERVAL);
	ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
	let mut browser_deadline = Instant::now() + BROWSER_INTERVAL;
	loop {
		ticks.tick().await;
		let browser = Instant::now() >= browser_deadline;
		let check = async {
			context
				.idle_authority(outside)
				.await
				.map_err(|_| Closed::Authority)?;
			if browser {
				context.periodic_authority(outside).await?;
			}
			Ok(())
		};
		match tokio::time::timeout(BROWSER_INTERVAL, check).await {
			Ok(Ok(())) => {}
			Ok(Err(reason)) => return reason,
			Err(_) => return Closed::Authority,
		}
		if browser {
			browser_deadline = Instant::now() + BROWSER_INTERVAL;
		}
	}
}

async fn output_monitor<T>(service: &Service, control: &Control<T>) {
	let mut pending = control.pending.subscribe();
	loop {
		let deadline = (*pending.borrow_and_update())
			.map(|progress| progress + service.inner.settings.backpressure_timeout);
		match deadline {
			Some(deadline) => {
				if tokio::time::timeout_at(deadline, pending.changed())
					.await
					.is_err()
				{
					return;
				}
			}
			None => {
				let _ = pending.changed().await;
			}
		}
	}
}

use reinhardt::query::QueryStatementBuilder as _;

#[derive(Default)]
pub struct Frame(String);
impl Frame {
	pub fn id(mut self, value: impl AsRef<str>) -> Self {
		self.0.push_str(&format!("id: {}\n", value.as_ref()));
		self
	}
	pub fn event(mut self, value: impl AsRef<str>) -> Self {
		self.0.push_str(&format!("event: {}\n", value.as_ref()));
		self
	}
	pub fn data(mut self, value: impl AsRef<str>) -> Self {
		for line in value.as_ref().split('\n') {
			self.0.push_str(&format!("data: {line}\n"));
		}
		self
	}
	pub fn into_bytes(self) -> bytes::Bytes {
		format!("{}\n", self.0).into()
	}
}
