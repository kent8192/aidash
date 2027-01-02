//! The model requests of External Agents, which the Egress gateway forwards with the key of a
//! Connection. The gateway may read a Connection but no shared work, so the server admits and
//! settles each request for it.
use super::*;
use crate::{identity::crypto, models::CredentialStoreVersions};
use aidash_capability::workspace_secret::Attach;
use aidash_domain::{
	ForbiddenReason,
	ids::ConnectionId,
	keyless::{Destination, PermittedOrigins, destination},
	provider::usage::{ProviderCost, ReportedUsage, UsageOutcome, parse_nanocredits},
	provider_credentials::Provider,
};
use aidash_harness::acp::{self, GrantPayer};
use aidash_integrations::{
	egress::{ExternalAgentAuthority, ExternalAgentGatewayAdmission, ModelApi, ModelCall},
	openrouter::{CatalogModel, OpenRouterCatalog},
};
use app::{
	provider_access::{Context as AccessContext, ProviderAccess as _, Source as AccessSource},
	registry::Subscription,
	workspace_secrets::{SecretCall, endpoint_destination},
};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use std::time::Instant;
use tokio::sync::Mutex;

const PROOF: &str = "x-aidash-gateway-proof";
const PRICES_LAST: Duration = Duration::from_secs(3600);
/// How long to wait before the prices are asked for again after an error.
const PRICES_RETRY: Duration = Duration::from_secs(60);

/// Where the harness of `turn` sends its model requests, and with which token.
pub(super) fn address(
	store: &Store,
	runner: &Runner,
	tenant: TenantId,
	turn: &acp::Turn,
) -> app::Result<(String, SecretString)> {
	let (auth, operation) = (turn.authority, turn.operation);
	let origin = runner
		.external_agents()?
		.gateway(tenant, auth.workspace_id)?;
	let url = ModelApi::from(turn.agent.harness).base_url(origin, operation);
	let token = tokens::of_run(store, tokens::Purpose::Gateway, tenant, auth, operation)?;
	Ok((url, token))
}

