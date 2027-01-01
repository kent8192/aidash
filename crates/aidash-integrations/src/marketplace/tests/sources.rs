//! Which packages this Deployment's Marketplace Connection may bring in, and for whom.
use super::*;
use axum::{
	body::Body,
	response::{IntoResponse, Response},
};
use std::sync::{Arc, Mutex};

fn marketplace_source() -> PluginSource {
	PluginSource::Marketplace {
		plugin_id: Uuid::from_u128(1),
		version: "1.0.0".into(),
	}
}

fn connection(
	tenant_id: TenantId,
	personal_owner: Option<IdentityId>,
	secret_file: PathBuf,
) -> Connection {
	Connection {
		connection_id: Uuid::from_u128(9),
		owner_account_id: Uuid::from_u128(10),
		tenant_id,
		personal_owner,
		secret_file,
	}
}

fn secret(bytes: &[u8]) -> tempfile::NamedTempFile {
	let file = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(file.path(), bytes).unwrap();
	file
}

type Requests = Arc<Mutex<Vec<serde_json::Value>>>;

/// A Marketplace that gives every request what `answer` makes.
async fn marketplace(
	answer: impl Fn() -> Response + Clone + Send + Sync + 'static,
) -> (String, Requests) {
	let requests = Requests::default();
	let seen = requests.clone();
	let router = Router::new().route(
		"/api/marketplace/downloads",
		post(
			move |axum::Json(body): axum::Json<serde_json::Value>| async move {
				seen.lock().unwrap().push(body);
				answer()
			},
		),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
	(endpoint, requests)
}

async fn package(
	marketplace: Option<Client>,
	by: TenantAccess,
	source: &PluginSource,
) -> Result<Vec<PluginFile>> {
	let sources = Sources { marketplace };
	OutsideTx::test_root(async |outside| sources.package(outside, by, source).await).await
}

#[tokio::test]
async fn a_personal_library_serves_its_owner_and_names_no_workspace() {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let secret = secret(b"connection-secret\n");
	let (endpoint, requests) =
		marketplace(|| axum::Json(artifact(Some("1.0.0"))).into_response()).await;
	let library = |owner| {
		let connection = connection(tenant, Some(owner), secret.path().to_owned());
		Some(Client::new(&endpoint, connection).unwrap())
	};

	let somebody_else = package(library(Uuid::new_v4().into()), by, &marketplace_source()).await;
	assert!(
		matches!(
			somebody_else,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		),
		"{somebody_else:?}"
	);
	assert!(requests.lock().unwrap().is_empty());

	let files = package(library(by.identity_id()), by, &marketplace_source())
		.await
		.unwrap();
	assert_eq!(files.len(), 1);
	assert_eq!(files[0].path, "plugin.json");
	let requests = requests.lock().unwrap();
	assert_eq!(requests.len(), 1);
	assert!(requests[0].get("owner_workspace_id").is_none());
}

#[tokio::test]
async fn an_entitlement_that_ran_out_brings_nothing_in() {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let secret = secret(b"connection-secret");
	let (endpoint, _) = marketplace(|| {
		let mut expired = artifact(Some("1.0.0"));
		expired.entitlement_expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
		axum::Json(expired).into_response()
	})
	.await;
	let client = Client::new(
		&endpoint,
		connection(tenant, None, secret.path().to_owned()),
	)
	.unwrap();
	let answer = package(Some(client), by, &marketplace_source()).await;
	assert!(
		matches!(
			answer,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{answer:?}"
	);
}

const MIB: usize = 1024 * 1024;

fn announced() -> Response {
	vec![0_u8; 12 * MIB + 1].into_response()
}

fn streamed() -> Response {
	let chunks = (0..13).map(|_| Ok::<_, std::io::Error>(vec![0_u8; MIB]));
	Body::from_stream(futures_util::stream::iter(chunks)).into_response()
}

/// The Marketplace may announce the length of its answer or not. Neither fills this process.
#[rstest]
#[case::announced(announced)]
#[case::streamed(streamed)]
#[tokio::test]
async fn an_answer_over_the_limit_is_refused(#[case] answer: fn() -> Response) {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let secret = secret(b"connection-secret");
	let (endpoint, _) = marketplace(answer).await;
	let client = Client::new(
		&endpoint,
		connection(tenant, None, secret.path().to_owned()),
	)
	.unwrap();
	let error = package(Some(client), by, &marketplace_source())
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "Marketplace response too large");
}

/// The endpoint here answers nobody, so each refusal comes before a request.
#[rstest]
#[case::blank(b" \n".to_vec())]
#[case::two_words(b"connection secret".to_vec())]
#[case::no_text(vec![0xff])]
#[case::overlong(vec![b'a'; 8193])]
#[tokio::test]
async fn a_malformed_connection_secret_is_never_sent(#[case] bytes: Vec<u8>) {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let secret = secret(&bytes);
	let connection = connection(tenant, None, secret.path().to_owned());
	let client = Client::new("http://127.0.0.1:1", connection).unwrap();
	let error = package(Some(client), by, &marketplace_source())
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "invalid Marketplace Connection secret");
}

#[tokio::test]
async fn a_missing_connection_secret_is_an_outage_of_the_marketplace() {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let directory = tempfile::tempdir().unwrap();
	let connection = connection(tenant, None, directory.path().join("missing"));
	let client = Client::new("http://127.0.0.1:1", connection).unwrap();
	let error = package(Some(client), by, &marketplace_source())
		.await
		.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert_eq!(
		error.to_string(),
		"Marketplace Connection secret unavailable"
	);
}

/// Only a public package comes from here. The Registry copies the other kinds itself.
#[tokio::test]
async fn sources_of_the_tenant_itself_are_not_public_packages() {
	let tenant = Uuid::new_v4().into();
	let by = aidash_application::test_support::tenant_owner(tenant);
	let artifact = PluginSource::Artifact {
		artifact_id: Uuid::new_v4().into(),
		version: 1,
	};
	let authored = PluginSource::authored(&[]);
	for (source, message) in [
		(&artifact, "an Artifact is not a public package"),
		(&authored, "only the Tenant Configurator writes a Plugin"),
	] {
		let error = package(None, by, source).await.unwrap_err();
		assert_eq!(error.to_string(), message);
	}

	let unconnected = package(None, by, &marketplace_source()).await;
	assert!(
		matches!(
			unconnected,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{unconnected:?}"
	);

	let secret = secret(b"connection-secret");
	let connection = connection(tenant, None, secret.path().to_owned());
	let client = Client::new("http://127.0.0.1:1", connection).unwrap();
	let error = OutsideTx::test_root(async |outside| client.download(outside, by, &authored).await)
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "expected a Marketplace source");
}

/// The Connection's secret must not cross a network in the clear.
#[rstest]
#[case::plain_text("http://marketplace.example", false)]
#[case::encrypted("https://marketplace.example", true)]
#[case::this_host("http://localhost:8080", true)]
fn a_remote_marketplace_needs_https(#[case] endpoint: &str, #[case] accepted: bool) {
	let connection = connection(Uuid::new_v4().into(), None, "secret".into());
	match Client::new(endpoint, connection) {
		Ok(_) => assert!(accepted),
		Err(error) => {
			assert!(!accepted, "{error}");
			assert_eq!(
				error.to_string(),
				"Marketplace requires HTTPS except loopback"
			);
		}
	}
}
