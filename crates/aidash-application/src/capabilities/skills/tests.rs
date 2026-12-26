//! Unit tests for services::skills.
use super::*;
use aidash_domain::capabilities::skills::SkillMetadata;
use aidash_domain::tool::KnowledgeRefusal;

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

#[rstest::rstest]
fn skill_read_schema_accepts_chars_and_rejects_old_byte_input() {
	let request = json!({"skill_id":Uuid::nil(), "digest":"digest", "path":"guide.md", "offset":1, "max_chars":2});
	let parsed: SkillRead = serde_json::from_value(request.clone()).unwrap();
	assert_eq!(parsed.max_chars, Some(2));
	let mut old = request;
	old.as_object_mut().unwrap().remove("max_chars");
	old["max_bytes"] = json!(2);
	assert!(serde_json::from_value::<SkillRead>(old).is_err());
}

#[rstest::rstest]
fn loaded_skill_reserve_matches_the_escaped_system_prompt() {
	let instructions = "---\nname: check\n---\nA quoted \"line\" and a newline\n";
	let metadata = SkillMetadata {
		skill_id: Uuid::new_v4(),
		name: "check".into(),
		description: "Inspect input".into(),
		origin: "test".into(),
		digest: "digest".into(),
		license: None,
	};
	let mut pinned = vec![Pinned {
		loaded: true,
		metadata: metadata.clone(),
		files: vec![FileEntry {
			file_id: Uuid::new_v4(),
			path: "SKILL.md".into(),
			digest: "digest".into(),
			size: instructions.len() as u64,
			media_type: "application/octet-stream".into(),
			scope: FileScope::References,
			provenance: json!({}),
		}],
		instruction_json_len: Some(escaped_instruction_len(instructions).unwrap()),
	}];
	let actual = format!(
		"\nPinned Skills (select by UUID and origin; use skill_load):\n{}\n{}\n",
		serde_json::to_string(&metadata).unwrap(),
		instructions
	);
	assert_eq!(
		pinned_context_reserve(&pinned).unwrap(),
		escaped_instruction_len(&actual).unwrap()
	);
	pinned[0].instruction_json_len = None;
	assert!(pinned_context_reserve(&pinned).unwrap() >= escaped_instruction_len(&actual).unwrap());
}

