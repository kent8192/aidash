// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Write-only Secret Manager REST adapter of the Secret Store.
use aidash_application::{
	Error, Result,
	provider_credentials::{ClientBinding, Store, retired},
};
use aidash_capability::tenant_secret::sealed;
use aidash_capability::webhook;
use async_trait::async_trait;
use base64::Engine;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// Marks the empty secret that keeps the name of a deleted one.
const RETIRED: &str = "retired";
/// How long a deleted secret's name stays taken. A request that was sent
/// before the deletion ends within the client's 20 second timeout, and a
/// change that still counts on the old secret ends with its claim, within
/// minutes. Secret Manager then removes the marker itself.
const RETIRED_TTL: &str = "86400s";
/// Deletions tried against writers that keep recreating the name.
const RETIRE_ATTEMPTS: usize = 5;

fn is_retired(secret: &Value) -> bool {
	secret["labels"][RETIRED].is_string()
}

pub struct SecretManager {
	client: reqwest::Client,
	/// Metadata tokens carry Store authority and must never traverse an HTTP proxy.
	metadata_client: reqwest::Client,
	project: String,
	environment: String,
	/// Key Material and Plan Tokens (ADR 0002). Unchanged by Tenant Secrets.
	prefix: String,
	/// Tenant Secret payloads (ADR 0096), sealed with their hosts.
	tenant_prefix: String,
	oauth_prefix: String,
	api: String,
	metadata: String,
}
/// What Secret Manager answered to a request that reached it.
enum Answer {
	Done(Option<Value>),
	/// 404
	Missing,
	/// 409
	Conflict,
}
impl Answer {
	fn value(self, missing_ok: bool) -> Result<Option<Value>> {
		match self {
			Self::Done(value) => Ok(value),
			Self::Missing if missing_ok => Ok(None),
			Self::Missing => Err(refused(reqwest::StatusCode::NOT_FOUND)),
			Self::Conflict => Err(refused(reqwest::StatusCode::CONFLICT)),
		}
	}
}
fn refused(status: reqwest::StatusCode) -> Error {
	Error::upstream(
		aidash_application::upstream::Service::SecretStore,
		"call",
		format!("Secret Store request failed ({})", status.as_u16()),
	)
}
impl SecretManager {
	pub fn new(project: String, environment: String) -> Result<Self> {
		if project.is_empty()
			|| !project
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'-')
			|| environment.is_empty()
			|| !environment
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		{
			return Err(Error::Invalid(
				"invalid Secret Store project or environment".into(),
			));
		}
		let client = |builder: reqwest::ClientBuilder| {
			builder
				.timeout(Duration::from_secs(20))
				.connect_timeout(Duration::from_secs(3))
				.redirect(reqwest::redirect::Policy::none())
				.build()
				.map_err(aidash_integrations::http_error)
		};
		Ok(Self {
			client: client(reqwest::Client::builder())?,
			metadata_client: client(reqwest::Client::builder().no_proxy())?,
			project,
			prefix: format!("aidash-{environment}-cred-"),
			tenant_prefix: format!("aidash-{environment}-tsec-"),
            oauth_prefix: format!("aidash-{environment}-oauth-"),
			environment,
			api: "https://secretmanager.googleapis.com/v1".into(),
			metadata:
				"http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token"
					.into(),
		})
	}
	/// Accepts a resource in either namespace of this environment, so the
	/// lifecycle operations serve Key Material and Tenant Secrets alike.
	fn validate_resource(&self, resource: &str) -> Result<()> {
		let credential = format!("projects/{}/secrets/{}", self.project, self.prefix);
		let tenant = format!("projects/{}/secrets/{}", self.project, self.tenant_prefix);
		let oauth = format!("projects/{}/secrets/{}", self.project, self.oauth_prefix);
		let id = resource
			.strip_prefix(&credential)
			.or_else(|| {
				resource.strip_prefix(&tenant).map(|suffix| {
					suffix
						.strip_prefix(webhook::SECRET_PREFIX)
						.unwrap_or(suffix)
				})
			})
			.or_else(|| resource.strip_prefix(&oauth))
			.ok_or_else(|| {
				Error::Invalid("Secret Store resource is outside its environment".into())
			})?;
		let id = Uuid::parse_str(id)
			.map_err(|_| Error::Invalid("invalid Secret Store resource".into()))?;
		if id.get_version_num() != 7 {
			return Err(Error::Invalid("Secret Store ID must be UUIDv7".into()));
		}
		Ok(())
	}
	fn is_tenant_resource(&self, resource: &str) -> bool {
		resource.starts_with(&format!(
			"projects/{}/secrets/{}",
			self.project, self.tenant_prefix
		))
	}
	fn validate_version(&self, version: &str) -> Result<()> {
		let (resource, id) = version
			.rsplit_once("/versions/")
			.ok_or_else(|| Error::Invalid("invalid Secret Store version".into()))?;
		self.validate_resource(resource)?;
		if id.parse::<u64>().ok().filter(|n| *n > 0).is_none() {
			return Err(Error::Invalid(
				"Secret Store requires a numeric version pin".into(),
			));
		}
		Ok(())
	}
	async fn token(&self) -> Result<SecretString> {
		#[derive(Deserialize)]
		struct Token {
			access_token: SecretString,
		}
		let response = self
			.metadata_client
			.get(&self.metadata)
			.header("Metadata-Flavor", "Google")
			.send()
			.await
			.map_err(aidash_integrations::http_error)?;
		if !response.status().is_success()
			|| response
				.headers()
				.get("Metadata-Flavor")
				.and_then(|v| v.to_str().ok())
				!= Some("Google")
		{
			return Err(Error::upstream(
				aidash_application::upstream::Service::SecretStore,
				"fetch token",
				"Secret Store token is unavailable",
			));
		}
		let token: Token = aidash_integrations::response::json(response, 16384).await?;
		Ok(token.access_token)
	}
	async fn call(
		&self,
		method: reqwest::Method,
		path: &str,
		body: Option<Value>,
		missing_ok: bool,
	) -> Result<Option<Value>> {
		self.send(method, path, body).await?.value(missing_ok)
	}
	async fn send(
		&self,
		method: reqwest::Method,
		path: &str,
		body: Option<Value>,
	) -> Result<Answer> {
		let token = self.token().await?;
		let mut request = self
			.client
			.request(method, format!("{}/{}", self.api, path))
			.bearer_auth(token.expose_secret());
		if let Some(body) = body {
			request = request.json(&body);
		}
		let response = request
			.send()
			.await
			.map_err(aidash_integrations::http_error)?;
		match response.status() {
			reqwest::StatusCode::NOT_FOUND => return Ok(Answer::Missing),
			reqwest::StatusCode::CONFLICT => return Ok(Answer::Conflict),
			reqwest::StatusCode::NO_CONTENT => return Ok(Answer::Done(None)),
			status if !status.is_success() => return Err(refused(status)),
			_ => {}
		}
		Ok(Answer::Done(Some(
			aidash_integrations::response::json(response, 1024 * 1024)
				.await
				.map_err(|_| {
					Error::upstream(
						aidash_application::upstream::Service::SecretStore,
						"call",
						"Secret Store response is unavailable",
					)
				})?,
		)))
	}
	async fn create_resource(&self, resource: &str, labels: Value) -> Result<()> {
		if self.try_create(resource, labels, None).await? {
			return Ok(());
		}
		Err(retired())
	}
	/// Creates an empty secret and reports `false` when its name is taken.
	async fn try_create(&self, resource: &str, labels: Value, ttl: Option<&str>) -> Result<bool> {
		self.validate_resource(resource)?;
		let secret = resource
			.rsplit('/')
			.next()
			.ok_or_else(|| Error::Invalid("invalid Secret Store resource".into()))?;
		let mut body = json!({
			"replication": {"userManaged": {"replicas": [{"location": "us-central1"}]}},
			"labels": labels,
		});
		if let Some(ttl) = ttl {
			body["ttl"] = ttl.into();
		}
		match self
			.send(
				reqwest::Method::POST,
				&format!("projects/{}/secrets?secretId={secret}", self.project),
				Some(body),
			)
			.await?
		{
			Answer::Conflict => Ok(false),
			answer => answer.value(false).map(|_| true),
		}
	}
	/// The secret that a retried write continues, if there is one. A deleted
	/// secret is refused: its name is never used again.
	async fn existing(&self, resource: &str) -> Result<bool> {
		match self
			.call(reqwest::Method::GET, resource, None, true)
			.await?
		{
			Some(secret) if is_retired(&secret) => Err(retired()),
			secret => Ok(secret.is_some()),
		}
	}
	async fn create_oauth_resource(&self, id: Uuid) -> Result<()> {
		let resource = self.connection_resource(id);
		// Retried OAuth writes must preserve the existing version inventory.
		self.validate_resource(&resource)?;
		if self.existing(&resource).await? {
			return Ok(());
		}
		self.create_resource(
			&resource,
			json!({"environment":self.environment,"oauth-id":id.to_string()}),
		)
		.await
	}

	async fn add_version_bytes(&self, resource: &str, bytes: &[u8]) -> Result<String> {
		self.validate_resource(resource)?;
		let data = base64::engine::general_purpose::STANDARD.encode(bytes);
		let response = self
			.call(
				reqwest::Method::POST,
				&format!("{resource}:addVersion"),
				Some(json!({"payload":{"data":data}})),
				false,
			)
			.await?
			.ok_or_else(|| {
				Error::upstream(
					aidash_application::upstream::Service::SecretStore,
					"call",
					"Secret Store returned no version",
				)
			})?;
		let name = response["name"].as_str().ok_or_else(|| {
			Error::upstream(
				aidash_application::upstream::Service::SecretStore,
				"call",
				"Secret Store returned no version",
			)
		})?;
		let id = name.rsplit('/').next().unwrap_or_default();
		let version = format!("{resource}/versions/{id}");
		self.validate_version(&version)?;
		Ok(version)
	}

	pub(crate) fn webhook_resource(&self, trigger: Uuid) -> String {
		format!(
			"projects/{}/secrets/{}{}{trigger}",
			self.project,
			self.tenant_prefix,
			webhook::SECRET_PREFIX
		)
	}

	pub(crate) async fn add_webhook_version(
		&self,
		tenant: &str,
		trigger: Uuid,
		secret: &SecretString,
	) -> Result<String> {
		let resource = self.webhook_resource(trigger);
		if !self.existing(&resource).await? {
			self.create_resource(
				&resource,
				json!({"environment": self.environment, "webhook-trigger-id": trigger.to_string()}),
			)
			.await?;
		}
		let payload = webhook::seal(tenant, trigger, secret)
			.map_err(|_| Error::Invalid("invalid webhook signing secret".into()))?;
		let version = self.add_version_bytes(&resource, &payload).await?;
		Ok(version
			.rsplit('/')
			.next()
			.expect("a version name has a numeric suffix")
			.to_owned())
	}
}
#[async_trait]
impl Store for SecretManager {
	fn resource(&self, id: Uuid) -> String {
		format!("projects/{}/secrets/{}{id}", self.project, self.prefix)
	}
	fn secret_resource(&self, id: Uuid) -> String {
		format!(
			"projects/{}/secrets/{}{id}",
			self.project, self.tenant_prefix
		)
	}
	fn supports_oauth_client_secrets(&self) -> bool {
		true
	}
	fn connection_resource(&self, id: Uuid) -> String {
		format!(
			"projects/{}/secrets/{}{id}",
			self.project, self.oauth_prefix
		)
	}
	fn oauth_client_resource(&self, id: Uuid) -> String {
		self.connection_resource(id)
	}
	async fn create_connection(&self, _tenant: &str, id: Uuid) -> Result<()> {
		self.create_oauth_resource(id).await
	}
	async fn create_oauth_client(&self, _tenant: &str, id: Uuid) -> Result<()> {
		self.create_oauth_resource(id).await
	}
	async fn add_client_version(
		&self,
		_tenant: &str,
		resource: &str,
		binding: ClientBinding,
		secret: &SecretString,
	) -> Result<String> {
		use aidash_capability::connection::sealed::{self, Payload};
		if !resource.starts_with(&format!(
			"projects/{}/secrets/{}",
			self.project, self.oauth_prefix
		)) {
			return Err(Error::Invalid("invalid OAuth Client resource".into()));
		}
		let payload = match binding.redirect_uri {
			Some(redirect_uri) => {
				// Dynamic caches use their historical JSON bytes on self-hosted.
				let v: Value = serde_json::from_str(secret.expose_secret())
					.map_err(|_| Error::Invalid("invalid dynamic client secret".into()))?;
				let client_secret = v["client_secret"]
					.as_str()
					.ok_or_else(|| Error::Invalid("missing dynamic client secret".into()))?
					.to_owned()
					.into();
				Payload::DynamicClient {
					issuer: binding.issuer,
					client_id: binding.client_id,
					redirect_uri,
					client_secret,
				}
			}
			None => Payload::RegisteredClient {
				configured_resource: binding.configured_resource,
				issuer: binding.issuer,
				client_id: binding.client_id,
				client_secret: secret.clone(),
			},
		};
		let bytes = sealed::seal(payload)
			.map_err(|_| Error::Invalid("invalid OAuth Client binding".into()))?;
		self.add_version_bytes(resource, &bytes).await
	}

