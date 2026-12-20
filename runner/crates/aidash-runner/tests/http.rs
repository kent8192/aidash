use aidash_runner::*;
use aidash_runner_protocol::{control::*, version::*};
use axum::{
	body::Bytes,
	http::request::Parts,
	response::{IntoResponse, Response},
};
use opentelemetry::trace::TraceContextExt;
use rcgen::{
	BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
};
use std::{fs, net::SocketAddr, sync::Arc};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	sync::Notify,
	time::{Duration, timeout},
};
use tokio_rustls::{
	TlsConnector,
	rustls::{ClientConfig, RootCertStore, pki_types::PrivatePkcs8KeyDer},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

#[derive(Default)]
struct Controller {
	accepted: Notify,
	release: Notify,
	done: Notify,
}
#[async_trait::async_trait]
impl ControlPlane for Controller {
	async fn health(&self) -> Reply<RunnerHealth> {
		Ok(RunnerHealth {
			protocol: "aidash-runner/1".into(),
			runtime_class: "runsc".into(),
			image: "test".into(),
			maximum_seconds: 10,
			instance: Uuid::nil(),
			verified: false,
			probe: None,
			python_verified: false,
		})
	}
	async fn handshake(&self) -> Reply<Handshake> {
		let v = SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		};
		Ok(Handshake {
			admission: PodHealth {
				protocol: "aidash-runner/3".into(),
				verified: false,
				error: Some("probe pending".into()),
			},
			runner: RunnerManifest {
				protocol_version: WireProtocolVersion(v),
				capabilities: Default::default(),
			},
			helper: HelperManifest {
				protocol_version: HelperProtocolVersion(v),
				capabilities: Default::default(),
			},
			node_guard: NodeGuardManifest {
				protocol_version: NodeGuardProtocolVersion(v),
				capabilities: Default::default(),
			},
			sandbox: SandboxManifest {
				protocol_version: SandboxProtocolVersion(v),
				capabilities: Default::default(),
			},
			acp: AcpManifest {
				protocol_version: AcpProtocolVersion(v),
				capabilities: Default::default(),
			},
		})
	}
	async fn activity(&self) -> Reply<Activity> {
		Ok(Activity {
			protocol: "aidash-runner-activity/1".into(),
			counts: Default::default(),
			busy: true,
			last_work_completed: 0.into(),
		})
	}
	async fn receipts(&self, q: ReceiptQuery) -> Reply<ReceiptPage> {
		Ok(ReceiptPage {
			instance: Uuid::nil(),
			receipts: vec![],
			next_after: q.after,
			pending_evidence: 0,
		})
	}
	async fn acknowledge(&self, id: Uuid, ack: AllocationAck) -> Reply<AllocationAcknowledgement> {
		self.accepted.notify_one();
		self.release.notified().await;
		self.done.notify_one();
		Ok(AllocationAcknowledgement {
			allocation_id: id,
			instance: ack.instance,
			digest: ack.digest,
			acknowledged: true,
		})
	}
	async fn dispatch(&self, parts: Parts, body: Bytes) -> Reply<Response> {
		if parts.uri.path() == "/v2/large" {
			return Ok(vec![0u8; 8 << 20].into_response());
		}
		let trace = tracing::Span::current()
			.context()
			.span()
			.span_context()
			.trace_id();
		Ok(format!("{} {trace}", body.len()).into_response())
	}
}

async fn start(auth: Auth) -> (SocketAddr, Arc<Controller>) {
	static INIT: std::sync::Once = std::sync::Once::new();
	INIT.call_once(|| telemetry::initialize().unwrap());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let plane = Arc::new(Controller::default());
	tokio::spawn(serve(listener, auth, plane.clone()));
	(addr, plane)
}
async fn send(mut stream: impl AsyncRead + AsyncWrite + Unpin, route: &str, body: &[u8]) -> String {
	let request = format!(
		"{route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-request-id: abc\r\ntraceparent: 00-0123456789abcdef0123456789abcdef-0123456789abcdef-01\r\nContent-Length: {}\r\n\r\n",
		body.len()
	);
	stream.write_all(request.as_bytes()).await.unwrap();
	let _ = stream.write_all(body).await;
	let mut response = String::new();
	let _ = timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
		.await
		.unwrap();
	response
}

#[tokio::test]
async fn limits_and_trace() {
	let (addr, _) = start(Auth::Loopback).await;
	for (route, size) in [
		("POST /v2/mcp/call", 6 << 20),
		("POST /v3/tasks/t/browser/call", 6 << 20),
		("PATCH /v2/base/chunk", 16 << 20),
		("PATCH /v3/spaces/s/base/blobs/d", 3 << 20),
		("POST /v3/external-agent-jobs/j/inputs/f", 3 << 20),
	] {
		let r = send(
			TcpStream::connect(addr).await.unwrap(),
			route,
			&vec![1; size],
		)
		.await;
		assert!(
			r.starts_with("HTTP/1.1 200")
				&& r.contains("x-request-id: abc")
				&& r.ends_with(&format!("{size} 0123456789abcdef0123456789abcdef")),
			"{r}"
		);
	}
	for (route, size) in [
		("POST /v2/commands/submit", 2 << 20),
		("POST /v2/mcp/call", 6 << 20),
		("PATCH /v2/base/chunk", 16 << 20),
	] {
		let r = send(
			TcpStream::connect(addr).await.unwrap(),
			route,
			&vec![0; size + 1],
		)
		.await;
		assert!(r.starts_with("HTTP/1.1 413"), "{r}");
	}
}

