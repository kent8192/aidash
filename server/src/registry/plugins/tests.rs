//! What an administrator takes into the Registry and turns on, and what one Agent keeps with it.
use super::*;
use crate::{
	database::test_root,
	registry::tests::{participant, publish_as, skill_package},
	testing::{in_tenant, tenant_of, workspace},
};
use flate2::{Compression, write::GzEncoder};
use http::StatusCode;
use rstest::rstest;
use std::io::Write as _;
use tar::EntryType;

fn request(method: &str, body: Value) -> Request {
	Request {
		method: method.into(),
		path: String::new(),
		headers: Default::default(),
		body: body.to_string().into(),
		query: Default::default(),
	}
}

struct Desk<'a> {
	store: &'a Store,
	ws: WorkspaceId,
	person: IdentityId,
}

impl Desk<'_> {
	async fn registry(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &[&str],
		body: Value,
	) -> Result<Reply> {
		let tenant = tenant_of(self.store, outside, self.ws).await;
		let request = request(method, body);
		crate::registry::tenant(self.store, outside, self.person, tenant, path, &request).await
	}

	/// The same in the Workspace, for the person or for a Run.
	async fn work(
		&self,
		outside: &mut OutsideTx,
		run: Option<RunAuthority>,
		method: &str,
		path: &[&str],
		body: Value,
	) -> Result<Reply> {
		let caller = Caller {
			person: self.person,
			subject: String::new(),
			email: None,
			run,
			script: None,
		};
		let request = request(method, body);
		crate::registry::handle(self.store, outside, &caller, self.ws, path, &request).await
	}

	/// The id of the package in `artifact`, which nobody has turned on yet.
	async fn pin(&self, outside: &mut OutsideTx, artifact: &Artifact) -> String {
		let new = from_artifact(self.ws, artifact);
		let pinned = read(self.registry(outside, "POST", &["plugins"], new).await);
		pinned["id"].as_str().unwrap().to_owned()
	}

	async fn enable(&self, outside: &mut OutsideTx, plugin: &str, keeps_data: bool) -> Value {
		let path = ["plugins", plugin, "enable"];
		let body = json!({"keeps_data": keeps_data});
		read(self.registry(outside, "POST", &path, body).await)
	}
}

fn from_artifact(ws: WorkspaceId, artifact: &Artifact) -> Value {
	let source = json!({
		"kind": "artifact", "artifact_id": artifact.id, "version": artifact.version,
	});
	json!({"source": source, "workspace_id": ws})
}

fn read(reply: Result<Reply>) -> Value {
	serde_json::from_slice(&reply.unwrap().body).unwrap()
}

fn refused(reply: Result<Reply>) -> (StatusCode, String) {
	let refused = reply.err().unwrap().http_response();
	let body: Value = serde_json::from_slice(&refused.body).unwrap();
	(refused.status, body["error"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_workspace_offers_a_package_from_when_it_is_enabled_until_it_is_disabled() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let run = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let artifact = Box::pin(publish_as(&store, outside, run, &skill_package())).await;
		let id = desk.pin(outside, &artifact).await;
		assert_eq!(desk.pin(outside, &artifact).await, id);
		let all = ["plugins"];
		let listed = read(desk.registry(outside, "GET", &all, Value::Null).await);
		assert_eq!(listed.as_array().unwrap().len(), 1);
		assert_eq!(listed[0]["package"]["name"], "probe");
		assert_eq!(listed[0]["enabled"], false);
		assert_eq!(listed[0]["saved_by"], Value::Null);

		// The same files from elsewhere are not what the Registry says it has.
		let copy = Box::pin(publish_as(&store, outside, run, &skill_package())).await;
		assert_ne!(copy.reference(), artifact.reference());
		let copy = from_artifact(ws, &copy);
		let (status, reason) = refused(desk.registry(outside, "POST", &all, copy).await);
		assert_eq!(status, StatusCode::CONFLICT);
		assert_eq!(reason, "Plugin source changed");

		let required = Required {
			components: [agent_plugin::Component::Skill("probe".into())].into(),
			calls: vec![],
		};
		let path = ["plugins", id.as_str(), "test"];
		let report = desk.registry(outside, "POST", &path, json!(required)).await;
		let report = read(report);
		assert_eq!(report["problems"], json!([]));
		let tested = read(desk.registry(outside, "GET", &all, Value::Null).await);
		assert_eq!(tested[0]["last_check"], report);
		assert_eq!(tested[0]["enabled"], false);
		for by in [None, Some(run)] {
			let offered = read(desk.work(outside, by, "GET", &all, Value::Null).await);
			assert_eq!(offered, json!([]));
		}

		let enabled = desk.enable(outside, &id, true).await;
		assert_eq!(enabled["enabled"], true);
		assert_eq!(enabled["keeps_data"], true);
		assert_eq!(enabled["saved_by"], json!(person));
		for by in [None, Some(run)] {
			let offered = read(desk.work(outside, by, "GET", &all, Value::Null).await);
			assert_eq!(offered, json!([enabled]));
		}

		let path = ["plugins", id.as_str(), "disable"];
		let disabled = read(desk.registry(outside, "POST", &path, Value::Null).await);
		assert_eq!(disabled["enabled"], false);
		assert_eq!(disabled["saved_by"], json!(person));
		let offered = desk.work(outside, None, "GET", &all, Value::Null).await;
		assert_eq!(read(offered), json!([]));

		let nobody = Uuid::new_v4().to_string();
		for (action, plugin, status) in [
			("disable", nobody.as_str(), StatusCode::NOT_FOUND),
			("disable", "probe", StatusCode::UNPROCESSABLE_ENTITY),
			("remove", id.as_str(), StatusCode::NOT_FOUND),
		] {
			let path = ["plugins", plugin, action];
			let answer = desk.registry(outside, "POST", &path, Value::Null).await;
			assert_eq!(refused(answer).0, status, "{action} {plugin}");
		}
	})
	.await;
}

