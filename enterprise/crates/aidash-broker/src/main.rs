// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Cloud-only composition. No private signing key or provider key is configured here.
use aidash_broker::{
	Broker, CloudLogging, Config, ConfiguratorSigner, RunAuthority, Standing,
	workspace_secret::{WorkspaceSecretBroker, WorkspaceSecretConfig},
};
use aidash_capability::PublicKeys;
use aidash_gcp::capability::{
	MetadataTokenSource, SecretManagerKeyMaterialSource, SecretManagerWorkspaceSecretSource,
	caller::{IdentityTokenSource, MetadataIdentitySource, RUN_ACTIVE},
	connections::SecretManagerConnectionStore,
	run_use::CredentialUse,
};
use reqwest::StatusCode;
use secrecy::ExposeSecret;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

fn env(name: &str) -> Result<String, &'static str> {
	std::env::var(name).map_err(|_| "missing broker configuration")
}
struct ServerAuthority {
	client: reqwest::Client,
	endpoint: url::Url,
	identity: Arc<dyn IdentityTokenSource>,
}

impl ServerAuthority {
	fn from_env() -> Result<Arc<Self>, &'static str> {
		let endpoint = env("AIDASH_BROKER_AUTHORITY_URL")?;
		let identity = MetadataIdentitySource::new(&endpoint)
			.map_err(|_| "invalid broker identity configuration")?;
		Self::new(&endpoint, Arc::new(identity))
	}

	fn new(
		endpoint: &str,
		identity: Arc<dyn IdentityTokenSource>,
	) -> Result<Arc<Self>, &'static str> {
		let endpoint = url::Url::parse(endpoint).map_err(|_| "invalid broker authority URL")?;
		let loopback = match endpoint.host() {
			Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
			Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
			_ => false,
		};
		if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback))
			|| !endpoint.username().is_empty()
			|| endpoint.password().is_some()
			|| endpoint.query().is_some()
			|| endpoint.fragment().is_some()
			|| endpoint.path() != RUN_ACTIVE
		{
			return Err("invalid broker authority configuration");
		}
		let client = reqwest::Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.no_proxy()
			.timeout(Duration::from_secs(2))
			.build()
			.map_err(|_| "invalid broker authority HTTP client")?;
		Ok(Arc::new(Self {
			client,
			endpoint,
			identity,
		}))
	}
}

#[async_trait::async_trait]
impl RunAuthority for ServerAuthority {
	async fn standing(&self, asked: CredentialUse) -> Standing {
		let Ok(token) = self.identity.token().await else {
			tracing::warn!("Google gave this broker no ID token for the server");
			return Standing::Unanswered;
		};
		let answer = self
			.client
			.post(self.endpoint.clone())
			.bearer_auth(token.expose_secret())
			.json(&asked)
			.send()
			.await;
		let status = match answer {
			Ok(answer) => answer.status(),
			Err(error) => {
				tracing::warn!(timeout = error.is_timeout(), "the server cannot be reached");
				return Standing::Unanswered;
			}
		};
		match status {
			StatusCode::NO_CONTENT => Standing::Current,
			StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => Standing::Unanswered,
			status if status.is_server_error() => {
				tracing::warn!(status = status.as_u16(), "the server gave no answer");
				Standing::Unanswered
			}
			StatusCode::UNAUTHORIZED => {
				tracing::error!("the server does not know this broker");
				Standing::Over
			}
			_ => Standing::Over,
		}
	}
}

