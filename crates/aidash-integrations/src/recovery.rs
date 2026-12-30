//! Independently durable recovery objects stored through the GCS JSON API.
use crate::{Error, Result};
use aidash_application::ports::memory::objects::{
	MAX_OBJECT_BYTES, Object, ObjectName, ObjectPage, RecoveryObjects,
};
use aidash_application::upstream::Service;
use async_trait::async_trait;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub struct GcsObjects {
	client: Client,
	bucket: String,
	endpoint: String,
	metadata: String,
	token: Mutex<Option<(SecretString, Instant)>>,
}
#[derive(Deserialize)]
struct Token {
	access_token: String,
	expires_in: u64,
}
#[derive(Deserialize)]
struct Metadata {
	generation: String,
}
#[derive(Deserialize)]
struct Listed {
	name: String,
	generation: String,
}
#[derive(Deserialize)]
struct Listing {
	#[serde(default)]
	items: Vec<Listed>,
	#[serde(rename = "nextPageToken")]
	next: Option<String>,
}

impl GcsObjects {
	pub fn new(bucket: String) -> Result<Self> {
		Self::at(bucket, "https://storage.googleapis.com".into(),
			"http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token".into())
	}
	fn at(bucket: String, endpoint: String, metadata: String) -> Result<Self> {
		if !(3..=222).contains(&bucket.len())
			|| !bucket.bytes().all(|byte| {
				byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
			}) {
			return Err(Error::Invalid("invalid recovery bucket name".into()));
		}
		crate::validate_endpoint(&endpoint)?;
		let client = Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.timeout(Duration::from_secs(20))
			.connect_timeout(Duration::from_secs(5))
			.build()
			.map_err(|_| unavailable())?;
		Ok(Self {
			client,
			bucket,
			endpoint: endpoint.trim_end_matches('/').into(),
			metadata,
			token: Mutex::new(None),
		})
	}
	async fn credential(&self) -> Result<SecretString> {
		let mut cached = self.token.lock().await;
		if let Some((token, expires)) = &*cached
			&& *expires > Instant::now()
		{
			return Ok(token.clone());
		}
		let response = self
			.client
			.get(&self.metadata)
			.header("Metadata-Flavor", "Google")
			.timeout(Duration::from_secs(5))
			.send()
			.await
			.map_err(|_| unavailable())?;
		if !response.status().is_success() {
			return Err(unavailable());
		}
		let token: Token = serde_json::from_slice(&bounded(response, 64 * 1024).await?)
			.map_err(|_| unavailable())?;
		if token.access_token.is_empty()
			|| token.access_token.len() > 16384
			|| token.expires_in == 0
		{
			return Err(unavailable());
		}
		let value: SecretString = token.access_token.into();
		let expires = Instant::now()
			.checked_add(Duration::from_secs(token.expires_in.saturating_sub(30)))
			.ok_or_else(unavailable)?;
		*cached = Some((value.clone(), expires));
		Ok(value)
	}
	async fn request(&self, method: Method, path: &str) -> Result<RequestBuilder> {
		let credential = self.credential().await?;
		Ok(self
			.client
			.request(method, format!("{}{path}", self.endpoint))
			.bearer_auth(credential.expose_secret()))
	}
	fn object_path(&self, name: &str) -> Result<String> {
		validate_name(name)?;
		Ok(format!(
			"/storage/v1/b/{}/o/{}",
			self.bucket,
			utf8_percent_encode(name, NON_ALPHANUMERIC)
		))
	}
}

