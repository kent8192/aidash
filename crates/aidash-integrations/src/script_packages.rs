//! Fetches a Script tool's pinned dependency files from their public registries
//! once, when the version is registered (#1657 d5). Nothing is installed or
//! executed here: the pin decides which bytes are accepted.
use crate::{Error, Result, keyless, response};
use aidash_application::ports::registry::{ScriptPackage, ScriptPackages};
use aidash_application::upstream::Service;
use aidash_domain::tool::script::ScriptDependency;
use async_trait::async_trait;
use base64::Engine as _;
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use sha2::{Digest as _, Sha256, Sha384, Sha512};
use std::collections::BTreeMap;
use std::time::Duration;

mod archive;
#[cfg(test)]
mod tests;

/// A package's own metadata. JSR has no smaller document than all versions.
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
struct Registries {
	pypi: Url,
	pypi_files: Url,
	npm: Url,
	jsr: Url,
}

impl Registries {
	fn official() -> Self {
		let url = |value| Url::parse(value).expect("static package registry URL");
		Self {
			pypi: url("https://pypi.org/"),
			pypi_files: url("https://files.pythonhosted.org/"),
			npm: url("https://registry.npmjs.org/"),
			jsr: url("https://npm.jsr.io/"),
		}
	}
}

/// PyPI, npm and JSR over HTTPS, without credentials.
pub struct PublicScriptPackages;

#[async_trait]
impl ScriptPackages for PublicScriptPackages {
	async fn fetch(&self, dependency: &ScriptDependency, limit: usize) -> Result<ScriptPackage> {
		let client = keyless::public_client(Duration::from_secs(60), Duration::from_secs(10))?;
		fetch(&client, &Registries::official(), dependency, limit).await
	}
}

#[derive(Deserialize)]
struct PypiRelease {
	urls: Vec<PypiFile>,
}

#[derive(Deserialize)]
struct PypiFile {
	filename: String,
	packagetype: String,
	url: String,
	digests: PypiDigests,
}

#[derive(Deserialize)]
struct PypiDigests {
	sha256: String,
}

#[derive(Deserialize)]
struct NpmVersion {
	dist: NpmDist,
}

#[derive(Deserialize)]
struct NpmDist {
	tarball: String,
}

#[derive(Deserialize)]
struct NpmPackage {
	versions: BTreeMap<String, NpmVersion>,
}

fn refused(dependency: &ScriptDependency, reason: &str) -> Error {
	Error::Unprocessable(format!(
		"script dependency '{}@{}' {reason}",
		dependency.name, dependency.version
	))
}

/// `base` with `segments` as its path, each escaped as one segment.
fn at(base: &Url, segments: &[&str]) -> Result<Url> {
	let mut url = base.clone();
	url.path_segments_mut()
		.map_err(|()| Error::Internal("package registry URL has no path".into()))?
		.pop_if_empty()
		.extend(segments);
	Ok(url)
}

async fn get(
	client: &Client,
	url: Url,
	dependency: &ScriptDependency,
	limit: usize,
) -> Result<Vec<u8>> {
	let reply = client.get(url).send().await.map_err(keyless::send_error)?;
	match reply.status() {
		StatusCode::OK => {}
		StatusCode::NOT_FOUND => {
			return Err(refused(dependency, "is not in its package registry"));
		}
		status => {
			return Err(Error::upstream(
				Service::Web,
				"fetch script dependency",
				format!("the package registry answered {status}"),
			));
		}
	}
	response::bytes(reply, limit).await
}

/// The file a registry names, only when it is served by that registry's own host.
fn file_url(value: &str, host: &Url, dependency: &ScriptDependency) -> Result<Url> {
	Url::parse(value)
		.ok()
		.filter(|url| {
			url.origin() == host.origin() && url.username().is_empty() && url.password().is_none()
		})
		.ok_or_else(|| refused(dependency, "is served from an unexpected address"))
}

async fn fetch(
	client: &Client,
	registries: &Registries,
	dependency: &ScriptDependency,
	limit: usize,
) -> Result<ScriptPackage> {
	let (filename, url) = locate(client, registries, dependency).await?;
	let bytes = get(client, url, dependency, limit).await?;
	verify(dependency, &bytes)?;
	let inspect = {
		let zip = filename.ends_with(".whl");
		let dependency = dependency.clone();
		move || {
			if zip {
				archive::zip(&bytes)
			} else {
				archive::tar_gz(&bytes)
			}
			.map(|contents| (bytes, contents))
			.map_err(|reason| refused(&dependency, &format!("cannot be used: {reason}")))
		}
	};
	let (bytes, contents) = tokio::task::spawn_blocking(inspect)
		.await
		.map_err(|error| Error::Internal(error.to_string()))??;
	Ok(ScriptPackage {
		filename,
		bytes,
		entries: contents.entries,
		native: contents.native,
	})
}