#[tokio::test]
async fn the_registry_takes_no_package_from_a_place_it_cannot_read() {
	let (fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	let elsewhere = fixture.workspace("elsewhere").await.workspace().unwrap();
	let artifact = json!({"kind": "artifact", "artifact_id": Uuid::new_v4(), "version": 1});
	let digest = format!("sha256:{}", "a".repeat(64));
	let wrong = StatusCode::UNPROCESSABLE_ENTITY;
	test_root(async |outside| {
		for (body, status, reason) in [
			(
				json!({"source": artifact}),
				wrong,
				"An Artifact needs the Workspace that it is in",
			),
			(
				json!({"source": artifact, "workspace_id": elsewhere}),
				StatusCode::NOT_FOUND,
				"Workspace",
			),
			(
				json!({"source": {"kind": "github", "url": "https://github.com/a/b/tree/main"}}),
				wrong,
				"a GitHub source is a directory at one commit",
			),
			(
				json!({"source": {"kind": "authored", "digest": digest}}),
				wrong,
				"only the Tenant Configurator writes a Plugin",
			),
			(
				// This server is not connected to a Marketplace.
				json!({"source": {
					"kind": "marketplace", "plugin_id": Uuid::new_v4(), "version": "1.0.0",
				}}),
				StatusCode::SERVICE_UNAVAILABLE,
				"temporarily unavailable",
			),
			(
				json!({"source": {"kind": "floppy"}}),
				wrong,
				"unknown variant `floppy`",
			),
		] {
			let answer = desk.registry(outside, "POST", &["plugins"], body).await;
			let (refused, told) = refused(answer);
			assert_eq!(refused, status, "{reason}: {told}");
			assert!(told.contains(reason), "{told}");
		}
		let listed = desk
			.registry(outside, "GET", &["plugins"], Value::Null)
			.await;
		assert_eq!(read(listed), json!([]));
	})
	.await;
}

#[tokio::test]
async fn an_agent_keeps_its_own_data_while_the_plugin_may_keep_any() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let run = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let artifact = Box::pin(publish_as(&store, outside, run, &skill_package())).await;
		let id = desk.pin(outside, &artifact).await;
		desk.enable(outside, &id, true).await;
		let own = ["plugin-data", "alpha", id.as_str()];
		let empty = read(desk.work(outside, None, "GET", &own, Value::Null).await);
		let nothing = json!({
			"agent_id": "alpha", "plugin_id": id, "version": 0, "files": [], "updated_at": null,
		});
		assert_eq!(empty, nothing);

		let write = |expected: i64, content: &str| {
			let file = json!({"path": "notes.md", "content_base64": content});
			json!({"expected_version": expected, "files": [file]})
		};
		let (one, three) = (STANDARD.encode("1"), STANDARD.encode("333"));
		let first = desk.work(outside, None, "PUT", &own, write(0, &one)).await;
		assert_eq!(read(first)["version"], 1);
		let second = write(1, &three);
		let second = read(desk.work(outside, Some(run), "PUT", &own, second).await);
		assert_eq!(second["version"], 2);
		let files = json!([{"path": "notes.md", "size_bytes": 3}]);
		assert_eq!(second["files"], files);

		let other = ["plugin-data", "beta", id.as_str()];
		for (by, method, path, body, status) in [
			(None, "PUT", &own, write(1, &one), StatusCode::CONFLICT),
			(
				None,
				"PUT",
				&own,
				write(2, "%"),
				StatusCode::UNPROCESSABLE_ENTITY,
			),
			(None, "DELETE", &own, Value::Null, StatusCode::NOT_FOUND),
			(Some(run), "GET", &other, Value::Null, StatusCode::FORBIDDEN),
			(
				Some(run),
				"PUT",
				&other,
				write(0, &one),
				StatusCode::FORBIDDEN,
			),
		] {
			let answer = desk.work(outside, by, method, path, body.clone()).await;
			assert_eq!(refused(answer).0, status, "{method} {path:?} {body}");
		}
		assert_eq!(
			read(
				desk.work(outside, Some(run), "GET", &own, Value::Null)
					.await
			),
			second
		);

		// The transaction that writes decides again, whatever its caller has read.
		let by = Principal::Person(person);
		let key = DataKey {
			workspace_id: ws,
			agent_id: "alpha",
			plugin_id: id.parse().unwrap(),
		};
		let saved = store.data(by, key).await.unwrap().data.unwrap();
		let next = PluginData {
			version: 3,
			..saved.clone()
		};
		let damaged = PluginData {
			payload: b"other".to_vec(),
			..next.clone()
		};
		for (expected, data) in [(1, &next), (2, &damaged)] {
			let refused = store.compare_and_save(by, expected, data).await;
			assert!(
				matches!(refused, Err(app::Error::Invalid(_))),
				"{refused:?}"
			);
		}
		let late = store.compare_and_save(by, 1, &saved).await;
		assert!(
			matches!(&late, Err(app::Error::Conflict(why)) if why.ends_with("version is 2")),
			"{late:?}"
		);
		desk.enable(outside, &id, false).await;
		let refused = store.compare_and_save(by, 2, &next).await;
		assert!(refused.unwrap_err().is_forbidden());
		desk.enable(outside, &id, true).await;
		let path = ["plugins", id.as_str(), "disable"];
		read(desk.registry(outside, "POST", &path, Value::Null).await);
		let refused = store.compare_and_save(by, 2, &next).await;
		assert!(refused.unwrap_err().is_forbidden());
		assert_eq!(store.data(by, key).await.unwrap().data, Some(saved));
	})
	.await;
}

