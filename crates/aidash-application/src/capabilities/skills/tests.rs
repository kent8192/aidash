//! Unit tests for services::skills.
use super::*;
use aidash_domain::capabilities::skills::SkillMetadata;
use aidash_domain::tool::KnowledgeRefusal;
use serde_json::Value;

#[rstest::rstest]
#[case("abc")]
#[case("日本語")]
#[case("A😀B")]
#[case("e\u{301}界")]
fn text_pages_reconstruct_using_scalar_cursors(#[case] text: &str) {
	let mut offset = 0;
	let mut reconstructed = String::new();
	loop {
		let (chunk, next) = text_chunk(text, offset, 1, 4).unwrap();
		assert_eq!(chunk.chars().count(), 1);
		assert!(chunk.len() <= 4);
		reconstructed.push_str(chunk);
		let Some(next) = next else {
			break;
		};
		assert_eq!(next, offset + 1);
		offset = next;
	}
	assert_eq!(reconstructed, text);
}

#[rstest::rstest]
fn scalar_quota_and_encoded_byte_cap_are_independent() {
	assert_eq!(text_chunk("😀界a", 0, 100, 4).unwrap(), ("😀", Some(1)));
	assert_eq!(text_chunk("😀界a", 1, 100, 4).unwrap(), ("界a", None));
	assert!(
		matches!(text_chunk("😀", 0, 1, 3), Err(Error::ToolRefused(ref found)) if **found == *KnowledgeRefusal::SkillReadBudget.boxed())
	);
	assert_eq!(text_chunk("😀", 1, 1, 1).unwrap(), ("", None));
	assert!(
		matches!(text_chunk("😀", 2, 1, 4), Err(Error::ToolRefused(ref found)) if **found == *KnowledgeRefusal::SkillReadRangeInvalid.boxed())
	);
}
fn metadata() -> SkillMetadata {
	SkillMetadata {
		skill_id: Uuid::new_v4(),
		name: "check".into(),
		description: "Inspect input".into(),
		origin: "test".into(),
		digest: "digest".into(),
		license: None,
	}
}

mod exposure {
	use super::*;
	use crate::capabilities::files::stored::{Attempt, StoredAnswer, StoredQuery};
	use crate::ports::capabilities::files::{Action, FileScopePort, Limits as FileLimits};
	use aidash_domain::ForbiddenReason;
	use aidash_domain::{
		capabilities::records::Record,
		policy::Resource,
		registry::{EntityRef, Entry, bindings::BindingSnapshot},
	};
	use std::collections::{BTreeMap, BTreeSet};

	const NODE: &str = "aidash://local";

