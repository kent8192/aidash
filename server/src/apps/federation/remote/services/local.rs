//! Federation inside one process (ADR 0064). A request to a Node of this
//! Deployment never leaves it: the same `accept` that decides a request off
//! the wire decides it here, with `Proof::InProcess` in place of a token, and
//! the same service function that the HTTP view calls answers it. Nothing but
//! this module builds `Proof::InProcess`.
//!
//! The sender, its Node and the subject it acts for are what the server
//! already authenticated: the `Route` was resolved from the caller's own Tenant
//! and policy. The caller's transaction can be open while this runs: a Read
//! dependency check asks the other Nodes of this Deployment inside the reader's
//! authority (#751). Such a check stops after 10 seconds, so a saturated
//! connection pool ends in "cannot confirm" and not in a hang. An authority that
//! holds the Tenant's policy row exclusively asks nobody, because the peer's own
//! shared lock would wait on it. One that holds the Deployment's distribution
//! lock shares it with the peer it asks (`database::native::distribution`),
//! because a shared request of the peer's own would queue behind a writer that
//! waits for the lock its caller holds. So nothing here may wait for work that
//! this request's own caller is holding up.
//!
//! Like a request off the wire, this one runs on its own task: the caller's task
//! already holds its one `OutsideTx` root, and maybe its one transaction, and
//! the peer opens its own (ADR 0234). It stays held to what the caller is held
//! to: a Configurator call keeps its restriction inside the peer.
use crate::{
	Error, Result,
	apps::federation::transactions::{
		Share, serializers::authority::Preflight, services::protocol::Transactions,
	},
	database::visibility::VisibilityEpoch,
	federation::Federation,
};
use aidash_application::federation::inbound::{Admitted, Inbound, Proof, RequestDigest};
use aidash_domain::{federation::route::Route, semantic::Failure};
use http::HeaderMap;
use reinhardt::Response;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::pin::Pin;
use uuid::Uuid;

/// What a handler answered, in the terms the transport ports use for both paths.
pub(crate) struct Outcome {
	pub status: u16,
	pub body: Value,
	pub semantic_reason: Option<Failure>,
	pub execution_refusal: Option<aidash_domain::federation::execution::Refusal>,
	pub transaction_pending: bool,
	pub policy_busy: Option<u64>,
	pub run_message_pending: bool,
}

impl Outcome {
	fn ok<T: Serialize>(value: &T) -> Self {
		match serde_json::to_value(value) {
			Ok(body) => Self {
				status: 200,
				body,
				semantic_reason: None,
				execution_refusal: None,
				transaction_pending: false,
				policy_busy: None,
				run_message_pending: false,
			},
			Err(error) => Error::from(error).into(),
		}
	}
}

impl From<Error> for Outcome {
	fn from(error: Error) -> Self {
		response(error.http_response())
	}
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
	headers
		.get(name)
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned)
}

/// The same fields the HTTP client reads off a response.
fn response(response: Response) -> Outcome {
	Outcome {
		status: response.status.as_u16(),
		// As the HTTP client does: the specific cause first, then the reason
		// established peers read.
		semantic_reason: ["x-aidash-semantic-cause", "x-aidash-semantic-reason"]
			.into_iter()
			.filter_map(|name| header(&response.headers, name))
			.find_map(|reason| serde_json::from_value(json!(reason)).ok()),
		execution_refusal: header(&response.headers, "x-aidash-execution-refusal")
			.as_deref()
			.and_then(aidash_domain::federation::execution::Refusal::from_header),
		transaction_pending: header(&response.headers, "x-aidash-transaction-pending")
			.is_some_and(|value| value == "1"),
		policy_busy: header(&response.headers, "x-aidash-policy-busy")
			.and_then(|value| value.parse().ok()),
		run_message_pending: response
			.headers
			.contains_key("x-aidash-run-message-pending"),
		body: serde_json::from_slice(&response.body).unwrap_or(Value::Null),
	}
}

fn respond<T: Serialize>(result: Result<T>) -> Outcome {
	match result {
		Ok(value) => Outcome::ok(&value),
		Err(error) => error.into(),
	}
}

fn decode<T: DeserializeOwned>(body: Option<&Value>) -> Result<T> {
	serde_json::from_value(body.cloned().unwrap_or(Value::Null))
		.map_err(|_| Error::Invalid("invalid JSON request".into()))
}

