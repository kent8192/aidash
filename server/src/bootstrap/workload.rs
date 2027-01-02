//! The HTTPS issuer owns no database connection. Provisioning binds the authenticated
//! ServiceAccount or Compose start key to the only identity it may request.

mod certificates;
mod listener;

use crate::{Error, Result, config::settings::ProjectSettings};
use aidash_domain::workload::{Workload, WorkloadIdentity};
use aidash_integrations::kubernetes::{Kubernetes, Settings};
use certificates::{Authority, invalid};
use chrono::Utc;
use rcgen::KeyPair;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde::Deserialize;
use std::{
	collections::BTreeMap,
	net::SocketAddr,
	path::{Path, PathBuf},
	sync::Arc,
};
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_rustls::{TlsAcceptor, rustls};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
	listen: SocketAddr,
	root_certificate: PathBuf,
	root_key: RootKey,
	#[serde(default)]
	infrastructure_dns: BTreeMap<String, String>,
	material: PathBuf,
	authentication: Authentication,
}
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RootKey {
	File(PathBuf),
	Kms(String),
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Authentication {
	Kubernetes {
		accounts: BTreeMap<String, WorkloadIdentity>,
	},
	Compose {
		keys: Vec<StartKey>,
	},
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartKey {
	file: PathBuf,
	identity: WorkloadIdentity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
	identity: WorkloadIdentity,
	csr: String,
}

struct Issuer {
	source: Option<PathBuf>,
	config: Descriptor,
	kube: Kubernetes,
	authority: Mutex<Authority>,
}

impl Issuer {
	async fn load(config: Descriptor, project: &ProjectSettings) -> Result<Self> {
		let settings = &project.kubernetes;
		let kube = Kubernetes::new(Settings {
			endpoint: settings.endpoint.clone(),
			namespace: settings.namespace.clone(),
			release: settings.release.clone(),
			ca_file: settings.ca_file.clone(),
			token_file: settings.token_file.clone(),
		});
		let authority = Self::renew(&config).await?;
		Ok(Self {
			source: Some(PathBuf::from(&project.workload.issuer_file)),
			config,
			kube,
			authority: Mutex::new(authority),
		})
	}

	async fn renew(config: &Descriptor) -> Result<Authority> {
		let config = config.clone();
		let runtime = tokio::runtime::Handle::current();
		tokio::task::spawn_blocking(move || Authority::load(&config, runtime, Utc::now()))
			.await
			.map_err(invalid)?
	}

	async fn current_authority(&self) -> Result<tokio::sync::MutexGuard<'_, Authority>> {
		let mut ca = self.authority.lock().await;
		let mut config = self.config.clone();
		if let Some(path) = &self.source {
			let settings: Descriptor =
				serde_json::from_slice(&tokio::fs::read(path).await?).map_err(invalid)?;
			config.root_key = settings.root_key;
		}
		let trust = tokio::fs::read(&config.root_certificate).await?;
		if ca.trust != trust
			|| ca.key_reference != config.root_key
			|| Utc::now() >= ca.schedule.renew_at
		{
			*ca = Self::renew(&config).await?;
		}
		Ok(ca)
	}

	async fn trust_changed(&self) -> bool {
		let published = tokio::fs::read(self.config.material.join("ca.pem")).await;
		let provisioned = tokio::fs::read(&self.config.root_certificate).await;
		!matches!((published, provisioned), (Ok(a), Ok(b)) if a == b)
	}

	async fn enrol(&self, token: &str, request: Request) -> Result<String> {
		let binding = match &self.config.authentication {
			Authentication::Kubernetes { accounts } => {
				let account = self.kube.authenticate_workload(token).await?;
				accounts.get(&account).ok_or(Error::Unauthorized)?
			}
			Authentication::Compose { keys } => {
				use sha2::{Digest, Sha256};
				if token.len() != 64 {
					return Err(Error::Unauthorized);
				}
				let digest = Sha256::digest(token.as_bytes());
				let mut bound = None;
				for key in keys {
					// A stopped Compose service may not have created its start key yet.
					let path = key.file.clone();
					let secret = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
						use std::io::Read;
						use std::os::unix::fs::OpenOptionsExt;
						let mut options = std::fs::OpenOptions::new();
						let file = match options
							.read(true)
							.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
							.open(path)
						{
							Ok(file) => file,
							Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
								return Ok(None);
							}
							Err(err) => return Err(err.into()),
						};
						if !file.metadata()?.is_file() {
							return Err(Error::Unauthorized);
						}
						let mut data = String::new();
						file.take(65).read_to_string(&mut data)?;
						Ok(Some(data))
					})
					.await
					.map_err(invalid)??;
					let Some(secret) = secret else { continue };
					if secret.trim().len() == 64
						&& Sha256::digest(secret.trim().as_bytes()) == digest
					{
						if bound.is_some() {
							return Err(invalid("duplicate Compose start key"));
						}
						bound = Some(&key.identity);
					}
				}
				bound.ok_or(Error::Unauthorized)?
			}
		};
		if binding != &request.identity {
			tracing::warn!(bound = %binding.dns_name(), requested = %request.identity.dns_name(), "refused Workload enrolment");
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let ca = self.current_authority().await?;
		let now = Utc::now();
		ca.sign_request(binding, &request.csr, now)
	}

	async fn self_issue(&self, workload: Workload, key: &KeyPair) -> Result<Leaf> {
		let identity = WorkloadIdentity::new(workload, None).map_err(invalid)?;
		let ca = self.current_authority().await?;
		let now = Utc::now();
		let schedule = workload
			.validity()
			.chain(now, ca.schedule.expires_at)
			.map_err(invalid)?;
		Ok(Leaf {
			chain: ca.sign(&identity, key, now)?,
			trust: ca.trust.clone(),
			schedule,
		})
	}
}