/// The proxy through which an ACP harness reaches the hosts that its Workspace allows plus its
/// own `vendor_hosts` (`aidash-harness-v1`). `None` if this Deployment has no gateway: a Pod then
/// only has the way to the vendors that its operator set up.
pub(super) fn proxy(
	store: &Store,
	runner: &Runner,
	tenant: TenantId,
	auth: RunAuthority,
) -> app::Result<Option<SecretString>> {
	let Ok(origin) = runner.external_agents()?.gateway(tenant, auth.workspace_id) else {
		return Ok(None);
	};
	let credential = crate::egress::issue_for_harness(store, tenant, auth)?;
	let invalid = || app::Error::Internal("invalid address of the Egress gateway".into());
	let mut url = reqwest::Url::parse(origin).map_err(|_| invalid())?;
	url.set_username("aidash").map_err(|()| invalid())?;
	url.set_password(Some(credential.expose_secret()))
		.map_err(|()| invalid())?;
	Ok(Some(url.as_str().trim_end_matches('/').into()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case", deny_unknown_fields)]
enum Ask {
	Admit {
		api: String,
		token: String,
		/// `None` for a question that costs nothing.
		attempt: Option<AttemptId>,
	},
	Active {
		authority: RunAuthority,
	},
	Settle {
		authority: RunAuthority,
		attempt: AttemptId,
		outcome: Box<Settled>,
	},
	RejectedSubscription {
		authority: RunAuthority,
		generation: i64,
	},
}

/// [`UsageOutcome`] on the wire.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Settled {
	Completed { usage: ReportedUsage },
	Rejected { class: String },
	Unknown,
}

impl From<&UsageOutcome> for Settled {
	fn from(outcome: &UsageOutcome) -> Self {
		match outcome.clone() {
			UsageOutcome::Completed(usage) => Self::Completed { usage },
			UsageOutcome::Rejected { class } => Self::Rejected { class },
			UsageOutcome::Unknown => Self::Unknown,
		}
	}
}

impl From<Settled> for UsageOutcome {
	fn from(outcome: Settled) -> Self {
		match outcome {
			Settled::Completed { usage } => Self::Completed(usage),
			Settled::Rejected { class } => Self::Rejected { class },
			Settled::Unknown => Self::Unknown,
		}
	}
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Paid {
	Connection {
		connection_id: ConnectionId,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		access: Option<CredentialStoreVersions>,
	},
	Subscription {
		access: CredentialStoreVersions,
	},
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
enum Told {
	Admitted {
		tenant_id: TenantId,
		authority: RunAuthority,
		payer: Box<Paid>,
		destination: String,
		expires_at: DateTime<Utc>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		subscription_generation: Option<i64>,
	},
	Done,
	Unauthorized,
	Forbidden,
	SecretUnavailable,
}

/// What the gateway sends about `outcome`.
#[cfg(test)]
pub(super) fn settled(outcome: &UsageOutcome) -> Value {
	json!(Settled::from(outcome))
}

/// Tell the gateway why. Any other error is this side's own, and the gateway asks again.
fn told(result: app::Result<Told>) -> app::Result<Told> {
	match result {
		Err(app::Error::Unauthorized) => Ok(Told::Unauthorized),
		// A rule of the shared work, such as that its Task or Run has ended.
		Err(app::Error::ToolRefused(_)) => Ok(Told::Forbidden),
		Err(app::Error::Invalid(code)) if code == "secret_unavailable" => {
			Ok(Told::SecretUnavailable)
		}
		Err(error) if error.is_forbidden() => Ok(Told::Forbidden),
		result => result,
	}
}

async fn answer(
	store: &Store,
	outside: &mut OutsideTx,
	operation: OperationId,
	ask: Ask,
) -> app::Result<Told> {
	match ask {
		Ask::Admit {
			api,
			token,
			attempt,
		} => {
			let claims = tokens::verify_run(store, tokens::Purpose::Gateway, &token, operation)?;
			let forbidden = || app::Error::ForbiddenBecause(ForbiddenReason::WrongScope);
			let api = ModelApi::parse(&api).ok_or_else(forbidden)?;
			let auth = claims.authority();
			let is_own = store
				.read_workspace(outside, auth.workspace_id, move |state, now| {
					let turn = acp::turn(state, auth, operation, now)?;
					Ok(ModelApi::from(turn.agent.harness) == api)
				})
				.await?;
			if !is_own {
				return Err(forbidden());
			}
			let grant = acp::admit_request(outside, store, auth, operation, attempt).await?;
			let (payer, subscription_generation) = match grant.payer {
				GrantPayer::Connection(connection_id) => {
					if store.connection_broker.is_some() {
						// Cloud / Dedicated: gateway routes through the Tenant Secret Broker.
						(
							Paid::Connection {
								connection_id,
								access: None,
							},
							None,
						)
					} else {
						// SelfHosted PostgreSQL Store (ADR 0295 H-R2-04): resolve on the server
						// and seal in transit using the domain-separated gateway transit key so
						// standalone `egress-gateway` never needs `AIDASH_PROVIDER_STORE_MASTER_KEY`.
						let sealed = match resolve_connection_key(
							store,
							outside,
							claims.tenant_id,
							connection_id,
							api,
							&grant.destination,
						)
						.await
						.and_then(|key| {
							crypto::seal_gateway_transit(store, claims.tenant_id, operation, &key)
								.map_err(app::Error::from)
						}) {
							Ok(sealed) => sealed,
							Err(error) => {
								tracing::warn!(
									%error,
									%operation,
									"No Connection key for External Agent gateway request"
								);
								if let Some(attempt) = attempt {
									let _ = acp::settle_request(
										outside,
										store,
										auth,
										attempt,
										UsageOutcome::not_dispatched(),
									)
									.await;
								}
								return Err(app::Error::Invalid("secret_unavailable".into()));
							}
						};
						(
							Paid::Connection {
								connection_id,
								access: Some(sealed),
							},
							None,
						)
					}
				}
				GrantPayer::Subscription(subscription) => {
					let resolved = resolve_subscription_token(
						store,
						outside,
						claims.tenant_id,
						auth,
						subscription,
					)
					.await;
					let (token, cred_generation) = match resolved {
						Ok(resolved) => resolved,
						Err(error) => {
							tracing::warn!(
								%error,
								%operation,
								"No subscription token for External Agent gateway request"
							);
							if let Some(attempt) = attempt {
								let _ = acp::settle_request(
									outside,
									store,
									auth,
									attempt,
									UsageOutcome::not_dispatched(),
								)
								.await;
							}
							return Err(app::Error::Invalid("secret_unavailable".into()));
						}
					};
					// M-R2-07: Never silently drop generation tracking errors; fail closed and
					// release the reserved attempt if the initial generation cannot be recorded.
					if let Some(generation) = cred_generation
						&& let Err(error) = acp::record_subscription_generation(
							outside, store, auth, operation, generation,
						)
						.await
					{
						if let Some(attempt) = attempt {
							let _ = acp::settle_request(
								outside,
								store,
								auth,
								attempt,
								UsageOutcome::not_dispatched(),
							)
							.await;
						}
						return Err(error);
					}
					let sealed =
						crypto::seal_gateway_transit(store, claims.tenant_id, operation, &token)?;
					(Paid::Subscription { access: sealed }, cred_generation)
				}
			};
			Ok(Told::Admitted {
				tenant_id: claims.tenant_id,
				authority: auth,
				payer: Box::new(payer),
				destination: grant.destination,
				expires_at: grant.expires_at,
				subscription_generation,
			})
		}
		Ask::Active { authority } => {
			store
				.read_workspace(outside, authority.workspace_id, move |state, now| {
					acp::turn(state, authority, operation, now)
				})
				.await?;
			Ok(Told::Done)
		}
		Ask::Settle {
			authority,
			attempt,
			outcome,
		} => {
			let mut outcome = UsageOutcome::from(*outcome);
			if let UsageOutcome::Completed(usage) = &mut outcome
				&& usage.cost.is_none()
			{
				let prices = outside.exclusive(async || prices().await).await;
				usage.cost = cost(usage, &prices).map(|nanocredits| ProviderCost {
					nanocredits,
					upstream_nanocredits: None,
				});
			}
			acp::settle_request(outside, store, authority, attempt, outcome).await?;
			Ok(Told::Done)
		}
		Ask::RejectedSubscription {
			authority,
			generation,
		} => {
			acp::record_rejected_subscription_generation(
				outside, store, authority, operation, generation,
			)
			.await?;
			Ok(Told::Done)
		}
	}
}

/// Answer the gateway. Its proof covers the whole request.
pub(super) async fn serve(
	store: Store,
	head: &Parts,
	operation: OperationId,
	tail: &[&str],
	body: impl Upload,
) -> crate::Result<ResponseBody> {
	if head.method != "POST" || !tail.is_empty() {
		return Err(no_route());
	}
	let body = collect(body, SMALL_BYTES).await?;
	let proof = head
		.headers
		.get(PROOF)
		.and_then(|value| value.to_str().ok())
		.ok_or(crate::Error::Unauthorized)?;
	tokens::verify_service(&store, proof, head.uri.path(), &body)?;
	let ask: Ask = serde_json::from_slice(&body)?;
	let told = detached(move |outside| {
		Box::pin(async move { told(answer(&store, outside, operation, ask).await) })
	})
	.await?;
	Ok(reply(StatusCode::OK, &json!(told)))
}

/// Prices of one million tokens, in nanocredits.
#[derive(Clone, Debug, PartialEq)]
struct Price {
	/// Its name without the vendor, as [`plain`] writes it.
	model: String,
	input: i64,
	output: i64,
}

/// One spelling for `anthropic/claude-sonnet-4.5`, `models/…` and `claude-sonnet-4-5-20250929`.
fn plain(model: &str) -> String {
	let name = model.rsplit('/').next().unwrap_or(model);
	let mut name = name.to_ascii_lowercase().replace('.', "-");
	if let Some((rest, date)) = name.rsplit_once('-')
		&& date.len() == 8
		&& date.bytes().all(|b| b.is_ascii_digit())
	{
		name.truncate(rest.len());
	}
	name.trim_end_matches("-latest").to_owned()
}

fn price(model: &CatalogModel) -> Option<Price> {
	// Variants such as `:free` have other terms than the vendor's own API.
	if model.id.contains(':')
		|| !["anthropic/", "openai/", "google/"]
			.iter()
			.any(|vendor| model.id.starts_with(vendor))
	{
		return None;
	}
	let million = |price: &str| parse_nanocredits(&format!("{price}e6"));
	Some(Price {
		model: plain(&model.id),
		input: million(&model.pricing.prompt)?,
		output: million(&model.pricing.completion)?,
	})
}

/// What the reported tokens cost at the listed prices. Cached input counts as any other: the
/// catalog has no price for it, and the amount may be too high but not too low.
fn cost(usage: &ReportedUsage, prices: &[Price]) -> Option<i64> {
	let model = plain(usage.provider_identity.as_ref()?.reported_model.as_ref()?);
	let price = prices.iter().find(|price| price.model == model)?;
	let of = |tokens: u64, price: i64| i128::from(tokens) * i128::from(price);
	let total = of(usage.input_tokens?, price.input) + of(usage.output_tokens?, price.output);
	i64::try_from((total + 999_999) / 1_000_000).ok()
}

/// The prices of the OpenRouter catalog, which this process asks for once an hour.
async fn prices() -> Arc<Vec<Price>> {
	static KNOWN: Mutex<Option<(Instant, Arc<Vec<Price>>)>> = Mutex::const_new(None);
	let mut known = KNOWN.lock().await;
	if let Some((until, prices)) = &*known
		&& Instant::now() < *until
	{
		return prices.clone();
	}
	let listed = async {
		let client = aidash_integrations::clients()?.direct;
		OpenRouterCatalog::new(client).models().await
	}
	.await;
	let (lasts, prices) = match listed {
		Ok(models) => (
			PRICES_LAST,
			Arc::new(models.iter().filter_map(price).collect()),
		),
		Err(error) => {
			tracing::warn!(%error, "Could not read the prices of models");
			let old = known.take().map(|(_, prices)| prices);
			(PRICES_RETRY, old.unwrap_or_default())
		}
	};
	*known = Some((Instant::now() + lasts, prices.clone()));
	prices
}

/// The side of the gateway process.
struct Authority {
	store: Store,
	/// The origin of the server. `None` in a process that is both.
	server: Option<String>,
	client: reqwest::Client,
}

/// What lets the Egress gateway serve External Agents. Returns `None` when External Agents are
/// disabled so ordinary Egress deployments without ACP or provider-credential keys still start
/// cleanly (ADR 0295 M-R2-09).
pub(crate) async fn authority(
	store: Store,
) -> app::Result<Option<Arc<dyn ExternalAgentAuthority>>> {
	let env_endpoint = std::env::var("AIDASH_ENDPOINT")
		.ok()
		.map(|url| url.trim().to_owned())
		.filter(|url| !url.is_empty());
	let server = match Runner::for_agents(&store).await? {
		Some(runner) => match runner.external_agents() {
			Ok(agents) => env_endpoint.or_else(|| Some(agents.control_url.clone())),
			Err(_) => return Ok(None),
		},
		None => {
			// Standalone Egress (`AIDASH_ENDPOINT` set) with no capability profile enabling
			// External Agents keeps `agents = None`; local in-process mode serves directly.
			if env_endpoint.is_some() {
				return Ok(None);
			}
			None
		}
	};
	if server.is_some() {
		// Fail closed at standalone gateway startup if `service_proof` or transit decryption
		// keys are missing when External Agents ARE enabled (ADR 0295 H1, M-R2-09).
		crypto::require_gateway_transit(&store)?;
	}
	let client = reqwest::Client::builder()
		.timeout(Duration::from_secs(30))
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.map_err(|error| app::Error::Port(Box::new(error)))?;
	Ok(Some(Arc::new(Authority {
		store,
		server: server.map(|url| url.trim_end_matches('/').to_owned()),
		client,
	})))
}

impl Authority {
	async fn ask(&self, operation: OperationId, ask: Ask) -> app::Result<Told> {
		let told = match &self.server {
			None => {
				let store = self.store.clone();
				detached(move |outside| {
					Box::pin(async move { told(answer(&store, outside, operation, ask).await) })
				})
				.await?
			}
			Some(server) => {
				let path = format!("{ROUTES}gateway/{operation}");
				let body = serde_json::to_vec(&ask)?;
				let failed = |error: reqwest::Error| app::Error::Port(Box::new(error));
				let response = self
					.client
					.post(format!("{server}{path}"))
					.header(PROOF, tokens::service_proof(&self.store, &path, &body)?)
					.header(CONTENT_TYPE, "application/json")
					.body(body)
					.send()
					.await
					.map_err(failed)?
					.error_for_status()
					.map_err(failed)?;
				serde_json::from_slice(&response.bytes().await.map_err(failed)?)?
			}
		};
		match told {
			Told::Unauthorized => Err(app::Error::Unauthorized),
			Told::Forbidden => Err(app::Error::ForbiddenBecause(ForbiddenReason::NotGranted)),
			Told::SecretUnavailable => Err(app::Error::Invalid("secret_unavailable".into())),
			told => Ok(told),
		}
	}
}

/// The gateway of a process that is the server as well.
#[cfg(test)]
pub(super) fn local(store: Store) -> impl ExternalAgentAuthority {
	Authority {
		store,
		server: None,
		client: reqwest::Client::new(),
	}
}

/// A standalone gateway pointing at a test server origin.
#[cfg(test)]
pub(super) fn remote(store: Store, server: String) -> impl ExternalAgentAuthority {
	Authority {
		store,
		server: Some(server.trim_end_matches('/').to_owned()),
		client: reqwest::Client::new(),
	}
}

#[async_trait]
impl ExternalAgentAuthority for Authority {
	async fn admit_external_agent_gateway(
		&self,
		operation_id: OperationId,
		api: ModelApi,
		token: &str,
		call: ModelCall,
	) -> app::Result<ExternalAgentGatewayAdmission> {
		let ask = Ask::Admit {
			api: api.as_str().into(),
			token: token.into(),
			attempt: match call {
				ModelCall::Inference(attempt) => Some(attempt),
				ModelCall::Lookup => None,
			},
		};
		let Told::Admitted {
			tenant_id,
			authority,
			payer,
			destination: host,
			expires_at,
			subscription_generation,
		} = self.ask(operation_id, ask).await?
		else {
			return Err(app::Error::Internal(
				"invalid answer about a model request".into(),
			));
		};
		let (credential, route, attach, is_subscription) = match *payer {
			Paid::Connection {
				connection_id,
				access,
			} => {
				let secret = match access {
					Some(sealed) => self
						.open_transit_secret(operation_id, api, &host, &sealed)
						.map(|key| (Some(key), None)),
					None => {
						self.secret(tenant_id, authority, connection_id, api, &host)
							.await
					}
				};
				let (credential, route) = match secret {
					Ok(secret) => secret,
					Err(error) => {
						tracing::warn!(%error, "No key for a model request of an External Agent");
						if let ModelCall::Inference(attempt) = call {
							let unsent = UsageOutcome::not_dispatched();
							self.settle_external_agent_gateway(
								operation_id,
								&authority,
								attempt,
								&unsent,
							)
							.await?;
						}
						return Err(app::Error::Invalid("secret_unavailable".into()));
					}
				};
				(credential, route, api.attach(), false)
			}
			Paid::Subscription { access } => {
				let opened = self.open_transit_secret(operation_id, api, &host, &access);
				let token = match opened {
					Ok(token) => token,
					Err(error) => {
						tracing::warn!(
							%error,
							"Could not open subscription token for External Agent gateway request"
						);
						if let ModelCall::Inference(attempt) = call {
							let unsent = UsageOutcome::not_dispatched();
							self.settle_external_agent_gateway(
								operation_id,
								&authority,
								attempt,
								&unsent,
							)
							.await?;
						}
						return Err(app::Error::Invalid("secret_unavailable".into()));
					}
				};
				(Some(token), None, Attach::Bearer, true)
			}
		};
		Ok(ExternalAgentGatewayAdmission {
			authority,
			tenant_id,
			destination: Destination::PublicOnly,
			expires_at,
			credential,
			attach,
			route,
			is_subscription,
			subscription_generation,
		})
	}

	async fn external_agent_gateway_active(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
	) -> app::Result<()> {
		let ask = Ask::Active {
			authority: *authority,
		};
		self.ask(operation_id, ask).await.map(drop)
	}

	async fn settle_external_agent_gateway(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
		attempt: AttemptId,
		outcome: &UsageOutcome,
	) -> app::Result<()> {
		let ask = Ask::Settle {
			authority: *authority,
			attempt,
			outcome: Box::new(outcome.into()),
		};
		self.ask(operation_id, ask).await.map(drop)
	}

	async fn report_subscription_auth_rejected(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
		generation: i64,
	) -> app::Result<()> {
		let ask = Ask::RejectedSubscription {
			authority: *authority,
			generation,
		};
		self.ask(operation_id, ask).await.map(drop)
	}
}

type Secret = (
	Option<SecretString>,
	Option<app::workspace_secrets::SecretRoute>,
);

impl Authority {
	fn open_transit_secret(
		&self,
		operation: OperationId,
		api: ModelApi,
		host: &str,
		sealed: &CredentialStoreVersions,
	) -> app::Result<SecretString> {
		let refused = || app::Error::ForbiddenBecause(ForbiddenReason::WrongScope);
		let origin = api.origin();
		let url = reqwest::Url::parse(origin).map_err(|_| refused())?;
		if url.host_str() != Some(host)
			|| destination(origin, &PermittedOrigins::default())? == Destination::Forbidden
		{
			return Err(refused());
		}
		Ok(crypto::open_gateway_transit(
			&self.store,
			operation,
			sealed,
		)?)
	}

	/// The key itself, or the way through the broker that has it.
	async fn secret(
		&self,
		tenant: TenantId,
		auth: RunAuthority,
		connection: ConnectionId,
		api: ModelApi,
		host: &str,
	) -> app::Result<Secret> {
		let refused = || app::Error::ForbiddenBecause(ForbiddenReason::WrongScope);
		let origin = api.origin();
		let url = reqwest::Url::parse(origin).map_err(|_| refused())?;
		if url.host_str() != Some(host)
			|| destination(origin, &PermittedOrigins::default())? == Destination::Forbidden
		{
			return Err(refused());
		}
		let (store, host) = (self.store.clone(), host.to_owned());
		try_isolated_root(move |outside| {
			Box::pin(async move {
				if store.connection_broker.is_some() {
					let call = SecretCall {
						destination: endpoint_destination(origin)?,
						methods: vec!["GET".into(), "POST".into()],
						attach: api.attach(),
						subject: crate::identity::run_subject(tenant, auth, Uuid::new_v4()),
						max_response_bytes: None,
					};
					let route =
						crate::identity::forward(&store, outside, tenant, connection, call).await?;
					return Ok((None, Some(route)));
				}
				let (bound, key) =
					crate::identity::credential(&store, outside, tenant, connection, &host).await?;
				if bound != host {
					return Err(refused());
				}
				Ok((Some(key), None))
			})
		})
		.await
		.map_err(|_| app::Error::Unavailable("The gateway is stopping".into()))?
	}
}

/// Resolve a SelfHosted PostgreSQL Connection API key on the server side inside `Ask::Admit`
/// after verifying the destination matches the vendor's public origin, so standalone
/// `egress-gateway` can receive it sealed under `gateway_transit` without holding the database
/// master key (ADR 0295 H-R2-04).
async fn resolve_connection_key(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	connection: ConnectionId,
	api: ModelApi,
	host: &str,
) -> app::Result<SecretString> {
	let refused = || app::Error::ForbiddenBecause(ForbiddenReason::WrongScope);
	let origin = api.origin();
	let url = reqwest::Url::parse(origin).map_err(|_| refused())?;
	if url.host_str() != Some(host)
		|| destination(origin, &PermittedOrigins::default())? == Destination::Forbidden
	{
		return Err(refused());
	}
	let (bound, key) =
		crate::identity::credential(store, outside, tenant, connection, host).await?;
	if bound != host {
		return Err(refused());
	}
	Ok(key)
}

/// Resolve the server-held subscription bearer token inside `Ask::Admit` so neither refresh tokens
/// nor plaintext credentials cross the wire to the gateway or any Pod (ADR 0295 OA3, OA5, OA6).
async fn resolve_subscription_token(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	subscription: Subscription,
) -> app::Result<(SecretString, Option<i64>)> {
	match subscription {
		Subscription::ChatgptPlan => {
			let plan = crate::identity::plan_access(store, outside, auth).await?;
			let context = AccessContext {
				tenant_id: tenant,
				workspace_id: Some(auth.workspace_id),
				run: Some(auth),
				..AccessContext::default()
			};
			let resolved = plan
				.resolve(
					outside,
					&context,
					Provider::Chatgpt.base_url(),
					&AccessSource::Plan {
						provider: Provider::Chatgpt.id().into(),
					},
				)
				.await?;
			Ok((resolved.bearer, None))
		}
		Subscription::ExternalAgent(Harness::ClaudeCode) => {
			let (token, generation) = accounts::access(store, outside, tenant).await?;
			Ok((token, Some(generation)))
		}
		Subscription::ExternalAgent(_) => Err(app::Error::ForbiddenBecause(
			ForbiddenReason::CredentialsNotIsolated,
		)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::provider::usage::ProviderIdentity;

	mod wire;

	fn usage(model: &str, input: u64, output: u64) -> ReportedUsage {
		ReportedUsage {
			input_tokens: Some(input),
			output_tokens: Some(output),
			provider_identity: Some(ProviderIdentity {
				reported_model: Some(model.into()),
				..Default::default()
			}),
			..Default::default()
		}
	}

	#[test]
	fn a_reported_model_is_found_under_the_vendors_own_name() {
		let listed: CatalogModel = serde_json::from_value(json!({
			"id": "anthropic/claude-sonnet-4.5", "name": "Sonnet", "context_length": 200_000,
			"pricing": {"prompt": "0.000003", "completion": "0.000015"},
			"architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
		}))
		.unwrap();
		let prices = [price(&listed).unwrap()];
		let of = |model| cost(&usage(model, 1_000, 100), &prices);
		assert_eq!(of("claude-sonnet-4-5-20250929"), Some(4_500_000));
		assert_eq!(of("anthropic/claude-sonnet-4.5"), Some(4_500_000));
		// Nobody knows what this one costs.
		assert_eq!(of("claude-unknown"), None);
	}

	#[test]
	fn a_part_of_a_nanocredit_counts_as_a_whole_one() {
		let prices = [Price {
			model: "m".into(),
			input: 37_500,
			output: 0,
		}];
		assert_eq!(cost(&usage("m", 1, 0), &prices), Some(1));
	}
}
