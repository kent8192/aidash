use super::*;
use crate::database::{run_owner, run_root};
use async_trait::async_trait;
use rstest::rstest;

struct Source(ScriptPackage);

#[async_trait]
impl ScriptPackages for Source {
	async fn fetch(
		&self,
		_: &ScriptDependency,
		_: usize,
	) -> aidash_application::Result<ScriptPackage> {
		Ok(self.0.clone())
	}
}

async fn fetch(source: &Source, locks: Vec<ValidatedDependencyLock>) -> Result<Vec<Bundle>> {
	run_owner(run_root(async |outside| {
		fetch_bundles(outside, source, locks).await
	}))
	.await
}

fn package(filename: &str, entries: &[&str], native: bool) -> ScriptPackage {
	ScriptPackage {
		filename: filename.into(),
		bytes: b"archive".to_vec(),
		entries: entries.iter().map(|entry| (*entry).to_owned()).collect(),
		native,
	}
}

fn dependency(ecosystem: &str, name: &str) -> ScriptDependency {
	ScriptDependency {
		ecosystem: ecosystem.into(),
		name: name.into(),
		version: "1.0.0".into(),
		sha256: Some("a".repeat(64)),
		integrity: None,
	}
}

#[rstest]
#[tokio::test]
async fn a_bundle_holds_every_package_the_image_lacks() {
	let deps = [dependency("pypi", "Pad"), dependency("pypi", "numpy")];
	let locks = validate_dependencies(ScriptLanguage::Python, &deps).unwrap();
	let source = Source(package("pad-1.0.0-py3-none-any.whl", &["pad.py"], false));
	let bundles = fetch(&source, locks.clone()).await.unwrap();
	assert_eq!(bundles.len(), 1);
	assert_eq!(bundles[0].artifacts.len(), 1);
	assert_eq!(bundles[0].artifacts[0].name, "Pad");
	assert_eq!(
		open_bundle(&locks[0], &bundles[0].digest, &bundles[0].bytes).unwrap(),
		bundles[0].artifacts
	);

	// Other bytes, and a bundle that lost a package.
	assert!(open_bundle(&locks[0], &bundles[0].digest, b"[]").is_err());
	let empty = aidash_domain::digest::raw_hex_sha256(b"[]");
	assert!(open_bundle(&locks[0], &empty, b"[]").is_err());
}

#[rstest]
#[case::platform("pypi", package("pad-1.0.0-cp313-cp313-linux_x86_64.whl", &["pad.py"], false))]
#[case::source("pypi", package("pad-1.0.0.tar.gz", &["pad.py"], false))]
#[case::extension("pypi", package("pad-1.0.0-py3-none-any.whl", &["pad.so"], false))]
#[case::magic("npm", package("pad.tgz", &["package/tool"], true))]
#[case::addon("npm", package("pad.tgz", &["package/binding.gyp"], false))]
#[case::empty("npm", package("pad.tgz", &[], false))]
#[tokio::test]
async fn native_or_empty_packages_refuse_the_version(
	#[case] ecosystem: &str,
	#[case] found: ScriptPackage,
) {
	let language = if ecosystem == "pypi" {
		ScriptLanguage::Python
	} else {
		ScriptLanguage::TypeScript
	};
	let locks = validate_dependencies(language, &[dependency(ecosystem, "pad")]).unwrap();
	assert!(fetch(&Source(found), locks).await.is_err());
}

#[rstest]
fn undeclared_registries_and_missing_pins_are_refused() {
	let refused = |language, dep: ScriptDependency| {
		assert!(validate_dependencies(language, &[dep]).is_err());
	};
	refused(ScriptLanguage::TypeScript, dependency("deno", "pad"));
	refused(ScriptLanguage::Python, dependency("npm", "pad"));
	refused(ScriptLanguage::Shell, dependency("pypi", "pad"));
	let unpinned = ScriptDependency {
		sha256: None,
		..dependency("pypi", "pad")
	};
	refused(ScriptLanguage::Python, unpinned);
	let twice = [dependency("pypi", "a.b"), dependency("pypi", "a_b")];
	assert!(validate_dependencies(ScriptLanguage::Python, &twice).is_err());
}
