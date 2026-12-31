//! What the server and the migration publish before PostgreSQL is there, which Compose service
//! gets a certificate, and what a standalone preview replica learns from the listener.
use super::*;
use crate::{
	config::settings::{Core, WorkloadSettings},
	database::{
		postgres_timestamp,
		scope::DatabaseScope,
		test_database::{database, with_login},
		test_root,
	},
	http::{Actor, Request as Asked},
	models::{Identities, OidcExchanges},
	registry::tests::participant,
};
use aidash_application::{
	OutsideTx,
	ports::WorkspaceRepository as _,
	preview::{Issued, live::Status},
};
use aidash_domain::{
	ids::IdentityId,
	preview::{
		PreviewSecret,
		live::{Limits, LivePreview},
	},
	workload::DatabaseAuthMode,
};
use aidash_test_infra::isolated::isolated_process;
use chrono::TimeDelta;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, IsCa};
use reinhardt::db::orm::Model;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use reqwest::StatusCode;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};
use uuid::Uuid;
use x509_parser::prelude::{FromDer as _, GeneralName, X509Certificate};

/// The directory that provisioning gives the issuer.
struct Provisioned(tempfile::TempDir);

impl Provisioned {
	fn new(listen: &str, keys: Value) -> Self {
		let provisioned = Self(tempfile::tempdir().unwrap());
		let key = provisioned.write_root("root.key");
		provisioned.describe(listen, &key, keys);
		provisioned
	}

	fn path(&self, name: &str) -> PathBuf {
		self.0.path().join(name)
	}

	/// Replace the root certificate. Its key goes to `name`.
	fn write_root(&self, name: &str) -> PathBuf {
		let anchor = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut ca = CertificateParams::default();
		ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
		let key = self.path(name);
		std::fs::write(&key, anchor.serialize_pem()).unwrap();
		let certificate = ca.self_signed(&anchor).unwrap().pem();
		publish(self.0.path(), "root.pem", certificate.as_bytes()).unwrap();
		key
	}

	fn describe(&self, listen: &str, root_key: &Path, keys: Value) {
		let descriptor = json!({
			"listen": listen,
			"root_certificate": self.path("root.pem"),
			"root_key": {"file": root_key},
			"material": self.path("material"),
			"authentication": {"kind": "compose", "keys": keys},
		});
		publish(
			self.0.path(),
			"issuer.json",
			descriptor.to_string().as_bytes(),
		)
		.unwrap();
	}

	fn settings(&self) -> ProjectSettings {
		settings(
			self.path("issuer.json").to_str().unwrap(),
			DatabaseAuthMode::WorkloadCertificate,
		)
	}

	fn published(&self, name: &str) -> Vec<u8> {
		std::fs::read(self.path("material").join(name)).unwrap()
	}
}

fn settings(issuer_file: &str, database_auth_mode: DatabaseAuthMode) -> ProjectSettings {
	ProjectSettings {
		core: Core {
			databases: BTreeMap::new(),
		},
		workload: WorkloadSettings {
			issuer_file: issuer_file.into(),
			database_auth_mode,
		},
		kubernetes: Settings {
			endpoint: String::new(),
			namespace: String::new(),
			release: String::new(),
			ca_file: String::new(),
			token_file: String::new(),
		},
	}
}

/// What went wrong, for an answer without a `Debug` of its own.
fn refusal<T>(answer: Result<T>) -> Error {
	answer.err().expect("a refusal")
}