async fn locate(
	client: &Client,
	registries: &Registries,
	dependency: &ScriptDependency,
) -> Result<(String, Url)> {
	let name = dependency.name.as_str();
	let version = dependency.version.as_str();
	match dependency.ecosystem.as_str() {
		"pypi" => {
			let pin = dependency
				.sha256
				.as_deref()
				.ok_or_else(|| refused(dependency, "must pin a sha256 digest"))?;
			let pin = pin.strip_prefix("sha256:").unwrap_or(pin);
			let url = at(&registries.pypi, &["pypi", name, version, "json"])?;
			let release: PypiRelease =
				serde_json::from_slice(&get(client, url, dependency, MAX_METADATA_BYTES).await?)?;
			let file = release
				.urls
				.into_iter()
				.find(|file| file.digests.sha256.eq_ignore_ascii_case(pin))
				.ok_or_else(|| refused(dependency, "has no file with the pinned sha256"))?;
			// A source distribution runs its own build, which nothing here does.
			if file.packagetype != "bdist_wheel" || !file.filename.ends_with(".whl") {
				return Err(refused(dependency, "must pin a wheel, not a source file"));
			}
			let url = file_url(&file.url, &registries.pypi_files, dependency)?;
			Ok((file.filename, url))
		}
		"npm" => {
			let url = at(&registries.npm, &[name, version])?;
			let found: NpmVersion =
				serde_json::from_slice(&get(client, url, dependency, MAX_METADATA_BYTES).await?)?;
			tarball(&found, &registries.npm, dependency)
		}
		"jsr" => {
			let (scope, package) = name
				.strip_prefix('@')
				.and_then(|name| name.split_once('/'))
				.ok_or_else(|| refused(dependency, "must be named @scope/name"))?;
			let url = at(&registries.jsr, &[&format!("@jsr/{scope}__{package}")])?;
			let found: NpmPackage =
				serde_json::from_slice(&get(client, url, dependency, MAX_METADATA_BYTES).await?)?;
			let found = found
				.versions
				.get(version)
				.ok_or_else(|| refused(dependency, "is not in its package registry"))?;
			tarball(found, &registries.jsr, dependency)
		}
		other => Err(Error::Invalid(format!(
			"script dependency ecosystem '{other}' has no package registry"
		))),
	}
}

fn tarball(found: &NpmVersion, host: &Url, dependency: &ScriptDependency) -> Result<(String, Url)> {
	let url = file_url(&found.dist.tarball, host, dependency)?;
	let filename = url
		.path_segments()
		.and_then(|mut segments| segments.next_back())
		.filter(|name| name.ends_with(".tgz"))
		.ok_or_else(|| refused(dependency, "is not published as a .tgz file"))?
		.to_owned();
	Ok((filename, url))
}

/// Compare the bytes with every pin the dependency names. One is required.
fn verify(dependency: &ScriptDependency, bytes: &[u8]) -> Result<()> {
	let mut pinned = false;
	if let Some(pin) = &dependency.sha256 {
		let pin = pin.strip_prefix("sha256:").unwrap_or(pin);
		if !format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(pin) {
			return Err(refused(dependency, "does not match its pinned sha256"));
		}
		pinned = true;
	}
	if let Some(integrity) = &dependency.integrity {
		let encode = |digest: &[u8]| base64::engine::general_purpose::STANDARD.encode(digest);
		let (algorithm, expected) = integrity.split_once('-').unwrap_or((integrity, ""));
		let actual = match algorithm {
			"sha256" => encode(&Sha256::digest(bytes)),
			"sha384" => encode(&Sha384::digest(bytes)),
			"sha512" => encode(&Sha512::digest(bytes)),
			_ => {
				return Err(refused(
					dependency,
					"needs a sha256, sha384 or sha512 integrity",
				));
			}
		};
		if actual != expected {
			return Err(refused(dependency, "does not match its pinned integrity"));
		}
		pinned = true;
	}
	if pinned {
		Ok(())
	} else {
		Err(refused(dependency, "must pin a digest"))
	}
}