#[async_trait]
impl RecoveryObjects for GcsObjects {
	async fn get(&self, name: &str, generation: Option<&str>) -> Result<Option<Object>> {
		let path = self.object_path(name)?;
		let generation = match generation {
			Some(value) => {
				validate_generation(value)?;
				value.to_owned()
			}
			None => match self.head_generation(name).await? {
				Some(generation) => generation,
				None => return Ok(None),
			},
		};
		let response = self
			.request(Method::GET, &path)
			.await?
			.query(&[("alt", "media"), ("generation", generation.as_str())])
			.send()
			.await
			.map_err(|_| unavailable())?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(None);
		}
		check_status("read object", response.status())?;
		Ok(Some(Object {
			bytes: bounded(response, MAX_OBJECT_BYTES).await?,
			generation,
		}))
	}
	async fn head_generation(&self, name: &str) -> Result<Option<String>> {
		let path = self.object_path(name)?;
		let response = self
			.request(Method::GET, &path)
			.await?
			.query(&[("fields", "generation")])
			.send()
			.await
			.map_err(|_| unavailable())?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(None);
		}
		check_status("read metadata", response.status())?;
		let metadata: Metadata = serde_json::from_slice(&bounded(response, 64 * 1024).await?)
			.map_err(|_| unavailable())?;
		validate_generation(&metadata.generation)?;
		Ok(Some(metadata.generation))
	}
	async fn create(&self, name: &str, bytes: &[u8]) -> Result<String> {
		match self.put_if_generation(name, None, bytes).await {
			Ok(generation) => Ok(generation),
			Err(Error::Conflict(_)) => {
				let existing = self.get(name, None).await?.ok_or_else(unavailable)?;
				if existing.bytes != bytes {
					return Err(Error::Conflict(
						"immutable recovery object already has different contents".into(),
					));
				}
				Ok(existing.generation)
			}
			Err(error) => Err(error),
		}
	}
	async fn put_if_generation(
		&self,
		name: &str,
		expected_generation: Option<&str>,
		bytes: &[u8],
	) -> Result<String> {
		validate_name(name)?;
		let expected = match expected_generation {
			Some(generation) => {
				validate_generation(generation)?;
				generation
			}
			None => "0",
		};
		if bytes.len() > MAX_OBJECT_BYTES {
			return Err(Error::Invalid(
				"recovery object exceeds its size cap".into(),
			));
		}
		let response = self
			.request(
				Method::POST,
				&format!("/upload/storage/v1/b/{}/o", self.bucket),
			)
			.await?
			.query(&[
				("uploadType", "media"),
				("name", name),
				("ifGenerationMatch", expected),
			])
			.header("content-type", "application/octet-stream")
			.body(bytes.to_owned())
			.send()
			.await
			.map_err(|_| unavailable())?;
		if response.status() == StatusCode::PRECONDITION_FAILED {
			return Err(Error::Conflict("recovery object generation changed".into()));
		}
		check_status("write object", response.status())?;
		let metadata: Metadata = serde_json::from_slice(&bounded(response, 64 * 1024).await?)
			.map_err(|_| unavailable())?;
		validate_generation(&metadata.generation)?;
		Ok(metadata.generation)
	}
	async fn list(&self, prefix: &str, page: Option<&str>) -> Result<ObjectPage> {
		if prefix.len() > 1024 || prefix.chars().any(char::is_control) {
			return Err(Error::Invalid("invalid recovery object prefix".into()));
		}
		let mut request = self
			.request(Method::GET, &format!("/storage/v1/b/{}/o", self.bucket))
			.await?
			.query(&[
				("prefix", prefix),
				("maxResults", "1000"),
				("fields", "items(name,generation),nextPageToken"),
			]);
		if let Some(page) = page {
			request = request.query(&[("pageToken", page)]);
		}
		let response = request.send().await.map_err(|_| unavailable())?;
		check_status("list objects", response.status())?;
		let listing: Listing = serde_json::from_slice(&bounded(response, 1024 * 1024).await?)
			.map_err(|_| unavailable())?;
		let mut objects = Vec::with_capacity(listing.items.len());
		for item in listing.items {
			validate_name(&item.name)?;
			validate_generation(&item.generation)?;
			if !item.name.starts_with(prefix) {
				return Err(Error::Invalid("recovery listing escaped its prefix".into()));
			}
			objects.push(ObjectName {
				name: item.name,
				generation: item.generation,
			});
		}
		Ok(ObjectPage {
			objects,
			next: listing.next.filter(|next| !next.is_empty()),
		})
	}
	async fn delete(&self, name: &str, generation: &str) -> Result<()> {
		validate_generation(generation)?;
		let response = self
			.request(Method::DELETE, &self.object_path(name)?)
			.await?
			.query(&[("ifGenerationMatch", generation)])
			.send()
			.await
			.map_err(|_| unavailable())?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(());
		}
		check_status("delete object", response.status())
	}
}