#[tokio::test]
async fn whoever_holds_another_copy_neither_reads_nor_changes_the_pinned_one() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let run = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let artifact = Box::pin(publish_as(&store, outside, run, &skill_package())).await;
		let id = desk.pin(outside, &artifact).await.parse().unwrap();
		let by = in_tenant(&store, outside, ws, |state, _| state.access(person)).await;
		let plugin = PluginRepository::get(&store, By::Tenant(by), id).await;
		let plugin = plugin.unwrap();
		let changed = TenantPlugin {
			enabled: true,
			package: AgentPluginRef {
				version: Some("9.9.9".into()),
				..plugin.package.clone()
			},
			..plugin.clone()
		};
		let foreign = TenantPlugin {
			enabled: true,
			tenant_id: Uuid::new_v4().into(),
			..plugin.clone()
		};
		for other in [&changed, &foreign] {
			let files = store.pinned_files(outside, By::Tenant(by), other).await;
			assert!(files.unwrap_err().is_forbidden());
			let settings = PluginRepository::settings(&store, by, other).await;
			assert!(settings.unwrap_err().is_forbidden());
		}
		let report = |digest: &str, checked_at| CheckReport {
			digest: digest.into(),
			findings: vec![],
			problems: vec![],
			checked_at,
		};
		let now = Utc::now();
		let other = report("sha256:other", now);
		let refused = store.record_check(by, &plugin, &other).await;
		assert!(refused.unwrap_err().is_forbidden());
		// A test that took longer does not replace what a later one showed.
		let latest = report(&plugin.package.digest, now);
		let earlier = report(&plugin.package.digest, now - chrono::Duration::hours(1));
		for report in [&latest, &earlier] {
			store.record_check(by, &plugin, report).await.unwrap();
		}
		let kept = PluginRepository::get(&store, By::Tenant(by), id).await;
		let kept = kept.unwrap();
		assert_eq!(kept.last_check, Some(latest));
		assert_eq!(kept.package, plugin.package);
		assert!(!kept.enabled);
	})
	.await;
}

