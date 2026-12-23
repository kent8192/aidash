use super::archive::{self, Contents};
use super::*;
use axum::{Json, Router, extract::State, routing::get};
use flate2::{Compression, write::GzEncoder};
use rstest::rstest;
use serde_json::json;
use std::io::Write as _;

/// A zip with stored files, as `(name, mode, bytes)`.
fn zip(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
	let (mut out, mut directory) = (Vec::new(), Vec::new());
	for (name, mode, bytes) in files {
		let offset = out.len() as u32;
		let size = (bytes.len() as u32).to_le_bytes();
		let name_len = (name.len() as u16).to_le_bytes();
		out.extend(b"PK\x03\x04");
		out.extend([0; 14]);
		out.extend(size);
		out.extend(size);
		out.extend(name_len);
		out.extend([0; 2]);
		out.extend(name.as_bytes());
		out.extend(*bytes);
		directory.extend(b"PK\x01\x02");
		directory.extend([0; 16]);
		directory.extend(size);
		directory.extend(size);
		directory.extend(name_len);
		directory.extend([0; 8]);
		directory.extend((mode << 16).to_le_bytes());
		directory.extend(offset.to_le_bytes());
		directory.extend(name.as_bytes());
	}
	let start = out.len() as u32;
	let count = (files.len() as u16).to_le_bytes();
	out.extend(&directory);
	out.extend(b"PK\x05\x06");
	out.extend([0; 4]);
	out.extend(count);
	out.extend(count);
	out.extend((directory.len() as u32).to_le_bytes());
	out.extend(start.to_le_bytes());
	out.extend([0; 2]);
	out
}

/// A gzipped tar, as `(name, type, bytes)`.
fn tgz(files: &[(&str, u8, &[u8])]) -> Vec<u8> {
	let mut out = GzEncoder::new(Vec::new(), Compression::fast());
	for (name, kind, bytes) in files {
		let mut header = [0_u8; 512];
		header[..name.len()].copy_from_slice(name.as_bytes());
		header[124..135].copy_from_slice(format!("{:011o}", bytes.len()).as_bytes());
		header[156] = *kind;
		header[257..262].copy_from_slice(b"ustar");
		out.write_all(&header).unwrap();
		out.write_all(bytes).unwrap();
		out.write_all(&vec![0; bytes.len().next_multiple_of(512) - bytes.len()])
			.unwrap();
	}
	out.write_all(&[0; 1024]).unwrap();
	out.finish().unwrap()
}

#[rstest]
fn archives_name_their_files_and_tell_native_code_from_text() {
	let text = Contents {
		entries: vec!["pkg/__init__.py".into(), "pkg/zones".into()],
		native: false,
	};
	let zones: &[u8] = b"MZ is a zone name, and this line is longer than sixty-four bytes in all";
	assert_eq!(
		archive::zip(&zip(&[
			("pkg/__init__.py", 0o100_644, b"x = 1"),
			("pkg/zones", 0o100_644, zones),
		])),
		Ok(text)
	);
	let native = archive::tar_gz(&tgz(&[("package/tool", b'0', b"\x7fELF\x02")])).unwrap();
	assert!(native.native);
	assert_eq!(native.entries, ["package/tool"]);
	let long = archive::tar_gz(&tgz(&[
		("pax", b'x', b"22 path=package/a.mjs\n"),
		("short", b'0', b"export {}"),
	]))
	.unwrap();
	assert_eq!(long.entries, ["package/a.mjs"]);
}

#[rstest]
#[case::zip_parent(archive::zip(&zip(&[("../x.py", 0, b"")])))]
#[case::zip_absolute(archive::zip(&zip(&[("/x.py", 0, b"")])))]
#[case::zip_link(archive::zip(&zip(&[("x.py", 0o120_777, b"/etc/passwd")])))]
#[case::zip_cut(archive::zip(&zip(&[("x.py", 0, b"x")])[..40]))]
#[case::tar_parent(archive::tar_gz(&tgz(&[("a/../../x", b'0', b"")])))]
#[case::tar_link(archive::tar_gz(&tgz(&[("x", b'2', b"")])))]
#[case::tar_device(archive::tar_gz(&tgz(&[("x", b'3', b"")])))]
#[case::tar_plain(archive::tar_gz(b"not an archive"))]
fn unsafe_or_damaged_archives_are_refused(#[case] result: std::result::Result<Contents, String>) {
	assert!(result.is_err(), "{result:?}");
}

fn dependency(ecosystem: &str, name: &str) -> ScriptDependency {
	ScriptDependency {
		ecosystem: ecosystem.into(),
		name: name.into(),
		version: "1.0.0".into(),
		sha256: None,
		integrity: None,
	}
}