struct Leaf {
	chain: String,
	trust: Vec<u8>,
	schedule: aidash_domain::workload::CertificateSchedule,
}

impl Leaf {
	fn publish(&self, material: &Path) -> Result<()> {
		publish(material, "ca.pem", &self.trust)?;
		publish(material, "tls.crt", self.chain.as_bytes())?;
		publish(
			material,
			"expires_at",
			self.schedule.expires_at.timestamp().to_string().as_bytes(),
		)
	}
}

async fn descriptor(settings: &ProjectSettings) -> Result<Option<Descriptor>> {
	let path = &settings.workload.issuer_file;
	if path.is_empty() {
		return Ok(None);
	}
	let bytes = tokio::fs::read(path).await?;
	serde_json::from_slice(&bytes).map(Some).map_err(invalid)
}

fn publish(path: &Path, name: &str, bytes: &[u8]) -> Result<()> {
	use std::io::Write;
	std::fs::create_dir_all(path)?;
	let mut file = tempfile::NamedTempFile::new_in(path)?;
	file.write_all(bytes)?;
	file.persist(path.join(name)).map_err(|err| err.error)?;
	Ok(())
}

pub(crate) struct Server(JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}

pub(crate) async fn start(settings: &ProjectSettings) -> Result<Option<Server>> {
	let Some(config) = descriptor(settings).await? else {
		if settings.workload.database_auth_mode
			!= aidash_domain::workload::DatabaseAuthMode::WorkloadCertificate
		{
			return Ok(None);
		}
		return Err(invalid("server requires workload.issuer_file"));
	};
	let issuer = Arc::new(Issuer::load(config, settings).await?);
	let socket = tokio::net::TcpListener::bind(issuer.config.listen).await?;
	let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(invalid)?;
	let leaf = issuer.self_issue(Workload::Server, &key).await?;
	publish(
		&issuer.config.material,
		"tls.key",
		key.serialize_pem().as_bytes(),
	)?;
	leaf.publish(&issuer.config.material)?;
	let acceptor = tls(&leaf.chain, &key)?;
	Ok(Some(Server(tokio::spawn(listener::serve(
		socket,
		issuer,
		key,
		acceptor,
		leaf.schedule.renew_at,
	)))))
}