fn uuid(segment: &str) -> Result<Uuid> {
	Uuid::parse_str(segment).map_err(|_| Error::Invalid("invalid identifier".into()))
}

/// Decode the request body or answer 400, like the HTTP extractor.
macro_rules! input {
	($body:expr, $ty:ty) => {
		match decode::<$ty>($body) {
			Ok(value) => value,
			Err(error) => return error.into(),
		}
	};
}

/// The same as `input!`, then the validation the view runs before its service.
macro_rules! checked {
	($body:expr, $ty:ty) => {{
		let value = input!($body, $ty);
		if let Err(error) = crate::http::validate(&value) {
			return error.into();
		}
		value
	}};
}

macro_rules! id {
	($segment:expr) => {
		match uuid($segment) {
			Ok(id) => id,
			Err(error) => return error.into(),
		}
	};
}

/// Answer `method path` at the Node `route.target` for the sender `route`
/// names. A refusal is the same status the wire would answer.
pub(crate) async fn call(
	f: &Federation,
	route: &Route,
	method: &str,
	path: &str,
	body: Option<&Value>,
) -> Result<Outcome> {
	let (f, route, body) = (f.clone(), route.clone(), body.cloned());
	let (method, path) = (method.to_owned(), path.to_owned());
	// The answer runs on a task of its own: the caller may hold a transaction,
	// as over the wire. Each arm lends the token as its route's view does.
	let answered = crate::database::provider_io::try_isolated_task_scoped(async move {
		answer(&f, &route, &method, &path, body.as_ref()).await
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	answered.apply_refusal_note();
	answered.value
}

async fn answer(
	f: &Federation,
	route: &Route,
	method: &str,
	path: &str,
	body: Option<&Value>,
) -> Result<Outcome> {
	let bytes = body
		.map(serde_json::to_vec)
		.transpose()?
		.unwrap_or_default();
	let request = RequestDigest {
		method,
		path,
		body: &bytes,
	};
	let inbound = Inbound {
		receiver: route.target.clone(),
		sender: route.sender.clone(),
		subject: route.subject.clone().unwrap_or_default(),
		proof: Proof::InProcess,
	};
	let admitted =
		match rooted(async |outside| super::inbound::accept(outside, inbound, &request, f).await)
			.await
		{
			Ok(admitted) => admitted,
			Err(error) => return Ok(error.into()),
		};
	// Visibility fences atomic transactions for everything except their own
	// protocol, as the peer routes do over HTTP.
	let _visibility = if super::inbound::is_transaction_protocol(&request) {
		None
	} else {
		match rooted(async |outside| VisibilityEpoch::begin_for(outside, &f.store, "peer").await)
			.await
		{
			Ok(visibility) => Some(visibility),
			Err(error) => return Ok(error.into()),
		}
	};
	let dispatch_path = path.split_once('?').map_or(path, |(path, _)| path);
	Ok(dispatch(f, admitted, method, dispatch_path, body, &request).await)
}

/// Build a route's future on this function's frame and move it to the heap.
/// Built inline, an unoptimized `dispatch` keeps every route's future on its
/// own poll frame, about 1 MiB of a debug stack under each in-process peer
/// request (#645).
#[inline(never)]
fn boxed<'a, F: Future + Send + 'a>(
	future: impl FnOnce() -> F,
) -> Pin<Box<dyn Future<Output = F::Output> + Send + 'a>> {
	Box::pin(future())
}

/// What a route's view does around a service that takes the token.
async fn rooted<T>(work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> T) -> T {
	crate::database::run_owner(crate::database::run_root(work)).await
}

/// One arm per peer route, calling what the route's view calls.
async fn dispatch(
	f: &Federation,
	admitted: Admitted,
	method: &str,
	path: &str,
	body: Option<&Value>,
	request: &RequestDigest<'_>,
) -> Outcome {
	use crate::apps::identity::serializers::{
		peer::DiscoveryInput, peer_admission, peer_execution::InspectInput, peer_reads,
		remote::VerifyInput,
	};
	use crate::authorization::{peer as identity_peer, remote::execution as remote_execution};
	let f = f.clone();
	let segments = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
	match (method, segments.as_slice()) {
		("POST", ["scoped", "execution", "admissions"]) => {
			let input = checked!(body, peer_admission::Input);
			let service = crate::apps::identity::peer::admission::PeerAdmissions { runtime: f };
			respond(
				boxed(|| {
					rooted(async move |outside| service.admit(outside, admitted, input).await)
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "admissions", id, "verify"]) => {
			let id = id!(id);
			let service = crate::apps::identity::peer::admission::PeerAdmissions { runtime: f };
			respond(
				boxed(|| rooted(async move |outside| service.verify(outside, admitted, id).await))
					.await,
			)
		}
		("POST", ["scoped", "execution", "admissions", id, "activate"]) => {
			let id = id!(id);
			let input = checked!(body, peer_admission::Input);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						identity_peer::admission::activate(outside, f, admitted, id, input).await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "admissions", id, "control"]) => {
			let id = id!(id);
			let input = checked!(body, peer_admission::RemoteExecutionControlInput);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						identity_peer::admission::control(outside, f, admitted, id, input, request)
							.await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "admissions", id, "messages"]) => {
			let id = id!(id);
			let input = checked!(body, peer_admission::MessageInput);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						identity_peer::admission::message(outside, f, admitted, id, input).await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "status"]) => {
			let input = checked!(body, peer_admission::Input);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						identity_peer::admission::status(outside, f, admitted, input).await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "inspect"]) => {
			let input = input!(body, InspectInput);
			let service = crate::apps::identity::peer::execution::PeerExecution { runtime: f };
			respond(boxed(|| service.inspect(admitted, input)).await)
		}
		("POST", ["scoped", "execution", "topology-migrations", "prepare"]) => {
			let input = input!(
				body,
				aidash_domain::topology::migration::nodes::PrepareRequest
			);
			respond(
				boxed(|| {
					crate::apps::identity::services::execution::conductor::migration::nodes::handle_prepare(
						f,
						admitted,
						input,
					)
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "topology-migrations", "apply"]) => {
			let input = input!(
				body,
				aidash_domain::topology::migration::nodes::ApplyDecisionRequest
			);
			respond(
				boxed(|| {
					crate::apps::identity::services::execution::conductor::migration::nodes::handle_apply_decision(
						f,
						admitted,
						input,
					)
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "topology-migrations", "outcome"]) => {
			let input = input!(
				body,
				aidash_domain::topology::migration::nodes::RereadRequest
			);
			respond(
				boxed(|| {
					crate::apps::identity::services::execution::conductor::migration::nodes::handle_reread(
						f, admitted, input,
					)
				})
				.await,
			)
		}
		("POST", ["scoped", "previews", "tickets"]) => {
			let input = input!(body, aidash_domain::federation::preview::TicketRequest);
			respond(
				boxed(|| {
					crate::apps::execution::capabilities::services::federation_previews::issue(
						f, admitted, input,
					)
				})
				.await,
			)
		}
		("POST", ["scoped", "previews", "inspect"]) => {
			let input = input!(body, aidash_domain::federation::preview::InspectRequest);
			respond(
				boxed(|| {
					crate::apps::execution::capabilities::services::federation_previews::inspect(
						f, admitted, input,
					)
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "commands"]) => {
			let input = checked!(body, remote_execution::commands::Input);
			respond(boxed(|| remote_execution::commands::handle(f, admitted, input)).await)
		}
		("POST", ["scoped", "execution", "deliveries", "prepare"]) => {
			let input = checked!(body, remote_execution::commands::DeliveryOpen);
			let result = match crate::database::provider_io::try_isolated_root(move |outside| {
				Box::pin(remote_execution::commands::delivery_prepare(
					outside, f, admitted, input,
				))
			})
			.await
			{
				Ok(result) => result,
				Err(error) => Err(Error::Conflict(error.to_string())),
			};
			respond(result)
		}
		("POST", ["scoped", "execution", "deliveries", "chunks"]) => {
			let input = checked!(body, remote_execution::commands::DeliveryChunk);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						remote_execution::commands::delivery_chunk(outside, f, admitted, input)
							.await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "execution", "deliveries", "commit"]) => {
			let input = checked!(body, remote_execution::commands::DeliveryOpen);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						remote_execution::commands::delivery_commit(outside, f, admitted, input)
							.await
					})
				})
				.await,
			)
		}
		("POST", ["thread-attachment", "1", "fetch"]) => {
			let input = checked!(body, remote_execution::commands::AttachmentInput);
			respond(
				boxed(|| remote_execution::commands::thread_attachment(f, admitted, input)).await,
			)
		}
		("POST", ["scoped", "execution", "grants", "activation"]) => {
			let input = input!(body, VerifyInput);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						remote_execution::activation_binding(outside, f, admitted, input).await
					})
				})
				.await,
			)
		}
		(
			"POST",
			[
				"scoped",
				"execution",
				"grants",
				operation @ ("describe" | "verify" | "snapshot"),
			],
		) => {
			let input = input!(body, VerifyInput);
			let service = crate::apps::identity::remote::RemoteGrants { runtime: f };
			match *operation {
				"describe" => respond(
					boxed(|| {
						rooted(async move |outside| {
							service.describe(outside, admitted, input).await
						})
					})
					.await,
				),
				"verify" => respond(boxed(|| service.verify(admitted, input)).await),
				_ => respond(boxed(|| service.snapshot(admitted, input)).await),
			}
		}
		("POST", ["scoped", "registry", "verify"]) => {
			let input = input!(body, peer_reads::VerifyInput);
			let service = crate::apps::identity::peer::reads::PeerReads { runtime: f };
			respond(boxed(|| service.verify(admitted, input)).await)
		}
		("POST", ["scoped", "dependencies", "verify"]) => {
			let input = input!(body, crate::apps::identity::peer::dependencies::Input);
			respond(
				boxed(|| crate::apps::identity::peer::dependencies::verify(f, admitted, input))
					.await,
			)
		}
		("POST", ["scoped", "task-models"]) => {
			let input = input!(body, aidash_domain::registry::EntityRef);
			respond(boxed(|| identity_peer::task_models_for(f, admitted, input)).await)
		}
		("POST", ["scoped", "discover"]) => {
			let input = input!(body, DiscoveryInput);
			respond(boxed(|| identity_peer::discover_for(f, admitted, input)).await)
		}
		// The view reads no body: the sender is the whole question (ADR 0139).
		("POST", ["scoped", "tools", "discover"]) => {
			respond(boxed(|| identity_peer::tools_discover_for(f, admitted)).await)
		}
		("POST", ["scoped", "semantic", "query"]) => {
			let input = input!(body, crate::semantic::remote::Operation);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						crate::authorization::remote::semantic::search(outside, f, admitted, input)
							.await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "semantic", "verify-operation"]) => {
			let input = input!(body, crate::semantic::remote::Operation);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						identity_peer::semantic::verify_operation(outside, f, admitted, input).await
					})
				})
				.await,
			)
		}
		// An event for a Duty's `node_event` trigger from another Node of this
		// Deployment (#1013), as the `duty-node-event` view handles it.
		("POST", ["scoped", "duty-events"]) => {
			use crate::apps::workspaces::{
				serializers::duties::NodeEventInput, services::duty_events::receive_from_node,
			};
			let input = input!(body, NodeEventInput);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						receive_from_node(
							outside,
							&f,
							admitted,
							input.trigger_id,
							input.payload,
							input.cause,
						)
						.await
					})
				})
				.await,
			)
		}
		(
			"POST",
			[
				"scoped",
				"generation",
				operation @ ("cancel" | "describe" | "prepare"),
			],
		) => {
			use crate::generation::foreign;
			let input = input!(body, foreign::Reference);
			match *operation {
				"cancel" => respond(
					boxed(|| {
						rooted(async move |outside| {
							foreign::cancel_at(outside, f, admitted, input).await
						})
					})
					.await,
				),
				"describe" => respond(
					boxed(|| {
						rooted(async move |outside| {
							foreign::describe(outside, f, admitted, input).await
						})
					})
					.await,
				),
				_ => respond(boxed(|| foreign::prepare(f, admitted, input)).await),
			}
		}
		("POST", ["scoped", "usage", "finalize"]) => {
			use crate::generation::remote::{dispatch, protocol};
			let input = input!(body, dispatch::FinalizeInput);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						protocol::finalize(outside, f, admitted, input).await
					})
				})
				.await,
			)
		}
		("POST", ["scoped", "usage", operation @ ("reserve" | "verify")]) => {
			use crate::generation::remote::{dispatch, protocol};
			let input = input!(body, dispatch::Input);
			match *operation {
				"reserve" => respond(
					boxed(|| {
						rooted(async move |outside| {
							protocol::reserve(outside, f, admitted, input).await
						})
					})
					.await,
				),
				_ => respond(
					boxed(|| {
						rooted(async move |outside| {
							protocol::verify(outside, f, admitted, input).await
						})
					})
					.await,
				),
			}
		}
		(
			"POST",
			[
				"transactions",
				operation @ ("reserve" | "prepare" | "finish"),
			],
		) => {
			let manifest = input!(body, Share);
			let service = Transactions::for_peers(f);
			match *operation {
				"reserve" => respond(
					boxed(|| {
						rooted(async move |outside| {
							service.reserve(outside, admitted, manifest).await
						})
					})
					.await,
				),
				"prepare" => respond(
					boxed(|| {
						rooted(async move |outside| {
							service.prepare(outside, admitted, manifest).await
						})
					})
					.await,
				),
				_ => respond(
					boxed(|| {
						rooted(async move |outside| {
							service.finish(outside, admitted, manifest).await
						})
					})
					.await,
				),
			}
		}
		("POST", ["transactions", operation @ ("preflight" | "access")]) => {
			let input = input!(body, Preflight);
			let service = Transactions::for_peers(f);
			match *operation {
				"preflight" => respond(boxed(|| service.preflight(admitted, input)).await),
				_ => respond(
					boxed(|| {
						rooted(async move |outside| {
							service.read_access(outside, admitted, input).await
						})
					})
					.await,
				),
			}
		}
		("GET", ["transactions", id, "decision"]) => {
			let id = id!(id);
			let service = Transactions::for_peers(f);
			respond(
				boxed(|| {
					rooted(async move |outside| service.decision(outside, admitted, id).await)
				})
				.await,
			)
		}
		("GET", ["transactions", id, "authority"]) => {
			let id = id!(id);
			let service = Transactions::for_peers(f);
			respond(
				boxed(|| {
					rooted(async move |outside| {
						service.authority_ticket(outside, admitted, id).await
					})
				})
				.await,
			)
		}
		_ => Error::NotFound("not found".into()).into(),
	}
}