#[tokio::test]
async fn only_a_database_with_workload_certificates_needs_an_issuer() {
	let local = settings("", DatabaseAuthMode::Local);
	assert!(start(&local).await.unwrap().is_none());
	assert!(prepare_migration(&local).await.unwrap().is_none());

	let certificates = settings("", DatabaseAuthMode::WorkloadCertificate);
	assert_eq!(
		refusal(start(&certificates).await).to_string(),
		"Workload certificate: server requires workload.issuer_file"
	);
	assert_eq!(
		refusal(prepare_migration(&certificates).await).to_string(),
		"Workload certificate: migration requires workload.issuer_file"
	);

	// A named file has to be there and to describe an issuer, whatever the mode is.
	let root = tempfile::tempdir().unwrap();
	let file = root.path().join("issuer.json");
	let named = settings(file.to_str().unwrap(), DatabaseAuthMode::Local);
	assert!(matches!(
		refusal(start(&named).await),
		Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound
	));
	std::fs::write(&file, r#"{"listen": "127.0.0.1:0"}"#).unwrap();
	assert!(matches!(refusal(start(&named).await), Error::Invalid(_)));
}

/// A migration can take longer than the root it started with. The certificate it connects
/// with follows a new root, and a root without its key never replaces a good one.
#[tokio::test]
async fn a_migration_keeps_its_certificate_through_a_change_of_the_root() {
	// Arrange
	let provisioned = Provisioned::new("127.0.0.1:0", json!([]));
	let first = std::fs::read(provisioned.path("root.pem")).unwrap();
	let _issuer = prepare_migration(&provisioned.settings())
		.await
		.unwrap()
		.unwrap();
	let key = provisioned.published("tls.key");
	assert_eq!(provisioned.published("ca.pem"), first);
	verify_migration(&provisioned);

	// Act: the certificate comes before the descriptor that names its key.
	tokio::time::pause();
	let next = provisioned.write_root("next.key");
	for _ in 0..50 {
		tokio::time::advance(Duration::from_secs(6)).await;
	}
	assert_eq!(provisioned.published("ca.pem"), first);
	provisioned.describe("127.0.0.1:0", &next, json!([]));
	let second = std::fs::read(provisioned.path("root.pem")).unwrap();
	assert_ne!(first, second);
	// Files are read on the real clock, and the wait between two looks on the paused one.
	let deadline = Instant::now() + Duration::from_secs(30);
	let issued = provisioned.published("tls.crt");
	while provisioned.published("ca.pem") != second || provisioned.published("tls.crt") == issued {
		assert!(Instant::now() < deadline, "the certificate is renewed");
		tokio::time::advance(Duration::from_secs(6)).await;
	}

	// Assert
	assert_eq!(provisioned.published("tls.key"), key);
	verify_migration(&provisioned);
}

/// The published files name the migration, end with the root and fit each other.
fn verify_migration(provisioned: &Provisioned) {
	let der = |pem: &[u8]| {
		CertificateDer::pem_slice_iter(pem)
			.collect::<std::result::Result<Vec<_>, _>>()
			.unwrap()
	};
	let chain = provisioned.published("tls.crt");
	let (certificates, roots) = (der(&chain), der(&provisioned.published("ca.pem")));
	assert_eq!((certificates.len(), roots.len()), (2, 1));
	let (_, leaf) = X509Certificate::from_der(&certificates[0]).unwrap();
	let (_, issuing) = X509Certificate::from_der(&certificates[1]).unwrap();
	let (_, root) = X509Certificate::from_der(&roots[0]).unwrap();
	leaf.verify_signature(Some(issuing.public_key())).unwrap();
	issuing.verify_signature(Some(root.public_key())).unwrap();
	let names = leaf.subject_alternative_name().unwrap().unwrap();
	assert_eq!(
		names.value.general_names,
		[GeneralName::DNSName("migration.workload.aidash.internal")]
	);
	let expires_at = String::from_utf8(provisioned.published("expires_at")).unwrap();
	assert_eq!(
		expires_at,
		leaf.validity().not_after.timestamp().to_string()
	);
	let key = String::from_utf8(provisioned.published("tls.key")).unwrap();
	let key = KeyPair::from_pem(&key).unwrap();
	assert!(tls(std::str::from_utf8(&chain).unwrap(), &key).is_ok());
}

enum StartFile {
	Holds(&'static str),
	Absent,
	Link,
	Directory,
}
use StartFile::{Absent, Directory, Holds, Link};

const TOKEN: &str = "1212121212121212121212121212121212121212121212121212121212121212";
const OTHER: &str = "3434343434343434343434343434343434343434343434343434343434343434";

#[rstest]
#[case::its_own_key(&[Holds(TOKEN)], TOKEN, None)]
// Compose starts the services in any order, and an editor may end the file with a newline.
#[case::beside_a_service_that_has_not_started(
	&[Absent, Holds("1212121212121212121212121212121212121212121212121212121212121212\n")],
	TOKEN,
	None
)]
#[case::a_short_key(&[Holds("12")], "12", Some("unauthorized"))]
#[case::the_key_of_nobody(&[Absent, Holds(OTHER)], TOKEN, Some("unauthorized"))]
#[case::a_key_of_two_services(
	&[Holds(TOKEN), Holds(TOKEN)],
	TOKEN,
	Some("Workload certificate: duplicate Compose start key")
)]
#[case::a_directory_for_a_key(&[Directory], TOKEN, Some("unauthorized"))]
// The file of a start key must not lead anywhere else.
#[case::a_link_to_a_key(&[Link], TOKEN, Some("symbolic link"))]
#[tokio::test]
async fn a_compose_service_enrols_with_the_start_key_of_its_own_file(
	#[case] files: &[StartFile],
	#[case] token: &str,
	#[case] refused: Option<&str>,
) {
	// Arrange
	let worker = WorkloadIdentity::new(Workload::Worker, Some("cell-a".into())).unwrap();
	let provisioned = Provisioned::new("127.0.0.1:0", json!([]));
	let mut keys = Vec::new();
	for (index, file) in files.iter().enumerate() {
		let path = provisioned.path(&format!("start-{index}"));
		match file {
			Holds(key) => std::fs::write(&path, key).unwrap(),
			Absent => {}
			Directory => std::fs::create_dir(&path).unwrap(),
			Link => {
				let target = provisioned.path("elsewhere");
				std::fs::write(&target, token).unwrap();
				std::os::unix::fs::symlink(&target, &path).unwrap();
			}
		}
		keys.push(json!({"file": path, "identity": worker}));
	}
	provisioned.describe("127.0.0.1:0", &provisioned.path("root.key"), json!(keys));
	let settings = provisioned.settings();
	let config = descriptor(&settings).await.unwrap().unwrap();
	let issuer = Issuer::load(config, &settings).await.unwrap();
	let mut csr = CertificateParams::default();
	csr.distinguished_name = DistinguishedName::new();
	let csr = csr
		.serialize_request(&KeyPair::generate().unwrap())
		.unwrap()
		.pem()
		.unwrap();
	let request = Request {
		identity: worker.clone(),
		csr,
	};

	// Act
	let answer = issuer.enrol(token, request).await;

	// Assert
	match refused {
		None => {
			let chain = answer.unwrap();
			let leaf = CertificateDer::from_pem_slice(chain.as_bytes()).unwrap();
			let (_, leaf) = X509Certificate::from_der(&leaf).unwrap();
			let names = leaf.subject_alternative_name().unwrap().unwrap();
			let name = worker.dns_name();
			assert_eq!(names.value.general_names, [GeneralName::DNSName(&name)]);
		}
		Some(reason) => {
			let refusal = refusal(answer).to_string();
			assert!(refusal.contains(reason), "{refusal}");
		}
	}
}

