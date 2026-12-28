//! Disposable root, issuing CA and role-specific files for one fixture.
use rcgen::{
	BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
	KeyUsagePurpose,
};
use std::{fs, path::Path};
use tempfile::TempDir;

/// Provision a fresh temporary directory containing the 15-role test PKI.
pub fn provision() -> TempDir {
	let directory = tempfile::tempdir().unwrap();
	provision_in(directory.path());
	directory
}

/// Write the 15-role test PKI into an existing empty directory.
pub fn provision_in(directory: &Path) {
	let mut ca = CertificateParams::default();
	ca.distinguished_name = DistinguishedName::new();
	ca.distinguished_name
		.push(DnType::CommonName, "fixture-root");
	ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
	ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
	let key = KeyPair::generate().unwrap();
	fs::write(directory.join("root.key"), key.serialize_pem()).unwrap();
	let root = CertifiedIssuer::self_signed(ca, key).unwrap();
	let mut issuing = CertificateParams::default();
	issuing.distinguished_name = DistinguishedName::new();
	issuing
		.distinguished_name
		.push(DnType::CommonName, "fixture-issuer");
	issuing.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
	issuing.key_usages = vec![KeyUsagePurpose::KeyCertSign];
	let issuer = CertifiedIssuer::signed_by(issuing, KeyPair::generate().unwrap(), &root).unwrap();
	for (role, cell) in [
		("postgres", Some("default")),
		("nats", Some("default")),
		("server", None),
		("migration", None),
		("worker", Some("default")),
		("worker", Some("cell-b")),
		("activity", Some("default")),
		("memory-recovery", Some("default")),
		("egress-gateway", Some("default")),
		("preview-gateway", Some("default")),
		("runner", Some("default")),
		("fixture-admin", None),
		("scoped_fixture", None),
		("schema_probe", None),
		("member_probe", None),
		("grant_probe", None),
	] {
		let dns = match cell {
			Some(cell) => format!("{role}.{cell}.workload.aidash.internal"),
			None => format!("{role}.workload.aidash.internal"),
		};
		let mut names = vec![dns];
		if matches!(role, "postgres" | "nats") {
			names.extend(["127.0.0.1".into(), "localhost".into()]);
		}
		let mut leaf = CertificateParams::new(names).unwrap();
		leaf.distinguished_name = DistinguishedName::new();
		if let Some(cell) = cell {
			leaf.distinguished_name
				.push(DnType::OrganizationalUnitName, cell);
		}
		leaf.distinguished_name.push(DnType::CommonName, role);
		let key = KeyPair::generate().unwrap();
		let cert = leaf.signed_by(&key, &issuer).unwrap();
		let path = match cell {
			Some(cell) if cell != "default" => directory.join(format!("{role}-{cell}")),
			_ => directory.join(role),
		};
		fs::create_dir(&path).unwrap();
		fs::write(path.join("ca.pem"), root.pem()).unwrap();
		fs::write(path.join("tls.key"), key.serialize_pem()).unwrap();
		fs::write(path.join("tls.crt"), cert.pem() + &issuer.pem()).unwrap();
	}
}

pub fn database_url(mut url: reqwest::Url, directory: &Path, login: &str) -> String {
	let role = match login {
		"aidash" => "fixture-admin",
		"aidash_server" => "server",
		"aidash_owner" => "migration",
		"aidash_worker" => "worker",
		"aidash_egress" => "egress-gateway",
		"aidash_preview" => "preview-gateway",
		"aidash_runner" => "runner",
		"aidash_memory_recovery" => "memory-recovery",
		"aidash_observer" => "activity",
		other => other,
	};
	url.set_username(login).unwrap();
	url.set_password(None).unwrap();
	let query = url
		.query_pairs()
		.filter(|(k, _)| !matches!(k.as_ref(), "sslmode" | "sslcert" | "sslkey" | "sslrootcert"))
		.map(|(k, v)| (k.into_owned(), v.into_owned()))
		.collect::<Vec<_>>();
	url.set_query(None);
	url.query_pairs_mut()
		.extend_pairs(query)
		.append_pair("sslmode", "verify-full");
	for (param, file) in [
		("sslrootcert", "ca.pem"),
		("sslcert", "tls.crt"),
		("sslkey", "tls.key"),
	] {
		url.query_pairs_mut()
			.append_pair(param, &directory.join(role).join(file).to_string_lossy());
	}
	url.to_string()
}
