//! Marketplace distribution uses only the configured Deployment endpoint and
//! Connection. Neither a source URI nor a caller supplies transport credentials.
use crate::{Error, Result};
use aidash_application::upstream::Service;
use aidash_application::{OutsideTx, plugins::Package};
use aidash_domain::{
	ArtifactVersionRef, ForbiddenReason, PluginSource, WorkspaceId,
	agent_plugin::{self, PluginFile},
	ids::IdentityId,
	marketplace::distribution::{Artifact, Recall},
	task::Actor,
};
use async_trait::async_trait;
use std::path::PathBuf;
use uuid::Uuid;
#[derive(Clone)]
pub struct Connection {
	pub connection_id: Uuid,
	pub owner_account_id: Uuid,
	pub workspace_id: WorkspaceId,
	/// A personal library requires that person's local identity, verified
	/// against the account by the server. Otherwise use the Workspace library.
	pub personal_owner: Option<IdentityId>,
	pub secret_file: PathBuf,
}
#[derive(Clone)]
pub struct Client {
	endpoint: String,
	connection: Connection,
	http: reqwest::Client,
}
impl Client {
	pub fn new(endpoint: &str, connection: Connection) -> Result<Self> {
		crate::validate_endpoint(endpoint)?;
		let parsed = reqwest::Url::parse(endpoint)
			.map_err(|_| Error::Invalid("invalid Marketplace endpoint".into()))?;
		if parsed.scheme() != "https"
			&& !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
		{
			return Err(Error::Invalid(
				"Marketplace requires HTTPS except loopback".into(),
			));
		}
		let http = reqwest::Client::builder()
			.timeout(std::time::Duration::from_secs(30))
			.connect_timeout(std::time::Duration::from_secs(5))
			.redirect(reqwest::redirect::Policy::none())
			.no_proxy()
			.user_agent(crate::USER_AGENT)
			.build()
			.map_err(crate::http_error)?;
		Ok(Self {
			endpoint: endpoint.trim_end_matches('/').into(),
			connection,
			http,
		})
	}
	async fn secret(&self) -> Result<secrecy::SecretString> {
		let bytes = tokio::fs::read(&self.connection.secret_file)
			.await
			.map_err(|_| {
				Error::upstream(
					Service::Marketplace,
					"call Marketplace",
					"Marketplace Connection secret unavailable",
				)
			})?;
		if bytes.len() > 8192 {
			return Err(Error::Invalid(
				"invalid Marketplace Connection secret".into(),
			));
		}
		let value = String::from_utf8(bytes)
			.map_err(|_| Error::Invalid("invalid Marketplace Connection secret".into()))?;
		let value = value.trim();
		if value.is_empty() || value.chars().any(char::is_whitespace) {
			return Err(Error::Invalid(
				"invalid Marketplace Connection secret".into(),
			));
		}
		Ok(value.to_owned().into())
	}
	pub async fn recalls(&self) -> Result<Vec<Recall>> {
		use secrecy::ExposeSecret;
		#[derive(serde::Deserialize)]
		struct Recalls {
			recalls: Vec<Recall>,
		}
		let secret = self.secret().await?;
		let response = self
			.http
			.get(format!("{}/api/marketplace/recalls", self.endpoint))
			.bearer_auth(secret.expose_secret())
			.send()
			.await
			.map_err(crate::http_error)?;
		let bytes = bounded(response).await?;
		let value: Recalls = serde_json::from_slice(&bytes).map_err(|_| {
			Error::upstream(
				Service::Marketplace,
				"call Marketplace",
				"invalid Marketplace Recall response",
			)
		})?;
		Ok(value.recalls)
	}
}
const MAX_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
async fn bounded(mut response: reqwest::Response) -> Result<Vec<u8>> {
	if matches!(response.status().as_u16(), 401 | 403) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	if !response.status().is_success() {
		return Err(Error::upstream(
			Service::Marketplace,
			"call Marketplace",
			"Marketplace request refused",
		));
	}
	if response
		.content_length()
		.is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
	{
		return Err(Error::Invalid("Marketplace response too large".into()));
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(crate::http_error)? {
		if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
			return Err(Error::Invalid("Marketplace response too large".into()));
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}
/// The receipt belongs to this acquisition and is separate from the immutable package.
#[derive(Debug)]
pub struct Acquisition {
	pub entitlement_expires_at: Option<chrono::DateTime<chrono::Utc>>,
	pub files: Vec<PluginFile>,
}

impl Client {
	pub async fn download(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Actor<'_>,
		source: &PluginSource,
	) -> Result<Acquisition> {
		by.within(workspace, chrono::Utc::now())?;
		if workspace != self.connection.workspace_id || self.connection.personal_owner.is_some_and(|owner| {
			!matches!(by, Actor::Person(person) if person.is_owner() && person.identity_id() == owner)
		}) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		source.validate()?;
		let PluginSource::Marketplace { plugin_id, version } = source else {
			return Err(Error::Invalid("expected a Marketplace source".into()));
		};
		outside
			.exclusive(async || self.acquire(*plugin_id, version).await)
			.await
	}

	async fn acquire(&self, plugin_id: Uuid, version: &str) -> Result<Acquisition> {
		use base64::Engine;
		use secrecy::ExposeSecret;
		#[derive(serde::Serialize)]
		struct Download<'a> {
			connection_id: Uuid,
			owner_account_id: Uuid,
			plugin_id: Uuid,
			version: &'a str,
			#[serde(skip_serializing_if = "Option::is_none")]
			owner_workspace_id: Option<WorkspaceId>,
		}
		let secret = self.secret().await?;
		let response = self
			.http
			.post(format!("{}/api/marketplace/downloads", self.endpoint))
			.bearer_auth(secret.expose_secret())
			.json(&Download {
				connection_id: self.connection.connection_id,
				owner_account_id: self.connection.owner_account_id,
				plugin_id,
				version,
				owner_workspace_id: self
					.connection
					.personal_owner
					.is_none()
					.then_some(self.connection.workspace_id),
			})
			.send()
			.await
			.map_err(crate::http_error)?;
		let bytes = bounded(response).await?;
		let artifact: Artifact = serde_json::from_slice(&bytes)
			.map_err(|_| Error::Invalid("invalid Marketplace artifact response".into()))?;
		if artifact.plugin_id != plugin_id || artifact.version != version {
			return Err(Error::Invalid(
				"Marketplace artifact binding mismatch".into(),
			));
		}
		if artifact
			.entitlement_expires_at
			.is_some_and(|end| end <= chrono::Utc::now())
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		artifact
			.validate()
			.map_err(|reason| Error::Invalid(format!("AGENT_PLUGIN_INVALID: {reason}")))?;
		let files: Vec<PluginFile> = artifact
			.files
			.into_iter()
			.map(|(path, content)| {
				base64::engine::general_purpose::STANDARD
					.decode(content)
					.map(|bytes| PluginFile { path, bytes })
					.map_err(|_| Error::Invalid("invalid artifact base64".into()))
			})
			.collect::<Result<_>>()?;
		Ok(Acquisition {
			entitlement_expires_at: artifact.entitlement_expires_at,
			files,
		})
	}
}

/// Read a live published version under current Workspace access. No URL or
/// path submitted by a Plugin is used to locate its source files.
#[async_trait]
pub trait ArtifactFiles: Send + Sync {
	async fn published(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Actor<'_>,
		version: ArtifactVersionRef,
	) -> Result<(aidash_domain::Artifact, Vec<PluginFile>)>;
}

/// Implements the source side of `PluginRepository::package`. The repository
/// retains the pinned files and rechecks the actor before inserting the pin.
pub struct Sources {
	pub marketplace: Option<Client>,
	pub artifacts: std::sync::Arc<dyn ArtifactFiles>,
}

impl Sources {
	pub async fn package(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		by: Actor<'_>,
		source: &PluginSource,
	) -> Result<Package> {
		by.within(workspace, chrono::Utc::now())?;
		source.validate()?;
		let mut artifact = None;
		let files = match source {
			PluginSource::Github { url } => {
				crate::agent_plugin_import::PublicAgentPluginSource
					.pinned(outside, url)
					.await?
			}
			PluginSource::Marketplace { .. } => {
				self.marketplace
					.as_ref()
					.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?
					.download(outside, workspace, by, source)
					.await?
					.files
			}
			PluginSource::Artifact {
				artifact_id,
				version,
			} => {
				let version = ArtifactVersionRef {
					artifact_id: *artifact_id,
					version: *version,
				};
				let (published, files) = self
					.artifacts
					.published(outside, workspace, by, version)
					.await?;
				if PluginSource::of_artifact(workspace, &published, &files)? != *source {
					return Err(Error::Conflict("wrong Plugin Artifact version".into()));
				}
				artifact = Some(published);
				files
			}
		};
		agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
		Ok(Package { files, artifact })
	}
}

#[cfg(test)]
mod tests;