/// The error an atomic transaction RPC maps a status to, the same for either
/// path.
pub(crate) fn classify_transaction<T: DeserializeOwned>(
	outcome: Outcome,
) -> aidash_application::Result<T> {
	use aidash_application::Error as E;
	let status = outcome.status;
	if (200..300).contains(&status) {
		return serde_json::from_value(outcome.body).map_err(Into::into);
	}
	let label = http::StatusCode::from_u16(status)
		.map(|status| status.to_string())
		.unwrap_or_else(|_| status.to_string());
	Err(match status {
		400 | 422 | 404 | 405 => {
			E::Invalid(format!("transaction participant rejected request: {label}"))
		}
		401 => E::Unauthorized,
		403 => E::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
		409 => E::Conflict("transaction participant rejected its state precondition".into()),
		503 if outcome.transaction_pending => E::TransactionPending,
		_ => E::upstream(
			aidash_application::upstream::Service::Federation,
			"call transaction participant",
			format!("transaction participant returned {label}"),
		),
	})
}

#[cfg(test)]
impl Federation {
	/// A runtime over a test database, with no provider or peer configured.
	pub(crate) fn fixture(store: crate::store::Store) -> Self {
		let deployment = store.deployment.clone();
		let registry = crate::registry::Registry::new(store.pool.clone(), &deployment).unwrap();
		let config = crate::config::Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			deployment,
			endpoint: "http://localhost:8080".into(),
			database_url: "postgres://localhost/test".into(),
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
			nats_url: "nats://localhost:4222".into(),
			web_dir: "web/dist".into(),
			lease_seconds: 30,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			demo_data: false,
			oidc: None,
			sign_in: None,
			marketplace: crate::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			federation: true,
			deployment_key: None,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		};
		Self {
			sandbox: Default::default(),
			store,
			registry,
			config,
			client: reqwest::Client::new(),
			notify: std::sync::Arc::new(tokio::sync::Notify::new()),
		}
	}
}
