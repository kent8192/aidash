//! Live preview persistence and gateway authority.
use crate::{
	Error as NativeError, Result as NativeResult,
	apps::execution::capabilities::models::CoreLivePreviews,
	apps::identity::services::identity::SubjectIdentity, authorization::access::Access,
	store::Store,
};
use aidash_application::ports::authorization::ExecutionGrantRepository as _;
use aidash_application::preview::{
	self as application, Exchange, HandoverScreen, Page, Preview, TicketIssue,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::preview::{
	PreviewKind, PreviewLabel, PreviewSecret, Session, label_of,
	live::{State as LiveState, StopReason},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoValue as _, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use uuid::Uuid;

const PREVIEW_SCOPE: DeploymentScopeReason = DeploymentScopeReason::PreviewGateway;

pub(crate) struct PeerRunAdmission {
	pub node: String,
	pub task_id: Uuid,
	pub tenant: String,
	pub credential_id: Uuid,
	pub description: serde_json::Value,
}
crate::native_record!(PeerRunAdmission {
	node,
	task_id,
	tenant,
	credential_id,
	description
});

struct ConsumedTicket {
	preview_id: Uuid,
	subject: String,
	credential_id: Uuid,
	origin: String,
	peer_sender: Option<String>,
	peer_receiver: Option<String>,
	peer_subject: Option<String>,
	peer_run_id: Option<Uuid>,
}
crate::native_record!(ConsumedTicket {
	preview_id,
	subject,
	credential_id,
	origin,
	peer_sender,
	peer_receiver,
	peer_subject,
	peer_run_id
});

struct PreviewSessionRow {
	id: Uuid,
	subject: String,
	credential_id: Uuid,
	origin: String,
	expires_at: DateTime<Utc>,
	peer_sender: Option<String>,
	peer_receiver: Option<String>,
	peer_subject: Option<String>,
	peer_run_id: Option<Uuid>,
}
crate::native_record!(PreviewSessionRow {
	id,
	subject,
	credential_id,
	origin,
	expires_at,
	peer_sender,
	peer_receiver,
	peer_subject,
	peer_run_id
});

pub(crate) async fn peer_run_admission(
	access: &mut Access,
	run_id: Uuid,
	source: &str,
) -> NativeResult<PeerRunAdmission> {
	crate::database::native::query_as(
		&Query::select()
			.columns(["node", "task_id", "tenant", "credential_id", "description"].map(Alias::new))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.and_where(Expr::col("source_node").eq(Expr::value(source)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["node", "task_id", "tenant", "credential_id", "description"])
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or(NativeError::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}

/// The ticket use case's authority and transaction.
pub(crate) struct Scope<'a> {
	pub access: &'a mut Access,
	pub store: &'a Store,
	pub domain: Option<&'a str>,
	pub public_port: Option<u16>,
	pub origin: &'a str,
	pub peer: Option<application::Peer>,
}

struct ResolvedRecord {
	id: Uuid,
	tenant: String,
	kind: String,
	live_preview_id: Option<Uuid>,
	handover_request_id: Option<Uuid>,
	target_port: Option<i32>,
	pod_host: Option<String>,
}
crate::native_record!(ResolvedRecord {
	id,
	tenant,
	kind,
	live_preview_id,
	handover_request_id,
	target_port,
	pod_host
});

/// The Pod address the Runner reported, if it is one the gateway may connect to:
/// a unicast address that is not loopback, link-local (metadata) or unspecified.
pub(crate) fn usable_pod_address(address: &str) -> Option<std::net::IpAddr> {
	use std::net::IpAddr;
	let address: IpAddr = address.trim().parse().ok()?;
	let usable = match address {
		IpAddr::V4(address) => {
			!(address.is_unspecified()
				|| address.is_loopback()
				|| address.is_link_local()
				|| address.is_multicast()
				|| address.is_broadcast())
		}
		IpAddr::V6(address) => {
			!(address.is_unspecified()
				|| address.is_loopback()
				|| address.is_multicast()
				|| (address.segments()[0] & 0xffc0) == 0xfe80
				|| address.to_ipv4_mapped().is_some())
		}
	};
	usable.then_some(address)
}

/// A `BROWSER_HANDOVER` human request as the screen's checks read it.
struct HandoverRequestRow {
	run_id: Uuid,
	kind: String,
	prompt: String,
	created_at: DateTime<Utc>,
	answered: bool,
}
crate::native_record!(HandoverRequestRow {
	run_id,
	kind,
	prompt,
	created_at,
	answered
});

async fn handover_request(
	access: &mut Access,
	request: Uuid,
) -> NativeResult<Option<HandoverRequestRow>> {
	let row: Option<HandoverRequestRow> = crate::database::native::query_as(
		&Query::select()
			.columns(["run_id", "kind", "prompt", "created_at"].map(Alias::new))
			.expr_as(Expr::cust("response IS NOT NULL"), Alias::new("answered"))
			.from(Alias::new("human_requests"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(request)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["run_id", "kind", "prompt", "created_at", "answered"])
	.fetch_optional(&mut **access.tx)
	.await?;
	Ok(row.filter(|row| row.kind == aidash_domain::browser::HANDOVER_REQUEST_KIND))
}

/// The person at the root of the Run's chain: the only one a Browser Handover
/// screen opens for (ADR 0163). A Run without a durable local grant has none.
async fn root_person(store: &Store, run: Uuid, tenant: &str) -> NativeResult<Option<String>> {
	let grant = crate::apps::identity::repositories::execution::Grants { store }
		.grant(run)
		.await?;
	Ok(grant
		.filter(|grant| grant.tenant == tenant)
		.map(|grant| grant.root_subject))
}

impl Scope<'_> {
	/// Check that the request is an open Browser Handover the caller may open
	/// the screen of, and return its parsed prompt. The caller is the person at
	/// the root of the Run's chain; the prompt names that Run.
	pub(crate) async fn check_handover(
		&mut self,
		request: Uuid,
	) -> NativeResult<crate::apps::execution::services::human_interaction::HandoverScreen> {
		let row = handover_request(self.access, request)
			.await?
			.ok_or_else(|| NativeError::NotFound("handover unavailable".into()))?;
		let tenant = self.access.identity.tenant.clone();
		if root_person(self.store, row.run_id, &tenant)
			.await?
			.as_deref()
			!= Some(self.access.identity.subject.as_str())
		{
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if row.answered {
			return Err(NativeError::Conflict("BROWSER_HANDOVER_ANSWERED".into()));
		}
		if Utc::now()
			>= row.created_at + chrono::Duration::seconds(aidash_domain::browser::HANDOVER_SECONDS)
		{
			return Err(NativeError::Conflict("BROWSER_HANDOVER_EXPIRED".into()));
		}
		let screen =
			crate::apps::execution::services::human_interaction::handover_screen(&row.prompt)?;
		if screen.run_id != row.run_id.to_string() {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(screen)
	}

	/// The screen of an open Browser Handover. It records one Preview row per
	/// request with the Pod address the server resolved; the row opens nothing
	/// without a ticket and a session that passes the gateway's recheck.
	async fn handover_screen_native(
		&mut self,
		request: Uuid,
		port: u16,
		pod_host: &str,
	) -> NativeResult<HandoverScreen> {
		let screen = self.check_handover(request).await?;
		let stored = match preview_of_handover(self.access, request).await? {
			Some(stored) => stored,
			None => insert_handover_preview(self.access, request, port, pod_host).await?,
		};
		// Pod addresses change when a Pod restarts: each ticket refreshes it.
		crate::database::native::query(
			&Query::update()
				.table(Alias::new("core_previews"))
				.value(Alias::new("pod_host"), pod_host.to_owned())
				.value(Alias::new("target_port"), i32::from(port))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(stored.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **self.access.tx)
		.await?;
		Ok(HandoverScreen {
			preview: Preview {
				id: stored.id,
				label: stored.label,
				kind: PreviewKind::Handover {
					request_id: request,
				},
			},
			landing: aidash_domain::preview::handover_landing(&screen.screen_token),
		})
	}

	async fn ticket_native(&mut self, ticket: TicketIssue) -> NativeResult<()> {
		let peer = ticket.peer.as_ref();
		let query = Query::insert()
			.into_table(Alias::new("core_preview_tickets"))
			.columns(
				[
					"id",
					"tenant",
					"preview_id",
					"subject",
					"credential_id",
					"peer_sender",
					"peer_receiver",
					"peer_subject",
					"peer_run_id",
					"origin",
					"digest",
					"expires_at",
				]
				.map(Alias::new),
			)
			.values(vec![
				Uuid::new_v4().into(),
				self.access.identity.tenant.clone().into(),
				ticket.preview_id.into(),
				ticket.subject.into(),
				ticket.credential_id.into(),
				peer.map(|peer| peer.sender.clone()).into_value(),
				peer.map(|peer| peer.receiver.clone()).into_value(),
				peer.map(|peer| peer.subject.clone()).into_value(),
				peer.map(|peer| peer.run_id).into_value(),
				ticket.origin.into(),
				ticket.digest.into(),
				ticket.expires_at.into(),
			])
			.map_err(NativeError::Invalid)?
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query)
			.execute(&mut **self.access.tx)
			.await?;
		Ok(())
	}
}

#[async_trait]
impl application::Scope for Scope<'_> {
	fn preview_domain(&self) -> Option<&str> {
		self.domain
	}
	fn public_port(&self) -> Option<u16> {
		self.public_port
	}
	fn origin(&self) -> &str {
		self.origin
	}
	fn subject(&self) -> &str {
		&self.access.identity.subject
	}
	fn credential_id(&self) -> Uuid {
		self.access.identity.credential_id
	}
	fn peer(&self) -> Option<&application::Peer> {
		self.peer.as_ref()
	}
	async fn handover_screen(
		&mut self,
		request: Uuid,
		port: u16,
		pod_host: &str,
	) -> aidash_application::Result<HandoverScreen> {
		self.handover_screen_native(request, port, pod_host)
			.await
			.map_err(Into::into)
	}
	async fn ticket(&mut self, ticket: TicketIssue) -> aidash_application::Result<()> {
		self.ticket_native(ticket).await.map_err(Into::into)
	}
	async fn live_preview(&mut self, id: Uuid) -> aidash_application::Result<Preview> {
		let row = CoreLivePreviews::objects()
			.filter(CoreLivePreviews::field_id().eq(id))
			.all_with_executor(&mut **self.access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(NativeError::from)?
			.pop()
			.ok_or_else(|| NativeError::NotFound("live preview unavailable".into()))?;
		let live = super::live_previews::domain(row)?;
		if !matches!(live.state, LiveState::Running | LiveState::Stale) {
			return Err(NativeError::NotFound("live preview unavailable".into()).into());
		}
		authorize_live(self.access, live.run_id)
			.await
			.map_err(|error| match error {
				NativeError::ForbiddenBecause(_) | NativeError::NotFound(_) => {
					NativeError::NotFound("live preview unavailable".into())
				}
				error => error,
			})?;
		let preview = match preview_of_live(self.access, id).await? {
			Some(preview) => preview,
			None => insert_live_preview(self.access, id, live.tenant.clone()).await?,
		};
		Ok(Preview {
			id: preview.id,
			label: preview.label,
			kind: PreviewKind::Live {
				live_preview_id: id,
			},
		})
	}
}

async fn authorize_live(access: &mut Access, run: Uuid) -> NativeResult<()> {
	access.run_for_reads(run).await.map(drop)
}

struct StoredPreview {
	id: Uuid,
	label: PreviewLabel,
}

/// The Preview row of a Live preview, one random subdomain for its lifetime.
async fn preview_of_live(access: &mut Access, live: Uuid) -> NativeResult<Option<StoredPreview>> {
	let row: Option<(Uuid, String)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("label")])
			.from(Alias::new("core_previews"))
			.and_where(Expr::col(Alias::new("kind")).eq(Expr::value("live")))
			.and_where(Expr::col(Alias::new("live_preview_id")).eq(Expr::value(live)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "label"])
	.fetch_optional(&mut **access.tx)
	.await?;
	match row {
		Some((id, label)) => Ok(Some(StoredPreview {
			id,
			label: PreviewLabel::parse(label)?,
		})),
		None => Ok(None),
	}
}

/// The Preview row of a Browser Handover, one random subdomain per request.
async fn preview_of_handover(
	access: &mut Access,
	request: Uuid,
) -> NativeResult<Option<StoredPreview>> {
	let row: Option<(Uuid, String)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("label")])
			.from(Alias::new("core_previews"))
			.and_where(
				Expr::col(Alias::new("kind"))
					.eq(Expr::value(aidash_domain::preview::HANDOVER_KIND)),
			)
			.and_where(Expr::col(Alias::new("handover_request_id")).eq(Expr::value(request)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "label"])
	.fetch_optional(&mut **access.tx)
	.await?;
	match row {
		Some((id, label)) => Ok(Some(StoredPreview {
			id,
			label: PreviewLabel::parse(label)?,
		})),
		None => Ok(None),
	}
}

async fn insert_handover_preview(
	access: &mut Access,
	request: Uuid,
	port: u16,
	pod_host: &str,
) -> NativeResult<StoredPreview> {
	for _ in 0..4 {
		let label = PreviewLabel::generate()?;
		let query = Query::insert()
			.into_table(Alias::new("core_previews"))
			.columns(
				[
					"id",
					"tenant",
					"kind",
					"handover_request_id",
					"target_port",
					"pod_host",
					"label",
					"created_by",
				]
				.map(Alias::new),
			)
			.values(vec![
				Uuid::new_v4().into(),
				access.identity.tenant.clone().into(),
				aidash_domain::preview::HANDOVER_KIND.into(),
				request.into_value(),
				i32::from(port).into(),
				pod_host.to_owned().into(),
				label.as_str().to_owned().into(),
				access.identity.subject.clone().into(),
			])
			.map_err(NativeError::Invalid)?
			.on_conflict(
				OnConflict::column(Alias::new("handover_request_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query)
			.execute(&mut **access.tx)
			.await?;
		if let Some(existing) = preview_of_handover(access, request).await? {
			return Ok(existing);
		}
	}
	Err(NativeError::Internal(
		"preview label could not be allocated".into(),
	))
}

async fn insert_live_preview(
	access: &mut Access,
	live: Uuid,
	_tenant: String,
) -> NativeResult<StoredPreview> {
	for _ in 0..4 {
		let label = PreviewLabel::generate()?;
		let query = Query::insert()
			.into_table(Alias::new("core_previews"))
			.columns(
				[
					"id",
					"tenant",
					"kind",
					"live_preview_id",
					"label",
					"created_by",
				]
				.map(Alias::new),
			)
			.values(vec![
				Uuid::new_v4().into(),
				access.identity.tenant.clone().into(),
				"live".into(),
				live.into_value(),
				label.as_str().to_owned().into(),
				access.identity.subject.clone().into(),
			])
			.map_err(NativeError::Invalid)?
			.on_conflict(
				OnConflict::column(Alias::new("live_preview_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query)
			.execute(&mut **access.tx)
			.await?;
		if let Some(existing) = preview_of_live(access, live).await? {
			return Ok(existing);
		}
	}
	Err(NativeError::Internal(
		"preview label could not be allocated".into(),
	))
}

/// What the gateway decided about one Live preview request.
enum Gate {
	Serve(aidash_domain::preview::live::LivePreview),
	/// It stopped the preview, a decision to commit, and refuses the request.
	Stopped(NativeError),
}

/// The gateway: a separate listener holding only the pool and the domain.
#[derive(Clone)]
pub(crate) struct Gateway {
	pub store: Store,
	pub domain: String,
	pub runtime: Option<crate::federation::Federation>,
}

struct Resolved {
	tenant: String,
	preview_id: Uuid,
	kind: String,
	live_preview_id: Option<Uuid>,
	handover_request_id: Option<Uuid>,
	target_port: Option<u16>,
	pod_host: Option<String>,
}

impl Gateway {
	#[allow(clippy::too_many_arguments)]
	async fn with_viewer_access<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		subject: String,
		credential_id: Uuid,
		origin: &str,
		peer: (Option<String>, Option<String>, Option<String>, Option<Uuid>),
		work: impl for<'a> AsyncFnOnce(&'a mut Access) -> NativeResult<T>,
	) -> NativeResult<T> {
		enum PeerExpectation {
			Local,
			Peer {
				sender: String,
				receiver: aidash_domain::nodes::NodeAddress,
				source_subject: String,
				run_id: Uuid,
			},
		}
		let expectation = match peer {
			(None, None, None, None) => PeerExpectation::Local,
			(Some(sender), Some(receiver), Some(source_subject), Some(run_id)) => {
				PeerExpectation::Peer {
					sender,
					receiver: aidash_domain::nodes::NodeAddress::parse(&receiver)?,
					source_subject,
					run_id,
				}
			}
			_ => {
				return Err(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
		};
		match &expectation {
			PeerExpectation::Local => {
				let identity = SubjectIdentity {
					http_session: None,
					credential_id,
					tenant: tenant.to_owned(),
					subject: subject.clone(),
				};
				Access::scoped(outside, &self.store, &identity, work).await
			}
			PeerExpectation::Peer {
				sender,
				receiver,
				source_subject,
				run_id,
			} => {
				let f = self.runtime.as_ref().ok_or(NativeError::Internal(
					"the preview viewer has no runtime".into(),
				))?;
				crate::apps::identity::services::peer::with_mapped_access_scoped(
					outside,
					f,
					&receiver.node,
					sender,
					source_subject,
					false,
					async |access| {
						if receiver.deployment != f.config.deployment
							|| access.identity.tenant != tenant
							|| access.identity.subject != subject
							|| access.identity.credential_id != credential_id
						{
							return Err(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let sender_node = aidash_domain::nodes::NodeAddress::parse(sender)?;
						let registration =
							crate::apps::identity::repositories::node_registrations::get_locked(
								&mut **access.tx,
								tenant,
								receiver.node.as_str(),
								&sender_node,
								true,
							)
							.await?
							.ok_or(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							))?;
						let expected_origin = if sender_node.deployment == f.config.deployment {
							f.config.dashboard_origin.as_str()
						} else {
							registration.dashboard_origin.as_deref().ok_or(
								NativeError::ForbiddenBecause(
									aidash_domain::ForbiddenReason::NotGranted,
								),
							)?
						};
						if !registration.enabled
							|| aidash_domain::preview::origin(expected_origin)?
								!= aidash_domain::preview::origin(origin)?
						{
							return Err(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						}
						let record = peer_run_admission(access, *run_id, sender).await?;
						let description: aidash_domain::federation::execution::Description =
							serde_json::from_value(record.description)?;
						if record.node != receiver.node.as_str()
							|| record.tenant != tenant
							|| record.credential_id != credential_id
							|| description.source_subject != *source_subject
							|| description.source_node != *sender
							|| description.target_node != receiver.to_string()
							|| description.expires_at <= Utc::now()
						{
							return Err(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let persisted = crate::apps::execution::models::Run::read_in(
							&mut **access.tx,
							*run_id,
							None,
						)
						.await?
						.ok_or(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?;
						// A delegated Run is fenced by its immutable admission; H does not
						// create a local execution grant for it. The File or Live Working Area
						// read below still checks current mapped-subject policy on every view.
						if persisted.node != receiver.node
							|| persisted.home_node != *sender
							|| persisted.task_id != record.task_id
							|| persisted.thread_id != description.task.thread_id
						{
							return Err(NativeError::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						work(access).await
					},
				)
				.await
			}
		}
	}

	async fn resolve(&self, host: &str) -> NativeResult<Resolved> {
		let label = label_of(host, &self.domain).ok_or(NativeError::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		let label = PreviewLabel::parse(label)?;
		// File previews were retired with the Working Area; only Live preview
		// and Browser Handover rows resolve.
		let row: Option<ResolvedRecord> = crate::database::native::query_as(
			// orm-query-exception: a scoped pool, which takes no ORM query, runs it
			&Query::select()
				.columns([
					Alias::new("id"),
					Alias::new("tenant"),
					Alias::new("kind"),
					Alias::new("live_preview_id"),
					Alias::new("handover_request_id"),
					Alias::new("target_port"),
					Alias::new("pod_host"),
				])
				.from(Alias::new("core_previews"))
				.and_where(Expr::col(Alias::new("kind")).is_in([
					"live",
					aidash_domain::preview::HANDOVER_KIND,
					aidash_domain::preview::APP_KIND,
				]))
				.and_where(Expr::col(Alias::new("label")).eq(Expr::value(label.as_str())))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&[
			"id",
			"tenant",
			"kind",
			"live_preview_id",
			"handover_request_id",
			"target_port",
			"pod_host",
		])
		.fetch_optional(
			self.store
				.pool
				.in_scope(&TenancyScope::Deployment(PREVIEW_SCOPE)),
		)
		.await?;
		let row = row.ok_or(NativeError::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		Ok(Resolved {
			tenant: row.tenant,
			preview_id: row.id,
			kind: row.kind,
			live_preview_id: row.live_preview_id,
			handover_request_id: row.handover_request_id,
			target_port: row.target_port.and_then(|port| u16::try_from(port).ok()),
			pod_host: row.pod_host,
		})
	}

	async fn exchange_native(
		&self,
		outside: &mut aidash_application::OutsideTx,
		host: &str,
		ticket: &str,
	) -> NativeResult<Exchange> {
		let preview = self.resolve(host).await?;
		let secret = PreviewSecret::parse(ticket)?;
		let scope = TenancyScope::tenant(&preview.tenant)?;
		self.store
			.pool
			.scoped_with(outside, &scope, async |tenant| {
				let consumed: Option<ConsumedTicket> = crate::database::native::query_as(
					&Query::update()
						.table(Alias::new("core_preview_tickets"))
						.value_expr(Alias::new("used_at"), Expr::cust("now()"))
						.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(secret.digest())))
						.and_where(
							Expr::col(Alias::new("preview_id")).eq(Expr::value(preview.preview_id)),
						)
						.and_where(Expr::col(Alias::new("used_at")).is_null())
						.and_where(Expr::cust("expires_at > now()"))
						.returning([
							Alias::new("preview_id"),
							Alias::new("subject"),
							Alias::new("credential_id"),
							Alias::new("origin"),
							Alias::new("peer_sender"),
							Alias::new("peer_receiver"),
							Alias::new("peer_subject"),
							Alias::new("peer_run_id"),
						])
						.to_string(PostgresQueryBuilder),
				)
				.columns(&[
					"preview_id",
					"subject",
					"credential_id",
					"origin",
					"peer_sender",
					"peer_receiver",
					"peer_subject",
					"peer_run_id",
				])
				.fetch_optional(&mut **tenant)
				.await?;
				let Some(ConsumedTicket {
					preview_id,
					subject,
					credential_id,
					origin,
					peer_sender: sender,
					peer_receiver: receiver,
					peer_subject: source,
					peer_run_id: run_id,
				}) = consumed
				else {
					return Err(NativeError::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				};
				if preview_id != preview.preview_id {
					return Err(NativeError::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				let session = PreviewSecret::generate()?;
				let expires_at = Utc::now()
					+ chrono::TimeDelta::try_seconds(aidash_domain::preview::SESSION_SECONDS)
						.expect("Preview session lifetime fits");
				let insert = Query::insert()
					.into_table(Alias::new("core_preview_sessions"))
					.columns(
						[
							"id",
							"tenant",
							"preview_id",
							"subject",
							"credential_id",
							"peer_sender",
							"peer_receiver",
							"peer_subject",
							"peer_run_id",
							"origin",
							"digest",
							"expires_at",
						]
						.map(Alias::new),
					)
					.values(vec![
						Uuid::new_v4().into(),
						preview.tenant.clone().into(),
						preview.preview_id.into(),
						subject.into(),
						credential_id.into(),
						sender.into_value(),
						receiver.into_value(),
						source.into_value(),
						run_id.into_value(),
						origin.into(),
						session.digest().into(),
						expires_at.into(),
					])
					.map_err(NativeError::Invalid)?
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&insert)
					.execute(&mut **tenant)
					.await?;
				Ok(Exchange {
					cookie: session,
					max_age: aidash_domain::preview::SESSION_SECONDS,
				})
			})
			.await
	}

	async fn served_native(&self, tenant: &str, session: Uuid, bytes: u64) -> NativeResult<()> {
		if bytes == 0 {
			return Ok(());
		}
		let query = Query::update()
			.table(Alias::new("core_preview_sessions"))
			.value_expr(
				Alias::new("served_bytes"),
				Expr::cust_with_values("served_bytes + ?", [bytes as i64]),
			)
			.value_expr(Alias::new("last_seen_at"), Expr::cust("now()"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(session)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&query)
			.execute(self.store.pool.in_scope(&TenancyScope::tenant(tenant)?))
			.await?;
		Ok(())
	}
}

impl Gateway {
	async fn live_native(
		&self,
		outside: &mut aidash_application::OutsideTx,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> NativeResult<Option<application::Proxy>> {
		let resolved = match self.resolve(host).await {
			Ok(resolved) => resolved,
			Err(NativeError::ForbiddenBecause(_)) => return Ok(None),
			Err(error) => return Err(error),
		};
		if resolved.kind == aidash_domain::preview::HANDOVER_KIND {
			return self
				.handover_native(outside, resolved, cookie)
				.await
				.map(Some);
		}
		if resolved.kind == aidash_domain::preview::APP_KIND {
			return Ok(None);
		}
		let live_id = resolved
			.live_preview_id
			.ok_or_else(|| NativeError::NotFound("preview unavailable".into()))?;
		let secret = PreviewSecret::parse(cookie)?;
		let session: Option<PreviewSessionRow> = crate::database::native::query_as(
			&Query::select()
				.columns([
					Alias::new("id"),
					Alias::new("subject"),
					Alias::new("credential_id"),
					Alias::new("origin"),
					Alias::new("expires_at"),
					Alias::new("peer_sender"),
					Alias::new("peer_receiver"),
					Alias::new("peer_subject"),
					Alias::new("peer_run_id"),
				])
				.from(Alias::new("core_preview_sessions"))
				.and_where(Expr::col(Alias::new("preview_id")).eq(Expr::value(resolved.preview_id)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(secret.digest())))
				.and_where(Expr::cust("expires_at > CURRENT_TIMESTAMP"))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&[
			"id",
			"subject",
			"credential_id",
			"origin",
			"expires_at",
			"peer_sender",
			"peer_receiver",
			"peer_subject",
			"peer_run_id",
		])
		.fetch_optional(
			self.store
				.pool
				.in_scope(&TenancyScope::tenant(&resolved.tenant)?),
		)
		.await?;
		let Some(PreviewSessionRow {
			id: session_id,
			subject,
			credential_id,
			origin,
			expires_at,
			peer_sender: sender,
			peer_receiver: receiver,
			peer_subject: source,
			peer_run_id: run_id,
		}) = session
		else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		};
		if (Session { expires_at }).accept(Utc::now()).is_err() {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		crate::database::authority_change::enter(&self.store.pool, &resolved.tenant).await;
		let live = match self
			.with_viewer_access(
				outside,
				&resolved.tenant,
				subject,
				credential_id,
				&origin,
				(sender, receiver, source, run_id),
				async |access| {
					let now = Utc::now();
					// A stop the gateway decides is committed before the request is refused:
					// returning the refusal as an error would roll the stop back with it.
					let row: CoreLivePreviews =
						crate::database::lock_order::queries::query_optional_model(
							&mut **access.tx,
							crate::database::lock_order::LockResource::CoreLivePreviews,
							vec![crate::database::lock_order::LockKey::Uuid(live_id)],
							crate::database::lock_order::LockMode::Update,
							None,
							Query::select()
								.column(reinhardt::query::ColumnRef::Asterisk)
								.from(Alias::new(CoreLivePreviews::table_name()))
								.and_where(Expr::col("id").eq(Expr::value(live_id)))
								.to_owned(),
						)
						.await?
						.ok_or(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
					let mut live = super::live_previews::domain(row)?;
					if !matches!(live.state, LiveState::Running | LiveState::Stale) {
						return Err(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::AuthorityChanged,
						));
					}
					if let Some(reason) = live.expired(now) {
						live.stopping(reason);
						CoreLivePreviews::objects()
							.save_with_executor(
								&mut **access.tx,
								&super::live_previews::to_row(&live),
							)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						return Ok(Gate::Stopped(NativeError::Conflict(
							"PREVIEW_EXPIRED".into(),
						)));
					}
					// A Node on the Run's chain did not answer its Read Recheck: hold
					// the responses back until a check is confirmed (ADR 0129).
					if live.unconfirmed_since.is_some() {
						return Err(NativeError::Conflict("PREVIEW_UNAVAILABLE".into()));
					}
					// Persist a confirmed loss of Run read authority. Transient errors do not stop the Pod.
					match authorize_live(access, live.run_id).await {
						Ok(()) => {}
						Err(
							error @ (NativeError::ForbiddenBecause(_)
							| NativeError::Unauthorized
							| NativeError::CredentialUnauthorized(_)
							| NativeError::CredentialForbidden(_)
							| NativeError::AccountSuspended { .. }
							| NativeError::NotFound(_)),
						) => {
							live.stopping(StopReason::RunAuthorityRevoked);
							CoreLivePreviews::objects()
								.save_with_executor(
									&mut **access.tx,
									&super::live_previews::to_row(&live),
								)
								.await
								.map_err(reinhardt::core::exception::Error::from)?;
							return Ok(Gate::Stopped(error));
						}
						Err(error) => return Err(error),
					}
					if activity && now - live.last_request_at >= chrono::Duration::seconds(60) {
						live.last_request_at = now;
						CoreLivePreviews::objects()
							.save_with_executor(
								&mut **access.tx,
								&super::live_previews::to_row(&live),
							)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
					}
					Ok(Gate::Serve(live))
				},
			)
			.await?
		{
			Gate::Serve(live) => live,
			Gate::Stopped(refusal) => return Err(refusal),
		};
		let pod_host = live
			.pod_host
			.clone()
			.ok_or_else(|| NativeError::NotFound("preview unavailable".into()))?;
		Ok(Some(application::Proxy {
			preview_id: live.id,
			tenant: live.tenant,
			session: session_id,
			frame_ancestor: origin,
			upstream: format!("{pod_host}:{}", live.port),
			screen_token: None,
		}))
	}
}

impl Gateway {
	/// A request to a Browser Handover screen: the session must still belong
	/// to the person at the root of the Run's chain, and the request must
	/// still be open. The Pod address and port never reach the browser.
	async fn handover_native(
		&self,
		outside: &mut aidash_application::OutsideTx,
		resolved: Resolved,
		cookie: &str,
	) -> NativeResult<application::Proxy> {
		let request_id = resolved
			.handover_request_id
			.ok_or_else(|| NativeError::NotFound("preview unavailable".into()))?;
		let port = resolved
			.target_port
			.ok_or_else(|| NativeError::NotFound("preview unavailable".into()))?;
		let secret = PreviewSecret::parse(cookie)?;
		let session: Option<PreviewSessionRow> = crate::database::native::query_as(
			&Query::select()
				.columns([
					Alias::new("id"),
					Alias::new("subject"),
					Alias::new("credential_id"),
					Alias::new("origin"),
					Alias::new("expires_at"),
					Alias::new("peer_sender"),
					Alias::new("peer_receiver"),
					Alias::new("peer_subject"),
					Alias::new("peer_run_id"),
				])
				.from(Alias::new("core_preview_sessions"))
				.and_where(Expr::col(Alias::new("preview_id")).eq(Expr::value(resolved.preview_id)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(secret.digest())))
				.and_where(Expr::cust("expires_at > CURRENT_TIMESTAMP"))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&[
			"id",
			"subject",
			"credential_id",
			"origin",
			"expires_at",
			"peer_sender",
			"peer_receiver",
			"peer_subject",
			"peer_run_id",
		])
		.fetch_optional(
			self.store
				.pool
				.in_scope(&TenancyScope::tenant(&resolved.tenant)?),
		)
		.await?;
		let Some(PreviewSessionRow {
			id: session_id,
			subject,
			credential_id,
			origin,
			expires_at,
			peer_sender: sender,
			peer_receiver: receiver,
			peer_subject: source,
			peer_run_id: run_id,
		}) = session
		else {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		};
		if (Session { expires_at }).accept(Utc::now()).is_err() {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		crate::database::authority_change::enter(&self.store.pool, &resolved.tenant).await;
		let screen_token = self
			.with_viewer_access(
				outside,
				&resolved.tenant,
				subject,
				credential_id,
				&origin,
				(sender, receiver, source, run_id),
				async |access| {
					// The cookie is not authority: the request must still be open and
					// the session's person must still be the Run's root person.
					let row = handover_request(access, request_id).await?.ok_or(
						NativeError::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
					)?;
					if root_person(&self.store, row.run_id, &resolved.tenant)
						.await?
						.as_deref() != Some(access.identity.subject.as_str())
					{
						return Err(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					if row.answered
						|| Utc::now()
							>= row.created_at
								+ chrono::Duration::seconds(
									aidash_domain::browser::HANDOVER_SECONDS,
								) {
						return Err(NativeError::Conflict("PREVIEW_EXPIRED".into()));
					}
					let screen =
						crate::apps::execution::services::human_interaction::handover_screen(
							&row.prompt,
						)?;
					Ok(screen.screen_token)
				},
			)
			.await?;
		// The address the server resolved when it issued the ticket.
		let pod_host: std::net::IpAddr = resolved
			.pod_host
			.as_deref()
			.and_then(|host| host.parse().ok())
			.ok_or_else(|| NativeError::NotFound("preview unavailable".into()))?;
		let upstream = match pod_host {
			std::net::IpAddr::V4(address) => format!("{address}:{port}"),
			std::net::IpAddr::V6(address) => format!("[{address}]:{port}"),
		};
		Ok(application::Proxy {
			preview_id: resolved.preview_id,
			tenant: resolved.tenant,
			session: session_id,
			frame_ancestor: origin,
			upstream,
			screen_token: Some(screen_token),
		})
	}
}

#[async_trait]
impl application::Authority for Gateway {
	async fn exchange(&self, host: &str, ticket: &str) -> aidash_application::Result<Exchange> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| self.exchange_native(outside, host, ticket).await,
		))
		.await
		.map_err(Into::into)
	}
	async fn view(
		&self,
		_host: &str,
		_cookie: &str,
		_path: &str,
	) -> aidash_application::Result<Page> {
		Err(aidash_application::Error::NotFound(
			"preview unavailable".into(),
		))
	}
	async fn live(
		&self,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> aidash_application::Result<Option<application::Proxy>> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| self.live_native(outside, host, cookie, activity).await,
		))
		.await
		.map_err(Into::into)
	}
	async fn served(
		&self,
		tenant: &str,
		session: Uuid,
		bytes: u64,
	) -> aidash_application::Result<()> {
		self.served_native(tenant, session, bytes)
			.await
			.map_err(Into::into)
	}
	async fn app(
		&self,
		host: &str,
		cookie: &str,
		method: &str,
		path: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppProxyTarget>> {
		let builtins = crate::apps::tenant_apps::builtins::shipped()?;
		let signing_key = self.runtime.as_ref().and_then(|f| {
			crate::apps::collections::scope_token::signing_key_from_seed(
				&f.config.transaction_seed_key,
			)
			.ok()
		});
		let cdn_allowlist = crate::apps::tenant_apps::builtins::default_cdn_allowlist();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::apps::tenant_apps::preview_authority::handle_app(
					outside,
					&self.store,
					&self.domain,
					signing_key.as_ref(),
					builtins,
					&cdn_allowlist,
					host,
					cookie,
					method,
					path,
				)
				.await
			},
		))
		.await
	}
	async fn app_events(
		&self,
		host: &str,
		cookie: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppEventStream>> {
		let builtins = crate::apps::tenant_apps::builtins::shipped()?;
		let cdn_allowlist = crate::apps::tenant_apps::builtins::default_cdn_allowlist();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::apps::tenant_apps::preview_authority::handle_app_events(
					outside,
					&self.store,
					&self.domain,
					builtins,
					&cdn_allowlist,
					host,
					cookie,
				)
				.await
			},
		))
		.await
	}
	async fn app_changes(
		&self,
		host: &str,
		cookie: &str,
		stream: &aidash_application::preview::AppEventStream,
	) -> aidash_application::Result<Box<dyn aidash_application::preview::AppChangeFeed>> {
		use aidash_application::preview::AppChangeFeed as _;
		let mut changes = AppChanges {
			gateway: self.clone(),
			host: host.to_owned(),
			cookie: cookie.to_owned(),
			stream: stream.clone(),
			position: Default::default(),
			looks: 0,
		};
		// Whatever happens after the page is told it is connected reaches it.
		changes.next().await?;
		Ok(Box::new(changes))
	}
}

/// Looks between two checks of the viewer's session, Placement and version while
/// nothing changes. A change is never told without a check after it was read.
const LOOKS_PER_CHECK: u32 = 6;

/// One open app page's changes, checked against the viewer's current authority.
struct AppChanges {
	gateway: Gateway,
	host: String,
	cookie: String,
	stream: aidash_application::preview::AppEventStream,
	position: crate::apps::tenant_apps::events_sse::Position,
	looks: u32,
}

impl AppChanges {
	/// Asks again what the viewer may look at now. It fails when that is nothing.
	async fn check(&mut self) -> aidash_application::Result<()> {
		self.looks = 0;
		self.stream = aidash_application::preview::Authority::app_events(
			&self.gateway,
			&self.host,
			&self.cookie,
		)
		.await?
		.ok_or_else(|| aidash_application::Error::NotFound("app placement not found".into()))?;
		Ok(())
	}
}

#[async_trait::async_trait]
impl aidash_application::preview::AppChangeFeed for AppChanges {
	async fn next(
		&mut self,
	) -> aidash_application::Result<Vec<aidash_application::preview::AppNotice>> {
		self.looks += 1;
		if self.looks >= LOOKS_PER_CHECK {
			self.check().await?;
		}
		let tenant = aidash_application::tenancy::TenancyScope::tenant(&self.stream.tenant)?;
		let (stream, position) = (&self.stream, &mut self.position);
		let mut notices = self
			.gateway
			.store
			.pool
			.scoped(&tenant, async |tx| {
				position.look(tx, stream, chrono::Utc::now()).await
			})
			.await?;
		if !notices.is_empty() {
			// This check begins after the changes were read. Whoever lost a Node
			// before one of them was committed is therefore not told of it.
			self.check().await?;
			notices.retain(|notice| self.stream.admits(notice));
		}
		Ok(notices)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_pod_address_is_a_unicast_address_the_gateway_may_reach() {
		assert!(usable_pod_address("10.1.2.3").is_some());
		assert!(usable_pod_address("fd00::7").is_some());
		for bad in [
			"127.0.0.1",
			"169.254.169.254",
			"0.0.0.0",
			"::1",
			"fe80::1",
			"pod.example",
			"",
		] {
			assert!(usable_pod_address(bad).is_none(), "{bad}");
		}
	}
}
