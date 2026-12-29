// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_application::OutsideTx;

const WORKSPACE: WorkspaceId = WorkspaceId::new(Uuid::from_u128(123));

#[test]
fn resources_and_numeric_pins_are_confined_to_the_configured_environment() {
	let store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	let id = Uuid::now_v7();
	let resource = store.resource(id);
	assert_eq!(
		resource,
		format!("projects/byok-project/secrets/aidash-dev-cred-{id}")
	);
	assert!(store.validate_resource(&resource).is_ok());
	assert_eq!(
		store
			.physical_version(WORKSPACE, &format!("{resource}/versions/1"))
			.unwrap(),
		format!("{resource}-{WORKSPACE}/versions/1")
	);
	for value in [
		resource.replace("dev-cred", "prod-cred"),
		resource.replace("byok-project", "shared-project"),
		resource.replace(&id.to_string(), &Uuid::new_v4().to_string()),
	] {
		assert!(store.validate_resource(&value).is_err());
	}
	for pin in ["latest", "0", "01", "+1", "1:access", "../access"] {
		assert!(
			store
				.physical_version(WORKSPACE, &format!("{resource}/versions/{pin}"))
				.is_err()
		);
	}
}

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}
async fn serve(app: axum::Router) -> (String, Server) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	(
		url,
		Server(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		})),
	)
}
#[tokio::test]
async fn rest_store_writes_payload_once_and_uses_only_metadata_and_lifecycle_endpoints() {
	use axum::{
		Json, Router,
		body::Bytes,
		http::{HeaderMap, Method, Uri},
	};
	use std::sync::{Arc, Mutex};
	let id = Uuid::now_v7();
	let resource = format!("projects/byok-project/secrets/aidash-dev-cred-{id}");
	let calls = Arc::new(Mutex::new(Vec::new()));
	let history = calls.clone();
	let remote = format!("{resource}-{WORKSPACE}");
	let app=Router::new().fallback(move |method:Method,uri:Uri,headers:HeaderMap,body:Bytes| { let history=history.clone();let remote=remote.clone(); async move {
  let path=uri.to_string();
  let value = if path=="/token" { assert_eq!(headers["metadata-flavor"],"Google"); json!({"access_token":"metadata-token","expires_in":3600}) } else {
  assert_eq!(headers["authorization"],"Bearer metadata-token");
  let body:Value=if body.is_empty(){Value::Null}else{serde_json::from_slice(&body).unwrap()};
  history.lock().unwrap().push((method.to_string(),path.clone(),body));
  if path.contains(":addVersion") {json!({"name":format!("{remote}/versions/2")})}
  else if path.contains("pageToken="){json!({"versions":[{"name":format!("{remote}/versions/3"),"state":"DESTROYED"}]})}
  else if path.contains("?pageSize="){json!({"versions":[{"name":format!("{remote}/versions/1"),"state":"DISABLED"},{"name":format!("{remote}/versions/2"),"state":"ENABLED"}],"nextPageToken":"next page"})}
  else if method==Method::GET && path.ends_with("/versions/1"){json!({"state":"DISABLED"})}
  else if method==Method::GET && path.ends_with("/versions/3"){json!({"state":"DESTROYED"})}
  else {json!({"state":"ENABLED"})}
  };
  ([("Metadata-Flavor", "Google")], Json(value))
 }});
	let (url, _server) = serve(app).await;
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	store.api = format!("{url}/v1");
	store.metadata = format!("{url}/token");
	OutsideTx::test_root(async |outside| store.create(outside, WORKSPACE, id).await)
		.await
		.unwrap();
	let key: SecretString = "canary-provider-write-only-key".into();
	let version = OutsideTx::test_root(async |outside| {
		store.add_version(outside, WORKSPACE, &resource, &key).await
	})
	.await
	.unwrap();
	assert_eq!(version, format!("{resource}/versions/2"));
	assert_eq!(
		OutsideTx::test_root(async |outside| store.versions(outside, WORKSPACE, &resource).await)
			.await
			.unwrap()
			.len(),
		2
	);
	OutsideTx::test_root(async |outside| store.disable(outside, WORKSPACE, &version).await)
		.await
		.unwrap();
	OutsideTx::test_root(async |outside| {
		store
			.disable(outside, WORKSPACE, &format!("{resource}/versions/1"))
			.await
	})
	.await
	.unwrap();
	OutsideTx::test_root(async |outside| store.destroy(outside, WORKSPACE, &version).await)
		.await
		.unwrap();
	OutsideTx::test_root(async |outside| {
		store
			.destroy(outside, WORKSPACE, &format!("{resource}/versions/3"))
			.await
	})
	.await
	.unwrap();
	OutsideTx::test_root(async |outside| store.delete(outside, WORKSPACE, &resource).await)
		.await
		.unwrap();
	let calls = calls.lock().unwrap();
	assert!(
		calls.iter().all(|(_, p, _)| !p.contains(":access")
			&& (!p.ends_with("/secrets") || p.contains("secretId=")))
	);
	let created = &calls[0].2;
	assert_eq!(
		created["replication"]["userManaged"]["replicas"][0]["location"],
		"us-central1"
	);
	assert_eq!(created["labels"].as_object().unwrap().len(), 2);
	let writes: Vec<_> = calls
		.iter()
		.filter(|(_, p, _)| p.ends_with(":addVersion"))
		.collect();
	assert_eq!(writes.len(), 1);
	assert_eq!(
		writes[0].2["payload"]["data"],
		base64::engine::general_purpose::STANDARD.encode(key.expose_secret())
	);
	assert!(
		!calls
			.iter()
			.any(|(_, p, _)| p.ends_with("/versions/1:disable")
				|| p.ends_with("/versions/3:destroy"))
	);
	assert!(
		calls
			.iter()
			.any(|(_, p, _)| p.ends_with("/versions/2:disable"))
	);
	assert!(
		calls
			.iter()
			.any(|(_, p, _)| p.ends_with("/versions/2:destroy"))
	);
}
#[tokio::test]
async fn rest_store_rejects_metadata_tokens_without_the_google_response_header() {
	use axum::{Json, Router, http::Uri};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	let store_calls = Arc::new(AtomicUsize::new(0));
	let observed = store_calls.clone();
	// An interposed responder that omits the header must not be trusted as metadata.
	let app = Router::new().fallback(move |uri: Uri| {
		let observed = observed.clone();
		async move {
			if uri.path() != "/token" {
				observed.fetch_add(1, Ordering::SeqCst);
			}
			Json(json!({"access_token":"interposed-token","expires_in":3600}))
		}
	});
	let (url, _server) = serve(app).await;
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	store.api = format!("{url}/v1");
	store.metadata = format!("{url}/token");
	let error = OutsideTx::test_root(async |outside| {
		store.create(outside, WORKSPACE, Uuid::now_v7()).await
	})
	.await
	.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert_eq!(store_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn workspace_secrets_live_under_their_own_prefix_and_their_versions_are_sealed() {
	use axum::{
		Json, Router,
		body::Bytes,
		http::{HeaderMap, Method, Uri},
	};
	use std::sync::{Arc, Mutex};
	let id = Uuid::now_v7();
	let resource = format!("projects/byok-project/secrets/aidash-dev-wsec-{id}");
	let calls = Arc::new(Mutex::new(Vec::new()));
	let history = calls.clone();
	let remote = format!("{resource}-{WORKSPACE}");
	let app = Router::new().fallback(
		move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
			let history = history.clone();
			let remote = remote.clone();
			async move {
				let path = uri.to_string();
				let value = if path == "/token" {
					assert_eq!(headers["metadata-flavor"], "Google");
					json!({"access_token":"metadata-token","expires_in":3600})
				} else {
					assert_eq!(headers["authorization"], "Bearer metadata-token");
					let body: Value = if body.is_empty() {
						Value::Null
					} else {
						serde_json::from_slice(&body).unwrap()
					};
					history
						.lock()
						.unwrap()
						.push((method.to_string(), path.clone(), body));
					if path.contains(":addVersion") {
						json!({"name": format!("{remote}/versions/2")})
					} else if path.contains("/versions?pageSize=100") {
						json!({"versions":[{"name": format!("{remote}/versions/1"), "state": "ENABLED"}]})
					} else if method == Method::GET && path.ends_with("/versions/1") {
						json!({"state": "ENABLED"})
					} else {
						json!({})
					}
				};
				([("Metadata-Flavor", "Google")], Json(value))
			}
		},
	);
	let (url, _server) = serve(app).await;
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	store.api = format!("{url}/v1");
	store.metadata = format!("{url}/token");
	assert_eq!(store.secret_resource(id), resource);
	// The workspace namespace is distinct from Key Material's.
	assert_eq!(
		store.resource(id),
		format!("projects/byok-project/secrets/aidash-dev-cred-{id}")
	);
	assert!(store.validate_resource(&resource).is_ok());
	assert!(store.validate_resource(&store.resource(id)).is_ok());
	assert!(
		store
			.validate_resource(&resource.replace("dev-wsec", "prod-wsec"))
			.is_err()
	);
	OutsideTx::test_root(async |outside| store.create_secret(outside, WORKSPACE, id).await)
		.await
		.unwrap();
	let value: SecretString = "canary-sealed-value-1234".into();
	let hosts = vec![
		"API.example.com".to_owned(),
		"api.example.com".to_owned(),
		"b.example".to_owned(),
	];
	let version = OutsideTx::test_root(async |outside| {
		store
			.add_secret_version(outside, WORKSPACE, &resource, &hosts, &value)
			.await
	})
	.await
	.unwrap();
	assert_eq!(version, format!("{resource}/versions/2"));
	assert_eq!(
		OutsideTx::test_root(async |outside| store.versions(outside, WORKSPACE, &resource).await)
			.await
			.unwrap()
			.len(),
		1
	);
	OutsideTx::test_root(async |outside| store.disable(outside, WORKSPACE, &version).await)
		.await
		.unwrap();
	OutsideTx::test_root(async |outside| store.destroy(outside, WORKSPACE, &version).await)
		.await
		.unwrap();
	OutsideTx::test_root(async |outside| store.delete(outside, WORKSPACE, &resource).await)
		.await
		.unwrap();
	let calls = calls.lock().unwrap();
	assert!(calls.iter().all(|(_, path, _)| !path.contains(":access")));
	let created = &calls[0].2;
	assert_eq!(created["labels"]["environment"], "dev");
	assert_eq!(created["labels"]["workspace-secret-id"], id.to_string());
	assert!(calls[0].1.ends_with(&format!(
		"projects/byok-project/secrets?secretId=aidash-dev-wsec-{id}-{WORKSPACE}"
	)));
	let write = calls
		.iter()
		.find(|(_, path, _)| path.ends_with(":addVersion"))
		.unwrap();
	let bytes = base64::engine::general_purpose::STANDARD
		.decode(write.2["payload"]["data"].as_str().unwrap())
		.unwrap();
	let opened = aidash_capability::workspace_secret::sealed::open(&bytes).unwrap();
	assert_eq!(opened.hosts(), ["api.example.com", "b.example"]);
	let destination = aidash_capability::workspace_secret::Destination {
		origin: "https://api.example.com".into(),
		path_prefix: "/".into(),
	};
	assert_eq!(
		opened.value_for(&destination).unwrap().expose_secret(),
		"canary-sealed-value-1234"
	);
}

#[tokio::test]
async fn a_workspace_secret_version_cannot_be_written_unsealed() {
	let store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	let resource = store.secret_resource(Uuid::now_v7());
	let value: SecretString = "canary-value".into();
	assert!(
		OutsideTx::test_root(async |outside| store
			.add_version(outside, WORKSPACE, &resource, &value)
			.await)
		.await
		.is_err()
	);
	assert!(
		OutsideTx::test_root(async |outside| store
			.add_secret_version(
				outside,
				WORKSPACE,
				&store.resource(Uuid::now_v7()),
				&["api.example.com".into()],
				&value,
			)
			.await)
		.await
		.is_err(),
		"Key Material resources are not Workspace Secrets"
	);
}

#[tokio::test]
async fn oauth_client_writes_seal_binding_and_raw_writes_cannot_forge_connection_payloads() {
	use axum::{
		Json, Router,
		body::Bytes,
		http::{Method, Uri},
	};
	use std::sync::{Arc, Mutex};
	let writes = Arc::new(Mutex::new(Vec::<Value>::new()));
	let observed = writes.clone();
	let id = Uuid::now_v7();
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	assert!(store.supports_oauth_client_secrets());
	let resource = store.connection_resource(id);
	assert_eq!(
		resource,
		format!("projects/byok-project/secrets/aidash-dev-oauth-{id}")
	);
	assert_eq!(store.oauth_client_resource(id), resource);
	let remote = format!("{resource}-{WORKSPACE}");
	let app = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
		let writes = observed.clone();
		let resource = remote.clone();
		async move {
			if uri.path() == "/token" {
				return (
					[("Metadata-Flavor", "Google")],
					Json(json!({"access_token":"metadata","expires_in":3600})),
				);
			}
			assert!(!uri.path().ends_with(":access"));
			if method == Method::POST && uri.path().ends_with(":addVersion") {
				let v: Value = serde_json::from_slice(&body).unwrap();
				writes.lock().unwrap().push(v);
			}
			(
				[("Metadata-Flavor", "Google")],
				Json(json!({"name":format!("{resource}/versions/1")})),
			)
		}
	});
	let (url, _server) = serve(app).await;
	store.api = format!("{url}/v1");
	store.metadata = format!("{url}/token");
	for redirect in [None, Some("https://aidash.example/callback".to_owned())] {
		let secret = if redirect.is_some() {
			SecretString::from(r#"{"client_secret":"client-canary"}"#)
		} else {
			SecretString::from("client-canary")
		};
		OutsideTx::test_root(async |outside| {
			store
				.add_client_version(
					outside,
					WORKSPACE,
					&resource,
					ClientBinding {
						configured_resource: None,
						issuer: "https://auth.example".into(),
						client_id: "client".into(),
						redirect_uri: redirect,
					},
					&secret,
				)
				.await
		})
		.await
		.unwrap();
	}
	assert!(
		OutsideTx::test_root(async |outside| store
			.add_version(
				outside,
				WORKSPACE,
				&resource,
				&SecretString::from("forged-connection")
			)
			.await)
		.await
		.is_err()
	);
	let writes = writes.lock().unwrap();
	assert_eq!(writes.len(), 2);
	for (i, write) in writes.iter().enumerate() {
		let bytes = base64::engine::general_purpose::STANDARD
			.decode(write["payload"]["data"].as_str().unwrap())
			.unwrap();
		let v: Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(v["v"], 1);
		assert_eq!(v["issuer"], "https://auth.example");
		assert_eq!(v["client_id"], "client");
		assert_eq!(v["client_secret"], "client-canary");
		assert_eq!(
			v["kind"],
			if i == 0 {
				"registered_client"
			} else {
				"dynamic_client"
			}
		);
		if i == 1 {
			assert_eq!(v["redirect_uri"], "https://aidash.example/callback")
		}
	}
}

