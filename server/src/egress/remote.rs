//! Signed internal HTTP route (`POST /internal/egress/v1/`) and standalone gateway
//! client [`RemoteScopes`] implementing [`EgressScopes`], [`ServiceDispatch`], and
//! [`PackageAuthority`] so `egress-gateway` running under `aidash_egress` completes all
//! resolve, budget debit, recording, external service admission, and package cache
//! operations without extra PostgreSQL table privileges (ADR 0295 Slice S5, EG1).
use super::{DurableScopes, packages::LocalPackages};
use crate::{
	Store,
	database::provider_io::try_isolated_root,
	http::ResponseBody,
	identity::crypto,
	internal::{PROOF, post_signed, verify_service},
	models::CredentialStoreVersions,
};
use aidash_application::{
	self as app,
	egress::{
		Admission, ConnectionRecord, Direction, EgressScopes, ExternalAdmission, Meter,
		RefusalTally, RequestTimes, ScopeSettings, ServiceRefusal, Transfer,
	},
	packages::{OpenDownload, Opened, PackageAuthority, SettledDownload, Verdict},
	workspace_secrets::SecretRoute,
};
use aidash_domain::{
	ForbiddenReason, TenantId,
	egress::{
		ExternalService, SERVICE_METHOD_FORBIDDEN, SERVICE_NOT_AVAILABLE, SERVICE_NOT_DECLARED,
		ScopeId,
	},
	external_operations::{Dispatch, DispatchPermit},
	ids::OperationId,
	keyless::Destination,
};
use aidash_integrations::egress::{ServiceDispatch, ServiceRequest};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, NaiveDate, Utc};
use http::{
	HeaderValue, StatusCode,
	header::{CONTENT_TYPE, RETRY_AFTER},
	request::Parts,
};
use http_body_util::{BodyExt, Full, Limited};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

/// Prefix for the internal Egress gateway route on `AIDASH_ENDPOINT`.
pub(crate) const ROUTES: &str = "/internal/egress/v1/";

const SMALL_BYTES: usize = 2 * 1024 * 1024;
const BODY_TIME: Duration = Duration::from_secs(90);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Package settlement can wait up to 600 s for inspection; allow headroom on the internal hop.
const PACKAGE_SETTLE_TIMEOUT: Duration = Duration::from_secs(620);

#[derive(Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case", deny_unknown_fields)]
enum EgressAsk {
	Resolve {
		credential: String,
	},
	AdmitConnection {
		scope: Box<ScopeSettings>,
	},
	CheckActive {
		scope: Box<ScopeSettings>,
		credential: String,
	},
	Debit {
		scope: Box<ScopeSettings>,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	},
	ReportForwarded {
		scope: Box<ScopeSettings>,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	},
	Refund {
		scope: Box<ScopeSettings>,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	},
	Record {
		record: Box<ConnectionRecord>,
	},
	RecordRefusals {
		tallies: Vec<RefusalTally>,
	},
	NotifyManyHosts {
		scope: ScopeId,
		hosts: usize,
	},
	Dispatch {
		settings: Box<ScopeSettings>,
		request: Box<ServiceRequest>,
	},
	AdmitExternal {
		credential: String,
		service: String,
		permit: Box<DispatchPermit>,
	},
	MeterCheckActive {
		settings: Box<ScopeSettings>,
		transfer: Box<Transfer>,
		request: Uuid,
		operation: OperationId,
		dispatch: Dispatch,
	},
	MeterCharge {
		settings: Box<ScopeSettings>,
		transfer: Box<Transfer>,
		request: Uuid,
		operation: OperationId,
		dispatch: Dispatch,
		direction: Direction,
		pending: usize,
		cumulative: Option<u64>,
	},
	MeterFinish {
		settings: Box<ScopeSettings>,
		transfer: Box<Transfer>,
		request: Uuid,
		operation: OperationId,
		dispatch: Dispatch,
		status: u16,
		times: RequestTimes,
		error: Option<String>,
	},
	PackageOpen {
		credential: String,
		request: Box<OpenDownload>,
	},
	PackageSettle {
		credential: String,
		done: Box<SettledDownload>,
	},
	PackageBroken {
		credential: String,
		entry: Uuid,
	},
}

