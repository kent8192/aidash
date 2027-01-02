//! Workload mTLS, Bearer token, Loopback, and internal HTTP listeners for `aidash-inspector`.
use anyhow::{Context, Result, ensure};
use axum::{
	Extension, Router,
	extract::Request,
	http::StatusCode,
	middleware::{self, Next},
	response::{IntoResponse, Response},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
	io::{AsyncRead, AsyncWrite},
	net::TcpListener,
};
use tokio_rustls::{
	TlsAcceptor,
	rustls::{
		RootCertStore, ServerConfig,
		pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
		server::WebPkiClientVerifier,
	},
};
use x509_parser::prelude::*;

#[derive(Clone, Debug)]
pub enum Auth {
	Workload(PathBuf),
	Bearer(String),
	Loopback,
	Http,
}

#[derive(Clone)]
pub(crate) enum Access {
	Full,
	Token(Arc<str>),
	Denied,
}

pub(crate) fn with_auth_layer(router: Router) -> Router {
	router.layer(middleware::from_fn(enforce_access))
}

async fn enforce_access(
	Extension(access): Extension<Access>,
	req: Request,
	next: Next,
) -> Response {
	match access {
		Access::Full => next.run(req).await,
		Access::Token(expected) => {
			let authorized = req
				.headers()
				.get("authorization")
				.is_some_and(|v| bool::from(v.as_bytes().ct_eq(expected.as_bytes())));
			if authorized {
				next.run(req).await
			} else {
				(StatusCode::UNAUTHORIZED, "unauthorized").into_response()
			}
		}
		Access::Denied => (StatusCode::FORBIDDEN, "forbidden").into_response(),
	}
}

fn identity(der: &[u8]) -> Option<(String, Option<String>)> {
	let (_, cert) = parse_x509_certificate(der).ok()?;
	let mut attrs = cert.subject().iter_attributes();
	let first = attrs.next()?;
	let (cell, cn) = if first.attr_type() == &oid_registry::OID_X509_ORGANIZATIONAL_UNIT {
		let c = first.as_str().ok()?;
		if c.is_empty()
			|| c.len() > 63
			|| c.starts_with('-')
			|| c.ends_with('-')
			|| !c
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		{
			return None;
		}
		(Some(c.to_owned()), attrs.next()?)
	} else {
		(None, first)
	};
	if attrs.next().is_some() || cn.attr_type() != &oid_registry::OID_X509_COMMON_NAME {
		return None;
	}
	let role = cn.as_str().ok()?;
	if (role == "server") != cell.is_none() {
		return None;
	}
	let expected = format!(
		"{role}{}.workload.aidash.internal",
		cell.as_ref().map(|s| format!(".{s}")).unwrap_or_default()
	);
	let san = cert.subject_alternative_name().ok()??;
	let mut names = san.value.general_names.iter().filter_map(|n| match n {
		GeneralName::DNSName(s) if s.ends_with(".workload.aidash.internal") => Some(*s),
		_ => None,
	});
	(names.next() == Some(expected.as_str()) && names.next().is_none())
		.then(|| (role.to_owned(), cell))
}

async fn load_workload_tls(dir: &Path) -> Result<(TlsAcceptor, String)> {
	let read = |name: &str| tokio::fs::read(dir.join(name));
	let (leaf, key, ca) = tokio::try_join!(read("tls.crt"), read("tls.key"), read("ca.pem"))?;
	let chain = CertificateDer::pem_slice_iter(&leaf).collect::<Result<Vec<_>, _>>()?;
	let (role, cell) =
		identity(chain.first().context("missing leaf")?).context("invalid Inspector identity")?;
	ensure!(role == "inspector", "invalid Inspector workload");
	let mut roots = RootCertStore::empty();
	for cert in CertificateDer::pem_slice_iter(&ca) {
		roots.add(cert?)?;
	}
	let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
	let verifier =
		WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?;
	let config = ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()?
		.with_client_cert_verifier(verifier)
		.with_single_cert(chain, PrivateKeyDer::from_pem_slice(&key)?)?;
	Ok((
		TlsAcceptor::from(Arc::new(config)),
		cell.context("missing Inspector Cell")?,
	))
}

async fn serve_connection(
	io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
	app: Router,
	access: Access,
) {
	let svc = TowerToHyperService::new(app.layer(Extension(access)));
	if let Err(error) = hyper::server::conn::http1::Builder::new()
		.serve_connection(TokioIo::new(io), svc)
		.await
	{
		tracing::debug!(%error, "Inspector HTTP connection closed");
	}
}

pub async fn serve(listener: TcpListener, auth: Auth, app: Router) -> Result<()> {
	let app = with_auth_layer(app);
	let local = match &auth {
		Auth::Workload(dir) => {
			load_workload_tls(dir).await?;
			Access::Denied
		}
		Auth::Loopback => {
			ensure!(
				listener.local_addr()?.ip().is_loopback(),
				"loopback binding required"
			);
			Access::Full
		}
		Auth::Bearer(token) => {
			ensure!(!token.trim().is_empty(), "empty bearer token");
			Access::Token(format!("Bearer {token}").into())
		}
		Auth::Http => Access::Full,
	};
	loop {
		let (socket, _) = listener.accept().await?;
		let app = app.clone();
		if let Auth::Workload(dir) = &auth {
			let dir = dir.clone();
			tokio::spawn(async move {
				let (tls, _cell) = match load_workload_tls(&dir).await {
					Ok(pair) => pair,
					Err(error) => {
						tracing::warn!(%error, "Inspector credential refresh failed");
						return;
					}
				};
				let Ok(Ok(stream)) =
					tokio::time::timeout(Duration::from_secs(5), tls.accept(socket)).await
				else {
					tracing::debug!("Inspector TLS handshake closed");
					return;
				};
				let peer = stream
					.get_ref()
					.1
					.peer_certificates()
					.and_then(|c| c.first())
					.and_then(|c| identity(c));
				// Inspection runs exclusively in the server role (ADR 0295 contracts #11).
				let access = match peer {
					Some((role, None)) if role == "server" => Access::Full,
					_ => Access::Denied,
				};
				serve_connection(stream, app, access).await
			});
		} else {
			tokio::spawn(serve_connection(socket, app, local.clone()));
		}
	}
}