	struct Scope {
		snapshot: BindingSnapshot,
		pinned: Value,
		files: BTreeMap<String, Vec<u8>>,
		/// Objects written by `put_skill`, by file id.
		stored: BTreeMap<Uuid, Vec<u8>>,
		updates: usize,
		required: Vec<String>,
		reads: Vec<Uuid>,
		denied: BTreeSet<Uuid>,
		/// The Tenant policy refuses every action.
		refuses: bool,
		/// Whether the owner has read what a call asks for.
		draws: bool,
	}
	impl Scope {
		fn bytes_of(&mut self, file: &FileEntry) -> Result<Vec<u8>> {
			self.reads.push(file.file_id);
			if self.denied.contains(&file.file_id) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			Ok(self
				.stored
				.get(&file.file_id)
				.unwrap_or_else(|| &self.files[&file.path])
				.clone())
		}
	}
	fn done<T>(attempt: Attempt<T>) -> T {
		match attempt {
			Attempt::Done(value) => value,
			Attempt::Read(_) => panic!("the bytes were read"),
		}
	}
	async fn direct(scope: &mut Scope, run: &RunMetadata) -> Result<Vec<DirectSkill>> {
		super::super::direct(scope, run).await.map(done)
	}
	async fn direct_body(
		scope: &mut Scope,
		run: &RunMetadata,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		super::super::direct_body(scope, run, skill_id, digest)
			.await
			.map(done)
	}
	async fn direct_file(
		scope: &mut Scope,
		run: &RunMetadata,
		skill_id: Uuid,
		digest: &str,
		path: &str,
	) -> Result<Option<Vec<u8>>> {
		super::super::direct_file(scope, run, skill_id, digest, path)
			.await
			.map(done)
	}
	#[async_trait::async_trait]
	impl FileScopePort for Scope {
		fn local_node(&self) -> &str {
			NODE
		}
		fn binding_snapshot(&self) -> Result<&BindingSnapshot> {
			Ok(&self.snapshot)
		}
		fn limits(&self) -> Result<FileLimits> {
			Ok(FileLimits {
				read_bytes: 16,
				search_bytes: 10_000,
				search_seconds: 5,
			})
		}
		fn policy_revision(&self) -> i64 {
			0
		}
		fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
			Resource {
				tenant: "tenant".into(),
				kind: kind.into(),
				id: id.into(),
				attributes,
			}
		}
		async fn entry(&mut self, _: &EntityRef, _: &str) -> Result<Entry> {
			panic!("unexpected entry effect")
		}
		async fn check_pinned(&mut self, _: &Entry) -> Result<()> {
			panic!("unexpected check_pinned effect")
		}
		async fn effective(&mut self, _: &EntityRef) -> Result<Entry> {
			panic!("unexpected effective effect")
		}
		async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
			self.required.push(format!("{}:{action}", resource.id));
			if self.refuses {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			Ok(())
		}
		async fn for_run(&mut self, _: &RunMetadata) -> Result<Area> {
			panic!("unexpected for_run effect")
		}
		async fn authorize(&mut self, _: &Area, _: &str) -> Result<()> {
			panic!("unexpected authorize effect")
		}
		async fn execute(
			&mut self,
			_: Action,
			_: &mut Area,
			_: Value,
			_: &str,
		) -> Result<Attempt<Value>> {
			panic!("unexpected execute effect")
		}
		async fn output(&mut self, _: &Area, _: Uuid) -> Result<Option<(String, i64, String)>> {
			panic!("unexpected output effect")
		}
		/// The owner reads what a call asks for before the call is made again.
		fn stored(&mut self, query: &StoredQuery) -> Result<Option<StoredAnswer>> {
			if !self.draws {
				return Ok(None);
			}
			let mut files = BTreeMap::new();
			for file in query.files() {
				files.insert(file.file_id, self.bytes_of(file)?);
			}
			Ok(Some(StoredAnswer::Files(files)))
		}
		async fn unusable_references(&mut self, _: &[Uuid]) -> Result<BTreeSet<Uuid>> {
			panic!("unexpected unusable_references effect")
		}
		async fn cached(&mut self, _: Uuid, _: &str) -> Result<Option<Value>> {
			panic!("unexpected cached effect")
		}
		async fn cache(&mut self, _: Uuid, _: &str, _: &Value) -> Result<()> {
			panic!("unexpected cache effect")
		}
	}
	#[async_trait::async_trait]
	impl SkillScope for Scope {
		async fn read_skill_file(&mut self, file: &FileEntry) -> Result<Vec<u8>> {
			self.bytes_of(file)
		}
		async fn put_skill(&mut self, _: Uuid, bytes: &[u8]) -> Result<(Uuid, String)> {
			let id = Uuid::new_v4();
			self.stored.insert(id, bytes.to_vec());
			Ok((id, format!("stored:{id}")))
		}
		async fn skill_record(&mut self, _: Uuid) -> Result<Record> {
			Ok(Record {
				id: Uuid::nil(),
				tenant: "tenant".into(),
				owner: "owner".into(),
				area_id: None,
				kind: "skills".into(),
				state: "ready".into(),
				revision: 0,
				data: self.pinned.clone(),
				expires_at: None,
			})
		}
		async fn insert_skills(&mut self, _: Uuid, _: Uuid, data: Value) -> Result<()> {
			self.pinned = data;
			Ok(())
		}
		async fn update_skills(&mut self, record: &mut Record) -> Result<()> {
			self.updates += 1;
			self.pinned = record.data.clone();
			Ok(())
		}
		async fn context_authority(&mut self, _: &RunMetadata) -> Result<()> {
			Ok(())
		}
	}

	fn file(path: &str, bytes: &[u8]) -> FileEntry {
		FileEntry {
			file_id: Uuid::new_v4(),
			path: path.into(),
			digest: format!("stored:{path}"),
			size: bytes.len() as u64,
			media_type: "application/octet-stream".into(),
			scope: FileScope::References,
			provenance: json!({}),
		}
	}
	fn scope(deferred: bool, skill: &SkillMetadata) -> Scope {
		let mut root = crate::test_support::agent("agent");
		root.config["bindings"]
			.as_array_mut()
			.unwrap()
			.push(crate::test_support::binding(
				"source",
				NODE,
				"mounted-skills",
			));
		let source = crate::test_support::entry(
			"mounted-skills",
			"source",
			json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
		);
		let instructions = b"---\nname: check\n---\nInspect \"input\".";
		let files = BTreeMap::from([
			("SKILL.md".to_owned(), instructions.to_vec()),
			("guide.md".to_owned(), b"guide".to_vec()),
		]);
		let pinned = Pinned {
			metadata: skill.clone(),
			files: files
				.iter()
				.map(|(path, bytes)| file(path, bytes))
				.collect(),
			instruction_json_len: None,
		};
		let mut snapshot = crate::test_support::resolve(NODE, &root, false, vec![source]);
		if !deferred {
			crate::test_support::omit_exposure(&mut snapshot);
		}
		Scope {
			snapshot,
			pinned: json!([pinned]),
			files,
			stored: BTreeMap::new(),
			updates: 0,
			required: vec![],
			reads: vec![],
			denied: BTreeSet::new(),
			refuses: false,
			draws: true,
		}
	}

	fn run() -> RunMetadata {
		RunMetadata {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			home_node: NODE.into(),
			agent_id: "agent".into(),
			agent_version: "1.0.0".into(),
			revision: 0,
			ledger_worker_ready: true,
			..crate::test_support::ready_run_metadata(chrono::Utc::now())
		}
	}

	#[tokio::test]
	async fn direct_skills_expose_pinned_records_under_skill_asset_read_authority() {
		let skill = metadata();
		let mut scope = scope(true, &skill);
		let run = run();
		let direct = direct(&mut scope, &run).await.unwrap();
		assert_eq!(direct.len(), 1);
		assert_eq!(direct[0].origin, SkillOriginKind::Root);
		let text = std::str::from_utf8(&scope.files["SKILL.md"])
			.unwrap()
			.to_owned();
		assert_eq!(
			direct[0].body_bytes,
			escaped_instruction_len(&text).unwrap()
		);
		// SKILL.md is the instruction body, reserved for capability_load.
		assert_eq!(direct[0].files.len(), 1);
		assert_eq!(direct[0].files[0]["path"], "guide.md");
		assert!(direct[0].files[0].get("digest").is_none());
		assert_eq!(scope.required.len(), 1);
		assert!(scope.required[0].contains("aidash.skill_asset_read"));
		assert!(scope.required[0].ends_with(":tool.invoke"));
		assert_eq!(
			direct_body(&mut scope, &run, skill.skill_id, &skill.digest)
				.await
				.unwrap(),
			Some(text)
		);
		assert!(matches!(
			direct_body(&mut scope, &run, skill.skill_id, "changed").await,
			Err(Error::Conflict(code)) if code == "CAPABILITY_CHANGED"
		));
		assert_eq!(
			direct_file(&mut scope, &run, skill.skill_id, &skill.digest, "guide.md")
				.await
				.unwrap(),
			Some(b"guide".to_vec())
		);
		for path in ["other.md", "SKILL.md"] {
			assert!(
				matches!(
					direct_file(&mut scope, &run, skill.skill_id, &skill.digest, path).await,
					Err(Error::ToolRefused(found)) if *found == *KnowledgeRefusal::SkillFileUnavailable.boxed()
				),
				"{path}"
			);
		}
		assert_eq!(scope.updates, 0);
		// A model call prepares these records, so the refusal names the tool (#530).
		scope.refuses = true;
		let Err(Error::AuthorityRefused(refusal)) = self::direct(&mut scope, &run).await else {
			panic!("a refused reader must name its tool");
		};
		assert_eq!(
			refusal.to_string(),
			"skill_asset_read: tool.invoke was denied"
		);
	}

	fn area(manifest: Value) -> Area {
		serde_json::from_value(json!({
			"id": Uuid::new_v4(), "tenant": "tenant", "home_node": NODE,
			"thread_id": Uuid::new_v4(), "agent_id": "agent",
			"owner": "owner", "generation": 0, "revision": 0, "epoch": 0, "state": "ready",
			"manifest": manifest, "constraints": {},
		}))
		.unwrap()
	}

	#[rstest::rstest]
	#[case::attached(false)]
	#[case::mounted(true)]
	#[tokio::test]
	async fn direct_skills_pin_packages_larger_than_the_old_limits(#[case] mounted: bool) {
		let mut scope = scope(true, &metadata());
		let instructions = "---\nname: test\ndescription: Fixture\n---\nRead this.";
		let assets: Vec<_> = (0..65)
			.map(|index| SkillFile {
				path: format!("asset-{index}.txt"),
				content: "x".repeat(4_000),
				encoding: None,
			})
			.collect();
		let mut config = AgentConfig::from_snapshot(&scope.snapshot).unwrap();
		config.core_capabilities.skills = true;
		let area = if mounted {
			let root = ".agents/skills";
			config.skill_roots = vec![root.into()];
			let entries: Vec<_> = std::iter::once(("SKILL.md", instructions))
				.chain(
					assets
						.iter()
						.map(|asset| (asset.path.as_str(), asset.content.as_str())),
				)
				.map(|(path, content)| {
					let path = format!("{root}/test/{path}");
					let file = file(&path, content.as_bytes());
					scope.files.insert(path, content.as_bytes().to_vec());
					file
				})
				.collect();
			area(json!(entries))
		} else {
			let mut attachment = SkillAttachment {
				skill_id: Uuid::new_v4(),
				origin: "fixture".into(),
				digest: String::new(),
				instructions: instructions.into(),
				files: assets,
			};
			attachment.digest = content_digest(&attachment);
			config.skill_attachments = vec![attachment];
			area(json!([]))
		};

		pin(&mut scope, run().id, &area, &config).await.unwrap();

		let pinned: Vec<Pinned> = serde_json::from_value(scope.pinned).unwrap();
		assert_eq!(pinned.len(), 1);
		assert_eq!(pinned[0].files.len(), 66);
		assert_eq!(
			pinned[0].files.iter().map(|file| file.size).sum::<u64>(),
			260_000 + instructions.len() as u64
		);
	}

	#[tokio::test]
	async fn declared_binary_attachment_files_stay_binary_after_pinning() {
		// Arrange: base64 content whose decoded bytes happen to be UTF-8.
		use base64::Engine;
		let mut scope = scope(true, &metadata());
		let run = run();
		let mut attachment: SkillAttachment = serde_json::from_value(json!({
			"skill_id": Uuid::new_v4(), "origin": "fixture", "digest": "",
			"instructions": "---\nname: test\ndescription: Fixture\n---\nRead this.",
			"files": [
				{"path": "data.bin", "content": base64::engine::general_purpose::STANDARD.encode("plain"), "encoding": "base64"},
				{"path": "notes.md", "content": "notes"},
			],
		}))
		.unwrap();
		attachment.digest = content_digest(&attachment);
		let mut config = AgentConfig::from_snapshot(&scope.snapshot).unwrap();
		config.core_capabilities.skills = true;
		config.skill_attachments = vec![attachment.clone()];
		let area = area(json!([]));
		pin(&mut scope, run.id, &area, &config).await.unwrap();
		// Act
		let mut read = async |path| {
			direct_file(
				&mut scope,
				&run,
				attachment.skill_id,
				&attachment.digest,
				path,
			)
			.await
			.unwrap()
		};
		let (binary, text) = (read("data.bin").await, read("notes.md").await);
		// Assert
		assert_eq!(binary, None);
		assert_eq!(text.as_deref(), Some(&b"notes"[..]));
	}

	#[tokio::test]
	async fn legacy_runs_fail_direct_skill_catalog_with_exposure_retired() {
		let skill = metadata();
		let mut scope = scope(false, &skill);
		assert!(matches!(
			direct(&mut scope, &run()).await,
			Err(Error::ExposureRetired(_))
		));
		assert!(scope.required.is_empty());
	}

	#[tokio::test]
	async fn mixed_on_demand_skill_bodies_are_excluded_before_automatic_reads() {
		use aidash_domain::{
			context::source::{PinPolicy, SourceTools},
			registry::bindings::{
				QualifiedRef,
				sources::{NativeContext, NativeSource},
			},
		};
		let mut public = metadata();
		public.origin = "area:thread:.agents/skills/public".into();
		let mut private = metadata();
		private.origin = "area:thread:private/.agents/skills/private".into();
		let mut scope = scope(true, &public);
		let mut root = crate::test_support::agent("agent");
		root.config["exposure"] = json!({"version":"deferred@1"});
		for source in ["mounted-skills", "private-skills"] {
			root.config["bindings"]
				.as_array_mut()
				.unwrap()
				.push(crate::test_support::binding("source", NODE, source));
		}
		let mut on_demand = NativeContext {
			schema_version: 1,
			source: NativeSource::SkillRoots {
				roots: vec!["private/.agents/skills".into()],
			},
			context_source: None,
		};
		let mut declaration = on_demand.declaration(&QualifiedRef {
			registry_deployment: NODE.into(),
			id: "private-skills".into(),
			version: "1.0.0".into(),
		});
		declaration.pin = PinPolicy::OnDemand;
		let reader = QualifiedRef::builtin(NODE, SKILL_ASSET_READ);
		declaration.tools = SourceTools {
			read: vec![reader.clone()],
			detail: Some(reader),
			..Default::default()
		};
		on_demand.context_source = Some(declaration);
		scope.snapshot = crate::test_support::resolve(
			NODE,
			&root,
			false,
			vec![
				crate::test_support::entry(
					"mounted-skills",
					"source",
					json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
				),
				crate::test_support::entry("private-skills", "source", json!(on_demand)),
			],
		);
		let public_file = file("SKILL.md", b"Always body");
		let private_file = file("SKILL.md", b"OnDemand body");
		scope
			.stored
			.insert(public_file.file_id, b"Always body".to_vec());
		scope
			.stored
			.insert(private_file.file_id, b"OnDemand body".to_vec());
		scope.denied.insert(private_file.file_id);
		scope.pinned = json!([
			Pinned {
				metadata: public.clone(),

				files: vec![public_file.clone()],
				instruction_json_len: None
			},
			Pinned {
				metadata: private.clone(),

				files: vec![private_file.clone()],
				instruction_json_len: None
			},
		]);

		let catalog = direct(&mut scope, &run()).await.unwrap();
		assert_eq!(
			catalog.len(),
			2,
			"OnDemand remains discoverable through its tools"
		);
		assert!(
			catalog
				.iter()
				.find(|skill| skill.metadata.skill_id == private.skill_id)
				.unwrap()
				.files
				.iter()
				.any(|file| file["path"] == "SKILL.md")
		);
		assert!(
			!catalog
				.iter()
				.find(|skill| skill.metadata.skill_id == public.skill_id)
				.unwrap()
				.files
				.iter()
				.any(|file| file["path"] == "SKILL.md")
		);
		assert!(
			!scope.reads.contains(&private_file.file_id),
			"discovery must not read old-record OnDemand bodies merely to measure them"
		);
		scope.reads.clear();
		assert_eq!(
			direct_body(&mut scope, &run(), private.skill_id, &private.digest)
				.await
				.unwrap(),
			None
		);
		assert_eq!(
			direct_body(&mut scope, &run(), public.skill_id, &public.digest)
				.await
				.unwrap()
				.as_deref(),
			Some("Always body")
		);
		assert_eq!(scope.reads, [public_file.file_id]);
		scope.denied.clear();
		assert_eq!(
			direct_file(
				&mut scope,
				&run(),
				private.skill_id,
				&private.digest,
				"SKILL.md"
			)
			.await
			.unwrap(),
			Some(b"OnDemand body".to_vec())
		);
		scope.reads.clear();
		assert!(
			matches!(direct_file(&mut scope, &run(), private.skill_id, "stale", "SKILL.md").await, Err(Error::Conflict(code)) if code == "CAPABILITY_CHANGED")
		);
		assert!(scope.reads.is_empty());
		assert!(
			matches!(direct_file(&mut scope, &run(), public.skill_id, &public.digest, "SKILL.md").await, Err(Error::ToolRefused(found)) if *found == *KnowledgeRefusal::SkillFileUnavailable.boxed())
		);
		scope.denied.insert(private_file.file_id);
		assert!(matches!(
			direct_file(
				&mut scope,
				&run(),
				private.skill_id,
				&private.digest,
				"SKILL.md"
			)
			.await,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		));
		assert_eq!(
			scope.reads,
			[private_file.file_id],
			"the denial comes from the current private object read"
		);
	}
}