#[tokio::test]
async fn a_migrated_database_lets_the_server_go_on_with_and_without_an_issuer() {
	let db = database().await;
	let issuer = Some(Server(tokio::spawn(std::future::pending())));
	for issuer in [&issuer, &None] {
		tokio::time::timeout(Duration::from_secs(30), wait_for_database(&db.url, issuer))
			.await
			.expect("the database is ready")
			.unwrap();
	}
}

/// A login of `person` at a dashboard on `http://localhost:8080`.
async fn sign_in(
	store: &crate::Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	token: &PreviewSecret,
) -> Uuid {
	let id = Uuid::new_v4();
	store
		.pool
		.atomic_with(outside, &DatabaseScope::Global, async |tx| {
			let identity = Identities::objects()
				.filter(Identities::field_id().eq(person.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.unwrap();
			let now = postgres_timestamp(Utc::now());
			OidcExchanges {
				id,
				issuer: identity.issuer,
				callback_uri: "http://localhost:8080/auth/oidc/callback".into(),
				state_hash: vec![2; 32],
				browser_hash: vec![1; 32],
				nonce: "login".into(),
				return_to: "/".into(),
				pkce_verifier: String::new(),
				created_at: now,
				expires_at: now + TimeDelta::minutes(2),
				consumed_at: Some(now),
				identity_id: Some(person.get()),
				auth_time: Some(now),
				provider_session: None,
				session_token_hash: Some(Sha256::digest(token.expose()).to_vec()),
				csrf_hash: Some(vec![3; 32]),
				session_expires_at: Some(now + TimeDelta::hours(1)),
				session_last_seen_at: Some(now),
				session_ended_at: None,
			}
			.add(tx)
			.await
		})
		.await
		.unwrap();
	id
}

async fn exchanges(store: &crate::Store) -> Vec<OidcExchanges> {
	test_root(async |outside| {
		store
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				OidcExchanges::rows(tx).await
			})
			.await
			.unwrap()
	})
	.await
}

