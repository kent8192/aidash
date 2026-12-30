//! Only the ordinary self-hosted server accepts secret-bearing hops from Egress.
use super::{Server, invalid};
use crate::{
	Error, Result,
	bootstrap::{
		ProcessRole, configure_oauth_connections, configure_provider_credentials,
		configure_tenant_secrets,
	},
	config::settings::ProjectSettings,
	federation::Federation,
	store::Store,
};
use aidash_domain::workload::{Workload, WorkloadIdentity};
use aidash_integrations::egress::attachment::{Forwarder, PREFIX, StreamBody, refused};
use hyper::{Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{collections::BTreeMap, convert::Infallible, path::Path, sync::Arc, time::Duration};
use tokio::sync::OnceCell;
use tokio_rustls::{
	TlsAcceptor,
	rustls::{
		self, RootCertStore,
		pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
	},
};
use x509_parser::prelude::*;

struct Attacher {
	federation: Federation,
	credentials: crate::apps::identity::serializers::provider_credentials::Settings,
	cells: BTreeMap<String, OnceCell<Store>>,
	forwarder: Forwarder,
}

impl Attacher {
	async fn store(
		&self,
		outside: &mut aidash_application::OutsideTx,
		cell: &str,
	) -> Result<&Store> {
		let server = &self.federation.store;
		if cell == "default" {
			return Ok(server);
		}
		let slot = self.cells.get(cell).ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		slot.get_or_try_init(|| async {
			let pools = server.cells.named(cell).await?;
			let mut store =
				Store::from_process_pools(pools.clone(), server.deployment.clone()).await?;
			store.keyless = server.keyless.clone();
			configure_provider_credentials(outside, &mut store, &self.credentials).await?;
			configure_tenant_secrets(&mut store, &self.credentials, ProcessRole::Server)?;
			let oauth = Arc::new(aidash_integrations::oauth::McpOAuth::new()?);
			configure_oauth_connections(
				&mut store,
				Some((oauth.clone(), oauth)),
				&self.credentials,
				ProcessRole::Server,
			)?;
			Ok(store)
		})
		.await
	}

	async fn separate_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		certified: &str,
		tenant: &str,
		node: &str,
	) -> Result<Option<&Store>> {
		use crate::database::cells::{Data, resolve, verify_active};
		let placement = resolve(
			outside,
			&self.federation.store.pool,
			tenant,
			Data::Node(node),
		)
		.await?;
		if placement.cell != certified {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let Some(home) = placement.home else {
			return Ok(None);
		};
		let serving = self.store(outside, certified).await?;
		verify_active(outside, &serving.pool, tenant, node).await?;
		self.store(outside, &home).await.map(Some)
	}

	async fn handle(
		&self,
		peer: &str,
		cell: Option<&str>,
		request: Request<Incoming>,
	) -> Response<StreamBody> {
		let denied = || {
			tracing::warn!(
				caller = peer,
				listener = "server.workload.aidash.internal",
				"refused Workload caller"
			);
			refused(StatusCode::FORBIDDEN, "secret_destination_refused")
		};
		let Some(cell) = cell else { return denied() };
		let Some(path) = request.uri().path().strip_prefix(PREFIX) else {
			return denied();
		};
		let Some(token) = request
			.headers()
			.get("x-aidash-secret-call")
			.and_then(|v| v.to_str().ok())
			.filter(|s| !s.is_empty() && s.len() <= 2048)
		else {
			return denied();
		};
		let result = async {
			let store = crate::database::run_owner(crate::database::run_root(async |outside| {
				self.store(outside, cell).await
			}))
			.await?;
			crate::apps::execution::repositories::egress::attachment::authorize(
				store,
				&self.federation.config.scratch_policy,
				token,
				request.method().as_str(),
				path,
				request.uri().query(),
				async move |tenant, node| {
					crate::database::run_owner(crate::database::run_root(async |outside| {
						self.separate_home(outside, cell, tenant, node).await
					}))
					.await
				},
			)
			.await
		}
		.await;
		match result {
			Ok(call) => self.forwarder.send(request, call).await,
			Err(Error::Unauthorized | Error::ForbiddenBecause(_) | Error::NotFound(_)) => denied(),
			Err(Error::Invalid(code)) if code == "secret_unavailable" => {
				refused(StatusCode::FAILED_DEPENDENCY, "secret_unavailable")
			}
			Err(Error::Invalid(code)) if code == "secret_destination_refused" => denied(),
			Err(Error::Invalid(code))
				if code == aidash_domain::oauth_connections::CONNECTION_REQUIRED =>
			{
				refused(StatusCode::CONFLICT, "connection_required")
			}
			Err(_) => refused(StatusCode::SERVICE_UNAVAILABLE, "broker_unavailable"),
		}
	}
}

fn identity(der: &[u8]) -> Option<(String, Option<WorkloadIdentity>)> {
	let (_, cert) = X509Certificate::from_der(der).ok()?;
	let san = cert.subject_alternative_name().ok()??;
	let [GeneralName::DNSName(name)] = san.value.general_names.as_slice() else {
		return None;
	};
	let cn = cert
		.subject()
		.iter_common_name()
		.map(|a| a.as_str())
		.collect::<std::result::Result<Vec<_>, _>>()
		.ok()?;
	let ous = cert
		.subject()
		.iter_organizational_unit()
		.map(|a| a.as_str())
		.collect::<std::result::Result<Vec<_>, _>>()
		.ok()?;
	let binding = match (cn.as_slice(), ous.as_slice()) {
		(["egress-gateway"], [cell]) => {
			WorkloadIdentity::new(Workload::EgressGateway, Some((*cell).to_owned())).ok()
		}
		(["server"], []) => WorkloadIdentity::new(Workload::Server, None).ok(),
		_ => None,
	}
	.filter(|id| id.dns_name() == *name);
	Some((name.to_string(), binding))
}

async fn acceptor(material: &Path) -> Result<TlsAcceptor> {
	let trust = tokio::fs::read(material.join("ca.pem")).await?;
	let leaf = tokio::fs::read(material.join("tls.crt")).await?;
	aidash_integrations::workload_certificate::require_current(&leaf)?;
	let key = tokio::fs::read(material.join("tls.key")).await?;
	let certs = CertificateDer::pem_slice_iter(&leaf)
		.collect::<std::result::Result<Vec<_>, _>>()
		.map_err(invalid)?;
	let (_, binding) = certs
		.first()
		.and_then(|c| identity(c.as_ref()))
		.ok_or(Error::Internal(
			"the server certificate names no workload identity".into(),
		))?;
	if !binding.is_some_and(|binding| binding.workload() == Workload::Server) {
		return Err(Error::Internal(
			"the server certificate is not for the Server workload".into(),
		));
	}
	let mut roots = RootCertStore::empty();
	for cert in CertificateDer::pem_slice_iter(&trust) {
		roots.add(cert.map_err(invalid)?).map_err(invalid)?;
	}
	let crypto = Arc::new(rustls::crypto::ring::default_provider());
	let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
		Arc::new(roots),
		crypto.clone(),
	)
	.build()
	.map_err(invalid)?;
	let tls = rustls::ServerConfig::builder_with_provider(crypto)
		.with_safe_default_protocol_versions()
		.map_err(invalid)?
		.with_client_cert_verifier(verifier)
		.with_single_cert(certs, PrivateKeyDer::from_pem_slice(&key).map_err(invalid)?)
		.map_err(invalid)?;
	Ok(TlsAcceptor::from(Arc::new(tls)))
}