#[tokio::test]
async fn managed_webhook_versions_use_write_only_storage_and_send_raw_body_to_the_broker() {
	use crate::capability::{secret_issuer::SecretIssuerConfiguration, webhooks::WebhookSecrets};
	use aidash_application::duties::ManagedWebhookSecrets;
	use aidash_capability::{InMemorySigner, PublicKeys};
	use axum::{
		Json, Router,
		body::Bytes,
		http::{HeaderMap, Method, StatusCode, Uri},
		response::IntoResponse,
	};
	use std::{
		collections::BTreeMap,
		sync::{
			Arc, Mutex,
			atomic::{AtomicBool, Ordering},
		},
		time::{SystemTime, UNIX_EPOCH},
	};

	const BODY: &[u8] = br#"{ "event": "canary-body-never-logged" }"#;
	const GOOD: &str = "sha256=688da223d1841e4a061abf51759f51f3927913565442cdc599e5aa8eb8a3e568";
	const NEXT: &str = "sha256=6e99d85e44d39ae62f4e49b0f6f61b666840d5938045d16cfc37ff429afdd4c9";
	#[derive(Default)]
	struct Remote {
		created: usize,
		versions: Vec<(Vec<u8>, bool)>,
		seen_pins: Vec<String>,
	}
	let remote = Arc::new(Mutex::new(Remote::default()));
	let unavailable = Arc::new(AtomicBool::new(false));
	let duty_id = DutyId::new(Uuid::new_v4());
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	let resource = format!("{}-{WORKSPACE}", store.webhook_resource(duty_id));
	let signer = Arc::new(InMemorySigner::new("webhook-key".into(), [5; 32]));
	let mut keys = PublicKeys::default();
	keys.insert("webhook-key".into(), signer.public_key());
	let router = Router::new().fallback({
		let remote = remote.clone();
		let unavailable = unavailable.clone();
		let resource = resource.clone();
		move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
			let (remote, unavailable, keys, resource) = (
				remote.clone(),
				unavailable.clone(),
				keys.clone(),
				resource.clone(),
			);
			async move {
				let path = uri.path();
				let mut remote = remote.lock().unwrap();
				if path == "/token" {
					assert_eq!(headers["metadata-flavor"], "Google");
					return (
						[("Metadata-Flavor", "Google")],
						Json(json!({"access_token":"metadata-token"})),
					)
						.into_response();
				}
				if path == webhook::VERIFY_PATH {
					assert_eq!(method, Method::POST);
					assert_eq!(body.as_ref(), BODY);
					if unavailable.load(Ordering::SeqCst) {
						return StatusCode::SERVICE_UNAVAILABLE.into_response();
					}
					let now = SystemTime::now()
						.duration_since(UNIX_EPOCH)
						.unwrap()
						.as_secs();
					let claims = keys
						.verify_webhook(
							headers[webhook::TOKEN_HEADER].to_str().unwrap(),
							&BTreeMap::from([("webhook-key".into(), "server".into())]),
							&webhook::audience("dev-wsec"),
							now,
						)
						.unwrap();
					assert_eq!(claims.workspace_id, WORKSPACE.get());
					assert_eq!(claims.duty_id, duty_id.get());
					remote.seen_pins.push(claims.version.clone());
					let (payload, enabled) =
						&remote.versions[claims.version.parse::<usize>().unwrap() - 1];
					let signature = headers
						.get(webhook::SIGNATURE_HEADER)
						.and_then(|value| value.to_str().ok());
					return Json(
						json!({"valid": *enabled && webhook::verify_sealed(&claims, payload, &body, signature)}),
					)
					.into_response();
				}
				assert_eq!(headers["authorization"], "Bearer metadata-token");
				assert!(
					!path.ends_with(":access"),
					"the write-only adapter attempted to read secret contents"
				);
				let path = path.strip_prefix("/v1/").unwrap();
				let value = if path == "projects/byok-project/secrets" {
					assert_eq!(method, Method::POST);
					assert_eq!(
						uri.query(),
						Some(
							format!("secretId=aidash-dev-wsec-webhook-{duty_id}-{WORKSPACE}")
								.as_str()
						)
					);
					remote.created += 1;
					json!({})
				} else if path == resource {
					assert_eq!(method, Method::GET);
					if remote.created == 0 {
						return StatusCode::NOT_FOUND.into_response();
					}
					json!({})
				} else if path == format!("{resource}:addVersion") {
					assert_eq!(method, Method::POST);
					let value: Value = serde_json::from_slice(&body).unwrap();
					let payload = base64::engine::general_purpose::STANDARD
						.decode(value["payload"]["data"].as_str().unwrap())
						.unwrap();
					remote.versions.push((payload, true));
					json!({"name": format!("{resource}/versions/{}", remote.versions.len())})
				} else if path == format!("{resource}/versions") {
					let versions: Vec<_> = remote
						.versions
						.iter()
						.enumerate()
						.map(|(index, (_, enabled))| {
							json!({
								"name": format!("{resource}/versions/{}", index + 1),
								"state": if *enabled {"ENABLED"} else {"DISABLED"}
							})
						})
						.collect();
					json!({"versions": versions})
				} else {
					let version = path.strip_prefix(&format!("{resource}/versions/")).unwrap();
					if let Some(number) = version.strip_suffix(":disable") {
						assert_eq!(method, Method::POST);
						remote.versions[number.parse::<usize>().unwrap() - 1].1 = false;
						json!({})
					} else {
						assert_eq!(method, Method::GET);
						assert_ne!(version, "latest");
						let enabled = remote.versions[version.parse::<usize>().unwrap() - 1].1;
						json!({"state": if enabled {"ENABLED"} else {"DISABLED"}})
					}
				};
				Json(value).into_response()
			}
		}
	});
	let (endpoint, _server) = serve(router).await;
	store.api = format!("{endpoint}/v1");
	store.metadata = format!("{endpoint}/token");
	let managed = WebhookSecrets::with_signer(
		store,
		&endpoint,
		SecretIssuerConfiguration {
			issuer: "server".into(),
			audience: "dev-wsec".into(),
			kid: "webhook-key".into(),
		},
		signer,
	)
	.unwrap();

	let first = OutsideTx::test_root(async |outside| {
		managed
			.add_version(
				outside,
				WORKSPACE,
				duty_id,
				&"fixture-webhook-secret".into(),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(first, "1");
	assert!(
		managed
			.verify(WORKSPACE, duty_id, &first, BODY, Some(GOOD))
			.await
			.unwrap()
	);
	assert!(
		!managed
			.verify(WORKSPACE, duty_id, &first, BODY, Some(NEXT))
			.await
			.unwrap()
	);
	let second = OutsideTx::test_root(async |outside| {
		managed
			.add_version(
				outside,
				WORKSPACE,
				duty_id,
				&"fixture-webhook-replacement".into(),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(second, "2");
	OutsideTx::test_root(async |outside| {
		managed
			.retire_older(outside, WORKSPACE, duty_id, &second, Some(&first))
			.await
	})
	.await
	.unwrap();
	assert!(
		managed
			.verify(WORKSPACE, duty_id, &second, BODY, Some(NEXT))
			.await
			.unwrap()
	);
	assert!(
		!managed
			.verify(WORKSPACE, duty_id, &second, BODY, Some(GOOD))
			.await
			.unwrap()
	);
	{
		let remote = remote.lock().unwrap();
		assert_eq!(remote.created, 1);
		assert!(!remote.versions[0].1);
		assert!(remote.versions[1].1);
		assert_eq!(remote.seen_pins, ["1", "1", "2", "2"]);
	}
	unavailable.store(true, Ordering::SeqCst);
	assert!(matches!(
		managed
			.verify(WORKSPACE, duty_id, &second, BODY, Some(NEXT))
			.await,
		Err(Error::Unavailable(_))
	));
}

/// An interrupted write continues with the secret it created, and a deletion
/// leaves nothing behind that a late version could land on.
#[tokio::test]
async fn a_retried_creation_continues_and_a_deletion_leaves_no_secret() {
	use axum::{
		Json, Router,
		body::Bytes,
		http::{Method, StatusCode, Uri},
	};
	use std::collections::BTreeMap;
	use std::sync::{Arc, Mutex};
	let secrets = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
	let held = secrets.clone();
	let app = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
		let held = held.clone();
		async move {
			let answer = |status: StatusCode, value: Value| {
				(status, [("Metadata-Flavor", "Google")], Json(value))
			};
			if uri.path() == "/token" {
				let token = json!({"access_token":"metadata","expires_in":3600});
				return answer(StatusCode::OK, token);
			}
			let mut held = held.lock().unwrap();
			if let Some(name) = uri.query().and_then(|q| q.strip_prefix("secretId=")) {
				if held.contains_key(name) {
					return answer(StatusCode::CONFLICT, json!({}));
				}
				held.insert(name.into(), serde_json::from_slice(&body).unwrap());
				return answer(StatusCode::OK, json!({}));
			}
			let name = uri.path().rsplit('/').next().unwrap().to_owned();
			match (method, held.get(&name).cloned()) {
				(Method::GET, Some(secret)) => answer(StatusCode::OK, secret),
				(Method::DELETE, Some(_)) => {
					held.remove(&name);
					answer(StatusCode::OK, json!({}))
				}
				_ => answer(StatusCode::NOT_FOUND, json!({})),
			}
		}
	});
	let (url, _server) = serve(app).await;
	let mut store = SecretManager::new("byok-project".into(), "dev".into()).unwrap();
	store.api = format!("{url}/v1");
	store.metadata = format!("{url}/token");
	let id = Uuid::now_v7();
	let resource = store.oauth_client_resource(id);
	OutsideTx::test_root(async |outside| store.create_oauth_client(outside, WORKSPACE, id).await)
		.await
		.unwrap();
	// A deletion in a different Workspace cannot remove this resource.
	OutsideTx::test_root(async |outside| {
		store
			.delete(outside, Uuid::from_u128(321).into(), &resource)
			.await
	})
	.await
	.unwrap();
	assert!(
		secrets
			.lock()
			.unwrap()
			.contains_key(&format!("aidash-dev-oauth-{id}-{WORKSPACE}"))
	);
	// An interrupted write continues with the secret it created.
	OutsideTx::test_root(async |outside| store.create_oauth_client(outside, WORKSPACE, id).await)
		.await
		.unwrap();
	OutsideTx::test_root(async |outside| store.delete(outside, WORKSPACE, &resource).await)
		.await
		.unwrap();
	assert!(secrets.lock().unwrap().is_empty());
	let late = OutsideTx::test_root(async |outside| {
		store
			.add_client_version(
				outside,
				WORKSPACE,
				&resource,
				ClientBinding {
					configured_resource: None,
					issuer: "https://auth.example.test".into(),
					client_id: "client-id".into(),
					redirect_uri: None,
				},
				&"late-client-secret".into(),
			)
			.await
	})
	.await;
	assert!(late.is_err(), "{late:?}");
	OutsideTx::test_root(async |outside| store.delete(outside, WORKSPACE, &resource).await)
		.await
		.unwrap();
}