/// The replica's own database login cannot read a session. It asks the server's issuer listener,
/// at a fixed port, about every request.
#[tokio::test]
async fn a_standalone_preview_replica_serves_what_the_server_admits_until_the_login_ends() {
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let pod = MockServiceWorker::new();
		pod.handle(
			rest::get("/data").respond_with(|_| MockResponse::json(json!({"from": "the Pod"}))),
		);
		pod.start().await;
		let port = reqwest::Url::parse(&pod.url()).unwrap().port().unwrap();
		let provisioned = Provisioned::new("127.0.0.1:8443", json!([]));
		let profile = provisioned.path("profile.json");
		let storage = provisioned.path("blobs");
		let content = json!({"admission": true, "storage": storage});
		std::fs::write(&profile, content.to_string()).unwrap();
		let listen = std::net::TcpListener::bind("127.0.0.1:0")
			.unwrap()
			.local_addr()
			.unwrap();
		assert!(
			!isolated_process(&[
				("AIDASH_CAPABILITY_PROFILE", profile.to_str().unwrap()),
				(
					"AIDASH_WORKLOAD_DIR",
					provisioned.path("material").to_str().unwrap()
				),
				(
					"AIDASH_WORKLOAD_ISSUER_FILE",
					provisioned.path("issuer.json").to_str().unwrap()
				),
				("AIDASH_ISSUER_HOST", "127.0.0.1"),
				("AIDASH_OIDC_PUBLIC_ORIGIN", "http://localhost:8080"),
				("AIDASH_PREVIEW_DOMAIN", "localhost"),
				("AIDASH_PREVIEW_LISTEN", listen.to_string().as_str()),
				("AIDASH_PREVIEW_POD_PORT", port.to_string().as_str()),
			])
			.await
		);
		// The Pod gets the request and never the cookie of the gateway.
		let calls = pod.all_calls();
		assert_eq!(calls.len(), 1);
		assert!(calls[0].url.ends_with("/data?x=1"), "{}", calls[0].url);
		assert!(!calls[0].headers.contains_key("cookie"));
		return;
	}

	// Arrange: the server, with an Artifact and a Live preview of a Run.
	let variable = |name: &str| std::env::var(name).unwrap();
	let (db, mut store, ws, person) = crate::testing::workspace().await;
	store.blobs = crate::bootstrap::blobs().unwrap();
	crate::preview::register(store.clone());
	let settings = settings(
		&variable("AIDASH_WORKLOAD_ISSUER_FILE"),
		DatabaseAuthMode::WorkloadCertificate,
	);
	let _issuer = start(&settings).await.unwrap().unwrap();
	let token = PreviewSecret::generate().unwrap();
	let id = Uuid::new_v4();
	let port: u16 = variable("AIDASH_PREVIEW_POD_PORT").parse().unwrap();
	let (session, urls) = test_root(async |outside| {
		let session = sign_in(&store, outside, person, &token).await;
		let auth = participant(&store, outside, ws, person, "author", Default::default()).await;
		let artifact = crate::tasks::publish(
			&store,
			outside,
			auth,
			json!({"name": "answer.txt", "media_type": "text/plain"}),
			b"The answer".to_vec(),
		)
		.await
		.unwrap()
		.reference();
		store
			.transact(outside, ws, |state, now| {
				let mut preview =
					LivePreview::starting(id, ws, auth.run_id, port, Limits::default(), now)?;
				preview.serving("127.0.0.1", now);
				let saved = json!({
					"auth": auth, "status": Status::of(&preview),
					"address": "127.0.0.1", "confirmed": false,
				});
				state
					.task_mut(auth.task_id)?
					.contexts
					.entry(auth.run_id)
					.or_insert_with(|| json!({}))["live_preview"] = saved;
				Ok(())
			})
			.await
			.unwrap();
		let by = Actor {
			person,
			subject: "person".into(),
			email: None,
			run: None,
			script: None,
		};
		let mut urls = Vec::new();
		for (route, body) in [
			(
				"artifact-tickets",
				json!({
					"workspace_id": ws,
					"artifact_id": artifact.artifact_id,
					"version": artifact.version,
				}),
			),
			("live-tickets", json!({"live_preview_id": id})),
		] {
			let path = format!("api/previews/{route}");
			let cookie = format!("aidash-session={}", token.expose());
			let mut headers = http::HeaderMap::new();
			headers.insert("cookie", http::HeaderValue::from_str(&cookie).unwrap());
			let request = Asked {
				method: "POST".into(),
				path: path.clone(),
				headers,
				body: serde_json::to_vec(&body).unwrap().into(),
				query: Default::default(),
			};
			let path: Vec<&str> = path.split('/').collect();
			let reply = Box::pin(crate::preview::handle(
				&store, outside, &by, &path, &request,
			))
			.await
			.unwrap();
			let issued: Issued = serde_json::from_slice(&reply.body).unwrap();
			urls.push(reqwest::Url::parse(&issued.url).unwrap());
		}
		(session, urls)
	})
	.await;

	// Act
	let address = variable("AIDASH_PREVIEW_LISTEN");
	let login = with_login(&db.url, "aidash_preview");
	let (stop, stopped) = tokio::sync::watch::channel(false);
	let replica = crate::preview::serve(&login, stopped);
	let browser = async {
		tokio::time::timeout(Duration::from_secs(30), async {
			while tokio::net::TcpStream::connect(&address).await.is_err() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("the replica listens");
		let client = reqwest::Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.pool_max_idle_per_host(0)
			.build()
			.unwrap();
		let get = async |host: &str, path: &str, cookie: &str| {
			client
				.get(format!("http://{address}{path}"))
				.header("host", host)
				.header("cookie", cookie)
				.send()
				.await
				.unwrap()
		};
		let mut opened = Vec::new();
		for url in &urls {
			let host = url.host_str().unwrap();
			let ticket = format!("{}?{}", url.path(), url.query().unwrap());
			let redirect = get(host, &ticket, "").await;
			assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
			let cookie = redirect.headers()["set-cookie"].to_str().unwrap();
			let cookie = cookie.split(';').next().unwrap().to_owned();
			let replayed = get(host, &ticket, "").await;
			assert_eq!(replayed.status(), StatusCode::FORBIDDEN);
			opened.push((host, cookie));
		}
		let [(file, reader), (live, viewer)] = &opened[..] else {
			panic!("two previews are open");
		};

		// Assert
		let page = get(file, "/", reader).await;
		assert_eq!(page.status(), StatusCode::OK);
		let policy = page.headers()["content-security-policy"].to_str().unwrap();
		assert!(
			policy.contains("frame-ancestors http://localhost:8080"),
			"{policy}"
		);
		assert_eq!(page.text().await.unwrap(), "The answer");
		// The server counts the bytes that the replica sent.
		assert!(exchanges(&store).await.iter().any(|row| {
			serde_json::from_str::<Value>(&row.nonce).is_ok_and(|binding| binding["bytes"] == 10)
		}));
		let below = get(file, "/other", reader).await;
		assert_eq!(below.status(), StatusCode::NOT_FOUND);
		let proxied = get(live, "/data?x=1", viewer).await;
		assert_eq!(proxied.status(), StatusCode::OK);
		let answer: Value = serde_json::from_slice(&proxied.bytes().await.unwrap()).unwrap();
		assert_eq!(answer, json!({"from": "the Pod"}));
		let crossed = get(live, "/data", reader).await;
		assert_eq!(crossed.status(), StatusCode::FORBIDDEN);

		// The end of the login ends both, with nothing told to the replica.
		test_root(async |outside| {
			store
				.pool
				.atomic_with(outside, &DatabaseScope::Global, async |tx| {
					let mut login = OidcExchanges::objects()
						.filter(OidcExchanges::field_id().eq(session))
						.all_with_executor(tx)
						.await?
						.pop()
						.unwrap();
					login.session_ended_at = Some(postgres_timestamp(Utc::now()));
					login.put(tx).await
				})
				.await
				.unwrap()
		})
		.await;
		for (host, path, cookie) in [(file, "/", reader), (live, "/data", viewer)] {
			let refused = get(host, path, cookie).await;
			assert_eq!(refused.status(), StatusCode::FORBIDDEN);
		}
		stop.send_replace(true);
	};
	let (served, ()) = tokio::join!(replica, browser);
	served.unwrap();
}
