//! Mutual TLS front end for in-process HTTP route fixtures.
use super::RunnerTls;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use std::{
	fs,
	net::Ipv4Addr,
	sync::{Arc, Mutex},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{
	TlsAcceptor,
	rustls::{self, RootCertStore, pki_types::PrivatePkcs8KeyDer},
};

pub struct Fixture {
	folder: tempfile::TempDir,
	root: CertifiedIssuer<'static, KeyPair>,
	accept: tokio::task::JoinHandle<()>,
	peers: Arc<Mutex<Vec<Vec<u8>>>>,
	pub endpoint: String,
}

impl Drop for Fixture {
	fn drop(&mut self) {
		self.accept.abort();
	}
}
impl Fixture {
	pub async fn new(upstream: &str) -> Self {
		let target = reqwest::Url::parse(upstream)
			.unwrap()
			.socket_addrs(|| None)
			.unwrap()[0];
		assert!(target.ip().is_loopback());
		let mut params = CertificateParams::default();
		params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
		let root = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
		let name = "runner.default.workload.aidash.internal";
		let key = KeyPair::generate().unwrap();
		let cert = CertificateParams::new(vec![name.to_owned()])
			.unwrap()
			.signed_by(&key, &root)
			.unwrap();
		let provider = Arc::new(rustls::crypto::ring::default_provider());
		let mut roots = RootCertStore::empty();
		roots.add(root.der().clone()).unwrap();
		let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
			Arc::new(roots),
			provider.clone(),
		)
		.build()
		.unwrap();
		let config = rustls::ServerConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_client_cert_verifier(verifier)
			.with_single_cert(
				vec![cert.der().clone()],
				PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
			)
			.unwrap();
		let tls = TlsAcceptor::from(Arc::new(config));
		let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let port = socket.local_addr().unwrap().port();
		let peers = Arc::new(Mutex::new(Vec::new()));
		let seen = peers.clone();
		let task = tokio::spawn(async move {
			while let Ok((stream, _)) = socket.accept().await {
				let tls = tls.clone();
				let seen = seen.clone();
				tokio::spawn(async move {
					let mut stream = tls.accept(stream).await.ok()?;
					seen.lock()
						.unwrap()
						.push(stream.get_ref().1.peer_certificates()?[0].as_ref().to_vec());
					let mut target = TcpStream::connect(target).await.ok()?;
					tokio::io::copy_bidirectional(&mut stream, &mut target)
						.await
						.ok()
				});
			}
		});
		let fixture = Self {
			folder: tempfile::tempdir().unwrap(),
			root,
			peers,
			accept: task,
			endpoint: format!("https://{name}:{port}"),
		};
		fs::write(fixture.folder.path().join("ca.pem"), fixture.root.pem()).unwrap();
		fixture.renew();
		fixture
	}
	pub fn tls(&self) -> RunnerTls {
		RunnerTls {
			directory: self.folder.path().into(),
			connect_host: Some("127.0.0.1".into()),
		}
	}
	pub fn renew(&self) {
		let key = KeyPair::generate().unwrap();
		let leaf = CertificateParams::new(vec!["server.workload.aidash.internal".to_owned()])
			.unwrap()
			.signed_by(&key, &self.root)
			.unwrap();
		fs::write(self.folder.path().join("tls.crt"), leaf.pem()).unwrap();
		fs::write(self.folder.path().join("tls.key"), key.serialize_pem()).unwrap();
	}
	pub fn peers(&self) -> Vec<Vec<u8>> {
		self.peers.lock().unwrap().clone()
	}
}
