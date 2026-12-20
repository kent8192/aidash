//! Only the root signs the in-memory issuing key. Only that key signs a leaf.
use super::{Descriptor, RootKey};
use crate::{Error, Result};
use aidash_domain::workload::{CertificateSchedule, CertificateValidity, WorkloadIdentity};
use chrono::{DateTime, Utc};
use rcgen::{
	BasicConstraints, CertificateParams, CertificateSigningRequestParams, CertifiedIssuer,
	DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
	PKCS_ECDSA_P256_SHA256, PublicKeyData, SignatureAlgorithm, SigningKey, SubjectPublicKeyInfo,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use x509_parser::prelude::{FromDer, X509Certificate};

pub(super) struct Authority {
	signer: CertifiedIssuer<'static, KeyPair>,
	pub schedule: CertificateSchedule,
	pub trust: Vec<u8>,
	pub key_reference: RootKey,
	service_names: std::collections::BTreeMap<String, String>,
}

struct RemoteRoot {
	public: SubjectPublicKeyInfo,
	version: String,
	runtime: tokio::runtime::Handle,
}
impl PublicKeyData for RemoteRoot {
	fn der_bytes(&self) -> &[u8] {
		self.public.der_bytes()
	}
	fn algorithm(&self) -> &'static SignatureAlgorithm {
		self.public.algorithm()
	}
}
impl SigningKey for RemoteRoot {
	fn sign(&self, message: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
		let digest = Sha256::digest(message).into();
		self.runtime
			.block_on(
				crate::bootstrap::build::current()
					.extension
					.sign_workload_digest(&self.version, &digest),
			)
			.map_err(|_| rcgen::Error::RemoteKeyError)
	}
}

pub(super) fn invalid(error: impl std::fmt::Display) -> Error {
	Error::Invalid(format!("Workload certificate: {error}"))
}

fn params(
	dns: Vec<String>,
	now: DateTime<Utc>,
	schedule: CertificateSchedule,
) -> Result<CertificateParams> {
	let mut params = CertificateParams::new(dns).map_err(invalid)?;
	params.distinguished_name = DistinguishedName::new();
	params.not_before = OffsetDateTime::from_unix_timestamp(now.timestamp()).map_err(invalid)?;
	params.not_after =
		OffsetDateTime::from_unix_timestamp(schedule.expires_at.timestamp()).map_err(invalid)?;
	Ok(params)
}

impl Authority {
	/// Called on the blocking pool. The configured certificate is the public half of the root.
	pub fn load(
		config: &Descriptor,
		runtime: tokio::runtime::Handle,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let pem = std::fs::read_to_string(&config.root_certificate)?;
		let (_, anchor) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).map_err(invalid)?;
		let root = anchor.parse_x509().map_err(invalid)?;
		if !root.is_ca() || !root.validity().is_valid() {
			return Err(invalid("root is not a current CA"));
		}
		let expires = DateTime::from_timestamp(root.validity().not_after.timestamp(), 0)
			.ok_or_else(|| invalid("root expiry"))?;
		let schedule = CertificateValidity::CELL
			.chain(now, expires)
			.map_err(invalid)?;
		let public = SubjectPublicKeyInfo::from_der(root.public_key().raw).map_err(invalid)?;
		if public.algorithm() != &PKCS_ECDSA_P256_SHA256 {
			return Err(invalid("root requires P-256"));
		}
		let key: Box<dyn SigningKey> = match &config.root_key {
			RootKey::File(path) => {
				Box::new(KeyPair::from_pem(&std::fs::read_to_string(path)?).map_err(invalid)?)
			}
			RootKey::Kms(version) => Box::new(RemoteRoot {
				public,
				version: version.clone(),
				runtime,
			}),
		};
		if key.algorithm() != &PKCS_ECDSA_P256_SHA256 {
			return Err(invalid("root key requires P-256"));
		}
		let anchor_der =
			tokio_rustls::rustls::pki_types::CertificateDer::from(anchor.contents.as_slice());
		let issuer = Issuer::from_ca_cert_der(&anchor_der, &*key).map_err(invalid)?;
		let mut ca = params(vec![], now, schedule)?;
		ca.distinguished_name.push(
			DnType::CommonName,
			format!("aidash-issuer-{}", uuid::Uuid::new_v4()),
		);
		ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
		ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
		let signer = CertifiedIssuer::signed_by(
			ca,
			KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(invalid)?,
			&issuer,
		)
		.map_err(invalid)?;
		// Detect a mismatched file key or KMS version before serving any enrolment.
		X509Certificate::from_der(signer.der())
			.map_err(invalid)?
			.1
			.verify_signature(Some(root.public_key()))
			.map_err(invalid)?;
		Ok(Self {
			signer,
			schedule,
			trust: pem.into_bytes(),
			key_reference: config.root_key.clone(),
			service_names: config.infrastructure_dns.clone(),
		})
	}

	pub fn sign(
		&self,
		identity: &WorkloadIdentity,
		key: &impl PublicKeyData,
		now: DateTime<Utc>,
	) -> Result<String> {
		if key.algorithm() != &PKCS_ECDSA_P256_SHA256 {
			return Err(invalid("leaf key requires P-256"));
		}
		let schedule = identity
			.workload()
			.validity()
			.chain(now, self.schedule.expires_at)
			.map_err(invalid)?;
		let name = identity.dns_name();
		let mut names = vec![name.clone()];
		if matches!(
			identity.workload(),
			aidash_domain::workload::Workload::Postgres | aidash_domain::workload::Workload::Nats
		) && let Some(service) = self.service_names.get(&name)
		{
			if service.ends_with(".workload.aidash.internal") || service.contains('*') {
				return Err(invalid("invalid infrastructure Service alias"));
			}
			names.push(service.clone());
		}
		let mut leaf = params(names, now, schedule)?;
		if let Some(cell) = identity.cell() {
			leaf.distinguished_name
				.push(DnType::OrganizationalUnitName, cell);
		}
		leaf.distinguished_name
			.push(DnType::CommonName, identity.workload().name());
		leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
		leaf.extended_key_usages = vec![
			ExtendedKeyUsagePurpose::ClientAuth,
			ExtendedKeyUsagePurpose::ServerAuth,
		];
		Ok(leaf.signed_by(key, &self.signer).map_err(invalid)?.pem() + &self.signer.pem())
	}

	pub fn sign_request(
		&self,
		identity: &WorkloadIdentity,
		csr: &str,
		now: DateTime<Utc>,
	) -> Result<String> {
		let request = CertificateSigningRequestParams::from_pem(csr).map_err(invalid)?;
		// Clients submit a signed public key with an empty name. All names come from provisioning.
		if request.params.distinguished_name.iter().next().is_some()
			|| !request.params.subject_alt_names.is_empty()
		{
			tracing::warn!(
				workload = identity.workload().name(),
				"refused names in a Workload CSR"
			);
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		self.sign(identity, &request.public_key, now)
	}
}
