use super::*;
use aidash_application::federation::key::Signing;
use aidash_capability::TokenSigner;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey, pkcs8::DecodePublicKey};
use rstest::rstest;

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
	use std::os::unix::fs::PermissionsExt;
	std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
	use std::os::unix::fs::PermissionsExt;
	std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn refused(path: &Path) -> String {
	FileDeploymentKey::load(path).unwrap_err().to_string()
}

/// A PKCS#8 key whose algorithm OID ends in `oid_arc`: 0x70 is Ed25519, 0x6e is
/// X25519, which has the same structure.
fn pem_with_algorithm(oid_arc: u8) -> String {
	let mut der = SigningKey::from_bytes(&[3; 32])
		.to_pkcs8_der()
		.unwrap()
		.as_bytes()
		.to_vec();
	let oid = der
		.windows(5)
		.position(|window| window == [0x06, 0x03, 0x2b, 0x65, 0x70])
		.unwrap();
	der[oid + 4] = oid_arc;
	let body = STANDARD.encode(der);
	let lines = body
		.as_bytes()
		.chunks(64)
		.map(|line| std::str::from_utf8(line).unwrap())
		.collect::<Vec<_>>()
		.join("\n");
	format!("-----BEGIN PRIVATE KEY-----\n{lines}\n-----END PRIVATE KEY-----\n")
}

#[test]
fn a_generated_key_loads_with_the_same_identity_and_is_private_to_its_owner() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("keys").join("deployment-key.pem");
	let generated = FileDeploymentKey::generate(&path, false).unwrap();
	let loaded = FileDeploymentKey::load(&path).unwrap();
	assert_eq!(loaded.key_id(), generated.key_id());
	assert_eq!(loaded.public_key_pem(), generated.public_key_pem());
	assert_eq!(loaded.key_id().as_str().len(), DeploymentKeyId::LEN);
	assert!(
		loaded
			.public_key_pem()
			.starts_with("-----BEGIN PUBLIC KEY-----")
	);
	#[cfg(unix)]
	assert_eq!(mode(&path), 0o600);
}

#[test]
fn generate_keeps_an_existing_key_unless_it_is_told_to_replace_it() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("deployment-key.pem");
	let first = FileDeploymentKey::generate(&path, false).unwrap();
	let refusal = FileDeploymentKey::generate(&path, false).unwrap_err();
	assert!(matches!(refusal, Error::Conflict(_)), "{refusal}");
	assert_eq!(
		FileDeploymentKey::load(&path).unwrap().key_id(),
		first.key_id()
	);
	let second = FileDeploymentKey::generate(&path, true).unwrap();
	assert_ne!(second.key_id(), first.key_id());
	assert_eq!(
		FileDeploymentKey::load(&path).unwrap().key_id(),
		second.key_id()
	);
	assert!(!dir.path().join("deployment-key.pem.new").exists());
	#[cfg(unix)]
	assert_eq!(mode(&path), 0o600);
}

#[cfg(unix)]
#[rstest]
#[case::group_readable(0o640)]
#[case::world_readable(0o644)]
#[case::group_writable(0o620)]
#[case::world_executable(0o601)]
fn a_key_that_others_can_reach_is_refused_without_echoing_it(#[case] bits: u32) {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("deployment-key.pem");
	let key = SigningKey::from_bytes(&[5; 32]);
	let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
	std::fs::write(&path, pem.as_bytes()).unwrap();
	set_mode(&path, bits);
	let message = refused(&path);
	assert!(
		message.contains("readable by its group or others"),
		"{message}"
	);
	assert!(!message.contains("PRIVATE KEY"), "{message}");
	set_mode(&path, 0o600);
	FileDeploymentKey::load(&path).unwrap();
	set_mode(&path, 0o400);
	FileDeploymentKey::load(&path).unwrap();
}