#[rstest::rstest]
fn unloaded_skills_reserve_only_metadata() {
	let skill = metadata();
	let expected = format!(
		"\nPinned Skills (select by UUID and origin; use skill_load):\n{}\n",
		serde_json::to_string(&skill).unwrap()
	);
	let pinned = Pinned {
		metadata: skill,
		loaded: false,
		files: vec![],
		instruction_json_len: None,
	};
	assert_eq!(
		pinned_context_reserve(&[pinned]).unwrap(),
		escaped_instruction_len(&expected).unwrap()
	);
}
#[rstest::rstest]
fn loaded_skill_missing_instructions_is_rejected() {
	let pinned = Pinned {
		metadata: metadata(),
		loaded: true,
		files: vec![],
		instruction_json_len: Some(10),
	};
	assert!(matches!(
		pinned_context_reserve(&[pinned]),
		Err(Error::Internal(_))
	));
}
#[rstest::rstest]
fn no_pinned_skills_still_reserves_the_complete_header() {
	assert_eq!(
		pinned_context_reserve(&[]).unwrap(),
		escaped_instruction_len("\nPinned Skills (select by UUID and origin; use skill_load):\n")
			.unwrap()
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
		RunControl, RunPhase,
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
	/// A call whose bytes the owner has read.
	async fn invoke(
		scope: &mut dyn SkillScope,
		run: &RunMetadata,
		name: &str,
		input: Value,
	) -> Result<Value> {
		super::super::invoke(scope, run, name, input)
			.await
			.map(done)
	}
	fn done<T>(attempt: Attempt<T>) -> T {
		match attempt {
			Attempt::Done(value) => value,
			Attempt::Read(_) => panic!("the bytes were read"),
		}
	}
	async fn context(scope: &mut Scope, run: &RunMetadata) -> Result<String> {
		super::super::context(scope, run).await.map(done)
	}
	async fn context_items(scope: &mut Scope, run: &RunMetadata) -> Result<Vec<ContextItem>> {
		super::super::context_items(scope, run).await.map(done)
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
			_: Action<'_>,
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
		root.config["instructions"] = json!("");
		root.config["bindings"]
			.as_array_mut()
			.unwrap()
			.push(crate::test_support::binding(
				"source",
				NODE,
				"mounted-skills",
			));
		if deferred {
			root.config["exposure"] = json!({"version":"deferred@1"});
		}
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
			loaded: false,
			metadata: skill.clone(),
			files: files
				.iter()
				.map(|(path, bytes)| file(path, bytes))
				.collect(),
			instruction_json_len: None,
		};
		Scope {
			snapshot: crate::test_support::resolve(NODE, &root, false, vec![source]),
			pinned: json!([pinned]),
			files,
			stored: BTreeMap::new(),
			updates: 0,
			required: vec![],
			reads: vec![],
			denied: BTreeSet::new(),
			draws: true,
		}
	}
	/// The values two OCR Readers sent on 2026-12-17 (#1844): the first 29 and
	/// 37 hex digits of the pinned digest, then invented characters.
	const READER_DIGESTS: [&str; 2] = [
		"sha256:3650088552cd4d781f41cdd481a1c147a4be8caf",
		"sha256:3650088552cd4d781f41cdd481a1c56c1a147b5d4dc?",
	];

	#[rstest::rstest]
	#[case::load("skill_load", "expected_digest", "SKILL.md", 1)]
	#[case::read("skill_read", "digest", "guide.md", 0)]
	#[tokio::test]
	async fn a_pinned_skill_is_selected_by_its_id_without_copying_a_digest(
		#[case] operation: &str,
		#[case] field: &str,
		#[case] path: &str,
		#[case] updates: usize,
	) {
		use crate::registry::bindings::execution::validate_bound_input;
		use aidash_domain::registry::rules::digest;

		let mut skill = metadata();
		skill.digest = digest(&json!("pinned"));
		let mut scope = scope(false, &skill);
		let run = run();
		let binding = scope.snapshot.operation(operation).unwrap().clone();
		let listed = invoke(&mut scope, &run, "skill_list", json!({}))
			.await
			.unwrap();
		assert_eq!(listed["skills"][0]["skill_id"], json!(skill.skill_id));
		assert_eq!(listed["skills"][0].get("digest"), None);

		let mut input = json!({"skill_id":skill.skill_id});
		if operation == "skill_read" {
			input["path"] = json!(path);
		}
		for sent in READER_DIGESTS {
			let mut copied = input.clone();
			copied[field] = json!(sent);
			assert!(matches!(validate_bound_input(&binding, &copied),
				Err(Error::ToolRefused(found)) if *found == *KnowledgeRefusal::SkillDigestInvalid.boxed()));
		}
		let mut stale = input.clone();
		stale[field] = json!(digest(&json!("stale")));
		validate_bound_input(&binding, &stale).unwrap();
		assert!(matches!(invoke(&mut scope, &run, operation, stale).await,
			Err(Error::ToolRefused(found)) if *found == *KnowledgeRefusal::SkillContentChanged.boxed()));
		assert!(scope.reads.is_empty());

		validate_bound_input(&binding, &input).unwrap();
		let result = invoke(&mut scope, &run, operation, input.clone())
			.await
			.unwrap();
		assert_eq!(result["path"], path);
		assert_eq!(
			result["content"],
			std::str::from_utf8(&scope.files[path]).unwrap()
		);
		assert!(!result.to_string().contains(r#""digest":"#));
		if operation == "skill_load" {
			assert!(matches!(
				serde_json::from_value::<SkillLoadOutcome>(result.clone()).unwrap(),
				SkillLoadOutcome::Pinned(_)
			));
		} else {
			assert!(matches!(
				serde_json::from_value::<SkillReadOutcome>(result.clone()).unwrap(),
				SkillReadOutcome::Text { release: None, .. }
			));
		}
		assert_eq!(result.get("digest"), None);
		assert_eq!(result["skill"].get("digest"), None);
		if let Some(files) = result["files"].as_array() {
			assert!(files.iter().all(|file| file.get("digest").is_none()));
		}
		let mut exact = input;
		exact[field] = json!(skill.digest);
		invoke(&mut scope, &run, operation, exact).await.unwrap();
		assert_eq!(scope.reads.len(), 2);
		assert_eq!(scope.updates, 2 * updates);
	}

	#[tokio::test]
	async fn binary_skill_read_exposes_only_public_file_metadata() {
		let skill = metadata();
		let mut scope = scope(false, &skill);
		scope.files.insert("guide.md".into(), vec![0xff]);
		let value = invoke(
			&mut scope,
			&run(),
			"skill_read",
			json!({"skill_id":skill.skill_id,"path":"guide.md"}),
		)
		.await
		.unwrap();
		assert_eq!(value["metadata"]["path"], "guide.md");
		assert_eq!(value["encoding"], "binary");
		assert!(!value.to_string().contains(r#""digest":"#));
		assert!(scope.pinned.to_string().contains(r#""digest":"#));
	}

	#[tokio::test]
	async fn digest_free_pinned_skill_read_is_referenced_in_v5() {
		use aidash_domain::{
			context::{Context, ContextEvent},
			projection::{
				ProjectionVersion,
				native::{NativeMessage, native_context},
				rollout::{Features, Pin},
			},
			provider::ToolCall,
		};
		let mut ctx = Context {
			native_revision: ProjectionVersion::NativeV5,
			cache_pin: Some(Pin {
				features: Features {
					tool_results: true,
					rendering: true,
					..Default::default()
				},
				task_state: false,
				salt_version: 1,
			}),
			..Default::default()
		};
		let skill = metadata();
		let mut scope = scope(false, &skill);
		let run = run();
		let args = json!({"skill_id":skill.skill_id,"path":"guide.md"});
		let full = invoke(&mut scope, &run, "skill_read", args.clone())
			.await
			.unwrap();
		let repeat = invoke(&mut scope, &run, "skill_read", args.clone())
			.await
			.unwrap();
		assert!(!full.to_string().contains("digest"));
		let mut changed = full.clone();
		changed["content"] = json!("different".repeat(500));
		for (id, result) in [
			("one", full.clone()),
			("two", repeat),
			("three", changed.clone()),
		] {
			ctx.push(ContextEvent::Assistant {
				epoch: ctx.history.len() as i64,
				text: String::new(),
				calls: vec![id.into()],
				reasoning: None,
				provider_activity: vec![],
			});
			ctx.push(ContextEvent::tool(
				ToolCall {
					id: id.into(),
					name: "skill_read".into(),
					arguments: args.clone(),
				},
				result,
			));
		}
		let results: Vec<_> = native_context(&ctx, &json!({}))
			.history
			.into_iter()
			.filter_map(|message| match message {
				NativeMessage::Tool { envelope, .. } => Some(envelope.content),
				_ => None,
			})
			.collect();
		assert_eq!(results.len(), 3);
		assert_eq!(results[0], full);
		assert_eq!(results[1]["same_as_journal_seq"], 2);
		assert!(results[1].get("content").is_none());
		assert!(!results[1].to_string().contains("digest"));
		assert_eq!(results[2], changed);
	}

	#[tokio::test]
	async fn rejected_skill_pages_keep_the_remaining_skills_reachable() {
		let mut scope = scope(false, &metadata());
		let pinned = scope.pinned[0].clone();
		scope.pinned = json!(vec![pinned; 17]);
		// All thirteen rejected pages used a null cursor and one of these limits.
		for limit in [20, 25, 30] {
			let page = invoke(
				&mut scope,
				&run(),
				"skill_list",
				json!({"cursor":null,"limit":limit}),
			)
			.await
			.unwrap();
			assert_eq!(page["skills"].as_array().unwrap().len(), 16);
			assert_eq!(page["next_cursor"], 16);
			assert_eq!(page["input_correction"]["requested"], limit);
		}
	}

	fn run() -> RunMetadata {
		RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			home_node: NODE.into(),
			agent_id: "agent".into(),
			agent_version: "1.0.0".into(),
			phase: RunPhase::Ready,
			control: RunControl::Active,
			step: 0,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: chrono::Utc::now(),
		}
	}

	#[rstest::rstest]
	#[case::legacy(false, 1)]
	#[case::deferred(true, 0)]
	#[tokio::test]
	async fn only_legacy_skill_load_writes_the_pinned_record(
		#[case] deferred: bool,
		#[case] updates: usize,
	) {
		let skill = metadata();
		let mut scope = scope(deferred, &skill);
		let result = invoke(
			&mut scope,
			&run(),
			"skill_load",
			json!({"skill_id":skill.skill_id,"expected_digest":skill.digest}),
		)
		.await
		.unwrap();
		assert_eq!(result["path"], "SKILL.md");
		assert_eq!(scope.updates, updates);
		assert_eq!(scope.pinned[0]["loaded"], !deferred);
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

	#[rstest::rstest]
	#[case::legacy(false, "aidash.skill_list")]
	#[case::deferred(true, "aidash.skill_asset_read")]
	#[tokio::test]
	async fn skill_context_preserves_prompt_bytes_and_isolates_authorized_items(
		#[case] deferred: bool,
		#[case] support: &str,
	) {
		// Arrange distinct attachment/root bodies, including text that cannot
		// safely serve as a delimiter when recovering source boundaries.
		let mut attachment = metadata();
		attachment.origin = "attachment:first".into();
		let mut root = metadata();
		root.origin = "area:thread:.agents/skills/second".into();
		let mut unloaded = metadata();
		unloaded.origin = "attachment:unloaded".into();
		let mut scope = scope(deferred, &attachment);
		let bodies = [
			"First body\n{\"origin\":\"other\"}\n",
			"Second body 日本語\nPinned Skills (select by UUID and origin; use skill_load):\n",
			"Unloaded private body",
		];
		let skills = [attachment, root, unloaded];
		let mut pinned = vec![];
		for (index, skill) in skills.iter().enumerate() {
			let file = file("SKILL.md", bodies[index].as_bytes());
			scope
				.stored
				.insert(file.file_id, bodies[index].as_bytes().to_vec());
			pinned.push(Pinned {
				metadata: skill.clone(),
				loaded: index < 2,
				files: vec![file],
				instruction_json_len: None,
			});
		}
		scope.pinned = json!(pinned);
		let run = run();
		// The legacy listing leaves digests out; deferred selection still needs them.
		let listed = |skill: &SkillMetadata| {
			if deferred {
				serde_json::to_string(skill).unwrap()
			} else {
				let mut value = json!(skill);
				value.as_object_mut().unwrap().remove("digest");
				serde_json::to_string(&value).unwrap()
			}
		};
		let expected_items = [
			format!("{}\n{}\n", listed(&skills[0]), bodies[0]),
			format!("{}\n{}\n", listed(&skills[1]), bodies[1]),
			format!("{}\n", listed(&skills[2])),
		];
		let expected_context = format!(
			"\nPinned Skills (select by UUID and origin; use skill_load):\n{}{}{}",
			expected_items[0], expected_items[1], expected_items[2]
		);

		// Act
		let items = context_items(&mut scope, &run).await.unwrap();
		let text = context(&mut scope, &run).await.unwrap();

		// Assert each contribution retains only its own identity/body; unloaded
		// instructions stay private even when adjacent Skills are loaded.
		assert_eq!(items.len(), skills.len());
		for ((item, skill), expected) in items.iter().zip(&skills).zip(&expected_items) {
			assert_eq!(json!(item.metadata), json!(skill));
			assert_eq!(&item.text, expected);
		}
		assert_eq!(text, expected_context);
		// Nothing is read under the Run's authority, and one request names every
		// loaded body.
		scope.draws = false;
		let Attempt::Read(query) = super::super::context(&mut scope, &run).await.unwrap() else {
			panic!("the bodies were not read yet")
		};
		assert_eq!(query.files().len(), 2);
		scope.required.pop();
		assert_eq!(scope.updates, 0);
		assert_eq!(scope.required.len(), 2);
		for required in &scope.required {
			assert!(required.contains(support), "{:?}", scope.required);
		}
	}

	#[tokio::test]
	async fn legacy_runs_have_no_direct_skill_catalog_input() {
		let skill = metadata();
		let mut scope = scope(false, &skill);
		assert!(direct(&mut scope, &run()).await.unwrap().is_empty());
		assert!(scope.required.is_empty());
	}

	#[rstest::rstest]
	#[case::legacy(false)]
	#[case::deferred(true)]
	#[tokio::test]
	async fn mixed_on_demand_skill_bodies_are_excluded_before_automatic_reads(
		#[case] deferred: bool,
	) {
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
		let mut scope = scope(deferred, &public);
		let mut root = crate::test_support::agent("agent");
		root.config["instructions"] = json!("");
		if deferred {
			root.config["exposure"] = json!({"version":"deferred@1"});
		}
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
		let reader = QualifiedRef::builtin(
			NODE,
			if deferred {
				SKILL_ASSET_READ
			} else {
				"skill_read"
			},
		);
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
				loaded: true,
				files: vec![public_file.clone()],
				instruction_json_len: None
			},
			Pinned {
				metadata: private.clone(),
				loaded: true,
				files: vec![private_file.clone()],
				instruction_json_len: None
			},
		]);

		let items = context_items(&mut scope, &run()).await.unwrap();
		assert_eq!(items.len(), 1);
		assert_eq!(items[0].metadata.skill_id, public.skill_id);
		assert!(items[0].text.contains("Always body"));
		assert_eq!(scope.reads, [public_file.file_id]);
		if deferred {
			scope.reads.clear();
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
			return;
		}
		let read = json!({"skill_id":private.skill_id,"digest":private.digest,"path":"SKILL.md","max_chars":16});
		assert!(
			matches!(
				invoke(&mut scope, &run(), "skill_read", read.clone()).await,
				Err(Error::ForbiddenBecause(_))
			),
			"manual read reaches the same denied private object"
		);
		scope.denied.clear();
		assert_eq!(
			invoke(&mut scope, &run(), "skill_read", read)
				.await
				.unwrap()["content"],
			"OnDemand body"
		);
		// A clear-intent offset past the end is clamped like a file read.
		let past_end = json!({"skill_id":private.skill_id,"digest":private.digest,"path":"SKILL.md","offset":999,"max_chars":16});
		let corrected = invoke(&mut scope, &run(), "skill_read", past_end)
			.await
			.unwrap();
		assert_eq!(corrected["content"], "");
		assert_eq!(corrected["input_correction"]["used"], 13);
	}
}
