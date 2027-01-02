//! OCI image import from external registries into the Deployment-owned registry (ADR 0295).
//!
//! Security guarantees:
//! - Source registry requests use `keyless::public_client` (public DNS only, no proxy, no auto-redirects).
//! - Manual redirects (max 3 hops) enforce HTTPS and strip `Authorization` on cross-host redirects.
//! - Anonymous pull is attempted first; `is_public = true` ONLY if index, manifests, and all blobs
//!   succeed anonymously without any credential.
//! - Private registries require a dedicated `image_import` Connection and validate Bearer realm hosts
//!   against the Connection's allowed destinations.
//! - Every manifest/config/layer digest is sha256-verified and layer tar headers are checked before
//!   accepting the image (`/bin/sh` executable, no devices/FIFOs, `ENV <= 131072`).

pub mod auth;
pub mod check;
pub mod reference;

use crate::{Error, Result, keyless, response};
use aidash_application::{
	OutsideTx,
	ports::inspection::{ImageRegistry, ImportRequest, ImportedImage},
	upstream::Service,
};
use aidash_domain::custom_image::{Architecture, ImagePlatform};
use async_trait::async_trait;
use auth::{
	AuthChallenge, RegistryCredentialSource, RegistrySecret, fetch_bearer_token,
	parse_www_authenticate,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use check::{LayerCompression, LayerFsChecker, OciImageConfig};
use reference::OciReference;
use reqwest::{Client, Method, Response, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_LAYERS_PER_PLATFORM: usize = 127;
const MAX_REDIRECT_HOPS: usize = 3;
const DEFAULT_MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024 * 1024;

const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
const OCI_INDEX_MEDIA: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_LIST_MEDIA: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_MANIFEST_MEDIA: &str = "application/vnd.oci.image.manifest.v1+json";

#[derive(Clone, Debug)]
pub struct DestinationRegistryConfig {
	/// Internal HTTP(S) base URL of the Deployment registry API (e.g. `https://registry.internal`).
	pub push_url: String,
	/// Pullable registry prefix (e.g. `registry.internal/custom`) used to build `stored_reference`.
	pub pull_prefix: String,
	pub username: Option<String>,
	pub password: Option<SecretString>,
}

/// OCI image importer and stored-registry blob reader/deleter.
pub struct OciImageRegistry {
	source_client: Client,
	dest_client: Client,
	dest: DestinationRegistryConfig,
	credentials: Option<Arc<dyn RegistryCredentialSource>>,
	allow_source_http: bool,
}

impl OciImageRegistry {
	pub fn new(
		dest: DestinationRegistryConfig,
		credentials: Option<Arc<dyn RegistryCredentialSource>>,
	) -> Result<Self> {
		crate::validate_endpoint(&dest.push_url)?;
		let source_client =
			keyless::public_client(Duration::from_secs(300), Duration::from_secs(10))?;
		let dest_client = Client::builder()
			.timeout(Duration::from_secs(300))
			.connect_timeout(Duration::from_secs(10))
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.user_agent(crate::USER_AGENT)
			.build()
			.map_err(crate::http_error)?;
		Ok(Self {
			source_client,
			dest_client,
			dest,
			credentials,
			allow_source_http: false,
		})
	}

	#[cfg(test)]
	pub(crate) fn with_source_client_for_tests(
		source_client: Client,
		dest: DestinationRegistryConfig,
		credentials: Option<Arc<dyn RegistryCredentialSource>>,
		allow_source_http: bool,
	) -> Result<Self> {
		let dest_client = Client::builder()
			.timeout(Duration::from_secs(30))
			.connect_timeout(Duration::from_secs(5))
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.user_agent(crate::USER_AGENT)
			.build()
			.map_err(crate::http_error)?;
		Ok(Self {
			source_client,
			dest_client,
			dest,
			credentials,
			allow_source_http,
		})
	}

	fn dest_auth_header(&self) -> Option<String> {
		let pass = self.dest.password.as_ref()?.expose_secret();
		let user = self.dest.username.as_deref().unwrap_or("aidash");
		Some(format!(
			"Basic {}",
			STANDARD.encode(format!("{user}:{pass}").as_bytes())
		))
	}

	fn dest_url(&self, path: &str) -> String {
		format!("{}{path}", self.dest.push_url.trim_end_matches('/'))
	}

	async fn source_get(
		&self,
		url: &Url,
		accept: Option<&str>,
		auth_header: &mut Option<String>,
		used_credentials: &mut bool,
		secret: Option<&RegistrySecret>,
		username: Option<&str>,
	) -> Result<Response> {
		let reply = self
			.follow_redirects(url.clone(), accept, auth_header.as_deref())
			.await?;
		if reply.status() != StatusCode::UNAUTHORIZED {
			return Ok(reply);
		}
		let challenge = reply
			.headers()
			.get("www-authenticate")
			.and_then(|v| v.to_str().ok())
			.and_then(parse_www_authenticate)
			.ok_or(Error::Unauthorized)?;
		match challenge {
			AuthChallenge::Bearer {
				realm,
				service,
				scope,
			} => {
				// First attempt anonymous token pull when we have not yet used credentials!
				if !*used_credentials
					&& let Ok(anon_token) = fetch_bearer_token(
						&self.source_client,
						self.allow_source_http,
						&realm,
						service.as_deref(),
						scope.as_deref(),
						None,
						None,
					)
					.await
				{
					let bearer = format!("Bearer {anon_token}");
					let retry = self
						.follow_redirects(url.clone(), accept, Some(&bearer))
						.await?;
					if retry.status() != StatusCode::UNAUTHORIZED {
						*auth_header = Some(bearer);
						return Ok(retry);
					}
				}
				let Some(sec) = secret else {
					return Err(Error::Unauthorized);
				};
				let token = fetch_bearer_token(
					&self.source_client,
					self.allow_source_http,
					&realm,
					service.as_deref(),
					scope.as_deref(),
					Some(sec),
					username,
				)
				.await?;
				let bearer = format!("Bearer {token}");
				*used_credentials = true;
				*auth_header = Some(bearer.clone());
				self.follow_redirects(url.clone(), accept, Some(&bearer))
					.await
			}
			AuthChallenge::Basic { .. } => {
				let Some(sec) = secret else {
					return Err(Error::Unauthorized);
				};
				let basic = sec.basic_header(username);
				*used_credentials = true;
				*auth_header = Some(basic.clone());
				self.follow_redirects(url.clone(), accept, Some(&basic))
					.await
			}
		}
	}

	async fn follow_redirects(
		&self,
		mut url: Url,
		accept: Option<&str>,
		initial_auth: Option<&str>,
	) -> Result<Response> {
		let mut current_auth = initial_auth.map(str::to_owned);
		for hop in 0..=MAX_REDIRECT_HOPS {
			if url.scheme() != "https" && !(self.allow_source_http && url.scheme() == "http") {
				return Err(Error::Invalid(
					"External OCI registry URL must use HTTPS".into(),
				));
			}
			let mut req = self.source_client.request(Method::GET, url.clone());
			if let Some(a) = accept {
				req = req.header("accept", a);
			}
			if let Some(auth) = &current_auth {
				req = req.header("authorization", auth);
			}
			let reply = req.send().await.map_err(keyless::send_error)?;
			if !reply.status().is_redirection() {
				return Ok(reply);
			}
			if hop == MAX_REDIRECT_HOPS {
				return Err(Error::Invalid(
					"External OCI registry exceeded maximum redirect hops".into(),
				));
			}
			let location = reply
				.headers()
				.get("location")
				.and_then(|v| v.to_str().ok())
				.ok_or_else(|| Error::Invalid("Redirect missing Location header".into()))?;
			let next = url
				.join(location)
				.map_err(|_| Error::Invalid("Invalid redirect URL from OCI registry".into()))?;
			// CRITICAL: Strip Authorization whenever redirect crosses hosts or ports!
			if next.host_str() != url.host_str()
				|| next.port_or_known_default() != url.port_or_known_default()
			{
				current_auth = None;
			}
			url = next;
		}
		unreachable!()
	}

	async fn dest_blob_exists(&self, repo: &str, digest: &str) -> Result<bool> {
		let mut req = self
			.dest_client
			.head(self.dest_url(&format!("/v2/{repo}/blobs/{digest}")));
		if let Some(auth) = self.dest_auth_header() {
			req = req.header("authorization", auth);
		}
		let reply = req
			.send()
			.await
			.map_err(|e| crate::upstream_http(Service::Web, "check destination blob", e))?;
		Ok(reply.status().is_success())
	}

	async fn dest_put_blob(&self, repo: &str, digest: &str, bytes: Vec<u8>) -> Result<()> {
		if self.dest_blob_exists(repo, digest).await? {
			return Ok(());
		}
		let mut start = self
			.dest_client
			.post(self.dest_url(&format!("/v2/{repo}/blobs/uploads/")));
		if let Some(auth) = self.dest_auth_header() {
			start = start.header("authorization", auth);
		}
		let started = start
			.send()
			.await
			.map_err(|e| crate::upstream_http(Service::Web, "initiate blob upload", e))?;
		if !started.status().is_success() {
			return Err(Error::upstream(
				Service::Web,
				"initiate blob upload",
				format!("destination registry answered {}", started.status()),
			));
		}
		let location = started
			.headers()
			.get("location")
			.and_then(|v| v.to_str().ok())
			.ok_or_else(|| {
				Error::upstream(
					Service::Web,
					"initiate blob upload",
					"missing upload Location header",
				)
			})?;
		let base = Url::parse(&self.dest.push_url)
			.map_err(|_| Error::Internal("Invalid destination registry URL".into()))?;
		let mut upload_url = base
			.join(location)
			.map_err(|_| Error::Internal("Invalid upload Location URL".into()))?;
		upload_url.query_pairs_mut().append_pair("digest", digest);

		let mut put = self
			.dest_client
			.put(upload_url)
			.header("content-type", "application/octet-stream")
			.body(bytes);
		if let Some(auth) = self.dest_auth_header() {
			put = put.header("authorization", auth);
		}
		let done = put
			.send()
			.await
			.map_err(|e| crate::upstream_http(Service::Web, "upload destination blob", e))?;
		if !done.status().is_success() {
			return Err(Error::upstream(
				Service::Web,
				"upload destination blob",
				format!("destination registry answered {}", done.status()),
			));
		}
		Ok(())
	}

	async fn dest_put_manifest(
		&self,
		repo: &str,
		reference: &str,
		media_type: &str,
		bytes: Vec<u8>,
	) -> Result<()> {
		let mut put = self
			.dest_client
			.put(self.dest_url(&format!("/v2/{repo}/manifests/{reference}")))
			.header("content-type", media_type)
			.body(bytes);
		if let Some(auth) = self.dest_auth_header() {
			put = put.header("authorization", auth);
		}
		let done = put
			.send()
			.await
			.map_err(|e| crate::upstream_http(Service::Web, "upload manifest", e))?;
		if !done.status().is_success() {
			return Err(Error::upstream(
				Service::Web,
				"upload manifest",
				format!("destination registry answered {}", done.status()),
			));
		}
		Ok(())
	}
}

#[derive(Deserialize)]
struct OciIndexWire {
	#[serde(rename = "mediaType", default)]
	media_type: Option<String>,
	#[serde(default)]
	manifests: Vec<OciDescriptorWire>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OciDescriptorWire {
	#[serde(rename = "mediaType")]
	media_type: String,
	digest: String,
	size: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	platform: Option<OciPlatformWire>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OciPlatformWire {
	os: String,
	architecture: String,
}

#[derive(Deserialize)]
struct OciManifestWire {
	#[serde(rename = "mediaType", default)]
	media_type: Option<String>,
	config: OciDescriptorWire,
	layers: Vec<OciDescriptorWire>,
}

#[derive(Serialize)]
struct FilteredOciIndex {
	#[serde(rename = "schemaVersion")]
	schema_version: u32,
	#[serde(rename = "mediaType")]
	media_type: &'static str,
	manifests: Vec<OciDescriptorWire>,
}

fn sha256_prefixed(bytes: &[u8]) -> String {
	format!("sha256:{:x}", Sha256::digest(bytes))
}

fn verify_digest(expected: &str, bytes: &[u8]) -> Result<()> {
	let actual = sha256_prefixed(bytes);
	if !actual.eq_ignore_ascii_case(expected) {
		return Err(Error::Unprocessable(format!(
			"Digest mismatch: expected {expected}, got {actual}"
		)));
	}
	Ok(())
}

fn layer_compression(media_type: &str) -> Result<LayerCompression> {
	let mt = media_type.to_ascii_lowercase();
	if mt.contains("tar+gzip") || mt.ends_with(".tar.gzip") {
		Ok(LayerCompression::Gzip)
	} else if mt.ends_with(".tar") {
		Ok(LayerCompression::Plain)
	} else if mt.contains("zstd") {
		Err(Error::Unprocessable(
			"zstd-compressed OCI layers are not supported; rebuild with gzip layers".into(),
		))
	} else {
		Err(Error::Unprocessable(format!(
			"Unsupported OCI layer media type: {media_type}"
		)))
	}
}

fn parse_stored_repo_and_digest(
	stored_reference: &str,
	pull_prefix: &str,
) -> Result<(String, String)> {
	let (left, digest) = stored_reference
		.split_once('@')
		.ok_or_else(|| Error::Invalid("Stored image reference must be pinned by digest".into()))?;
	let trimmed_prefix = pull_prefix.trim_end_matches('/');
	let repo = if let Some(rest) = left
		.strip_prefix(trimmed_prefix)
		.and_then(|s| s.strip_prefix('/'))
		.filter(|s| !s.is_empty())
	{
		rest.to_owned()
	} else {
		match left.split_once('/') {
			Some((_, r)) if !r.is_empty() => r.to_owned(),
			_ => return Err(Error::Invalid("Invalid stored image reference".into())),
		}
	};
	Ok((repo, digest.to_owned()))
}

#[async_trait]
impl ImageRegistry for OciImageRegistry {
	async fn import(
		&self,
		outside: &mut OutsideTx,
		request: ImportRequest,
	) -> Result<ImportedImage> {
		let parsed = OciReference::parse(&request.reference)?;
		let secret = match (request.connection_id, &self.credentials) {
			(Some(conn_id), Some(source)) => {
				let sec = source.resolve(outside, request.tenant_id, conn_id).await?;
				if !sec.destinations.contains(&parsed.host) {
					return Err(Error::Invalid(format!(
						"Connection does not permit source registry host {}",
						parsed.host
					)));
				}
				Some(sec)
			}
			(Some(_), None) => {
				return Err(Error::Unavailable(
					"Registry credential resolver is not configured".into(),
				));
			}
			(None, _) => None,
		};

		let scheme = if self.allow_source_http {
			"http"
		} else {
			"https"
		};
		let base = parsed.base_url(scheme);
		let dest_repo = format!("{}/{}", request.tenant_id, request.image_id);
		let max_image_bytes = if request.max_image_bytes > 0 {
			request.max_image_bytes
		} else {
			DEFAULT_MAX_IMAGE_BYTES
		};
		let allowed_arches = if request.allowed_architectures.is_empty() {
			vec![Architecture::Amd64, Architecture::Arm64]
		} else {
			request.allowed_architectures.clone()
		};

		outside
			.exclusive(async || {
				let mut auth_header: Option<String> = None;
				let mut used_credentials = false;
				let root_url = Url::parse(&format!(
					"{base}/v2/{}/manifests/{}",
					parsed.repository,
					parsed.target.as_str()
				))
				.map_err(|_| Error::Invalid("Invalid OCI manifest URL".into()))?;
				let root_reply = self
					.source_get(
						&root_url,
						Some(ACCEPT_MANIFESTS),
						&mut auth_header,
						&mut used_credentials,
						secret.as_ref(),
						request.username.as_deref(),
					)
					.await?;
				let root_status = root_reply.status();
				let root_ct = root_reply
					.headers()
					.get("content-type")
					.and_then(|v| v.to_str().ok())
					.unwrap_or("")
					.to_owned();
				if root_status == StatusCode::NOT_FOUND {
					return Err(Error::NotFound("OCI image reference".into()));
				}
				if root_status == StatusCode::UNAUTHORIZED || root_status == StatusCode::FORBIDDEN {
					return Err(Error::Unauthorized);
				}
				if !root_status.is_success() {
					return Err(Error::upstream(
						Service::Web,
						"fetch OCI manifest",
						format!("source registry answered {root_status}"),
					));
				}
				let root_bytes = response::bytes(root_reply, MAX_MANIFEST_BYTES).await?;
				if let reference::ReferenceTarget::Digest(expected) = &parsed.target {
					verify_digest(expected, &root_bytes)?;
				}

				let is_index = root_ct.contains("image.index")
					|| root_ct.contains("manifest.list")
					|| serde_json::from_slice::<OciIndexWire>(&root_bytes)
						.ok()
						.is_some_and(|idx| {
							idx.media_type
								.as_deref()
								.is_some_and(|m| m == OCI_INDEX_MEDIA || m == DOCKER_LIST_MEDIA)
								|| !idx.manifests.is_empty()
						});

				let mut manifests_map: BTreeMap<String, Vec<u8>> = BTreeMap::new();
				let mut total_bytes: u64 = 0;
				let mut platforms: Vec<ImagePlatform> = Vec::new();
				let mut kept_descriptors: Vec<OciDescriptorWire> = Vec::new();

				let platform_manifests: Vec<(Option<OciDescriptorWire>, Vec<u8>, String)> =
					if is_index {
						let index: OciIndexWire =
							serde_json::from_slice(&root_bytes).map_err(|e| {
								Error::Unprocessable(format!("Invalid OCI image index: {e}"))
							})?;
						let mut selected = Vec::new();
						for desc in index.manifests {
							let Some(plat) = &desc.platform else { continue };
							if plat.os != "linux" {
								continue;
							}
							let Ok(arch) = plat.architecture.parse::<Architecture>() else {
								continue;
							};
							if !allowed_arches.contains(&arch) {
								continue;
							}
							let m_url = Url::parse(&format!(
								"{base}/v2/{}/manifests/{}",
								parsed.repository, desc.digest
							))
							.map_err(|_| Error::Invalid("Invalid platform manifest URL".into()))?;
							let m_reply = self
								.source_get(
									&m_url,
									Some(ACCEPT_MANIFESTS),
									&mut auth_header,
									&mut used_credentials,
									secret.as_ref(),
									request.username.as_deref(),
								)
								.await?;
							if !m_reply.status().is_success() {
								return Err(Error::upstream(
									Service::Web,
									"fetch platform manifest",
									format!("source registry answered {}", m_reply.status()),
								));
							}
							let m_ct = m_reply
								.headers()
								.get("content-type")
								.and_then(|v| v.to_str().ok())
								.unwrap_or(OCI_MANIFEST_MEDIA)
								.to_owned();
							let m_bytes = response::bytes(m_reply, MAX_MANIFEST_BYTES).await?;
							verify_digest(&desc.digest, &m_bytes)?;
							selected.push((Some(desc), m_bytes, m_ct));
						}
						if selected.is_empty() {
							return Err(Error::Unprocessable(
							"Image index contains no supported linux/amd64 or linux/arm64 manifests".into(),
						));
						}
						selected
					} else {
						let ct = if root_ct.is_empty() {
							OCI_MANIFEST_MEDIA.to_owned()
						} else {
							root_ct.clone()
						};
						vec![(None, root_bytes.clone(), ct)]
					};

				for (desc_opt, manifest_bytes, manifest_ct) in platform_manifests {
					let manifest_digest = sha256_prefixed(&manifest_bytes);
					let manifest: OciManifestWire = serde_json::from_slice(&manifest_bytes)
						.map_err(|e| Error::Unprocessable(format!("Invalid OCI manifest: {e}")))?;
					if manifest.layers.len() > MAX_LAYERS_PER_PLATFORM {
						return Err(Error::Unprocessable(format!(
							"Image has {} layers, exceeding limit of {MAX_LAYERS_PER_PLATFORM}",
							manifest.layers.len()
						)));
					}
					// Fetch & verify image config blob.
					let cfg_url = Url::parse(&format!(
						"{base}/v2/{}/blobs/{}",
						parsed.repository, manifest.config.digest
					))
					.map_err(|_| Error::Invalid("Invalid OCI config blob URL".into()))?;
					let cfg_reply = self
						.source_get(
							&cfg_url,
							None,
							&mut auth_header,
							&mut used_credentials,
							secret.as_ref(),
							request.username.as_deref(),
						)
						.await?;
					if !cfg_reply.status().is_success() {
						return Err(Error::upstream(
							Service::Web,
							"fetch OCI config",
							format!("source registry answered {}", cfg_reply.status()),
						));
					}
					let cfg_bytes = response::bytes(cfg_reply, MAX_MANIFEST_BYTES).await?;
					verify_digest(&manifest.config.digest, &cfg_bytes)?;
					let config: OciImageConfig =
						serde_json::from_slice(&cfg_bytes).map_err(|e| {
							Error::Unprocessable(format!("Invalid OCI image config: {e}"))
						})?;
					if config.os != "linux" {
						return Err(Error::Unprocessable(format!(
							"Unsupported image OS '{}'; only linux is supported",
							config.os
						)));
					}
					let arch: Architecture = config.architecture.parse().map_err(|_| {
						Error::Unprocessable(format!(
							"Unsupported image architecture '{}'",
							config.architecture
						))
					})?;
					if !allowed_arches.contains(&arch) {
						return Err(Error::Unprocessable(format!(
							"Image architecture '{arch}' is not permitted"
						)));
					}
					config.validate_env()?;
					self.dest_put_blob(&dest_repo, &manifest.config.digest, cfg_bytes)
						.await?;

					// Stream/check/upload each layer.
					let mut platform_bytes: u64 = manifest_bytes.len() as u64;
					let mut checker = LayerFsChecker::new();
					for layer in &manifest.layers {
						let compression = layer_compression(&layer.media_type)?;
						let remaining = max_image_bytes.saturating_sub(total_bytes);
						if layer.size > remaining {
							return Err(Error::Unprocessable(format!(
								"Image exceeds maximum allowed size of {max_image_bytes} bytes"
							)));
						}
						let blob_url = Url::parse(&format!(
							"{base}/v2/{}/blobs/{}",
							parsed.repository, layer.digest
						))
						.map_err(|_| Error::Invalid("Invalid OCI layer blob URL".into()))?;
						let blob_reply = self
							.source_get(
								&blob_url,
								None,
								&mut auth_header,
								&mut used_credentials,
								secret.as_ref(),
								request.username.as_deref(),
							)
							.await?;
						if !blob_reply.status().is_success() {
							return Err(Error::upstream(
								Service::Web,
								"fetch OCI layer",
								format!("source registry answered {}", blob_reply.status()),
							));
						}
						let cap = usize::try_from(remaining).unwrap_or(usize::MAX);
						let blob_bytes = response::bytes(blob_reply, cap).await?;
						verify_digest(&layer.digest, &blob_bytes)?;
						let len = blob_bytes.len() as u64;
						total_bytes = total_bytes.saturating_add(len);
						if total_bytes > max_image_bytes {
							return Err(Error::Unprocessable(format!(
								"Image exceeds maximum allowed size of {max_image_bytes} bytes"
							)));
						}
						platform_bytes = platform_bytes.saturating_add(len);
						checker.apply_layer(&blob_bytes, compression)?;
						self.dest_put_blob(&dest_repo, &layer.digest, blob_bytes)
							.await?;
					}

					let has_python = checker.finish(&config)?;
					let mt = manifest
						.media_type
						.as_deref()
						.unwrap_or(manifest_ct.as_str());
					self.dest_put_manifest(
						&dest_repo,
						&manifest_digest,
						mt,
						manifest_bytes.clone(),
					)
					.await?;
					manifests_map.insert(manifest_digest.clone(), manifest_bytes.clone());
					platforms.push(ImagePlatform {
						os: "linux".into(),
						architecture: arch,
						digest: manifest_digest.clone(),
						layer_digests: manifest.layers.iter().map(|l| l.digest.clone()).collect(),
						size_bytes: platform_bytes,
						has_python,
					});
					kept_descriptors.push(desc_opt.unwrap_or(OciDescriptorWire {
						media_type: mt.to_owned(),
						digest: manifest_digest,
						size: manifest_bytes.len() as u64,
						platform: Some(OciPlatformWire {
							os: "linux".into(),
							architecture: arch.as_str().to_owned(),
						}),
					}));
				}

				// Upload final index if multi-platform, or keep single manifest digest.
				let final_digest = if is_index {
					let filtered = FilteredOciIndex {
						schema_version: 2,
						media_type: OCI_INDEX_MEDIA,
						manifests: kept_descriptors,
					};
					let index_bytes = serde_json::to_vec(&filtered)?;
					let digest = sha256_prefixed(&index_bytes);
					self.dest_put_manifest(
						&dest_repo,
						&digest,
						OCI_INDEX_MEDIA,
						index_bytes.clone(),
					)
					.await?;
					manifests_map.insert(digest.clone(), index_bytes);
					digest
				} else {
					platforms[0].digest.clone()
				};

				let stored_reference = format!(
					"{}/{dest_repo}@{final_digest}",
					self.dest.pull_prefix.trim_end_matches('/')
				);
				Ok(ImportedImage {
					digest: final_digest,
					stored_reference,
					platforms,
					size_bytes: total_bytes,
					is_public: !used_credentials,
					manifests: manifests_map,
				})
			})
			.await
	}

	async fn blob(
		&self,
		outside: &mut OutsideTx,
		stored_reference: &str,
		digest: &str,
	) -> Result<Vec<u8>> {
		let (repo, _) = parse_stored_repo_and_digest(stored_reference, &self.dest.pull_prefix)?;
		outside
			.exclusive(async || {
				// Try blobs endpoint first; fall back to manifests for manifest digests.
				for kind in ["blobs", "manifests"] {
					let mut req = self
						.dest_client
						.get(self.dest_url(&format!("/v2/{repo}/{kind}/{digest}")));
					if kind == "manifests" {
						req = req.header("accept", ACCEPT_MANIFESTS);
					}
					if let Some(auth) = self.dest_auth_header() {
						req = req.header("authorization", auth);
					}
					let reply = req
						.send()
						.await
						.map_err(|e| crate::upstream_http(Service::Web, "read stored blob", e))?;
					if reply.status() == StatusCode::NOT_FOUND {
						continue;
					}
					if !reply.status().is_success() {
						return Err(Error::upstream(
							Service::Web,
							"read stored blob",
							format!("destination registry answered {}", reply.status()),
						));
					}
					let bytes = response::bytes(reply, DEFAULT_MAX_IMAGE_BYTES as usize).await?;
					verify_digest(digest, &bytes)?;
					return Ok(bytes);
				}
				Err(Error::NotFound(format!("Stored OCI blob {digest}")))
			})
			.await
	}

	async fn delete(&self, outside: &mut OutsideTx, stored_reference: &str) -> Result<()> {
		let (repo, digest) =
			parse_stored_repo_and_digest(stored_reference, &self.dest.pull_prefix)?;
		outside
			.exclusive(async || {
				let mut req = self
					.dest_client
					.delete(self.dest_url(&format!("/v2/{repo}/manifests/{digest}")));
				if let Some(auth) = self.dest_auth_header() {
					req = req.header("authorization", auth);
				}
				let reply = req
					.send()
					.await
					.map_err(|e| crate::upstream_http(Service::Web, "delete stored manifest", e))?;
				if reply.status().is_success() || reply.status() == StatusCode::NOT_FOUND {
					Ok(())
				} else {
					Err(Error::upstream(
						Service::Web,
						"delete stored manifest",
						format!("destination registry answered {}", reply.status()),
					))
				}
			})
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use axum::{
		Router,
		body::Bytes,
		extract::{Path, Query, State},
		http::{HeaderMap, StatusCode},
		response::IntoResponse,
		routing::{get, head, post, put},
	};
	use flate2::{Compression, write::GzEncoder};
	use serde_json::json;
	use std::collections::BTreeSet;
	use std::io::Write;
	use std::sync::Mutex;
	use tokio::net::TcpListener;
	use uuid::Uuid;

	fn make_tar_gz(with_sh: bool, with_python: bool, with_device: bool) -> Vec<u8> {
		let mut enc = GzEncoder::new(Vec::new(), Compression::default());
		let add = |enc: &mut GzEncoder<Vec<u8>>, name: &str, kind: u8, mode: u32, data: &[u8]| {
			let mut hdr = [0u8; 512];
			hdr[..name.len()].copy_from_slice(name.as_bytes());
			hdr[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
			hdr[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
			hdr[156] = kind;
			hdr[257..263].copy_from_slice(b"ustar\0");
			hdr[263..265].copy_from_slice(b"00");
			hdr[148..156].fill(b' ');
			let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
			hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
			enc.write_all(&hdr).unwrap();
			enc.write_all(data).unwrap();
			let pad = (512 - (data.len() % 512)) % 512;
			enc.write_all(&vec![0u8; pad]).unwrap();
		};
		if with_sh {
			add(&mut enc, "bin/sh", b'0', 0o755, b"#!/bin/sh");
		}
		if with_python {
			add(&mut enc, "usr/bin/python3", b'0', 0o755, b"py");
		}
		if with_device {
			add(&mut enc, "dev/sda", b'4', 0o600, b"");
		}
		enc.write_all(&[0u8; 1024]).unwrap();
		enc.finish().unwrap()
	}

	#[derive(Default)]
	struct FakeRegistryState {
		blobs: BTreeMap<String, Vec<u8>>,
		manifests: BTreeMap<String, (String, Vec<u8>)>,
		require_basic: bool,
		redirect_blob_to: Option<String>,
		saw_auth_on_redirect_target: bool,
		deleted: Vec<String>,
	}

	async fn spawn_fake_registry(state: Arc<Mutex<FakeRegistryState>>) -> String {
		let app = Router::new()
			.route(
				"/v2/{r1}/{r2}/manifests/{reference}",
				get(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path((_r1, _r2, reference)): Path<(String, String, String)>,
					 headers: HeaderMap| async move {
						let st = s.lock().unwrap();
						if st.require_basic && !headers.contains_key("authorization") {
							return (
								StatusCode::UNAUTHORIZED,
								[("www-authenticate", r#"Basic realm="test""#)],
								Bytes::new(),
							)
								.into_response();
						}
						if let Some((ct, body)) = st.manifests.get(&reference) {
							return (
								StatusCode::OK,
								[("content-type", ct.clone())],
								Bytes::from(body.clone()),
							)
								.into_response();
						}
						StatusCode::NOT_FOUND.into_response()
					},
				)
				.put(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path((_r1, _r2, reference)): Path<(String, String, String)>,
					 headers: HeaderMap,
					 body: Bytes| async move {
						let ct = headers
							.get("content-type")
							.and_then(|v| v.to_str().ok())
							.unwrap_or(OCI_MANIFEST_MEDIA)
							.to_owned();
						s.lock()
							.unwrap()
							.manifests
							.insert(reference, (ct, body.to_vec()));
						StatusCode::CREATED
					},
				)
				.delete(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path((_r1, _r2, reference)): Path<(String, String, String)>| async move {
						s.lock().unwrap().deleted.push(reference);
						StatusCode::ACCEPTED
					},
				),
			)
			.route(
				"/v2/{r1}/{r2}/blobs/{digest}",
				head(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path((_r1, _r2, digest)): Path<(String, String, String)>| async move {
						if s.lock().unwrap().blobs.contains_key(&digest) {
							StatusCode::OK
						} else {
							StatusCode::NOT_FOUND
						}
					},
				)
				.get(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path((_r1, _r2, digest)): Path<(String, String, String)>,
					 headers: HeaderMap| async move {
						let st = s.lock().unwrap();
						if st.require_basic && !headers.contains_key("authorization") {
							return (
								StatusCode::UNAUTHORIZED,
								[("www-authenticate", r#"Basic realm="test""#)],
								Bytes::new(),
							)
								.into_response();
						}
						if let Some(target) = &st.redirect_blob_to {
							return (
								StatusCode::TEMPORARY_REDIRECT,
								[("location", format!("{target}/cdn/{digest}"))],
								Bytes::new(),
							)
								.into_response();
						}
						if let Some(body) = st.blobs.get(&digest) {
							return (StatusCode::OK, Bytes::from(body.clone())).into_response();
						}
						StatusCode::NOT_FOUND.into_response()
					},
				),
			)
			.route(
				"/cdn/{digest}",
				get(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Path(digest): Path<String>,
					 headers: HeaderMap| async move {
						let mut st = s.lock().unwrap();
						if headers.contains_key("authorization") {
							st.saw_auth_on_redirect_target = true;
						}
						if let Some(body) = st.blobs.get(&digest) {
							return (StatusCode::OK, Bytes::from(body.clone())).into_response();
						}
						StatusCode::NOT_FOUND.into_response()
					},
				),
			)
			.route(
				"/v2/{r1}/{r2}/blobs/uploads/",
				post(|| async {
					(
						StatusCode::ACCEPTED,
						[("location", "/v2/upload/session-1")],
						"",
					)
				}),
			)
			.route(
				"/v2/upload/session-1",
				put(
					|State(s): State<Arc<Mutex<FakeRegistryState>>>,
					 Query(params): Query<BTreeMap<String, String>>,
					 body: Bytes| async move {
						let digest = params.get("digest").cloned().unwrap_or_default();
						s.lock().unwrap().blobs.insert(digest, body.to_vec());
						StatusCode::CREATED
					},
				),
			)
			.with_state(state);

		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		});
		format!("http://{addr}")
	}

	struct StaticCreds(RegistrySecret);

	#[async_trait]
	impl RegistryCredentialSource for StaticCreds {
		async fn resolve(
			&self,
			_: &mut OutsideTx,
			_: aidash_domain::ids::TenantId,
			_: aidash_domain::ids::ConnectionId,
		) -> Result<RegistrySecret> {
			Ok(self.0.clone())
		}
	}

	#[tokio::test]
	async fn imports_public_and_private_images_strips_auth_on_cross_host_redirect_and_checks_layers()
	 {
		let layer = make_tar_gz(true, true, false);
		let layer_digest = sha256_prefixed(&layer);
		let config = serde_json::to_vec(&json!({
			"os": "linux",
			"architecture": "amd64",
			"config": { "Env": ["PATH=/usr/bin:/bin"] }
		}))
		.unwrap();
		let config_digest = sha256_prefixed(&config);
		let manifest = serde_json::to_vec(&json!({
			"schemaVersion": 2,
			"mediaType": OCI_MANIFEST_MEDIA,
			"config": { "mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len() },
			"layers": [{ "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len() }]
		}))
		.unwrap();

		// CDN server on a separate port (cross-host/port redirect target).
		let cdn_state = Arc::new(Mutex::new(FakeRegistryState {
			blobs: BTreeMap::from([
				(layer_digest.clone(), layer.clone()),
				(config_digest.clone(), config.clone()),
			]),
			..Default::default()
		}));
		let cdn_url = spawn_fake_registry(cdn_state.clone()).await;

		let src_state = Arc::new(Mutex::new(FakeRegistryState {
			blobs: BTreeMap::from([
				(layer_digest.clone(), layer),
				(config_digest.clone(), config),
			]),
			manifests: BTreeMap::from([("v1".into(), (OCI_MANIFEST_MEDIA.into(), manifest))]),
			require_basic: true,
			redirect_blob_to: Some(cdn_url),
			..Default::default()
		}));
		let src_url = spawn_fake_registry(src_state.clone()).await;
		let src_authority = src_url.strip_prefix("http://").unwrap();

		let dest_state = Arc::new(Mutex::new(FakeRegistryState::default()));
		let dest_url = spawn_fake_registry(dest_state.clone()).await;

		let creds = Arc::new(StaticCreds(RegistrySecret {
			destinations: BTreeSet::from(["127.0.0.1".into()]),
			username: Some("bot".into()),
			secret: SecretString::from("supersecret".to_owned()),
		}));

		let registry = OciImageRegistry::with_source_client_for_tests(
			Client::builder()
				.redirect(reqwest::redirect::Policy::none())
				.build()
				.unwrap(),
			DestinationRegistryConfig {
				push_url: dest_url,
				pull_prefix: "registry.internal/custom".into(),
				username: None,
				password: None,
			},
			Some(creds),
			true,
		)
		.unwrap();

		OutsideTx::test_root(async |outside| {
			let imported = registry
				.import(
					outside,
					ImportRequest {
						tenant_id: Uuid::new_v4().into(),
						image_id: Uuid::new_v4(),
						reference: format!("{src_authority}/org/app:v1"),
						connection_id: Some(Uuid::new_v4().into()),
						username: Some("bot".into()),
						max_image_bytes: 1024 * 1024,
						allowed_architectures: vec![Architecture::Amd64],
					},
				)
				.await
				.unwrap();
			assert!(
				!imported.is_public,
				"private Basic auth must mark is_public = false"
			);
			assert!(imported.platforms[0].has_python);
			assert!(
				!cdn_state.lock().unwrap().saw_auth_on_redirect_target,
				"Authorization MUST be stripped on cross-host/port redirect!"
			);

			// Stored blob read and manifest delete succeed.
			let read_back = registry
				.blob(outside, &imported.stored_reference, &layer_digest)
				.await
				.unwrap();
			assert_eq!(sha256_prefixed(&read_back), layer_digest);
			registry
				.delete(outside, &imported.stored_reference)
				.await
				.unwrap();
			assert!(
				dest_state
					.lock()
					.unwrap()
					.deleted
					.contains(&imported.digest)
			);

			// Production public-DNS client refuses loopback/private source registries!
			let prod_registry = OciImageRegistry::new(
				DestinationRegistryConfig {
					push_url: "https://registry.internal".into(),
					pull_prefix: "registry.internal/custom".into(),
					username: None,
					password: None,
				},
				None,
			)
			.unwrap();
			let refused = prod_registry
				.import(
					outside,
					ImportRequest {
						tenant_id: Uuid::new_v4().into(),
						image_id: Uuid::new_v4(),
						reference: "127.0.0.1:5000/org/app:v1".into(),
						connection_id: None,
						username: None,
						max_image_bytes: 1024 * 1024,
						allowed_architectures: vec![Architecture::Amd64],
					},
				)
				.await;
			assert!(refused.is_err());
		})
		.await;
	}
}