async fn shutdown_signal() {
	#[cfg(unix)]
	let terminate = async {
		let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
			.expect("unable to install broker SIGTERM handler");
		signal.recv().await;
	};
	#[cfg(not(unix))]
	let terminate = std::future::pending::<()>();
	// allow-same-task-mux: top-level OS SIGINT/SIGTERM shutdown handler in stateless broker; no DB tx, provider, or Runner work
	tokio::select! {
		_ = tokio::signal::ctrl_c() => {},
		_ = terminate => {},
	}
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	tracing_subscriber::fmt().json().with_target(false).init();
	match std::env::var("AIDASH_BROKER_ROLE") {
		Ok(role) if role == "tenant-secrets" => tenant_secrets().await,
		Ok(role) if role.is_empty() => key_material().await,
		Ok(_) => Err("unknown broker role".into()),
		Err(std::env::VarError::NotPresent) => key_material().await,
		Err(_) => Err("invalid broker role".into()),
	}
}
/// The server's public keys have variables of their own. Among the Worker's, a broker that does not
/// know the Tenant Configurator yet would let them speak for Runs.
fn configurator() -> Result<Option<ConfiguratorSigner>, Box<dyn std::error::Error>> {
	let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
	match (
		set("AIDASH_CONFIGURATOR_PUBLIC_KEYS"),
		set("AIDASH_CONFIGURATOR_ISSUER"),
	) {
		(Some(keys), Some(issuer)) => {
			let keys: BTreeMap<String, String> = serde_json::from_str(&keys)
				.map_err(|_| "invalid Configurator public key configuration")?;
			Ok(Some(ConfiguratorSigner {
				issuer,
				keys: PublicKeys::from_pems(keys)?,
			}))
		}
		(None, None) => Ok(None),
		_ => Err("incomplete Configurator signer configuration".into()),
	}
}
/// The default Key Material role.
async fn key_material() -> Result<(), Box<dyn std::error::Error>> {
	let project = env("AIDASH_BYOK_PROJECT_NUMBER")?;
	let prefix = env("AIDASH_PROVIDER_CREDENTIAL_PREFIX")?;
	let keys: BTreeMap<String, String> =
		serde_json::from_str(&env("AIDASH_CAPABILITY_PUBLIC_KEYS")?)
			.map_err(|_| "invalid public key configuration")?;
	let config = Config {
		issuer: env("AIDASH_CAPABILITY_ISSUER")?,
		audience: env("AIDASH_CAPABILITY_AUDIENCE")?,
		byok_project_number: project.clone(),
		secret_prefix: prefix.clone(),
		requests_per_second: rate()?,
		burst: burst()?,
		inference_deadline: timeout()?,
	};
	let source = SecretManagerKeyMaterialSource::new(
		&project,
		&prefix,
		Arc::new(MetadataTokenSource::new()?),
	)?;
	let mut broker = Broker::new(
		config,
		PublicKeys::from_pems(keys)?,
		Arc::new(source),
		Arc::new(CloudLogging),
		ServerAuthority::from_env()?,
	)?;
	if let Some(signer) = configurator()? {
		broker = broker.with_configurator(signer)?;
	}
	serve(Arc::new(broker).router()).await
}
/// The Tenant Secret role. It has its own prefix, audience, issuer map and
/// public keys.
async fn tenant_secrets() -> Result<(), Box<dyn std::error::Error>> {
	let project = env("AIDASH_BYOK_PROJECT_NUMBER")?;
	let prefix = env("AIDASH_TENANT_SECRET_PREFIX")?;
	let audience = env("AIDASH_SECRET_CALL_AUDIENCE")?;
	let issuers: BTreeMap<String, String> =
		serde_json::from_str(&env("AIDASH_SECRET_CALL_ISSUERS")?)
			.map_err(|_| "invalid Tenant Secret issuer configuration")?;
	let keys: BTreeMap<String, String> =
		serde_json::from_str(&env("AIDASH_CAPABILITY_PUBLIC_KEYS")?)
			.map_err(|_| "invalid public key configuration")?;
	let config = WorkspaceSecretConfig {
		byok_project_number: project.clone(),
		secret_prefix: prefix.clone(),
		audience,
		issuers,
		server_issuers: serde_json::from_str(&env("AIDASH_WEBHOOK_VERIFY_ISSUERS")?)
			.map_err(|_| "invalid webhook verification issuer configuration")?,
		requests_per_second: rate()?,
		burst: burst()?,
		timeout: timeout()?,
	};
	let source = SecretManagerWorkspaceSecretSource::new(
		&project,
		&prefix,
		Arc::new(MetadataTokenSource::new()?),
	)?;
	let connections = aidash_broker::connection::ConnectionBroker::new(Arc::new(
		SecretManagerConnectionStore::new(
			&project,
			&prefix,
			Arc::new(MetadataTokenSource::new()?),
		)?,
	))?;
	let broker = Arc::new(
		WorkspaceSecretBroker::new(
			config,
			PublicKeys::from_pems(keys)?,
			Arc::new(source),
			Arc::new(CloudLogging),
			ServerAuthority::from_env()?,
		)?
		.with_connections(connections),
	);
	serve(broker.router()).await
}
fn rate() -> Result<f64, Box<dyn std::error::Error>> {
	Ok(std::env::var("AIDASH_BROKER_REQUESTS_PER_SECOND")
		.unwrap_or_else(|_| "5".into())
		.parse()?)
}
fn burst() -> Result<u32, Box<dyn std::error::Error>> {
	Ok(std::env::var("AIDASH_BROKER_BURST")
		.unwrap_or_else(|_| "20".into())
		.parse()?)
}
fn timeout() -> Result<Duration, Box<dyn std::error::Error>> {
	Ok(Duration::from_secs(
		std::env::var("AIDASH_BROKER_TIMEOUT_SECS")
			.unwrap_or_else(|_| "3600".into())
			.parse()?,
	))
}
async fn serve(router: axum::Router) -> Result<(), Box<dyn std::error::Error>> {
	let port: u16 = std::env::var("PORT")
		.unwrap_or_else(|_| "8080".into())
		.parse()?;
	let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
	axum::serve(listener, router)
		.with_graceful_shutdown(shutdown_signal())
		.await?;
	Ok(())
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;
	use aidash_capability::{RunSubject, SignError, TurnSubject};
	use aidash_gcp::capability::run_use::{LentCredential, RunUse, TurnUse};
	use axum::{Json, Router, http::HeaderMap, routing::post};
	use secrecy::SecretString;
	use tokio::io::{AsyncBufReadExt, BufReader};
	use uuid::Uuid;

	/// Google's token for the server, or none.
	struct Identity(Option<&'static str>);
	#[async_trait::async_trait]
	impl IdentityTokenSource for Identity {
		async fn token(&self) -> Result<SecretString, SignError> {
			self.0.map(Into::into).ok_or(SignError)
		}
	}

	#[tokio::test]
	async fn only_a_no_content_reply_for_the_signed_subject_allows_dispatch() {
		let run = RunSubject {
			tenant_id: Uuid::new_v4().into(),
			workspace_id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			execution_generation: 3,
			call: Uuid::new_v4(),
		};
		let asked = RunUse {
			run,
			credential: LentCredential::Connection(Uuid::new_v4()),
		};
		let answer = TurnUse {
			turn: TurnSubject {
				tenant_id: run.tenant_id,
				session: Uuid::new_v4(),
				turn: Uuid::new_v4(),
				call: Uuid::new_v4(),
			},
			credential: LentCredential::Secret(Uuid::new_v4()),
		};
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!(
			"http://{}/internal/broker/run-active",
			listener.local_addr().unwrap()
		);
		let server = Router::new().route(
			"/internal/broker/run-active",
			post(
				move |headers: HeaderMap, Json(sent): Json<CredentialUse>| async move {
					if headers["authorization"] != "Bearer fixture" {
						StatusCode::UNAUTHORIZED
					} else if [CredentialUse::Run(asked), CredentialUse::Turn(answer)]
						.contains(&sent)
					{
						StatusCode::NO_CONTENT
					} else {
						StatusCode::OK
					}
				},
			),
		);
		let handle = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
		let authority =
			|endpoint: &str, token| ServerAuthority::new(endpoint, Arc::new(Identity(token)));
		for invalid in [
			"http://example.org/internal/broker/run-active",
			"https://example.org/internal/broker/run-active?",
			"https://person@example.org/internal/broker/run-active",
			"https://example.org/",
		] {
			assert!(authority(invalid, Some("fixture")).is_err());
		}
		let known = authority(&endpoint, Some("fixture")).unwrap();
		let asked = CredentialUse::Run(asked);
		assert_eq!(known.standing(asked).await, Standing::Current);
		assert_eq!(
			known.standing(CredentialUse::Turn(answer)).await,
			Standing::Current
		);
		let credential = LentCredential::Connection(Uuid::new_v4());
		for changed in [
			CredentialUse::Run(RunUse {
				run: RunSubject {
					execution_generation: 2,
					..run
				},
				credential,
			}),
			CredentialUse::Run(RunUse { run, credential }),
			CredentialUse::Turn(TurnUse {
				credential,
				..answer
			}),
			CredentialUse::Turn(TurnUse {
				turn: TurnSubject {
					turn: Uuid::new_v4(),
					..answer.turn
				},
				..answer
			}),
		] {
			assert_eq!(known.standing(changed).await, Standing::Over);
		}
		let other = authority(&endpoint, Some("other")).unwrap();
		assert_eq!(other.standing(asked).await, Standing::Over);
		let nameless = authority(&endpoint, None).unwrap();
		assert_eq!(nameless.standing(asked).await, Standing::Unanswered);
		handle.abort();
		let _ = handle.await;
		// Use a new client so a pooled socket cannot outlive the listener.
		let offline = authority(&endpoint, Some("fixture")).unwrap();
		assert_eq!(offline.standing(asked).await, Standing::Unanswered);
	}

	#[tokio::test]
	async fn a_server_that_is_not_there_says_neither_yes_nor_no() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}{RUN_ACTIVE}", listener.local_addr().unwrap());
		let answer = Arc::new(std::sync::Mutex::new(StatusCode::OK));
		let shown = answer.clone();
		let server = Router::new().route(
			RUN_ACTIVE,
			post(move || {
				let status = *shown.lock().unwrap();
				async move { status }
			}),
		);
		tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
		let authority =
			ServerAuthority::new(&endpoint, Arc::new(Identity(Some("fixture")))).unwrap();
		let turn = TurnSubject {
			tenant_id: Uuid::new_v4().into(),
			session: Uuid::new_v4(),
			turn: Uuid::new_v4(),
			call: Uuid::new_v4(),
		};
		let credential = LentCredential::Secret(Uuid::new_v4());
		let asked = CredentialUse::Turn(TurnUse { turn, credential });
		for (status, standing) in [
			(204, Standing::Current),
			(200, Standing::Over),
			(302, Standing::Over),
			(400, Standing::Over),
			(401, Standing::Over),
			(403, Standing::Over),
			(404, Standing::Over),
			(408, Standing::Unanswered),
			(429, Standing::Unanswered),
			(500, Standing::Unanswered),
			(502, Standing::Unanswered),
			(503, Standing::Unanswered),
		] {
			*answer.lock().unwrap() = StatusCode::from_u16(status).unwrap();
			assert_eq!(authority.standing(asked).await, standing, "{status}");
		}
	}

	#[tokio::test]
	async fn shutdown_handles_sigterm_and_sigint_in_an_isolated_process() {
		const CHILD: &str = "AIDASH_BROKER_SIGNAL_TEST_CHILD";
		if std::env::var_os(CHILD).is_some() {
			let signal = shutdown_signal();
			tokio::pin!(signal);
			assert!(futures_util::poll!(&mut signal).is_pending());
			println!("broker-signal-ready");
			signal.await;
			return;
		}
		for signal in ["-TERM", "-INT"] {
			let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
				.args([
					"--exact",
					"tests::shutdown_handles_sigterm_and_sigint_in_an_isolated_process",
					"--nocapture",
				])
				.env(CHILD, "1")
				.stdout(std::process::Stdio::piped())
				.kill_on_drop(true)
				.spawn()
				.unwrap();
			let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
			tokio::time::timeout(Duration::from_secs(10), async {
				while let Some(line) = lines.next_line().await.unwrap() {
					if line.contains("broker-signal-ready") {
						return;
					}
				}
				panic!("signal helper exited before installing handlers");
			})
			.await
			.unwrap();
			assert!(
				tokio::process::Command::new("kill")
					.args([signal, &child.id().unwrap().to_string()])
					.status()
					.await
					.unwrap()
					.success()
			);
			assert!(
				tokio::time::timeout(Duration::from_secs(10), child.wait())
					.await
					.unwrap()
					.unwrap()
					.success()
			);
		}
	}
}