fn unavailable() -> Error {
	Error::upstream(
		Service::BlobStore,
		"use recovery object storage",
		"recovery object storage is unavailable",
	)
}
fn check_status(action: &str, status: StatusCode) -> Result<()> {
	if status.is_success() {
		Ok(())
	} else {
		// Never include provider response bodies, request URLs or bearer tokens.
		Err(Error::upstream(
			Service::BlobStore,
			"use recovery object storage",
			format!(
				"recovery storage could not {action} (HTTP {})",
				status.as_u16()
			),
		))
	}
}
fn validate_generation(value: &str) -> Result<()> {
	if value.is_empty() || value.len() > 30 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
		return Err(Error::Invalid("invalid recovery object generation".into()));
	}
	Ok(())
}
fn validate_name(value: &str) -> Result<()> {
	if value.is_empty()
		|| value.len() > 1024
		|| value.chars().any(char::is_control)
		|| value
			.split('/')
			.any(|part| part.is_empty() || matches!(part, "." | ".."))
	{
		return Err(Error::Invalid("invalid recovery object name".into()));
	}
	Ok(())
}
async fn bounded(mut response: Response, limit: usize) -> Result<Vec<u8>> {
	if response
		.content_length()
		.is_some_and(|length| length > limit as u64)
	{
		return Err(Error::Invalid(
			"recovery object exceeds its size cap".into(),
		));
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
		if bytes.len().saturating_add(chunk.len()) > limit {
			return Err(Error::Invalid(
				"recovery object exceeds its size cap".into(),
			));
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}

/// Conditional recovery object adapter over `object_store` (S3 `If-Match` / `If-None-Match` and in-memory tests).
pub struct ObjectStoreRecoveryObjects {
	store: std::sync::Arc<dyn object_store::ObjectStore>,
}

impl ObjectStoreRecoveryObjects {
	pub fn new(store: std::sync::Arc<dyn object_store::ObjectStore>) -> Self {
		Self { store }
	}

	pub fn in_memory() -> Self {
		Self::new(std::sync::Arc::new(object_store::memory::InMemory::new()))
	}

	pub fn s3(bucket: &str) -> Result<Self> {
		if bucket.trim().is_empty() || bucket.contains('/') || bucket != bucket.trim() {
			return Err(Error::Invalid("invalid recovery bucket name".into()));
		}
		let store = object_store::aws::AmazonS3Builder::from_env()
			.with_bucket_name(bucket)
			.build()
			.map_err(|_| unavailable())?;
		Ok(Self::new(std::sync::Arc::new(store)))
	}

	fn object_path(name: &str) -> Result<object_store::path::Path> {
		validate_name(name)?;
		object_store::path::Path::parse(name)
			.map_err(|_| Error::Invalid("invalid recovery object name".into()))
	}

	fn meta_generation(meta: &object_store::ObjectMeta) -> Result<String> {
		meta.e_tag
			.clone()
			.or_else(|| meta.version.clone())
			.filter(|value| !value.is_empty() && value.len() <= 256)
			.ok_or_else(unavailable)
	}
}

#[async_trait]
impl RecoveryObjects for ObjectStoreRecoveryObjects {
	async fn get(&self, name: &str, generation: Option<&str>) -> Result<Option<Object>> {
		let path = Self::object_path(name)?;
		let options = match generation {
			Some(expected) => {
				validate_etag_generation(expected)?;
				object_store::GetOptions {
					if_match: Some(expected.to_owned()),
					..Default::default()
				}
			}
			None => object_store::GetOptions::default(),
		};
		let response = match self.store.get_opts(&path, options).await {
			Ok(response) => response,
			Err(
				object_store::Error::NotFound { .. } | object_store::Error::Precondition { .. },
			) => return Ok(None),
			Err(_) => return Err(unavailable()),
		};
		if response.meta.size > MAX_OBJECT_BYTES as u64 {
			return Err(Error::Invalid(
				"recovery object exceeds its size cap".into(),
			));
		}
		let actual_generation = Self::meta_generation(&response.meta)?;
		let bytes = response.bytes().await.map_err(|_| unavailable())?;
		if bytes.len() > MAX_OBJECT_BYTES {
			return Err(Error::Invalid(
				"recovery object exceeds its size cap".into(),
			));
		}
		Ok(Some(Object {
			bytes: bytes.to_vec(),
			generation: actual_generation,
		}))
	}

	async fn head_generation(&self, name: &str) -> Result<Option<String>> {
		use object_store::ObjectStoreExt as _;
		let path = Self::object_path(name)?;
		match self.store.head(&path).await {
			Ok(meta) => Ok(Some(Self::meta_generation(&meta)?)),
			Err(object_store::Error::NotFound { .. }) => Ok(None),
			Err(_) => Err(unavailable()),
		}
	}

	async fn create(&self, name: &str, bytes: &[u8]) -> Result<String> {
		match self.put_if_generation(name, None, bytes).await {
			Ok(generation) => Ok(generation),
			Err(Error::Conflict(_)) => {
				let existing = self.get(name, None).await?.ok_or_else(unavailable)?;
				if existing.bytes != bytes {
					return Err(Error::Conflict(
						"immutable recovery object already has different contents".into(),
					));
				}
				Ok(existing.generation)
			}
			Err(error) => Err(error),
		}
	}

	async fn put_if_generation(
		&self,
		name: &str,
		expected_generation: Option<&str>,
		bytes: &[u8],
	) -> Result<String> {
		let path = Self::object_path(name)?;
		if bytes.len() > MAX_OBJECT_BYTES {
			return Err(Error::Invalid(
				"recovery object exceeds its size cap".into(),
			));
		}
		let mode = match expected_generation {
			None => object_store::PutMode::Create,
			Some(generation) => {
				validate_etag_generation(generation)?;
				object_store::PutMode::Update(object_store::UpdateVersion {
					e_tag: Some(generation.to_owned()),
					version: None,
				})
			}
		};
		let result = self
			.store
			.put_opts(
				&path,
				bytes.to_vec().into(),
				object_store::PutOptions {
					mode,
					..Default::default()
				},
			)
			.await;
		let outcome = match result {
			Ok(outcome) => outcome,
			Err(
				object_store::Error::AlreadyExists { .. }
				| object_store::Error::Precondition { .. },
			) => {
				return Err(Error::Conflict("recovery object generation changed".into()));
			}
			Err(_) => return Err(unavailable()),
		};
		if let Some(tag) = outcome.e_tag.or(outcome.version)
			&& !tag.is_empty()
		{
			return Ok(tag);
		}
		self.head_generation(name).await?.ok_or_else(unavailable)
	}

	async fn list(&self, prefix: &str, page: Option<&str>) -> Result<ObjectPage> {
		use futures_util::TryStreamExt as _;
		if prefix.len() > 1024 || prefix.chars().any(char::is_control) {
			return Err(Error::Invalid("invalid recovery object prefix".into()));
		}
		let prefix_path = if prefix.is_empty() {
			None
		} else {
			Some(
				object_store::path::Path::parse(prefix.trim_end_matches('/'))
					.map_err(|_| Error::Invalid("invalid recovery object prefix".into()))?,
			)
		};
		let mut stream = match (prefix_path.as_ref(), page) {
			(prefix_path, Some(after)) => {
				let offset = Self::object_path(after)?;
				self.store.list_with_offset(prefix_path, &offset)
			}
			(prefix_path, None) => self.store.list(prefix_path),
		};
		let mut all = Vec::new();
		while let Some(meta) = stream.try_next().await.map_err(|_| unavailable())? {
			let name = meta.location.to_string();
			if !name.starts_with(prefix) {
				continue;
			}
			validate_name(&name)?;
			all.push(ObjectName {
				name,
				generation: Self::meta_generation(&meta)?,
			});
			if all.len() == 1001 {
				break;
			}
		}
		let next = (all.len() > 1000).then(|| {
			all.pop();
			all.last().expect("page item").name.clone()
		});
		Ok(ObjectPage { objects: all, next })
	}

	async fn delete(&self, name: &str, generation: &str) -> Result<()> {
		use object_store::ObjectStoreExt as _;
		validate_etag_generation(generation)?;
		let path = Self::object_path(name)?;
		match self.head_generation(name).await? {
			None => return Ok(()),
			Some(current) if current != generation => {
				return Err(Error::Conflict("recovery object generation changed".into()));
			}
			Some(_) => {}
		}
		match self.store.delete(&path).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(_) => Err(unavailable()),
		}
	}
}

fn validate_etag_generation(value: &str) -> Result<()> {
	if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
		return Err(Error::Invalid("invalid recovery object generation".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests;
