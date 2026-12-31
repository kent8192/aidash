//! Observe SUB / UNSUB / PUB on a real async-nats socket. The test controls
//! deliveries and disconnects, without a routing implementation in the fixture.
use std::{fs, sync::Arc};
use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
	net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, rustls, server::TlsStream};

pub(super) struct Broker {
	listener: TcpListener,
	pub url: String,
	user: String,
	tls: TlsAcceptor,
	_material: tempfile::TempDir,
}

impl Broker {
	pub async fn new(role: &str) -> Self {
		let user = format!("{role}.workload.aidash.internal");
		let material = tempfile::tempdir().unwrap();
		let dir = material.path();
		let server = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
		let client = rcgen::generate_simple_self_signed(vec![user.clone()]).unwrap();
		fs::write(dir.join("ca.pem"), server.cert.pem()).unwrap();
		fs::write(dir.join("tls.crt"), client.cert.pem()).unwrap();
		fs::write(dir.join("tls.key"), client.signing_key.serialize_pem()).unwrap();
		let provider = Arc::new(rustls::crypto::ring::default_provider());
		let mut trust = rustls::RootCertStore::empty();
		trust.add(client.cert.der().clone()).unwrap();
		let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
			Arc::new(trust),
			provider.clone(),
		)
		.build()
		.unwrap();
		let config = rustls::ServerConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_client_cert_verifier(verifier)
			.with_single_cert(
				vec![server.cert.der().clone()],
				rustls::pki_types::PrivateKeyDer::Pkcs8(server.signing_key.serialize_der().into()),
			)
			.unwrap();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!(
			"tls://{}?workload_dir={}",
			listener.local_addr().unwrap(),
			dir.display()
		);
		Self {
			listener,
			url,
			user,
			tls: TlsAcceptor::from(Arc::new(config)),
			_material: material,
		}
	}

	/// Fail the first retry before INFO. Rebinding a port after disconnect
	/// races async-nats' own attempt with the supervisor's new connection.
	pub async fn refuse_retry(&self) {
		let (socket, _) = self.listener.accept().await.unwrap();
		drop(socket);
	}

	pub async fn accept(&self) -> Peer {
		let (mut socket, _) = self.listener.accept().await.unwrap();
		socket.set_nodelay(true).unwrap();
		socket
			.write_all(
				b"INFO {\"tls_required\":true,\"auth_required\":true,\"max_payload\":1048576}\r\n",
			)
			.await
			.unwrap();
		let mut peer = Peer(BufReader::new(self.tls.accept(socket).await.unwrap()));
		assert!(peer.command().await.starts_with("CONNECT "));
		let inbox = peer.command().await;
		assert!(inbox.starts_with(&format!("SUB _INBOX.{}.", self.user)));
		let sid = inbox.split_whitespace().last().unwrap();
		let info = peer.command().await;
		let reply = info
			.strip_prefix("PUB $SYS.REQ.USER.INFO ")
			.unwrap()
			.strip_suffix(" 0")
			.unwrap();
		assert_eq!(peer.command().await, "");
		peer.deliver(
			reply,
			sid,
			&serde_json::json!({"data": {"user": self.user}}),
		)
		.await;
		peer
	}
}

pub(super) struct Peer(BufReader<TlsStream<TcpStream>>);

impl Peer {
	pub async fn command(&mut self) -> String {
		loop {
			let mut line = String::new();
			assert_ne!(
				self.0.read_line(&mut line).await.unwrap(),
				0,
				"connection closed"
			);
			if line != "PING\r\n" {
				return line.trim_end().to_owned();
			}
			self.0.write_all(b"PONG\r\n").await.unwrap();
		}
	}

	pub async fn subscription(&mut self, subject: &str) -> String {
		let cmd = self.command().await;
		let (sub, sid) = cmd.rsplit_once(' ').unwrap();
		assert_eq!(sub, format!("SUB {subject}"));
		sid.to_owned()
	}

	pub async fn deliver(&mut self, subject: &str, sid: &str, value: &impl serde::Serialize) {
		let payload = serde_json::to_string(value).unwrap();
		let frame = format!("MSG {subject} {sid} {}\r\n{payload}\r\n", payload.len());
		self.0.write_all(frame.as_bytes()).await.unwrap();
	}
}