pub(crate) async fn start(
	settings: &ProjectSettings,
	federation: &Federation,
) -> Result<Option<Server>> {
	if federation.store.offering != aidash_domain::offering::Offering::SelfHosted {
		return Ok(None);
	}
	let Some(config) = super::descriptor(settings).await? else {
		if settings.workload.database_auth_mode
			!= aidash_domain::workload::DatabaseAuthMode::WorkloadCertificate
		{
			return Ok(None);
		}
		return Err(invalid("missing Workload issuer"));
	};
	let mut address = config.listen;
	if address.port() != 0 {
		address.set_port(8444);
	}
	let socket = tokio::net::TcpListener::bind(address).await?;
	let cells = settings
		.core
		.databases
		.keys()
		.filter_map(|key| key.strip_prefix("cell_").map(str::to_owned))
		.collect();
	let material = config.material;
	let federation = federation.clone();
	let credentials = settings.provider_credentials.clone();
	let forwarder = Forwarder::new()?;
	Ok(Some(Server(tokio::spawn(serve(
		socket,
		material,
		federation,
		credentials,
		cells,
		forwarder,
	)))))
}

/// Serve the Workload-only attachment endpoint with the runtime's authorized Cell bindings.
pub async fn serve(
	socket: tokio::net::TcpListener,
	material: std::path::PathBuf,
	federation: Federation,
	credentials: crate::apps::identity::serializers::provider_credentials::Settings,
	cells: Vec<String>,
	forwarder: Forwarder,
) {
	let service = Arc::new(Attacher {
		federation,
		credentials,
		cells: cells
			.into_iter()
			.map(|name| (name, OnceCell::new()))
			.collect(),
		forwarder,
	});
	let mut connections = tokio::task::JoinSet::new();
	loop {
		let Ok((stream, _)) = socket.accept().await else {
			tokio::time::sleep(Duration::from_millis(50)).await;
			continue;
		};
		while connections.try_join_next().is_some() {}
		if connections.len() >= 128 {
			continue;
		};
		let service = service.clone();
		let material = material.clone();
		connections.spawn(async move {
			let Ok(tls) = acceptor(&material).await else {
				return;
			};
			let Ok(Ok(stream)) =
				tokio::time::timeout(Duration::from_secs(10), tls.accept(stream)).await
			else {
				return;
			};
			let (name, binding) = stream
				.get_ref()
				.1
				.peer_certificates()
				.and_then(|chain| chain.first())
				.and_then(|cert| identity(cert.as_ref()))
				.unwrap_or_else(|| ("unknown".into(), None));
			let cell = binding.and_then(|id| id.cell().map(str::to_owned));
			let handler = service_fn(move |req| {
				let (service, cell, name) = (service.clone(), cell.clone(), name.clone());
				async move { Ok::<_, Infallible>(service.handle(&name, cell.as_deref(), req).await) }
			});
			let _ = hyper::server::conn::http1::Builder::new()
				.timer(TokioTimer::new())
				.header_read_timeout(Duration::from_secs(10))
				.keep_alive(false)
				.serve_connection(TokioIo::new(stream), handler)
				.await;
		});
	}
}
