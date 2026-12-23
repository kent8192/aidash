use crate::{RunnerApi, routes};
use aidash_runner_protocol::app_pod;
use anyhow::{Context, Result, ensure};
use axum::{
	Extension, Router,
	http::{HeaderMap, Method, Uri},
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

pub enum Auth {
	Workload(PathBuf),
	Bearer(String),
	Loopback,
}
#[derive(Clone)]
pub(crate) enum Access {
	Full,
	Activity,
	/// Only what opening an app needs.
	AppPods,
	Token(Arc<str>),
	Denied,
}
impl Access {
	pub fn permits(&self, method: &Method, uri: &Uri, h: &HeaderMap) -> bool {
		match self {
			Self::Full => true,
			Self::Activity => {
				method == Method::GET && uri.path() == "/v1/activity" && uri.query().is_none()
			}
			Self::AppPods => {
				let path = uri.path();
				method == Method::POST
					&& uri.query().is_none()
					&& (path == app_pod::ENSURE_PATH
						|| path
							.strip_prefix(app_pod::APP_PODS_PATH)
							.and_then(|rest| rest.strip_prefix('/')?.strip_suffix("/package"))
							.is_some_and(|pod| !pod.is_empty() && !pod.contains('/')))
			}
			Self::Token(token) => h
				.get("authorization")
				.is_some_and(|v| bool::from(v.as_bytes().ct_eq(token.as_bytes()))),
			Self::Denied => false,
		}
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

async fn load(dir: &Path) -> Result<(TlsAcceptor, String)> {
	let read = |name: &str| tokio::fs::read(dir.join(name));
	let (leaf, key, ca) = tokio::try_join!(read("tls.crt"), read("tls.key"), read("ca.pem"))?;
	let chain = CertificateDer::pem_slice_iter(&leaf).collect::<Result<Vec<_>, _>>()?;
	let (role, cell) =
		identity(chain.first().context("missing leaf")?).context("invalid Runner identity")?;
	ensure!(role == "runner", "invalid Runner workload");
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
		cell.context("missing Runner Cell")?,
	))
}

async fn connection(
	io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
	app: Router,
	access: Access,
) {
	let svc = TowerToHyperService::new(app.layer(Extension(access)));
	if let Err(error) = hyper::server::conn::http1::Builder::new()
		.serve_connection(TokioIo::new(io), svc)
		.await
	{
		tracing::warn!(%error,"Runner HTTP connection closed");
	}
}

/// C3 supplies the admitted controllers. Each new connection pins one credential generation.
pub async fn serve(listener: TcpListener, auth: Auth, plane: Arc<dyn RunnerApi>) -> Result<()> {
	crate::telemetry::initialize()?;
	let app = routes(plane);
	let local = match &auth {
		Auth::Workload(dir) => {
			load(dir).await?;
			Access::Denied
		}
		Auth::Loopback => {
			ensure!(
				listener.local_addr()?.ip().is_loopback(),
				"loopback binding required"
			);
			Access::Full
		}
		Auth::Bearer(t) => {
			ensure!(!t.trim().is_empty(), "empty bearer");
			Access::Token(format!("Bearer {t}").into())
		}
	};
	loop {
		let (socket, _) = listener.accept().await?;
		let app = app.clone();
		if let Auth::Workload(dir) = &auth {
			let dir = dir.clone();
			tokio::spawn(async move {
				let (tls, cell) = match load(&dir).await {
					Ok(pair) => pair,
					Err(error) => {
						tracing::warn!(%error,"credential refresh failed");
						return;
					}
				};
				let Ok(Ok(stream)) =
					tokio::time::timeout(Duration::from_secs(5), tls.accept(socket)).await
				else {
					tracing::debug!("TLS handshake closed");
					return;
				};
				let peer = stream
					.get_ref()
					.1
					.peer_certificates()
					.and_then(|c| c.first())
					.and_then(|c| identity(c));
				let access = match peer {
					Some((role, None)) if role == "server" => Access::Full,
					Some((role, Some(c))) if c == cell && role == "worker" => Access::Full,
					Some((role, Some(c))) if c == cell && role == "activity" => Access::Activity,
					Some((role, Some(c))) if c == cell && role == "preview-gateway" => {
						Access::AppPods
					}
					_ => Access::Denied,
				};
				connection(stream, app, access).await
			});
		} else {
			tokio::spawn(connection(socket, app, local.clone()));
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_preview_gateway_only_opens_apps() {
		for (method, path, permitted) in [
			(Method::POST, "/v3/app-pods/ensure", true),
			(Method::POST, "/v3/app-pods/app-1/package", true),
			(Method::GET, "/v3/app-pods/ensure", false),
			(Method::GET, "/v3/app-pods", false),
			(Method::POST, "/v3/app-pods/stop", false),
			(Method::POST, "/v3/app-pods/tools/call", false),
			(Method::POST, "/v3/app-pods//package", false),
			(Method::POST, "/v3/app-pods/a/b/package", false),
			(Method::POST, "/v3/tasks/t/commands/submit", false),
		] {
			let uri = path.parse().unwrap();
			let seen = Access::AppPods.permits(&method, &uri, &HeaderMap::new());
			assert_eq!(seen, permitted, "{method} {path}");
		}
	}
}