#[rstest]
fn bytes_must_match_every_pin() {
	let sha256 = format!("{:x}", Sha256::digest(b"abc"));
	let sha512 = format!(
		"sha512-{}",
		base64::engine::general_purpose::STANDARD.encode(Sha512::digest(b"abc"))
	);
	let pin = |sha256: Option<&str>, integrity: Option<&str>| ScriptDependency {
		sha256: sha256.map(str::to_owned),
		integrity: integrity.map(str::to_owned),
		..dependency("npm", "pad")
	};
	assert!(verify(&pin(Some(&sha256), Some(&sha512)), b"abc").is_ok());
	assert!(verify(&pin(None, Some(&sha512)), b"abc").is_ok());
	assert!(verify(&pin(Some(&sha256), Some(&sha512)), b"abd").is_err());
	assert!(verify(&pin(Some(&sha256), Some("sha512-AAAA")), b"abc").is_err());
	assert!(verify(&pin(None, Some("sha1-AAAA")), b"abc").is_err());
	assert!(verify(&pin(None, None), b"abc").is_err());
}

#[derive(Clone)]
struct Served {
	base: String,
	wheel: Vec<u8>,
	tarball: Vec<u8>,
}

async fn serve(wheel: Vec<u8>, tarball: Vec<u8>) -> Registries {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}", listener.local_addr().unwrap());
	let served = Served {
		base: base.clone(),
		wheel,
		tarball,
	};
	let app = Router::new()
		.route(
			"/pypi/{name}/{version}/json",
			get(|State(served): State<Served>| async move {
				let sha256 = format!("{:x}", Sha256::digest(&served.wheel));
				Json(json!({"info": {}, "urls": [
					{"filename": "pad-1.0.0.tar.gz", "packagetype": "sdist",
						"url": format!("{}/sdist", served.base), "digests": {"sha256": "a".repeat(64)}},
					{"filename": "pad-1.0.0-py3-none-any.whl", "packagetype": "bdist_wheel",
						"url": format!("{}/wheel", served.base), "digests": {"sha256": sha256}},
				]}))
			}),
		)
		.route(
			"/wheel",
			get(|State(served): State<Served>| async move { served.wheel }),
		)
		.route(
			"/{package}",
			get(|State(served): State<Served>| async move {
				Json(json!({"versions": {"1.0.0": {"dist": {
					"tarball": format!("{}/files/pad.tgz", served.base)}}}}))
			}),
		)
		.route(
			"/{package}/{version}",
			get(|State(served): State<Served>| async move {
				Json(json!({"dist": {"tarball": format!("{}/files/pad.tgz", served.base)}}))
			}),
		)
		.route(
			"/files/pad.tgz",
			get(|State(served): State<Served>| async move { served.tarball }),
		)
		.with_state(served);
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let base = Url::parse(&base).unwrap();
	Registries {
		pypi: base.clone(),
		pypi_files: base.clone(),
		npm: base.clone(),
		jsr: base,
	}
}

#[rstest]
#[tokio::test]
async fn each_registry_serves_its_pinned_file() {
	let wheel = zip(&[("pad/__init__.py", 0o100_644, b"x = 1")]);
	let tarball = tgz(&[("package/index.js", b'0', b"export {}")]);
	let registries = serve(wheel.clone(), tarball.clone()).await;
	let client = Client::new();
	let pinned = |ecosystem, name, bytes: &[u8]| ScriptDependency {
		sha256: Some(format!("{:x}", Sha256::digest(bytes))),
		..dependency(ecosystem, name)
	};

	let found = fetch(&client, &registries, &pinned("pypi", "pad", &wheel), 4096)
		.await
		.unwrap();
	assert_eq!(found.filename, "pad-1.0.0-py3-none-any.whl");
	assert_eq!(found.bytes, wheel);
	assert_eq!(found.entries, ["pad/__init__.py"]);
	for (ecosystem, name) in [("npm", "@scope/pad"), ("jsr", "@scope/pad")] {
		let found = fetch(
			&client,
			&registries,
			&pinned(ecosystem, name, &tarball),
			4096,
		)
		.await
		.unwrap();
		assert_eq!(found.entries, ["package/index.js"], "{ecosystem}");
	}

	// A source distribution, an unknown pin, a changed file and a large one.
	let source = ScriptDependency {
		sha256: Some("a".repeat(64)),
		..dependency("pypi", "pad")
	};
	assert!(fetch(&client, &registries, &source, 4096).await.is_err());
	let unknown = pinned("pypi", "pad", b"other");
	assert!(fetch(&client, &registries, &unknown, 4096).await.is_err());
	let changed = pinned("npm", "pad", b"other");
	assert!(fetch(&client, &registries, &changed, 4096).await.is_err());
	let large = pinned("npm", "pad", &tarball);
	assert!(fetch(&client, &registries, &large, 16).await.is_err());
	let elsewhere = Registries {
		pypi_files: Url::parse("https://files.pythonhosted.org/").unwrap(),
		..registries
	};
	let moved = pinned("pypi", "pad", &wheel);
	assert!(fetch(&client, &elsewhere, &moved, 4096).await.is_err());
}
