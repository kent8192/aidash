use super::*;
use secrecy::SecretString;
use std::time::Duration;

fn clients() -> Clients {
	Clients::new(
		reqwest::Client::new(),
		Duration::from_secs(5),
		Duration::from_secs(1),
	)
	.unwrap()
}

fn access(keyless: Option<Destination>) -> Access {
	Access {
		endpoint: "https://embeddings.example/v1".into(),
		bearer: SecretString::from(String::new()),
		keyless,
	}
}

#[tokio::test]
async fn a_name_resolving_to_loopback_is_refused_before_connecting() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let error = clients()
		.public
		.post(format!("http://localhost:{port}/v1/embeddings"))
		.send()
		.await
		.unwrap_err();
	assert!(matches!(
		send_error(error),
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied)
	));
	assert!(
		tokio::time::timeout(Duration::from_millis(200), listener.accept())
			.await
			.is_err(),
		"no connection may reach the loopback listener"
	);
}

/// A permitted origin cannot redirect a request to another origin.
#[tokio::test]
async fn permitted_origins_follow_no_redirects() {
	use axum::{Router, http::StatusCode, response::Redirect, routing::get};
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let app = Router::new()
		.route("/v1", get(|| async { Redirect::temporary("/elsewhere") }))
		.route("/elsewhere", get(|| async { StatusCode::OK }));
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let clients = clients();
	let client = clients
		.select(&access(Some(Destination::Permitted)))
		.unwrap();
	let response = client.get(format!("{url}/v1")).send().await.unwrap();
	assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
	server.abort();
}