	async fn create(&self, _tenant: &str, id: Uuid) -> Result<()> {
		let labels = json!({
			"environment": self.environment,
			"credential-id": id.to_string(),
		});
		self.create_resource(&self.resource(id), labels).await
	}
	async fn create_secret(&self, _tenant: &str, id: Uuid) -> Result<()> {
		let labels = json!({
			"environment": self.environment,
			"tenant-secret-id": id.to_string(),
		});
		self.create_resource(&self.secret_resource(id), labels)
			.await
	}
	fn seals_secret_hosts(&self) -> bool {
		true
	}
	async fn add_version(
		&self,
		_tenant: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		// A Tenant Secret version must be sealed with its hosts; only
		// `add_secret_version` may write one.
		if self.is_tenant_resource(resource)
			|| resource.starts_with(&format!(
				"projects/{}/secrets/{}",
				self.project, self.oauth_prefix
			)) {
			return Err(Error::Invalid(
				"a Tenant Secret version must carry its hosts".into(),
			));
		}
		self.add_version_bytes(resource, key.expose_secret().as_bytes())
			.await
	}
	async fn add_secret_version(
		&self,
		_tenant: &str,
		resource: &str,
		hosts: &[String],
		value: &SecretString,
	) -> Result<String> {
		if !self.is_tenant_resource(resource)
			|| resource.starts_with(&format!(
				"projects/{}/secrets/{}{}",
				self.project,
				self.tenant_prefix,
				webhook::SECRET_PREFIX
			)) {
			return Err(Error::Invalid("invalid Tenant Secret resource".into()));
		}
		self.validate_resource(resource)?;
		let payload = sealed::seal(hosts, value.expose_secret())
			.map_err(|_| Error::Invalid("invalid Tenant Secret hosts".into()))?;
		self.add_version_bytes(resource, &payload).await
	}
	async fn versions(&self, _tenant: &str, resource: &str) -> Result<Vec<String>> {
		self.validate_resource(resource)?;
		let mut versions = Vec::new();
		let mut page = String::new();
		loop {
			let mut path = format!("{resource}/versions?pageSize=100");
			if !page.is_empty() {
				path.push_str("&pageToken=");
				path.push_str(
					&percent_encoding::utf8_percent_encode(
						&page,
						percent_encoding::NON_ALPHANUMERIC,
					)
					.to_string(),
				);
			}
			let Some(value) = self.call(reqwest::Method::GET, &path, None, true).await? else {
				return Ok(versions);
			};
			if let Some(items) = value["versions"].as_array() {
				for v in items {
					if v["state"] == "DESTROYED" {
						continue;
					}
					let name = v["name"].as_str().ok_or_else(|| {
						Error::upstream(
							aidash_application::upstream::Service::SecretStore,
							"call",
							"Secret Store returned an invalid version",
						)
					})?;
					let version = format!(
						"{resource}/versions/{}",
						name.rsplit('/').next().unwrap_or_default()
					);
					self.validate_version(&version)?;
					versions.push(version);
				}
			}
			page = value["nextPageToken"].as_str().unwrap_or_default().into();
			if page.is_empty() {
				break;
			}
			if versions.len() > 10000 {
				return Err(Error::upstream(
					aidash_application::upstream::Service::SecretStore,
					"call",
					"Secret Store version inventory exceeds its limit",
				));
			}
		}
		Ok(versions)
	}
	async fn disable(&self, _tenant: &str, version: &str) -> Result<()> {
		self.validate_version(version)?;
		let Some(metadata) = self.call(reqwest::Method::GET, version, None, true).await? else {
			return Ok(());
		};
		if metadata["state"] == "DISABLED" || metadata["state"] == "DESTROYED" {
			return Ok(());
		}
		self.call(
			reqwest::Method::POST,
			&format!("{version}:disable"),
			Some(json!({})),
			true,
		)
		.await?;
		Ok(())
	}
	async fn destroy(&self, _tenant: &str, version: &str) -> Result<()> {
		self.validate_version(version)?;
		let Some(metadata) = self.call(reqwest::Method::GET, version, None, true).await? else {
			return Ok(());
		};
		if metadata["state"] == "DESTROYED" {
			return Ok(());
		}
		self.call(
			reqwest::Method::POST,
			&format!("{version}:destroy"),
			Some(json!({})),
			true,
		)
		.await?;
		Ok(())
	}
	async fn delete(&self, _tenant: &str, resource: &str) -> Result<()> {
		self.validate_resource(resource)?;
		// The Store's role may create and delete a secret but not change one,
		// so the marker is a new secret that takes the name. A writer can take
		// it first, between the two calls; its secret is deleted in turn.
		for _ in 0..RETIRE_ATTEMPTS {
			let current = self
				.call(reqwest::Method::GET, resource, None, true)
				.await?;
			match current {
				Some(secret) if is_retired(&secret) => return Ok(()),
				Some(_) => {
					self.call(reqwest::Method::DELETE, resource, None, true)
						.await?;
				}
				None => {}
			}
			let labels = json!({"environment": self.environment, RETIRED: "true"});
			if self.try_create(resource, labels, Some(RETIRED_TTL)).await? {
				return Ok(());
			}
		}
		Err(Error::upstream(
			aidash_application::upstream::Service::SecretStore,
			"call",
			"Secret Store resource was recreated while it was deleted",
		))
	}
}
#[cfg(test)]
mod tests;