#[derive(Serialize, Deserialize)]
struct SealedSecretRoute {
	tenant_id: TenantId,
	base: String,
	token: CredentialStoreVersions,
}

#[derive(Serialize, Deserialize)]
struct WireAdmission {
	permit: DispatchPermit,
	destination: Destination,
	request: Uuid,
	service: String,
	definition: ExternalService,
	expires_at: DateTime<Utc>,
	credential: Option<CredentialStoreVersions>,
	route: Option<SealedSecretRoute>,
	settings: ScopeSettings,
	transfer: Transfer,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireExternalAdmission {
	Reconnect {
		resource: String,
	},
	Admitted {
		admission: Box<WireAdmission>,
	},
	Refused {
		code: String,
		available: Vec<String>,
	},
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
enum WireError {
	Unauthorized,
	Forbidden { reason: ForbiddenReason },
	Conflict { code: String },
	Refused { code: String },
	Invalid { message: String },
	NotFound { message: String },
	Unavailable { message: String },
	ConnectionStoreUnavailable,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
enum EgressAnswer {
	Scope { scope: Box<ScopeSettings> },
	Done,
	DispatchPermit { permit: Box<DispatchPermit> },
	ExternalAdmission { admission: WireExternalAdmission },
	PackageOpened { opened: Opened },
	PackageVerdict { verdict: Verdict },
	Error { error: WireError },
}

fn wire_error(error: app::Error) -> Result<WireError, app::Error> {
	match error {
		app::Error::Unauthorized => Ok(WireError::Unauthorized),
		app::Error::ForbiddenBecause(reason) => Ok(WireError::Forbidden { reason }),
		app::Error::Conflict(code) => Ok(WireError::Conflict { code }),
		app::Error::Refused(code) => Ok(WireError::Refused { code }),
		app::Error::Invalid(message) => Ok(WireError::Invalid { message }),
		app::Error::NotFound(message) => Ok(WireError::NotFound { message }),
		app::Error::Unavailable(message) => Ok(WireError::Unavailable { message }),
		app::Error::ConnectionStoreUnavailable => Ok(WireError::ConnectionStoreUnavailable),
		other => Err(other),
	}
}

fn unwrap_error(error: WireError) -> app::Error {
	match error {
		WireError::Unauthorized => app::Error::Unauthorized,
		WireError::Forbidden { reason } => app::Error::ForbiddenBecause(reason),
		WireError::Conflict { code } => app::Error::Conflict(code),
		WireError::Refused { code } => app::Error::Refused(code),
		WireError::Invalid { message } => app::Error::Invalid(message),
		WireError::NotFound { message } => app::Error::NotFound(message),
		WireError::Unavailable { message } => app::Error::Unavailable(message),
		WireError::ConnectionStoreUnavailable => app::Error::ConnectionStoreUnavailable,
	}
}

fn static_service_code(code: &str) -> &'static str {
	match code {
		SERVICE_NOT_AVAILABLE => SERVICE_NOT_AVAILABLE,
		SERVICE_NOT_DECLARED => SERVICE_NOT_DECLARED,
		SERVICE_METHOD_FORBIDDEN => SERVICE_METHOD_FORBIDDEN,
		_ => SERVICE_NOT_AVAILABLE,
	}
}

fn told(result: app::Result<EgressAnswer>) -> app::Result<EgressAnswer> {
	match result {
		Ok(answer) => Ok(answer),
		Err(error) => match wire_error(error) {
			Ok(error) => Ok(EgressAnswer::Error { error }),
			Err(other) => Err(other),
		},
	}
}

fn reply_json(status: StatusCode, value: &Value) -> ResponseBody {
	let mut response =
		http::Response::new(Full::new(Bytes::from(value.to_string())).boxed_unsync());
	*response.status_mut() = status;
	response
		.headers_mut()
		.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
	response
}

fn refusal(error: crate::Error) -> ResponseBody {
	if !matches!(error, crate::Error::Unauthorized) && !error.is_forbidden() {
		tracing::warn!(%error, "Internal egress request failed");
	}
	let answer = error.http_response();
	let mut response = http::Response::new(Full::new(answer.body).boxed_unsync());
	*response.status_mut() = answer.status;
	*response.headers_mut() = answer.headers;
	if answer.status.is_server_error() {
		response
			.headers_mut()
			.insert(RETRY_AFTER, HeaderValue::from_static("2"));
	}
	response
}

/// Handle `POST /internal/egress/v1/` on the Aidash server.
pub(crate) async fn respond(
	store: Store,
	head: &Parts,
	body: impl crate::acp::Upload,
) -> ResponseBody {
	Box::pin(serve(store, head, body))
		.await
		.unwrap_or_else(refusal)
}

async fn serve(
	store: Store,
	head: &Parts,
	body: impl crate::acp::Upload,
) -> crate::Result<ResponseBody> {
	if head.method != "POST" || head.uri.path() != ROUTES {
		return Err(crate::Error::NotFound("Egress internal route".into()));
	}
	let bytes = tokio::time::timeout(BODY_TIME, Limited::new(body, SMALL_BYTES).collect())
		.await
		.map_err(|_| app::Error::Unavailable("The request took too long".into()))?
		.map_err(|_| app::Error::Invalid("invalid or oversized request body".into()))?
		.to_bytes();
	let proof = head
		.headers
		.get(PROOF)
		.and_then(|value| value.to_str().ok())
		.ok_or(crate::Error::Unauthorized)?;
	verify_service(&store, proof, head.uri.path(), &bytes)?;
	let ask: EgressAsk = serde_json::from_slice(&bytes)?;
	let answer = tokio::spawn(async move { told(dispatch_ask(store, ask).await) })
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))??;
	Ok(reply_json(StatusCode::OK, &json!(answer)))
}

