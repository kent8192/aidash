use super::*;
use crate::outside_tx::Within;
use crate::ports::registry::{
	DefinitionLookup,
	workbench::{DraftAuthority, DraftScope},
};
use crate::ports::registry::{DefinitionWriter, workbench::PublicationScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::registry::workbench::{RegistrationEvidence, RegistrationRecord, ShareRecord};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation, PolicyBundle},
	registry::Entry,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

async fn create(repository: &Repository, input: CreateDraft) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::create(repository, outside, input).await,
	))
	.await
}
async fn save(repository: &Repository, id: Uuid, input: SaveDraft) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::save(repository, outside, id, input).await,
	))
	.await
}
async fn list(repository: &Repository, page: DraftPage) -> Result<Vec<Draft>> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::list(repository, outside, page).await,
	))
	.await
}
async fn get(repository: &Repository, id: Uuid) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::get(repository, outside, id).await,
	))
	.await
}
async fn duplicate(repository: &Repository, id: Uuid, input: RevisionInput) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::duplicate(repository, outside, id, input).await,
	))
	.await
}
async fn share(repository: &Repository, id: Uuid, input: ShareInput) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::share(repository, outside, id, input).await,
	))
	.await
}
async fn shares(repository: &Repository, id: Uuid) -> Result<Vec<DraftShare>> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::shares(repository, outside, id).await,
	))
	.await
}
async fn transfer(repository: &Repository, id: Uuid, input: TransferInput) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::transfer(repository, outside, id, input).await,
	))
	.await
}
async fn archive(repository: &Repository, id: Uuid, input: ArchiveInput) -> Result<Draft> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::archive(repository, outside, id, input).await,
	))
	.await
}
async fn pub_register(
	repository: &Repository,
	validation: &crate::registry::DefinitionValidation,
	id: Uuid,
	input: RevisionInput,
) -> Result<aidash_domain::registry::workbench::Registration> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| publication::register(repository, outside, validation, id, input).await,
	))
	.await
}
async fn pub_validate(
	repository: &Repository,
	validation: &crate::registry::DefinitionValidation,
	id: Uuid,
	input: RevisionInput,
) -> Result<aidash_domain::registry::workbench::Validation> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| publication::validate(repository, outside, validation, id, input).await,
	))
	.await
}
async fn pub_versions(
	repository: &Repository,
	id: Uuid,
) -> Result<Vec<aidash_domain::registry::workbench::RegisteredVersion>> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| publication::versions(repository, outside, id).await,
	))
	.await
}
#[fixture]
fn draft() -> Draft {
	Draft {
		id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		owner: "owner".into(),
		revision: 3,
		entry: json!({"id":"managed"}),
		documents: json!([]),
		release_notes: String::new(),
		source_id: None,
		source_version: None,
		archived: false,
		updated_at: chrono::DateTime::from_timestamp(1000, 0).unwrap(),
	}
}
#[fixture]
fn entry() -> Entry {
	serde_json::from_value(json!({"id":"managed","version":"1.0.0","kind":"agent","name":{"en":"Managed agent"},"description":{"en":"Publication fixture"},"config":{"bindings":[],"remove_default":[],"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Follow the fixture request."}})).unwrap()
}
struct Repository {
	definitions: Vec<Entry>,
	draft: Draft,
	log: Arc<Mutex<Vec<String>>>,
	deny: bool,
	pages: Vec<Vec<Draft>>,
	deployment_administrator: bool,
	previous: Option<RegistrationEvidence>,
	completed: bool,
	inserted: bool,
	fail_documents: bool,
	fail_image_embedding: bool,
}
impl Repository {
	fn new(draft: Draft) -> Self {
		Self {
			definitions: vec![],
			draft,
			log: Arc::new(Mutex::new(Vec::new())),
			deny: false,
			pages: Vec::new(),
			deployment_administrator: false,
			previous: None,
			completed: false,
			inserted: true,
			fail_documents: false,
			fail_image_embedding: false,
		}
	}
	fn logs(&self) -> Vec<String> {
		self.log.lock().unwrap().clone()
	}
	fn make_scope(&self) -> Scope {
		Scope {
			denied_dependency: None,
			definitions: crate::test_support::builtin_entries("aidash://node")
				.into_iter()
				.chain(self.definitions.clone())
				.map(|entry| ((entry.id.clone(), entry.version.clone()), entry))
				.collect(),
			draft: self.draft.clone(),
			log: self.log.clone(),
			deny: self.deny,
			pages: self.pages.clone(),
			deployment_administrator: self.deployment_administrator,
			previous: self.previous,
			completed: self.completed,
			inserted: self.inserted,
			fail_documents: self.fail_documents,
		}
	}
}
struct Scope {
	definitions: std::collections::BTreeMap<(String, String), Entry>,
	denied_dependency: Option<String>,
	draft: Draft,
	log: Arc<Mutex<Vec<String>>>,
	deny: bool,
	pages: Vec<Vec<Draft>>,
	deployment_administrator: bool,
	previous: Option<RegistrationEvidence>,
	completed: bool,
	inserted: bool,
	fail_documents: bool,
}
impl Scope {
	fn record(&self, value: impl Into<String>) {
		self.log.lock().unwrap().push(value.into());
	}
}
impl DraftRepository for Repository {
	fn principal(&self) -> Principal {
		if self.deployment_administrator {
			return Principal::DeploymentAdministrator;
		}
		Principal::Subject {
			tenant: "tenant".into(),
			subject: "owner".into(),
		}
	}
	fn node_id(&self) -> &str {
		"aidash://node"
	}
	fn with_scope<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn DraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.log.lock().unwrap().push("begin".into());
			let mut scope = self.make_scope();
			let result = work(&mut scope, PhantomData).await;
			if result.is_ok() {
				self.log.lock().unwrap().push("commit".into());
			}
			result
		})
	}
	fn with_publication_scope<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		_preview: Option<&Entry>,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn PublicationScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.log.lock().unwrap().push("begin".into());
			let mut scope = self.make_scope();
			let result = work(&mut scope, PhantomData).await;
			if result.is_ok() {
				self.log.lock().unwrap().push("commit".into());
			}
			result
		})
	}
	fn embed_reference_images<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		reference: &'o aidash_domain::registry::EntityRef,
		images: &'o [aidash_domain::registry::knowledge::ValidatedImage],
	) -> BoxFuture<'o, Result<(Entry, Vec<Vec<f32>>)>> {
		Box::pin(async move {
			self.log.lock().unwrap().push("image-embedding".into());
			if self.fail_image_embedding {
				return Err(Error::upstream(
					crate::upstream::Service::Semantic,
					"embed images",
					"embedding unavailable",
				));
			}
			let entry = self
				.definitions
				.iter()
				.find(|entry| entry.id == reference.id && entry.version == reference.version)
				.cloned()
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			Ok((entry, images.iter().map(|_| vec![1.0, 0.0]).collect()))
		})
	}
}
#[async_trait]
impl DefinitionLookup for Scope {
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		self.record(format!("definition:{id}@{version}"));
		if let Some(entry) = self.definitions.get(&(id.into(), version.into())) {
			return Ok(entry.clone());
		}
		if id == "model" {
			return Ok(serde_json::from_value(
				json!({"id":id,"version":version,"kind":"model","name":{"en":"Fixture model"},"description":{"en":"Publication model"},"config":{"provider":"openai_compatible","model_id":"model","endpoint":"https://openrouter.ai/api/v1","context_window":32768,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}}),
			)?);
		}
		let mut entry: Entry = serde_json::from_value(self.draft.entry.clone())?;
		entry.version = version.into();
		Ok(entry)
	}
}
#[async_trait]
impl DraftAuthority for Scope {
	fn principal(&self) -> Principal {
		if self.deployment_administrator {
			return Principal::DeploymentAdministrator;
		}
		Principal::Subject {
			tenant: "tenant".into(),
			subject: "owner".into(),
		}
	}
	async fn lock_identity(&mut self) -> Result<()> {
		self.record("identity");
		if self.deny {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn share(&mut self, _: Uuid, _: &str) -> Result<Option<(bool, String)>> {
		self.record("share");
		Ok(None)
	}
	async fn evaluate(&mut self, _: &str, evaluation: &Evaluation) -> Result<Decision> {
		self.record(&evaluation.action);
		Ok(Decision {
			allowed: !(evaluation.action == "agent_dependency.read"
				&& self.denied_dependency.as_ref() == Some(&evaluation.resource.id)),
			reason: "fixture".into(),
			matched_policies: Vec::new(),
			effective_roles: Default::default(),
			revision: 1,
		})
	}
	async fn bundle(&mut self, _: &str) -> Result<PolicyBundle> {
		self.record("target");
		Ok(serde_json::from_value(
			json!({"tenant":"tenant","subjects":{"owner":{"kind":"user","delegated_by":null},"guest":{"kind":"user","delegated_by":null}}}),
		)
		.unwrap())
	}
}
#[async_trait]
impl DraftScope for Scope {
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Draft> {
		assert_eq!(id, self.draft.id);
		self.record(format!("read:{lock}"));
		Ok(self.draft.clone())
	}
	async fn insert(&mut self, draft: &Draft, managed_id: &str) -> Result<Draft> {
		self.record("insert");
		assert_eq!(draft.entry["id"], managed_id);
		assert_eq!(draft.revision, 1);
		Ok(draft.clone())
	}
	async fn save_content(
		&mut self,
		id: Uuid,
		entry: Value,
		documents: Value,
		notes: &str,
	) -> Result<Draft> {
		assert_eq!(id, self.draft.id);
		self.record("save");
		self.draft.entry = entry;
		self.draft.documents = documents;
		self.draft.release_notes = notes.into();
		self.draft.revision += 1;
		Ok(self.draft.clone())
	}
	async fn page(
		&mut self,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Draft>> {
		assert_eq!(tenant, Some("tenant"));
		self.record(format!(
			"page:{}",
			cursor.map_or_else(|| "none".into(), |(_, id)| id.to_string())
		));
		if self.pages.is_empty() {
			return Ok(Vec::new());
		}
		Ok(self.pages.remove(0))
	}
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()> {
		self.record(format!("event:{kind}:{payload}"));
		Ok(())
	}
	async fn shares(&mut self, _: Uuid) -> Result<Vec<ShareRecord>> {
		self.record("shares");
		Ok(vec![
			ShareRecord {
				subject: "current".into(),
				can_edit: true,
				documents_digest: digest(&self.draft.documents),
			},
			ShareRecord {
				subject: "stale".into(),
				can_edit: false,
				documents_digest: "old".into(),
			},
		])
	}
	async fn save_share(
		&mut self,
		id: Uuid,
		subject: &str,
		can_edit: bool,
		documents_digest: &str,
	) -> Result<()> {
		assert_eq!(id, self.draft.id);
		assert_eq!(documents_digest, digest(&self.draft.documents));
		self.record(format!("share-save:{subject}:{can_edit}"));
		Ok(())
	}
	async fn remove_share(&mut self, id: Uuid, subject: &str) -> Result<()> {
		assert_eq!(id, self.draft.id);
		self.record(format!("share-remove:{subject}"));
		Ok(())
	}
	async fn transfer(&mut self, id: Uuid, owner: &str) -> Result<()> {
		assert_eq!(id, self.draft.id);
		self.record(format!("transfer:{owner}"));
		self.draft.owner = owner.into();
		self.draft.revision += 1;
		Ok(())
	}
	async fn archive(&mut self, id: Uuid, archived: bool) -> Result<()> {
		assert_eq!(id, self.draft.id);
		self.record(format!("archive:{archived}"));
		self.draft.archived = archived;
		self.draft.revision += 1;
		Ok(())
	}
}
#[rstest]
#[tokio::test]
async fn create_authorizes_enabled_owner_before_insert(draft: Draft, mut entry: Entry) {
	let repository = Repository::new(draft);
	entry.id.clear();
	let saved = create(
		&repository,
		CreateDraft {
			tenant: None,
			owner: None,
			entry,
			documents: Vec::new(),
			release_notes: String::new(),
		},
	)
	.await
	.unwrap();
	assert_eq!(saved.entry["id"], saved.id.to_string());
	assert!(saved.entry["config"].get("schema_version").is_none());
	assert_eq!(
		repository.logs(),
		[
			"begin",
			"target",
			"identity",
			"agent_draft.create",
			"insert",
			"commit"
		]
	);
}
#[rstest]
#[tokio::test]
async fn creation_rejects_existing_identity_before_transaction(draft: Draft, entry: Entry) {
	let repository = Repository::new(draft);
	let result = create(
		&repository,
		CreateDraft {
			tenant: None,
			owner: None,
			entry,
			documents: Vec::new(),
			release_notes: String::new(),
		},
	)
	.await;
	assert!(matches!(result, Err(Error::Invalid(_))));
	assert!(repository.logs().is_empty());
}
#[rstest]
#[tokio::test]
async fn edit_uses_locked_revision_and_commits_content(draft: Draft, entry: Entry) {
	let repository = Repository::new(draft.clone());
	let saved = save(
		&repository,
		draft.id,
		SaveDraft {
			expected_revision: 3,
			entry,
			documents: Vec::new(),
			release_notes: "notes".into(),
		},
	)
	.await
	.unwrap();
	assert_eq!(saved.revision, 4);
	assert_eq!(saved.release_notes, "notes");
	assert_eq!(
		repository.logs(),
		[
			"begin",
			"read:true",
			"identity",
			"share",
			"agent_draft.write",
			"save",
			"commit"
		]
	);
}
#[rstest]
#[tokio::test]
async fn same_agent_id_at_another_version_still_requires_dependency_authority(
	mut draft: Draft,
	mut entry: Entry,
) {
	let repository = Repository::new(draft.clone());
	let mut scope = repository.make_scope();
	let mut model = scope.definition("model", "2.0.0").await.unwrap();
	model.id = entry.id.clone();
	let reference = aidash_domain::registry::EntityRef {
		id: model.id.clone(),
		version: model.version.clone(),
	};
	scope
		.definitions
		.insert((model.id.clone(), model.version.clone()), model);
	scope.denied_dependency = Some(crate::registry::workbench::ref_key(&reference));
	entry.config["model"] = json!(reference);
	draft.entry = json!(entry);
	let result = crate::registry::workbench::validate_content(
		&mut scope,
		&validation(),
		&draft,
		"aidash://node",
	)
	.await;
	assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	assert!(
		repository
			.logs()
			.iter()
			.any(|call| call == "agent_dependency.read")
	);
	scope.denied_dependency = None;
	crate::registry::workbench::validate_content(
		&mut scope,
		&validation(),
		&draft,
		"aidash://node",
	)
	.await
	.unwrap();
}
/// Migration 0138 left stored drafts at 1.1.0, which new Agents no longer accept.
#[rstest]
#[tokio::test]
async fn a_draft_with_earlier_exposure_tools_registers_with_the_current_ones(
	mut draft: Draft,
	mut entry: Entry,
	#[values("1.0.0", "1.1.0")] saved: &str,
) {
	use aidash_domain::registry::bindings::QualifiedRef;
	let mut target = QualifiedRef::builtin("aidash://node", "capability_load");
	let current = target.version.clone();
	target.version = saved.into();
	entry.config["bindings"] = json!([{"kind":"tool","target":target,"narrow":{}}]);
	draft.entry = json!(entry);
	let repository = Repository::new(draft.clone());
	let registered = pub_register(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: draft.revision,
		},
	)
	.await
	.unwrap();
	assert_eq!(
		registered.entry.config["bindings"][0]["target"]["version"],
		json!(current)
	);
	crate::registry::validation::check_registration_pins(&registered.entry).unwrap();
}
#[rstest]
#[case::revision(false, 2, "draft revision changed; local edits were not saved")]
#[case::archived(true, 3, "restore the archived draft before editing")]
#[tokio::test]
async fn stale_or_archived_edits_never_write(
	mut draft: Draft,
	entry: Entry,
	#[case] archived: bool,
	#[case] revision: i64,
	#[case] message: &str,
) {
	draft.archived = archived;
	let repository = Repository::new(draft.clone());
	assert_eq!(
		save(
			&repository,
			draft.id,
			SaveDraft {
				expected_revision: revision,
				entry,
				documents: Vec::new(),
				release_notes: String::new()
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		message
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step == "save" || step == "commit")
	);
}
#[rstest]
#[tokio::test]
async fn credential_revocation_precedes_revision_checks(draft: Draft, entry: Entry) {
	let mut repository = Repository::new(draft.clone());
	repository.deny = true;
	assert!(matches!(
		save(
			&repository,
			draft.id,
			SaveDraft {
				expected_revision: 0,
				entry,
				documents: Vec::new(),
				release_notes: String::new()
			}
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(repository.logs(), ["begin", "read:true", "identity"]);
}
#[rstest]
#[tokio::test]
async fn edits_cannot_rebind_managed_agent_identity(draft: Draft, mut entry: Entry) {
	entry.id = "other".into();
	let repository = Repository::new(draft.clone());
	assert_eq!(
		save(
			&repository,
			draft.id,
			SaveDraft {
				expected_revision: 3,
				entry,
				documents: Vec::new(),
				release_notes: String::new()
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"managed agent identity cannot change"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step == "save" || step == "commit")
	);
}

#[rstest]
#[tokio::test]
async fn get_checks_current_sharing_in_read_scope(draft: Draft) {
	let repository = Repository::new(draft.clone());
	let saved = get(&repository, draft.id).await.unwrap();
	assert_eq!(saved.id, draft.id);
	assert_eq!(
		repository.logs(),
		[
			"begin",
			"read:false",
			"identity",
			"share",
			"agent_draft.read",
			"commit"
		]
	);
}
#[rstest]
#[tokio::test]
async fn incomplete_cursor_does_not_query_a_page(draft: Draft) {
	let repository = Repository::new(draft.clone());
	assert_eq!(
		list(
			&repository,
			DraftPage {
				before_updated_at: Some(draft.updated_at),
				before_id: None
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"draft cursor requires both timestamp and ID"
	);
	assert!(repository.logs().is_empty());
}
#[rstest]
#[tokio::test]
async fn hidden_full_page_does_not_hide_later_visible_drafts(draft: Draft) {
	let mut repository = Repository::new(draft.clone());
	let hidden: Vec<_> = (1..=100)
		.map(|number| {
			let mut row = draft.clone();
			row.id = Uuid::from_u128(number);
			row.owner = "other".into();
			row
		})
		.collect();
	let after = hidden.last().unwrap().id;
	repository.pages = vec![hidden, vec![draft.clone()]];
	let visible = list(&repository, DraftPage::default()).await.unwrap();
	assert_eq!(
		visible.iter().map(|row| row.id).collect::<Vec<_>>(),
		[draft.id]
	);
	let pages: Vec<_> = repository
		.logs()
		.into_iter()
		.filter(|step| step.starts_with("page:"))
		.collect();
	assert_eq!(pages, ["page:none".to_owned(), format!("page:{after}")]);
	assert_eq!(repository.logs().last().map(String::as_str), Some("commit"));
}
#[rstest]
#[tokio::test]
async fn revoked_credential_drafts_are_not_disclosed(draft: Draft) {
	let mut repository = Repository::new(draft.clone());
	repository.deny = true;
	repository.pages = vec![vec![draft]];
	let visible = list(&repository, DraftPage::default()).await.unwrap();
	assert!(visible.is_empty());
	assert_eq!(
		repository.logs(),
		["begin", "page:none", "identity", "commit"]
	);
}

#[rstest]
#[tokio::test]
async fn duplicate_binds_new_identity_and_records_original_provenance(
	mut draft: Draft,
	mut entry: Entry,
) {
	entry.version = "2.0.0".into();
	draft.entry = serde_json::to_value(&entry).unwrap();
	let repository = Repository::new(draft.clone());
	let copied = duplicate(
		&repository,
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await
	.unwrap();
	assert_ne!(copied.id, draft.id);
	assert_eq!(copied.entry["id"], copied.id.to_string());
	assert_eq!(copied.entry["version"], "1.0.0");
	assert_eq!(copied.source_id, Some("managed".into()));
	assert_eq!(copied.source_version, Some("2.0.0".into()));
	assert_eq!(copied.owner, "owner");
	let logs = repository.logs();
	assert!(
		logs.iter()
			.any(|step| step.starts_with("event:agent_draft.duplicated:"))
	);
	assert_eq!(logs.last().map(String::as_str), Some("commit"));
}
#[rstest]
#[tokio::test]
async fn duplicate_checks_revision_before_allocating_or_writing(draft: Draft) {
	let repository = Repository::new(draft.clone());
	assert_eq!(
		duplicate(
			&repository,
			draft.id,
			RevisionInput {
				expected_revision: 2
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"draft revision changed"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step == "insert" || step == "commit")
	);
}

#[rstest]
#[tokio::test]
async fn duplicate_refuses_to_copy_private_reference_images(mut draft: Draft) {
	draft.documents =
		json!([{"name":"image.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	let repository = Repository::new(draft.clone());
	let error = duplicate(
		&repository,
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await
	.unwrap_err();
	assert!(error.to_string().contains("private reference images"));
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step == "insert" || step == "commit")
	);
}
#[rstest]
#[tokio::test]
async fn sharing_private_documents_requires_explicit_consent(mut draft: Draft) {
	draft.documents = json!([{"private":"text"}]);
	let repository = Repository::new(draft.clone());
	assert_eq!(
		share(
			&repository,
			draft.id,
			ShareInput {
				subject: "guest".into(),
				can_edit: true,
				enabled: true,
				include_documents: false
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"sharing this draft also shares its private documents; acknowledge include_documents"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step.starts_with("share-save") || step == "commit")
	);
}
#[rstest]
#[tokio::test]
async fn owner_sharing_uses_live_authority_and_current_digest(draft: Draft) {
	let repository = Repository::new(draft.clone());
	share(
		&repository,
		draft.id,
		ShareInput {
			subject: "guest".into(),
			can_edit: true,
			enabled: true,
			include_documents: true,
		},
	)
	.await
	.unwrap();
	let logs = repository.logs();
	assert_eq!(
		&logs[..6],
		[
			"begin",
			"read:true",
			"identity",
			"agent_draft.share",
			"target",
			"share-save:guest:true"
		]
	);
	assert!(logs[6].starts_with("event:agent_draft.share_changed:"));
	assert_eq!(logs[7], "commit");
}
#[rstest]
#[tokio::test]
async fn revocation_does_not_require_the_old_target_to_remain_enabled(draft: Draft) {
	let repository = Repository::new(draft.clone());
	share(
		&repository,
		draft.id,
		ShareInput {
			subject: "disabled".into(),
			can_edit: false,
			enabled: false,
			include_documents: false,
		},
	)
	.await
	.unwrap();
	assert!(repository.logs().contains(&"share-remove:disabled".into()));
	assert!(!repository.logs().contains(&"target".into()));
}
#[rstest]
#[tokio::test]
async fn share_listing_labels_current_private_document_consent(draft: Draft) {
	let repository = Repository::new(draft.clone());
	let grants = shares(&repository, draft.id).await.unwrap();
	assert_eq!(
		grants
			.iter()
			.map(|row| (row.subject.as_str(), row.documents_current))
			.collect::<Vec<_>>(),
		[("current", true), ("stale", false)]
	);
	assert_eq!(
		repository.logs(),
		[
			"begin",
			"read:false",
			"identity",
			"agent_draft.share",
			"shares",
			"commit"
		]
	);
}
#[rstest]
#[tokio::test]
async fn nonowners_cannot_share_before_policy_checks(mut draft: Draft) {
	draft.owner = "other".into();
	let repository = Repository::new(draft.clone());
	assert!(matches!(
		share(
			&repository,
			draft.id,
			ShareInput {
				subject: "guest".into(),
				can_edit: false,
				enabled: true,
				include_documents: true
			}
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(repository.logs(), ["begin", "read:true"]);
}

#[rstest]
#[tokio::test]
async fn transfer_removes_new_owner_share_before_changing_owner(draft: Draft) {
	let repository = Repository::new(draft.clone());
	let saved = transfer(
		&repository,
		draft.id,
		TransferInput {
			expected_revision: 3,
			new_owner: "guest".into(),
		},
	)
	.await
	.unwrap();
	assert_eq!(saved.owner, "guest");
	assert_eq!(saved.revision, 4);
	let logs = repository.logs();
	assert_eq!(
		&logs[..7],
		[
			"begin",
			"read:true",
			"identity",
			"agent_draft.transfer",
			"target",
			"share-remove:guest",
			"transfer:guest"
		]
	);
	assert!(logs[7].starts_with("event:agent_draft.owner_changed:"));
	assert_eq!(&logs[8..], ["read:false", "commit"]);
}
#[rstest]
#[tokio::test]
async fn transfer_requires_current_revision_before_target_lookup(draft: Draft) {
	let repository = Repository::new(draft.clone());
	assert_eq!(
		transfer(
			&repository,
			draft.id,
			TransferInput {
				expected_revision: 2,
				new_owner: "guest".into()
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"draft revision changed"
	);
	assert_eq!(
		repository.logs(),
		["begin", "read:true", "identity", "agent_draft.transfer"]
	);
}
#[rstest]
#[tokio::test]
async fn disabled_transfer_target_does_not_mutate_draft(draft: Draft) {
	let repository = Repository::new(draft.clone());
	assert_eq!(
		transfer(
			&repository,
			draft.id,
			TransferInput {
				expected_revision: 3,
				new_owner: "missing".into()
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"target subject must exist and be enabled in the same tenant"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step.starts_with("transfer:")
				|| step.starts_with("share-remove:")
				|| step == "commit")
	);
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn archive_and_restore_retain_revision_fence(draft: Draft, #[case] archived: bool) {
	let repository = Repository::new(draft.clone());
	let saved = archive(
		&repository,
		draft.id,
		ArchiveInput {
			expected_revision: 3,
			archived,
		},
	)
	.await
	.unwrap();
	assert_eq!(saved.archived, archived);
	assert_eq!(saved.revision, 4);
	let logs = repository.logs();
	assert_eq!(
		&logs[..4],
		["begin", "read:true", "identity", "agent_draft.archive"]
	);
	assert_eq!(logs[4], format!("archive:{archived}"));
	assert!(logs[5].starts_with("event:agent_draft.archived_changed:"));
	assert_eq!(&logs[6..], ["read:false", "commit"]);
}
#[rstest]
#[tokio::test]
async fn stale_archive_does_not_write_or_commit(draft: Draft) {
	let repository = Repository::new(draft.clone());
	assert_eq!(
		archive(
			&repository,
			draft.id,
			ArchiveInput {
				expected_revision: 2,
				archived: true
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"draft revision changed"
	);
	assert_eq!(
		repository.logs(),
		["begin", "read:true", "identity", "agent_draft.archive"]
	);
}

#[async_trait]
impl DefinitionWriter for Scope {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		self.record(format!("definition-insert:{}@{}", entry.id, entry.version));
		self.definitions
			.insert((entry.id.clone(), entry.version.clone()), entry.clone());
		Ok(self.inserted)
	}
}
#[async_trait]
impl PublicationScope for Scope {
	async fn insert_image_data(&mut self, _: &Entry, _: Value) -> Result<()> {
		self.record("image-data");
		Ok(())
	}
	async fn insert_image_index(&mut self, _: &Entry, _: Value) -> Result<()> {
		self.record("image-index");
		Ok(())
	}
	async fn insert_texts(
		&mut self,
		_: &Entry,
		_: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		Ok(())
	}
	async fn registrations(&mut self, _: Uuid, _: &str) -> Result<Vec<RegistrationRecord>> {
		self.record("registrations");
		Ok(Vec::new())
	}
	async fn registered_evidence(&mut self, _: &Entry) -> Result<Option<RegistrationEvidence>> {
		self.record("prior-evidence");
		Ok(self.previous)
	}
	async fn completed_test(&mut self, _: &Draft) -> Result<bool> {
		self.record("completed-test");
		Ok(self.completed)
	}
	async fn insert_documents(&mut self, _: &Entry, _: Value) -> Result<()> {
		self.record("documents-insert");
		if self.fail_documents {
			Err(Error::Conflict("private documents changed".into()))
		} else {
			Ok(())
		}
	}
	async fn record_registration(
		&mut self,
		_: &Draft,
		_: &Entry,
		actor: &str,
		tested: bool,
	) -> Result<()> {
		self.record(format!("registration:{actor}:{tested}"));
		Ok(())
	}
}
struct CoreCatalog;
impl crate::ports::registry::CoreToolCatalog for CoreCatalog {
	fn specifications(
		&self,
		_: &aidash_domain::capabilities::CoreCapabilities,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		Default::default()
	}
}
fn validation() -> crate::registry::DefinitionValidation {
	crate::registry::DefinitionValidation::new(Arc::new(CoreCatalog))
}
use crate::registry::workbench::publication;
#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn publication_embeds_all_reference_images_before_writes(
	mut draft: Draft,
	mut entry: Entry,
	#[case] fail: bool,
) {
	entry.config["reference_embedding"] = json!({"id":"embed","version":"1.0.0"});
	draft.entry = serde_json::to_value(entry).unwrap();
	draft.documents =
		json!([{"name":"chart.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	let mut repository = Repository::new(draft.clone());
	repository.fail_image_embedding = fail;
	repository.definitions.push(serde_json::from_value(json!({"id":"embed","version":"1.0.0","kind":"embedding","name":{"en":"Embedding"},"description":{"en":"Fixture"},"config":{"provider":"openai_compatible","endpoint":"https://example.com","model":"fixture","model_version":"1","dimensions":2,"inputs":["text","image"]}})).unwrap());
	let result = pub_register(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await;
	let logs = repository.logs();
	let embedded = logs
		.iter()
		.position(|step| step == "image-embedding")
		.unwrap();
	let preflight_commit = logs.iter().position(|step| step == "commit").unwrap();
	assert!(preflight_commit < embedded);
	if let Some(write_scope) = logs
		.iter()
		.enumerate()
		.skip(embedded + 1)
		.find(|(_, step)| *step == "begin")
		.map(|(index, _)| index)
	{
		assert!(embedded < write_scope);
	}
	if fail {
		assert!(result.is_err());
		assert!(
			!logs
				.iter()
				.any(|step| step.starts_with("definition-insert:") || step == "documents-insert")
		);
		assert_eq!(logs.iter().filter(|step| *step == "commit").count(), 1);
	} else {
		result.unwrap();
		let inserted = logs
			.iter()
			.position(|step| step.starts_with("definition-insert:"))
			.unwrap();
		assert!(embedded < inserted);
		assert!(logs.iter().any(|step| step == "image-data"));
		assert!(logs.iter().any(|step| step == "image-index"));
		assert_eq!(logs.last().map(String::as_str), Some("commit"));
	}
}
#[rstest]
#[tokio::test]
async fn publication_checks_evidence_before_definition_and_event(mut draft: Draft, entry: Entry) {
	draft.entry = serde_json::to_value(entry).unwrap();
	let mut repository = Repository::new(draft.clone());
	repository.completed = true;
	let registered = pub_register(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await
	.unwrap();
	assert!(registered.behavioral_tested);
	assert_eq!(registered.revision, 3);
	let logs = repository.logs();
	let prior = logs
		.iter()
		.position(|step| step == "prior-evidence")
		.unwrap();
	let insert = logs
		.iter()
		.position(|step| step.starts_with("definition-insert:"))
		.unwrap();
	assert!(prior < insert);
	assert!(logs.iter().any(|step| step == "registration:owner:true"));
	assert!(
		logs.iter()
			.any(|step| step.starts_with("event:registry.registered:"))
	);
	assert_eq!(logs.last().map(String::as_str), Some("commit"));
}
#[rstest]
#[case::other_draft(2, 3)]
#[case::other_revision(1, 2)]
#[tokio::test]
async fn existing_version_cannot_be_rebound(
	mut draft: Draft,
	entry: Entry,
	#[case] draft_id: u128,
	#[case] revision: i64,
) {
	draft.entry = serde_json::to_value(entry).unwrap();
	let mut repository = Repository::new(draft.clone());
	repository.previous = Some(RegistrationEvidence {
		draft_id: Uuid::from_u128(draft_id),
		revision,
		behavioral_tested: true,
	});
	assert_eq!(
		pub_register(
			&repository,
			&validation(),
			draft.id,
			RevisionInput {
				expected_revision: 3
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"version is already registered from another draft revision; choose a new semantic version"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step.starts_with("definition-insert:")
				|| step == "completed-test"
				|| step == "commit")
	);
}
#[rstest]
#[tokio::test]
async fn repeat_registration_preserves_original_test_evidence(mut draft: Draft, mut entry: Entry) {
	entry.config["reference_embedding"] = json!({"id":"embed","version":"1.0.0"});
	draft.entry = serde_json::to_value(entry).unwrap();
	draft.documents =
		json!([{"name":"chart.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	let mut repository = Repository::new(draft.clone());
	repository.definitions.push(serde_json::from_value(json!({"id":"embed","version":"1.0.0","kind":"embedding","name":{"en":"Embedding"},"description":{"en":"Fixture"},"config":{"provider":"openai_compatible","endpoint":"https://example.com","model":"fixture","model_version":"1","dimensions":2,"inputs":["text","image"]}})).unwrap());
	let mut preview = repository.make_scope();
	let saved =
		super::super::validate_content(&mut preview, &validation(), &draft, repository.node_id())
			.await
			.unwrap();
	repository.definitions.push(saved);
	repository.previous = Some(RegistrationEvidence {
		draft_id: draft.id,
		revision: 3,
		behavioral_tested: false,
	});
	repository.completed = true;
	repository.inserted = false;
	repository.fail_image_embedding = true;
	let registered = pub_register(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await
	.unwrap();
	assert!(!registered.behavioral_tested);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step == "image-embedding"
				|| step == "completed-test"
				|| step.starts_with("event:registry.registered:"))
	);
}
#[rstest]
#[tokio::test]
async fn private_document_failure_prevents_registration_and_commit(mut draft: Draft, entry: Entry) {
	draft.entry = serde_json::to_value(entry).unwrap();
	draft.documents = json!([{"name":"note","media_type":"text/plain","text":"private"}]);
	let mut repository = Repository::new(draft.clone());
	repository.fail_documents = true;
	assert_eq!(
		pub_register(
			&repository,
			&validation(),
			draft.id,
			RevisionInput {
				expected_revision: 3
			}
		)
		.await
		.unwrap_err()
		.to_string(),
		"private documents changed"
	);
	assert!(
		!repository
			.logs()
			.iter()
			.any(|step| step.starts_with("registration:") || step.starts_with("event:"))
	);
	assert_eq!(
		repository
			.logs()
			.iter()
			.filter(|step| *step == "commit")
			.count(),
		1
	);
}
#[rstest]
#[tokio::test]
async fn advisory_validation_reports_content_failure_after_read_commit(draft: Draft) {
	let repository = Repository::new(draft.clone());
	let checked = pub_validate(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: 3,
		},
	)
	.await
	.unwrap();
	assert!(!checked.valid);
	assert_eq!(checked.revision, 3);
	assert_eq!(repository.logs().last().map(String::as_str), Some("commit"));
}
#[rstest]
#[tokio::test]
async fn version_history_includes_unregistered_adopted_source(mut draft: Draft, entry: Entry) {
	draft.entry = serde_json::to_value(entry).unwrap();
	draft.source_id = Some("managed".into());
	draft.source_version = Some("0.9.0".into());
	let repository = Repository::new(draft.clone());
	let versions = pub_versions(&repository, draft.id).await.unwrap();
	assert_eq!(versions.len(), 1);
	assert_eq!(versions[0].entry.version, "0.9.0");
	assert_eq!(versions[0].draft_revision, None);
	assert_eq!(versions[0].behavioral_tested, None);
	assert_eq!(repository.logs().last().map(String::as_str), Some("commit"));
}

#[rstest]
#[tokio::test]
async fn reference_image_version_history_uses_the_canonical_private_digest(
	mut draft: Draft,
	mut entry: Entry,
) {
	draft.documents =
		json!([{"name":"chart.png","media_type":"image/png","data_base64":"iVBORw0KGgo="}]);
	let documents: Vec<aidash_domain::registry::ReferenceDocument> =
		serde_json::from_value(draft.documents.clone()).unwrap();
	let (canonical, _) =
		aidash_domain::registry::knowledge::canonical_documents(&documents).unwrap();
	let source = crate::registry::bindings::private::attach(
		&mut entry,
		"aidash://node",
		&serde_json::to_value(canonical).unwrap(),
	)
	.unwrap();
	draft.entry = serde_json::to_value(entry).unwrap();
	draft.source_id = Some("managed".into());
	draft.source_version = Some("1.0.0".into());
	let mut repository = Repository::new(draft.clone());
	repository.definitions.push(source);
	let versions = pub_versions(&repository, draft.id).await.unwrap();
	assert_eq!(versions.len(), 1);
	assert_eq!(
		versions[0].draft_knowledge_digest,
		versions[0].registered_knowledge_digest
	);
	assert!(versions[0].draft_knowledge_digest.is_some());
}

#[rstest]
#[case::cleared("cleared", false)]
#[case::replaced("replaced", false)]
#[case::unchanged("unchanged", false)]
#[case::copied_cleared("cleared", true)]
#[case::copied_replaced("replaced", true)]
#[case::copied_unchanged("unchanged", true)]
#[tokio::test]
async fn generated_document_sources_follow_current_draft_content(
	mut draft: Draft,
	mut entry: Entry,
	#[case] content: &str,
	#[case] copied_version: bool,
	#[values("explicit-reference", "private.explicit", "another-agent")] explicit_origin: &str,
) {
	let old_documents =
		json!([{"name":"note","media_type":"text/plain","text":"old private text"}]);
	let old_source =
		crate::registry::bindings::private::attach(&mut entry, "aidash://node", &old_documents)
			.unwrap();
	// An explicitly mounted private Source must survive document edits.
	let explicit = if explicit_origin == "another-agent" {
		let mut another = entry.clone();
		another.id = "another-agent".into();
		another.config["bindings"] = json!([]);
		crate::registry::bindings::private::attach(&mut another, "aidash://node", &old_documents)
			.unwrap()
	} else {
		let mut explicit = old_source.clone();
		explicit.id = explicit_origin.into();
		explicit
	};
	entry.config["bindings"]
		.as_array_mut()
		.unwrap()
		.push(crate::test_support::binding(
			"source",
			"aidash://node",
			&explicit.id,
		));
	if copied_version {
		draft.source_id = Some(entry.id.clone());
		draft.source_version = Some(entry.version.clone());
		entry.version = "1.1.0".into();
	}
	draft.entry = json!(entry);
	draft.documents = match content {
		"cleared" => json!([]),
		"replaced" => json!([{"name":"note","media_type":"text/plain","text":"replacement text"}]),
		_ => old_documents,
	};
	let mut repository = Repository::new(draft.clone());
	repository.definitions = vec![old_source.clone(), explicit.clone()];
	let mut scope = repository.make_scope();
	let validated = crate::registry::workbench::validate_content(
		&mut scope,
		&validation(),
		&draft,
		"aidash://node",
	)
	.await
	.unwrap();
	let registered = pub_register(
		&repository,
		&validation(),
		draft.id,
		RevisionInput {
			expected_revision: draft.revision,
		},
	)
	.await
	.unwrap();
	assert_eq!(registered.entry, validated);
	let bindings: aidash_domain::registry::bindings::AgentBindings =
		serde_json::from_value(validated.config).unwrap();
	assert!(
		bindings
			.bindings
			.iter()
			.any(|binding| binding.target.id == explicit.id)
	);
	let generated: Vec<_> = bindings
		.bindings
		.iter()
		.filter(|binding| binding.target.id != explicit.id)
		.collect();
	if content == "cleared" {
		assert!(generated.is_empty());
		assert!(
			!repository
				.logs()
				.iter()
				.any(|step| step == "documents-insert")
		);
	} else {
		let mut expected: Entry = serde_json::from_value(draft.entry.clone()).unwrap();
		expected.config["bindings"] = json!([]);
		// The Source pins the canonical records, which keep each text apart (#624).
		let documents: Vec<aidash_domain::registry::ReferenceDocument> =
			serde_json::from_value(draft.documents.clone()).unwrap();
		let (canonical, _) =
			aidash_domain::registry::knowledge::canonical_documents(&documents).unwrap();
		let source = crate::registry::bindings::private::attach(
			&mut expected,
			"aidash://node",
			&json!(canonical),
		)
		.unwrap();
		assert_eq!(generated.len(), 1);
		assert_eq!(generated[0].target.id, source.id);
		if content == "replaced" || copied_version {
			assert_ne!(generated[0].target.id, old_source.id);
		}
		assert_eq!(
			repository
				.logs()
				.iter()
				.filter(|step| *step == "documents-insert")
				.count(),
			1
		);
	}
}