#[tokio::test]
async fn disconnect_after_accept_and_during_write() {
	let (addr, plane) = start(Auth::Loopback).await;
	let mut client = TcpStream::connect(addr).await.unwrap();
	let body = serde_json::json!({"instance":Uuid::nil(),"digest":"test"}).to_string();
	client
		.write_all(
			format!(
				"POST /v1/allocations/{}/ack HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
				Uuid::nil(),
				body.len()
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	timeout(Duration::from_secs(3), plane.accepted.notified())
		.await
		.unwrap();
	drop(client);
	tokio::time::sleep(Duration::from_millis(50)).await;
	plane.release.notify_one();
	timeout(Duration::from_secs(3), plane.done.notified())
		.await
		.unwrap();
	let mut client = TcpStream::connect(addr).await.unwrap();
	client
		.write_all(b"GET /v2/large HTTP/1.1\r\nHost: localhost\r\n\r\n")
		.await
		.unwrap();
	let mut prefix = [0; 1024];
	client.read_exact(&mut prefix).await.unwrap();
	assert!(prefix.starts_with(b"HTTP/1.1 200"));
	drop(client);
	assert!(
		send(
			TcpStream::connect(addr).await.unwrap(),
			"GET /v1/health",
			b""
		)
		.await
		.starts_with("HTTP/1.1 200")
	);
}

fn ca() -> CertifiedIssuer<'static, KeyPair> {
	let mut params = CertificateParams::default();
	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}
fn leaf(
	ca: &CertifiedIssuer<'_, KeyPair>,
	role: &str,
	cell: &str,
) -> (rcgen::Certificate, KeyPair) {
	let mut dn = DistinguishedName::new();
	let suffix = if cell.is_empty() {
		String::new()
	} else {
		dn.push(DnType::OrganizationalUnitName, cell);
		format!(".{cell}")
	};
	dn.push(DnType::CommonName, role);
	let mut params =
		CertificateParams::new(vec![format!("{role}{suffix}.workload.aidash.internal")]).unwrap();
	params.distinguished_name = dn;
	let key = KeyPair::generate().unwrap();
	(params.signed_by(&key, ca).unwrap(), key)
}

#[tokio::test]
async fn workload_authorization_and_rotation() {
	let dir = tempfile::tempdir().unwrap();
	let install = |ca: &CertifiedIssuer<'_, KeyPair>| {
		let (cert, key) = leaf(ca, "runner", "blue");
		fs::write(dir.path().join("tls.crt"), cert.pem()).unwrap();
		fs::write(dir.path().join("tls.key"), key.serialize_pem()).unwrap();
		fs::write(dir.path().join("ca.pem"), ca.pem()).unwrap();
	};
	let first = ca();
	install(&first);
	let (addr, _) = start(Auth::Workload(dir.path().into())).await;
	let second = ca();
	for issuer in [&first, &second] {
		if std::ptr::eq(issuer, &second) {
			install(issuer);
		}
		for (role, cell, path, status) in [
			("activity", "blue", "/v1/activity", 200),
			("activity", "blue", "/v2/health", 403),
			("activity", "blue", "/unknown", 403),
			("activity", "red", "/v1/activity", 403),
			("worker", "blue", "/v1/health", 200),
			("worker", "red", "/v1/health", 403),
			("server", "red", "/v1/health", 403),
			("server", "", "/v1/health", 200),
			("server", "", "/v2/health", 200),
			("server", "", "/v3/health", 200),
			("server", "", "/v1/allocations/receipts", 200),
		] {
			let (cert, key) = leaf(issuer, role, cell);
			let mut roots = RootCertStore::empty();
			roots.add(issuer.der().clone()).unwrap();
			let config = ClientConfig::builder_with_provider(Arc::new(
				tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
			))
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_client_auth_cert(
				vec![cert.der().clone()],
				PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
			)
			.unwrap();
			let stream = TlsConnector::from(Arc::new(config))
				.connect(
					"runner.blue.workload.aidash.internal".try_into().unwrap(),
					TcpStream::connect(addr).await.unwrap(),
				)
				.await
				.unwrap();
			let r = send(stream, &format!("GET {path}"), b"").await;
			assert!(
				r.starts_with(&format!("HTTP/1.1 {status}")),
				"{role} {cell} {path} {r}"
			);
			if status == 200 && matches!(path, "/v2/health" | "/v3/health") {
				let v: serde_json::Value =
					serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap();
				assert_eq!(v["verified"], false);
				for peer in ["runner", "helper", "node_guard", "sandbox", "acp"] {
					assert_eq!(v[peer]["protocol_version"], "1.0.0");
				}
			}
		}
	}
}

#[tokio::test]
async fn bearer_is_required_even_on_localhost() {
	let (addr, _) = start(Auth::Bearer("local-token".into())).await;
	for (token, status) in [("wrong", 401), ("local-token", 200)] {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		stream.write_all(format!("GET /v1/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
		let mut r = String::new();
		stream.read_to_string(&mut r).await.unwrap();
		assert!(r.starts_with(&format!("HTTP/1.1 {status}")), "{r}");
	}
}