#[test]
fn a_row_stands_for_the_package_that_it_was_pinned_with() {
	let files = skill_package();
	let source = PluginSource::authored(&files);
	let package = AgentPluginRef::of(&agent_plugin::load(&files).unwrap(), &source);
	let now = Utc::now();
	let row = Plugins {
		id: Uuid::from_u128(1),
		tenant_id: Uuid::from_u128(2),
		name: "probe".into(),
		version: "1.0.0".into(),
		source: json!(source),
		digest: package.digest.clone(),
		package_blob_key: None,
		manifest: json!({"package": package}),
		check_report: None,
		enabled: false,
		keeps_data: false,
		saved_by: None,
		created_at: now,
		updated_at: now,
	};
	let plugin = unpack(&row).unwrap();
	assert_eq!(plugin.package, package);
	validate(&plugin, &files).unwrap();
	let mut others = files;
	others[1].bytes.push(b'\n');
	let changed = validate(&plugin, &others);
	assert!(matches!(changed, Err(Error::Conflict(_))), "{changed:?}");

	let digest = Plugins {
		digest: format!("sha256:{}", "a".repeat(64)),
		..row.clone()
	};
	let source = Plugins {
		source: json!(PluginSource::authored(&others)),
		..row
	};
	for changed in [digest, source] {
		let refused = unpack(&changed);
		assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
	}
}

/// A tar archive with these entries, which may claim another size than they have.
fn packed<'a>(entries: impl IntoIterator<Item = (EntryType, &'a str, &'a [u8], u64)>) -> Vec<u8> {
	let mut archive = tar::Builder::new(vec![]);
	for (kind, path, bytes, size) in entries {
		let mut header = tar::Header::new_gnu();
		// The builder's own way to set a path would tidy it.
		header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
		header.set_entry_type(kind);
		header.set_mode(0o644);
		header.set_size(size);
		header.set_cksum();
		archive.append(&header, bytes).unwrap();
	}
	archive.into_inner().unwrap()
}

#[test]
fn an_archive_gives_its_regular_files_whether_or_not_it_is_compressed() {
	let plain = packed([
		(EntryType::Directory, "./skills/", &b""[..], 0),
		(EntryType::Regular, "./plugin.json", &b"{}"[..], 2),
		(EntryType::Regular, "skills/a.md", &b"abc"[..], 3),
	]);
	let mut compressed = GzEncoder::new(Vec::new(), Compression::fast());
	compressed.write_all(&plain).unwrap();
	let compressed = compressed.finish().unwrap();
	let file = |path: &str, bytes: &[u8]| PluginFile {
		path: path.into(),
		bytes: bytes.to_vec(),
	};
	let expected = [file("plugin.json", b"{}"), file("skills/a.md", b"abc")];
	assert_eq!(archive(&plain).unwrap(), expected);
	assert_eq!(archive(&compressed).unwrap(), expected);
}

#[rstest]
#[case::a_link(
	packed([(EntryType::Symlink, "plugin.json", &b""[..], 0)]),
	"unacceptable Plugin entry or package size"
)]
#[case::a_file_beyond_the_limit(
	packed([(EntryType::Regular, "plugin.json", &b""[..], (8 << 20) + 1)]),
	"unacceptable Plugin entry or package size"
)]
#[case::too_many_files(
	packed((0..513).map(|_| (EntryType::Regular, "a", &b""[..], 0))),
	"too many Plugin files"
)]
#[case::no_archive(b"{}".to_vec(), "invalid Plugin tar archive")]
#[case::a_damaged_compression(vec![31, 139, 0, 0], "invalid Plugin tar archive")]
fn an_archive_that_is_no_package_is_refused(#[case] bytes: Vec<u8>, #[case] reason: &str) {
	let refused = archive(&bytes);
	assert!(
		matches!(&refused, Err(Error::Invalid(why)) if why == reason),
		"{refused:?}"
	);
}