async fn dispatch_ask(store: Store, ask: EgressAsk) -> app::Result<EgressAnswer> {
	let scopes = DurableScopes {
		store: store.clone(),
		tools: None,
	};
	match ask {
		EgressAsk::Resolve { credential } => {
			let scope = scopes.resolve(&credential).await?;
			Ok(EgressAnswer::Scope {
				scope: Box::new(scope),
			})
		}
		EgressAsk::AdmitConnection { scope } => {
			scopes.admit_connection(&scope).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::CheckActive { scope, credential } => {
			let current = scopes.check_active(&scope, &credential).await?;
			Ok(EgressAnswer::Scope {
				scope: Box::new(current),
			})
		}
		EgressAsk::Debit {
			scope,
			direction,
			cumulative,
			day,
			connection,
		} => {
			scopes
				.debit(&scope, direction, cumulative, day, connection)
				.await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::ReportForwarded {
			scope,
			connection,
			direction,
			cumulative,
			day,
		} => {
			scopes
				.report_forwarded(&scope, connection, direction, cumulative, day)
				.await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::Refund {
			scope,
			direction,
			bytes,
			day,
		} => {
			scopes.refund(&scope, direction, bytes, day).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::Record { record } => {
			scopes.record(*record).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::RecordRefusals { tallies } => {
			scopes.record_refusals(tallies).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::NotifyManyHosts { scope, hosts } => {
			scopes.notify_many_hosts(&scope, hosts).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::Dispatch { settings, request } => {
			let permit = scopes.dispatch(&settings, &request).await?;
			Ok(EgressAnswer::DispatchPermit {
				permit: Box::new(permit),
			})
		}
		EgressAsk::AdmitExternal {
			credential,
			service,
			permit,
		} => {
			let admission = try_isolated_root(move |outside| {
				Box::pin(async move {
					let (admitted, transfer, settings) = scopes
						.admit_for_wire(outside, &credential, &service, *permit)
						.await?;
					let wire = match admitted {
						ExternalAdmission::Reconnect { resource } => {
							WireExternalAdmission::Reconnect { resource }
						}
						ExternalAdmission::Refused(refusal) => WireExternalAdmission::Refused {
							code: refusal.code.into(),
							available: refusal.available,
						},
						ExternalAdmission::Admitted(box_admission) => {
							let Admission {
								permit,
								destination,
								request,
								service,
								definition,
								expires_at,
								credential,
								route,
								meter: _,
							} = *box_admission;
							let op = permit.operation_id();
							let sealed_credential = credential
								.map(|secret| {
									crypto::seal_gateway_transit(
										&store,
										settings.tenant_id,
										op,
										&secret,
									)
									.map_err(app::Error::from)
								})
								.transpose()?;
							let sealed_route = route
								.map(|route| {
									let token = crypto::seal_gateway_transit(
										&store,
										route.tenant_id,
										op,
										&route.token,
									)
									.map_err(app::Error::from)?;
									Ok::<_, app::Error>(SealedSecretRoute {
										tenant_id: route.tenant_id,
										base: route.base.into(),
										token,
									})
								})
								.transpose()?;
							WireExternalAdmission::Admitted {
								admission: Box::new(WireAdmission {
									permit,
									destination,
									request,
									service,
									definition,
									expires_at,
									credential: sealed_credential,
									route: sealed_route,
									settings,
									transfer: transfer.ok_or_else(|| {
										app::Error::Internal("missing admitted transfer".into())
									})?,
								}),
							}
						}
					};
					Ok::<_, app::Error>(EgressAnswer::ExternalAdmission { admission: wire })
				})
			})
			.await
			.map_err(|error| app::Error::Internal(error.to_string()))??;
			Ok(admission)
		}
		EgressAsk::MeterCheckActive {
			settings,
			transfer,
			request,
			operation,
			dispatch,
		} => {
			let meter = super::scopes::meter_from_wire(
				store, *settings, *transfer, request, operation, dispatch,
			);
			meter.check_active().await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::MeterCharge {
			settings,
			transfer,
			request,
			operation,
			dispatch,
			direction,
			pending,
			cumulative,
		} => {
			let meter = super::scopes::meter_from_wire(
				store, *settings, *transfer, request, operation, dispatch,
			);
			match cumulative {
				Some(total) => meter.charge_cumulative(direction, pending, total).await?,
				None => meter.charge(direction, pending).await?,
			}
			Ok(EgressAnswer::Done)
		}
		EgressAsk::MeterFinish {
			settings,
			transfer,
			request,
			operation,
			dispatch,
			status,
			times,
			error,
		} => {
			let meter = super::scopes::meter_from_wire(
				store, *settings, *transfer, request, operation, dispatch,
			);
			meter.finish(status, times, error.as_deref()).await?;
			Ok(EgressAnswer::Done)
		}
		EgressAsk::PackageOpen {
			credential,
			request,
		} => {
			let limits = super::packages::cache_policy()?;
			let packages = LocalPackages { store, limits };
			let opened = packages.open(&credential, *request).await?;
			Ok(EgressAnswer::PackageOpened { opened })
		}
		EgressAsk::PackageSettle { credential, done } => {
			let limits = super::packages::cache_policy()?;
			let packages = LocalPackages { store, limits };
			let verdict = packages.settle(&credential, *done).await?;
			Ok(EgressAnswer::PackageVerdict { verdict })
		}
		EgressAsk::PackageBroken { credential, entry } => {
			let limits = super::packages::cache_policy()?;
			let packages = LocalPackages { store, limits };
			packages.broken(&credential, entry).await?;
			Ok(EgressAnswer::Done)
		}
	}
}

/// Standalone Egress gateway client calling `POST /internal/egress/v1/` on `AIDASH_ENDPOINT`.
#[derive(Clone)]
pub(crate) struct RemoteScopes {
	store: Store,
	server: String,
	client: reqwest::Client,
	package_client: reqwest::Client,
}

impl RemoteScopes {
	pub(crate) fn new(store: Store, server: String) -> app::Result<Self> {
		crypto::require_gateway_transit(&store)?;
		let build = |timeout: Duration| {
			reqwest::Client::builder()
				.no_proxy()
				.timeout(timeout)
				.redirect(reqwest::redirect::Policy::none())
				.build()
				.map_err(|error| app::Error::Port(Box::new(error)))
		};
		Ok(Self {
			store,
			server: server.trim_end_matches('/').to_owned(),
			client: build(RPC_TIMEOUT)?,
			package_client: build(PACKAGE_SETTLE_TIMEOUT)?,
		})
	}

	async fn ask(&self, ask: &EgressAsk) -> app::Result<EgressAnswer> {
		self.ask_with(&self.client, ask).await
	}

	async fn ask_with(
		&self,
		client: &reqwest::Client,
		ask: &EgressAsk,
	) -> app::Result<EgressAnswer> {
		let answer: EgressAnswer =
			post_signed(&self.store, client, &self.server, ROUTES, ask).await?;
		match answer {
			EgressAnswer::Error { error } => Err(unwrap_error(error)),
			other => Ok(other),
		}
	}
}

fn unexpected() -> app::Error {
	app::Error::Internal("unexpected answer from internal egress route".into())
}

#[async_trait]
impl EgressScopes for RemoteScopes {
	async fn resolve(&self, credential: &str) -> app::Result<ScopeSettings> {
		match self
			.ask(&EgressAsk::Resolve {
				credential: credential.to_owned(),
			})
			.await?
		{
			EgressAnswer::Scope { scope } => Ok(*scope),
			_ => Err(unexpected()),
		}
	}

	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		permit: DispatchPermit,
	) -> app::Result<ExternalAdmission> {
		let EgressAnswer::ExternalAdmission { admission } = self
			.ask(&EgressAsk::AdmitExternal {
				credential: credential.to_owned(),
				service: service.to_owned(),
				permit: Box::new(permit),
			})
			.await?
		else {
			return Err(unexpected());
		};
		match admission {
			WireExternalAdmission::Reconnect { resource } => {
				Ok(ExternalAdmission::Reconnect { resource })
			}
			WireExternalAdmission::Refused { code, available } => {
				Ok(ExternalAdmission::Refused(ServiceRefusal {
					code: static_service_code(&code),
					available,
				}))
			}
			WireExternalAdmission::Admitted { admission } => {
				let WireAdmission {
					permit,
					destination,
					request,
					service,
					definition,
					expires_at,
					credential,
					route,
					settings,
					transfer,
				} = *admission;
				let op = permit.operation_id();
				let dispatch = permit.dispatch();
				let opened_credential = credential
					.map(|sealed| {
						crypto::open_gateway_transit(&self.store, op, &sealed)
							.map_err(app::Error::from)
					})
					.transpose()?;
				let opened_route = route
					.map(|sealed| {
						let base = reqwest::Url::parse(&sealed.base)
							.map_err(|_| app::Error::Internal("invalid broker route URL".into()))?;
						let token = crypto::open_gateway_transit(&self.store, op, &sealed.token)
							.map_err(app::Error::from)?;
						Ok::<_, app::Error>(SecretRoute {
							tenant_id: sealed.tenant_id,
							base,
							token,
						})
					})
					.transpose()?;
				let meter = Arc::new(RemoteMeter {
					remote: self.clone(),
					settings,
					transfer,
					request,
					operation: op,
					dispatch,
				});
				Ok(ExternalAdmission::Admitted(Box::new(Admission {
					permit,
					destination,
					request,
					service,
					definition,
					expires_at,
					credential: opened_credential,
					route: opened_route,
					meter,
				})))
			}
		}
	}

	async fn admit_connection(&self, scope: &ScopeSettings) -> app::Result<()> {
		match self
			.ask(&EgressAsk::AdmitConnection {
				scope: Box::new(scope.clone()),
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn check_active(
		&self,
		scope: &ScopeSettings,
		credential: &str,
	) -> app::Result<ScopeSettings> {
		match self
			.ask(&EgressAsk::CheckActive {
				scope: Box::new(scope.clone()),
				credential: credential.to_owned(),
			})
			.await?
		{
			EgressAnswer::Scope { scope } => Ok(*scope),
			_ => Err(unexpected()),
		}
	}

	async fn debit(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	) -> app::Result<()> {
		match self
			.ask(&EgressAsk::Debit {
				scope: Box::new(scope.clone()),
				direction,
				cumulative,
				day,
				connection,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn report_forwarded(
		&self,
		scope: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	) -> app::Result<()> {
		match self
			.ask(&EgressAsk::ReportForwarded {
				scope: Box::new(scope.clone()),
				connection,
				direction,
				cumulative,
				day,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn refund(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	) -> app::Result<()> {
		match self
			.ask(&EgressAsk::Refund {
				scope: Box::new(scope.clone()),
				direction,
				bytes,
				day,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn record(&self, record: ConnectionRecord) -> app::Result<()> {
		match self
			.ask(&EgressAsk::Record {
				record: Box::new(record),
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> app::Result<()> {
		match self.ask(&EgressAsk::RecordRefusals { tallies }).await? {
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn notify_many_hosts(&self, scope: &ScopeId, hosts: usize) -> app::Result<()> {
		match self
			.ask(&EgressAsk::NotifyManyHosts {
				scope: *scope,
				hosts,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}
}

#[async_trait]
impl ServiceDispatch for RemoteScopes {
	async fn dispatch(
		&self,
		settings: &ScopeSettings,
		request: &ServiceRequest,
	) -> app::Result<DispatchPermit> {
		match self
			.ask(&EgressAsk::Dispatch {
				settings: Box::new(settings.clone()),
				request: Box::new(request.clone()),
			})
			.await?
		{
			EgressAnswer::DispatchPermit { permit } => Ok(*permit),
			_ => Err(unexpected()),
		}
	}
}

#[async_trait]
impl PackageAuthority for RemoteScopes {
	async fn open(&self, credential: &str, ask: OpenDownload) -> app::Result<Opened> {
		match self
			.ask(&EgressAsk::PackageOpen {
				credential: credential.to_owned(),
				request: Box::new(ask),
			})
			.await?
		{
			EgressAnswer::PackageOpened { opened } => Ok(opened),
			_ => Err(unexpected()),
		}
	}

	async fn settle(&self, credential: &str, done: SettledDownload) -> app::Result<Verdict> {
		match self
			.ask_with(
				&self.package_client,
				&EgressAsk::PackageSettle {
					credential: credential.to_owned(),
					done: Box::new(done),
				},
			)
			.await?
		{
			EgressAnswer::PackageVerdict { verdict } => Ok(verdict),
			_ => Err(unexpected()),
		}
	}

	async fn broken(&self, credential: &str, entry: Uuid) -> app::Result<()> {
		match self
			.ask(&EgressAsk::PackageBroken {
				credential: credential.to_owned(),
				entry,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}
}

#[derive(Clone)]
struct RemoteMeter {
	remote: RemoteScopes,
	settings: ScopeSettings,
	transfer: Transfer,
	request: Uuid,
	operation: OperationId,
	dispatch: Dispatch,
}

#[async_trait]
impl Meter for RemoteMeter {
	async fn check_active(&self) -> app::Result<()> {
		match self
			.remote
			.ask(&EgressAsk::MeterCheckActive {
				settings: Box::new(self.settings.clone()),
				transfer: Box::new(self.transfer.clone()),
				request: self.request,
				operation: self.operation,
				dispatch: self.dispatch,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn charge(&self, direction: Direction, bytes: usize) -> app::Result<()> {
		match self
			.remote
			.ask(&EgressAsk::MeterCharge {
				settings: Box::new(self.settings.clone()),
				transfer: Box::new(self.transfer.clone()),
				request: self.request,
				operation: self.operation,
				dispatch: self.dispatch,
				direction,
				pending: bytes,
				cumulative: None,
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn charge_cumulative(
		&self,
		direction: Direction,
		pending: usize,
		cumulative: u64,
	) -> app::Result<()> {
		match self
			.remote
			.ask(&EgressAsk::MeterCharge {
				settings: Box::new(self.settings.clone()),
				transfer: Box::new(self.transfer.clone()),
				request: self.request,
				operation: self.operation,
				dispatch: self.dispatch,
				direction,
				pending,
				cumulative: Some(cumulative),
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}

	async fn finish(
		&self,
		status: u16,
		times: RequestTimes,
		error: Option<&str>,
	) -> app::Result<()> {
		match self
			.remote
			.ask(&EgressAsk::MeterFinish {
				settings: Box::new(self.settings.clone()),
				transfer: Box::new(self.transfer.clone()),
				request: self.request,
				operation: self.operation,
				dispatch: self.dispatch,
				status,
				times,
				error: error.map(str::to_owned),
			})
			.await?
		{
			EgressAnswer::Done => Ok(()),
			_ => Err(unexpected()),
		}
	}
}
