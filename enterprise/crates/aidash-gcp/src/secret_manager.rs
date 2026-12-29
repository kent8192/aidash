// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Write-only Secret Manager REST adapter of the Secret Store.
use aidash_application::{
	Error, Result,
	provider_credentials::{ClientBinding, Store},
};
use aidash_capability::webhook;
use aidash_capability::workspace_secret::sealed;
use aidash_domain::{WorkspaceId, ids::DutyId};
use async_trait::async_trait;
use base64::Engine;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// The application stores a logical pin. Only the Cloud adapters translate it
/// into a physical Secret Manager name, including for rotation and deletion.
pub(crate) fn scoped_resource(workspace_id: Uuid, resource: &str) -> Option<String> {
	(!workspace_id.is_nil()).then(|| format!("{resource}-{workspace_id}"))
}

fn version_parts(version: &str) -> Result<(&str, &str)> {
	version
		.rsplit_once("/versions/")
		.filter(|(_, id)| aidash_capability::connection::version_valid(id))
		.ok_or_else(|| Error::Invalid("Secret Store requires a numeric version pin".into()))
}

pub struct SecretManager {
	client: reqwest::Client,
	/// Metadata tokens carry Store authority and must never traverse an HTTP proxy.
	metadata_client: reqwest::Client,
	project: String,
	environment: String,
	/// Provider Key Material (ADR 0002).
	prefix: String,
	/// Workspace Secret payloads (ADR 0096), sealed with their hosts.
	workspace_prefix: String,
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
				.retry(reqwest::retry::never())
				.build()
				.map_err(aidash_integrations::http_error)
		};
		Ok(Self {
			client: client(reqwest::Client::builder())?,
			metadata_client: client(reqwest::Client::builder().no_proxy())?,
			project,
			prefix: format!("aidash-{environment}-cred-"),
			workspace_prefix: format!("aidash-{environment}-wsec-"),
			oauth_prefix: format!("aidash-{environment}-oauth-"),
			environment,
			api: "https://secretmanager.googleapis.com/v1".into(),
			metadata:
				"http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token"
					.into(),
		})
	}
	fn validate_resource(&self, resource: &str) -> Result<()> {
		let credential = format!("projects/{}/secrets/{}", self.project, self.prefix);
		let workspace = format!(
			"projects/{}/secrets/{}",
			self.project, self.workspace_prefix
		);
		let oauth = format!("projects/{}/secrets/{}", self.project, self.oauth_prefix);
		let duty = resource
			.strip_prefix(&workspace)
			.and_then(|suffix| suffix.strip_prefix(webhook::SECRET_PREFIX));
		let id = duty
			.or_else(|| resource.strip_prefix(&credential))
			.or_else(|| resource.strip_prefix(&workspace))
			.or_else(|| resource.strip_prefix(&oauth))
			.ok_or_else(|| {
				Error::Invalid("Secret Store resource is outside its environment".into())
			})?;
		let id = Uuid::parse_str(id)
			.map_err(|_| Error::Invalid("invalid Secret Store resource".into()))?;
		if id.get_version_num() != 7 && !(duty.is_some() && id.get_version_num() == 4) {
			return Err(Error::Invalid("invalid Secret Store UUID version".into()));
		}
		Ok(())
	}
	fn is_workspace_resource(&self, resource: &str) -> bool {
		resource.starts_with(&format!(
			"projects/{}/secrets/{}",
			self.project, self.workspace_prefix
		))
	}
	fn physical_resource(&self, workspace_id: WorkspaceId, resource: &str) -> Result<String> {
		self.validate_resource(resource)?;
		scoped_resource(workspace_id.get(), resource)
			.ok_or_else(|| Error::Invalid("missing Secret Store Workspace".into()))
	}

	fn physical_version(&self, workspace_id: WorkspaceId, version: &str) -> Result<String> {
		let (resource, id) = version_parts(version)?;
		let physical = self.physical_resource(workspace_id, resource)?;
		Ok(format!("{physical}/versions/{id}"))
	}

	fn logical_version(&self, resource: &str, physical: &str, name: &str) -> Result<String> {
		let (parent, id) = version_parts(name)?;
		// GCP can canonicalize a project ID to its number, never the secret name.
		let canonical = !self.project.bytes().all(|b| b.is_ascii_digit())
			&& parent
				.strip_prefix("projects/")
				.and_then(|p| p.split_once('/'))
				.is_some_and(|(number, path)| {
					!number.is_empty()
						&& number.bytes().all(|b| b.is_ascii_digit())
						&& physical.strip_prefix(&format!("projects/{}/", self.project))
							== Some(path)
				});
		if parent != physical && !canonical {
			return Err(Error::Invalid(
				"Secret Store returned a different resource".into(),
			));
		}
		Ok(format!("{resource}/versions/{id}"))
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
	async fn create_resource(
		&self,
		workspace_id: WorkspaceId,
		resource: &str,
		labels: Value,
	) -> Result<()> {
		let physical = self.physical_resource(workspace_id, resource)?;
		if self.try_create(&physical, labels).await? {
			return Ok(());
		}
		Err(refused(reqwest::StatusCode::CONFLICT))
	}
	/// Creates an empty secret and reports `false` when its name is taken.
	async fn try_create(&self, resource: &str, labels: Value) -> Result<bool> {
		let secret = resource
			.rsplit('/')
			.next()
			.ok_or_else(|| Error::Invalid("invalid Secret Store resource".into()))?;
		let body = json!({
			"replication": {"userManaged": {"replicas": [{"location": "us-central1"}]}},
			"labels": labels,
		});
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
	/// Creates a secret that a retried write may continue. It keeps the
	/// versions of one that is already there.
	async fn ensure_resource(
		&self,
		workspace_id: WorkspaceId,
		resource: &str,
		labels: Value,
	) -> Result<()> {
		let physical = self.physical_resource(workspace_id, resource)?;
		if self
			.call(reqwest::Method::GET, &physical, None, true)
			.await?
			.is_none()
		{
			self.try_create(&physical, labels).await?;
		}
		Ok(())
	}
	async fn create_oauth_resource(&self, workspace_id: WorkspaceId, id: Uuid) -> Result<()> {
		self.ensure_resource(
			workspace_id,
			&self.connection_resource(id),
			json!({"environment":self.environment,"oauth-id":id.to_string()}),
		)
		.await
	}

	async fn add_version_bytes(
		&self,
		workspace_id: WorkspaceId,
		resource: &str,
		bytes: &[u8],
	) -> Result<String> {
		let physical = self.physical_resource(workspace_id, resource)?;
		let data = base64::engine::general_purpose::STANDARD.encode(bytes);
		let response = self
			.call(
				reqwest::Method::POST,
				&format!("{physical}:addVersion"),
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
		self.logical_version(resource, &physical, name)
	}

	pub(crate) fn webhook_resource(&self, duty_id: DutyId) -> String {
		format!(
			"projects/{}/secrets/{}{}{duty_id}",
			self.project,
			self.workspace_prefix,
			webhook::SECRET_PREFIX
		)
	}

	pub(crate) async fn add_webhook_version(
		&self,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		secret: &SecretString,
	) -> Result<String> {
		let resource = self.webhook_resource(duty_id);
		self.ensure_resource(
			workspace_id,
			&resource,
			json!({"environment": self.environment, "webhook-duty-id": duty_id.to_string()}),
		)
		.await?;
		let payload = webhook::seal(workspace_id.get(), duty_id.get(), secret)
			.map_err(|_| Error::Invalid("invalid webhook signing secret".into()))?;
		let version = self
			.add_version_bytes(workspace_id, &resource, &payload)
			.await?;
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
			self.project, self.workspace_prefix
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
	async fn create_connection(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
	) -> Result<()> {
		self.create_oauth_resource(workspace_id, id).await
	}
	async fn create_oauth_client(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
	) -> Result<()> {
		self.create_oauth_resource(workspace_id, id).await
	}
	async fn add_client_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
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
		self.add_version_bytes(workspace_id, resource, &bytes).await
	}

	async fn create(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
	) -> Result<()> {
		let labels = json!({
			"environment": self.environment,
			"credential-id": id.to_string(),
		});
		self.create_resource(workspace_id, &self.resource(id), labels)
			.await
	}
	async fn create_secret(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
	) -> Result<()> {
		let labels = json!({
			"environment": self.environment,
			"workspace-secret-id": id.to_string(),
		});
		self.create_resource(workspace_id, &self.secret_resource(id), labels)
			.await
	}
	fn seals_secret_hosts(&self) -> bool {
		true
	}
	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		// A Workspace Secret version must be sealed with its hosts; only
		// `add_secret_version` may write one.
		if self.is_workspace_resource(resource)
			|| resource.starts_with(&format!(
				"projects/{}/secrets/{}",
				self.project, self.oauth_prefix
			)) {
			return Err(Error::Invalid(
				"a Workspace Secret version must carry its hosts".into(),
			));
		}
		self.add_version_bytes(workspace_id, resource, key.expose_secret().as_bytes())
			.await
	}
	async fn add_secret_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
		hosts: &[String],
		value: &SecretString,
	) -> Result<String> {
		if !self.is_workspace_resource(resource)
			|| resource.starts_with(&format!(
				"projects/{}/secrets/{}{}",
				self.project,
				self.workspace_prefix,
				webhook::SECRET_PREFIX
			)) {
			return Err(Error::Invalid("invalid Workspace Secret resource".into()));
		}
		self.validate_resource(resource)?;
		let payload = sealed::seal(hosts, value.expose_secret())
			.map_err(|_| Error::Invalid("invalid Workspace Secret hosts".into()))?;
		self.add_version_bytes(workspace_id, resource, &payload)
			.await
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
	) -> Result<Vec<String>> {
		let physical = self.physical_resource(workspace_id, resource)?;
		let mut versions = Vec::new();
		let mut page = String::new();
		loop {
			let mut path = format!("{physical}/versions?pageSize=100");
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
					versions.push(self.logical_version(resource, &physical, name)?);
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
	async fn disable(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		version: &str,
	) -> Result<()> {
		let version = self.physical_version(workspace_id, version)?;
		let Some(metadata) = self
			.call(reqwest::Method::GET, &version, None, true)
			.await?
		else {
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
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		version: &str,
	) -> Result<()> {
		let version = self.physical_version(workspace_id, version)?;
		let Some(metadata) = self
			.call(reqwest::Method::GET, &version, None, true)
			.await?
		else {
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
	async fn delete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
	) -> Result<()> {
		let physical = self.physical_resource(workspace_id, resource)?;
		self.call(reqwest::Method::DELETE, &physical, None, true)
			.await
			.map(drop)
	}
}
#[cfg(test)]
mod tests;