fn tls(cert: &str, key: &KeyPair) -> Result<TlsAcceptor> {
	let chain = CertificateDer::pem_slice_iter(cert.as_bytes())
		.collect::<std::result::Result<Vec<_>, _>>()
		.map_err(invalid)?;
	let key = PrivateKeyDer::try_from(key.serialize_der()).map_err(invalid)?;
	let config = rustls::ServerConfig::builder_with_provider(Arc::new(
		rustls::crypto::ring::default_provider(),
	))
	.with_safe_default_protocol_versions()
	.map_err(invalid)?
	.with_no_client_auth()
	.with_single_cert(chain, key)
	.map_err(invalid)?;
	Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(crate) async fn prepare_migration(settings: &ProjectSettings) -> Result<Option<Server>> {
	let Some(config) = descriptor(settings).await? else {
		if settings.workload.database_auth_mode
			!= aidash_domain::workload::DatabaseAuthMode::WorkloadCertificate
		{
			return Ok(None);
		}
		return Err(invalid("migration requires workload.issuer_file"));
	};
	let issuer = Issuer::load(config, settings).await?;
	let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(invalid)?;
	let leaf = issuer.self_issue(Workload::Migration, &key).await?;
	publish(
		&issuer.config.material,
		"tls.key",
		key.serialize_pem().as_bytes(),
	)?;
	leaf.publish(&issuer.config.material)?;
	let mut renew = leaf.schedule.renew_at;
	Ok(Some(Server(tokio::spawn(async move {
		loop {
			tokio::time::sleep(
				(renew - Utc::now())
					.to_std()
					.unwrap_or_default()
					.min(std::time::Duration::from_secs(5)),
			)
			.await;
			if Utc::now() < renew && !issuer.trust_changed().await {
				continue;
			}
			match issuer
				.self_issue(Workload::Migration, &key)
				.await
				.and_then(|leaf| {
					leaf.publish(&issuer.config.material)?;
					Ok(leaf.schedule.renew_at)
				}) {
				Ok(next) => renew = next,
				Err(error) => {
					tracing::warn!(%error, "failed to renew migration certificate");
					tokio::time::sleep(std::time::Duration::from_secs(30)).await;
					renew = Utc::now();
				}
			}
		}
	}))))
}

/// Wait until PostgreSQL has every migration of this release, and refuse the database of
/// another installation. Without an issuer nothing depends on this process, so it ends instead.
pub(crate) async fn wait_for_database(url: &str, issuer: &Option<Server>) -> Result<()> {
	let roots = super::roots();
	// PostgreSQL starts only after this issuer has given it a certificate.
	while issuer.is_some() && !crate::database::workload::reachable(url).await? {
		tracing::warn!("Workload issuer is serving while PostgreSQL starts");
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
	crate::database::verify_clean_or_compatible_database(url).await?;
	if issuer.is_none() {
		return super::migrations::ledger_status(url, &roots)
			.await?
			.require_current();
	}
	wait_for_ledger(|| super::migrations::ledger_status(url, &roots)).await
}
async fn wait_for_ledger<F: Future<Output = Result<super::migrations::LedgerStatus>>>(
	mut inspect: impl FnMut() -> F,
) -> Result<()> {
	loop {
		match inspect().await?.require_current() {
			Ok(()) => return Ok(()),
			Err(reason) => {
				tracing::warn!(%reason, "Workload issuer is serving before application readiness")
			}
		}
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
}

#[cfg(test)]
mod start_tests;

#[cfg(test)]
mod tests {
	use super::*;
	use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, IsCa};

	#[tokio::test]
	async fn server_leaves_issuer_phase_once_the_ledger_matches() {
		use super::super::migrations::LedgerStatus;
		let mut reports = [
			LedgerStatus::DatabaseUnavailable,
			LedgerStatus::Pending(1),
			LedgerStatus::Current,
		]
		.into_iter();
		wait_for_ledger(|| std::future::ready(Ok(reports.next().unwrap())))
			.await
			.unwrap();
		assert!(reports.next().is_none());
	}

	/// PostgreSQL gets its certificate from the server's issuer. A server that ended
	/// before PostgreSQL answers would keep both of them down.
	#[tokio::test]
	async fn only_a_server_with_an_issuer_waits_for_postgresql_to_start() {
		let closed = std::net::TcpListener::bind("127.0.0.1:0")
			.unwrap()
			.local_addr()
			.unwrap();
		let database = aidash_test_infra::postgres::shared_fast_postgres_url().await;
		let mut url = reqwest::Url::parse(&database).unwrap();
		url.set_port(Some(closed.port())).unwrap();
		let issuer = Some(Server(tokio::spawn(std::future::pending())));
		let second = std::time::Duration::from_secs(1);
		assert!(
			tokio::time::timeout(second, wait_for_database(url.as_str(), &issuer))
				.await
				.is_err()
		);
		assert!(wait_for_database(url.as_str(), &None).await.is_err());
	}

	#[tokio::test]
	async fn only_the_bound_cell_and_workload_can_enrol_before_database_startup() {
		let root = tempfile::tempdir().unwrap();
		let path = root.path();
		let anchor = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut ca = CertificateParams::default();
		ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
		let cert = ca.self_signed(&anchor).unwrap();
		std::fs::write(path.join("root.pem"), cert.pem()).unwrap();
		std::fs::write(path.join("root.key"), anchor.serialize_pem()).unwrap();
		let token = "12".repeat(32);
		std::fs::write(path.join("worker"), &token).unwrap();
		let worker = WorkloadIdentity::new(Workload::Worker, Some("cell-b".into())).unwrap();
		let config = Descriptor {
			listen: "127.0.0.1:0".parse().unwrap(),
			material: path.into(),
			root_certificate: path.join("root.pem"),
			root_key: RootKey::File(path.join("root.key")),
			infrastructure_dns: BTreeMap::new(),
			authentication: Authentication::Compose {
				keys: vec![StartKey {
					file: path.join("worker"),
					identity: worker.clone(),
				}],
			},
		};
		let mut csr = CertificateParams::default();
		csr.distinguished_name = DistinguishedName::new();
		let request = csr
			.serialize_request(&KeyPair::generate().unwrap())
			.unwrap()
			.pem()
			.unwrap();
		// The same client key, CSR, binding and trust root survive the handover.
		let mut last_issuer = None;
		for _replica in 0..2 {
			let authority = Issuer::renew(&config).await.unwrap();
			let kube = Kubernetes::new(Settings {
				endpoint: String::new(),
				namespace: String::new(),
				release: String::new(),
				ca_file: String::new(),
				token_file: String::new(),
			});
			let issuer = Arc::new(Issuer {
				source: None,
				config: config.clone(),
				authority: Mutex::new(authority),
				kube,
			});
			let key = KeyPair::generate().unwrap();
			let server = issuer.self_issue(Workload::Server, &key).await.unwrap();
			server.publish(&issuer.config.material).unwrap();
			let tls = tls(&server.chain, &key).unwrap();
			let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let address = socket.local_addr().unwrap();
			let _task = Server(tokio::spawn(listener::serve(
				socket,
				issuer,
				key,
				tls,
				server.schedule.renew_at,
			)));
			let host = "server.workload.aidash.internal";
			let client = reqwest::Client::builder()
				.no_proxy()
				.resolve(host, address)
				.tls_certs_only([reqwest::Certificate::from_pem(cert.pem().as_bytes()).unwrap()])
				.build()
				.unwrap();
			for (who, status) in [
				(worker.clone(), 200),
				(
					WorkloadIdentity::new(Workload::Worker, Some("cell-a".into())).unwrap(),
					403,
				),
				(WorkloadIdentity::new(Workload::Server, None).unwrap(), 403),
			] {
				let response = client
					.post(format!("https://{host}:{}/v1/enrol", address.port()))
					.bearer_auth(&token)
					.json(&serde_json::json!({"identity":who,"csr":request}))
					.send()
					.await
					.unwrap();
				assert_eq!(response.status().as_u16(), status);
				if status == 200 {
					let chain = response.text().await.unwrap();
					let certs = CertificateDer::pem_slice_iter(chain.as_bytes())
						.collect::<std::result::Result<Vec<_>, _>>()
						.unwrap();
					assert_eq!(certs.len(), 2);
					if let Some(previous) = last_issuer.replace(certs[1].clone()) {
						assert_ne!(previous, certs[1]);
					}
				}
			}
		}
	}
}
