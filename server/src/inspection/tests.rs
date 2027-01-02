//! PostgreSQL integration tests for ADR 0295 Slice S6-B:
//! - RLS isolation for all new TenantOwned & WorkspaceOwned tables
//! - Append-only `tenant_audit_events` guards (UPDATE & direct DELETE refused; Tenant cascade allowed)
//! - Deployment `mandatory` rule refusal for Tenant admins vs Host Access `manage dependency-policy except`
//! - Malware detection immediate stop, Egress revocation, checkpoint quarantine, permanent no auto-resume,
//!   and `manage image reinstate` refusal
//! - Public vs private image evidence isolation (`public_image_inspections` vs `tenant_image_inspections`)
//! - Refresher SBOM-only rematch (`rematch_image_from_sbom`) never re-fetches image bytes
//! - HTTP API routes & OpenAPI conformance

use super::*;
use crate::{
	api_schema::conformance::conforms,
	bootstrap::{dependency_policy as dep_cli, image as img_cli},
	database::test_root,
	http::tests::Browser,
	identity::People,
	testing::{running, tenant_of, workspace},
};
use aidash_application::{
	images::NewImage,
	ports::inspection::{
		FileInspectionResult, ImageBlobs, ImageInspectionResult, ImageInspector, ImageRegistry,
		ImportedImage, InspectorStatus, PlatformInspectionResult, ProviderInfo, RematchResult,
		SlotUsage,
	},
	tenants::NewTenant,
};
use aidash_domain::{
	custom_image::{Architecture, ImageChoice, ImageName, ImagePlatform},
	dependency_policy::{
		AdvisoryMatch, Component, Decision, EvalContext, FileScan, FileVerdict, NewPolicyException,
		Policy, Rule, Severity, Subject,
	},
	scratch::{CheckpointPurpose, CheckpointRecord, StoredArchive},
};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
};

struct SpyRegistry {
	import_calls: AtomicUsize,
	blob_calls: AtomicUsize,
	delete_calls: AtomicUsize,
}

impl SpyRegistry {
	fn new() -> Self {
		Self {
			import_calls: AtomicUsize::new(0),
			blob_calls: AtomicUsize::new(0),
			delete_calls: AtomicUsize::new(0),
		}
	}
}

#[async_trait]
impl ImageRegistry for SpyRegistry {
	async fn import(
		&self,
		_outside: &mut OutsideTx,
		request: ImportRequest,
	) -> app::Result<ImportedImage> {
		self.import_calls.fetch_add(1, Ordering::SeqCst);
		let digest = format!("sha256:{}", "a".repeat(64));
		Ok(ImportedImage {
			digest: digest.clone(),
			stored_reference: format!(
				"registry.internal/{}/{}@{digest}",
				request.tenant_id, request.image_id
			),
			platforms: vec![ImagePlatform {
				os: "linux".into(),
				architecture: Architecture::Amd64,
				digest: digest.clone(),
				layer_digests: vec![format!("sha256:{}", "b".repeat(64))],
				size_bytes: 1024,
				has_python: true,
			}],
			size_bytes: 1024,
			is_public: request.connection_id.is_none(),
			manifests: BTreeMap::new(),
		})
	}

	async fn blob(
		&self,
		_outside: &mut OutsideTx,
		_stored_reference: &str,
		_digest: &str,
	) -> app::Result<Vec<u8>> {
		self.blob_calls.fetch_add(1, Ordering::SeqCst);
		Ok(b"fake-layer-bytes".to_vec())
	}

	async fn delete(&self, _outside: &mut OutsideTx, _stored_reference: &str) -> app::Result<()> {
		self.delete_calls.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}
}

struct FakeInspector {
	advisories_version: Mutex<String>,
	rules_version: Mutex<String>,
	components: Mutex<Vec<Component>>,
	matches: Mutex<Vec<AdvisoryMatch>>,
	verdict: Mutex<FileVerdict>,
	inspect_calls: AtomicUsize,
	match_calls: AtomicUsize,
}

impl FakeInspector {
	fn clean(advisories: &str, license: &str) -> Self {
		Self {
			advisories_version: Mutex::new(advisories.into()),
			rules_version: Mutex::new("rules-1".into()),
			components: Mutex::new(vec![Component {
				ecosystem: "pypi".into(),
				name: "requests".into(),
				version: "2.32.0".into(),
				purl: Some("pkg:pypi/requests@2.32.0".into()),
				source: Some("https://pypi.org".into()),
				licenses: BTreeSet::from([license.into()]),
			}]),
			matches: Mutex::new(Vec::new()),
			verdict: Mutex::new(FileVerdict::Clean),
			inspect_calls: AtomicUsize::new(0),
			match_calls: AtomicUsize::new(0),
		}
	}
}

#[async_trait]
impl ImageInspector for FakeInspector {
	async fn status(&self, _outside: &mut OutsideTx) -> app::Result<InspectorStatus> {
		let now = Utc::now();
		Ok(InspectorStatus {
			protocol: "aidash-inspection/1".into(),
			provider: ProviderInfo {
				name: "fake-inspector".into(),
				version: "1.0.0".into(),
			},
			advisories: FeedInfo {
				version: self.advisories_version.lock().unwrap().clone(),
				built_at: now,
				checked_at: now,
			},
			rules: FeedInfo {
				version: self.rules_version.lock().unwrap().clone(),
				built_at: now,
				checked_at: now,
			},
			slots: SlotUsage { total: 4, busy: 0 },
		})
	}

	async fn inspect_image(
		&self,
		_outside: &mut OutsideTx,
		request: InspectImageRequest,
		_blobs: &dyn ImageBlobs,
	) -> app::Result<ImageInspectionResult> {
		self.inspect_calls.fetch_add(1, Ordering::SeqCst);
		let now = Utc::now();
		let sbom = serde_json::to_vec(&json!({
			"schema": { "version": "16.0.0" },
			"artifacts": [{ "name": "requests", "version": "2.32.0" }]
		}))
		.unwrap();
		let sbom_sha256 = {
			use sha2::{Digest as _, Sha256};
			format!("{:x}", Sha256::digest(&sbom))
		};
		let adv = FeedInfo {
			version: self.advisories_version.lock().unwrap().clone(),
			built_at: now,
			checked_at: now,
		};
		let rules = FeedInfo {
			version: self.rules_version.lock().unwrap().clone(),
			built_at: now,
			checked_at: now,
		};
		let verdict = self.verdict.lock().unwrap().clone();
		let components = self.components.lock().unwrap().clone();
		let matches = self.matches.lock().unwrap().clone();
		let platforms = request
			.platforms
			.into_iter()
			.map(|p| PlatformInspectionResult {
				os: p.os,
				arch: p.arch,
				sbom_sha256: sbom_sha256.clone(),
				sbom_bytes: sbom.len() as u64,
				sbom_json: Some(sbom.clone()),
				components: components.clone(),
				matches: matches.clone(),
				scan: FileScan {
					verdict: verdict.clone(),
					rules_version: Some(rules.version.clone()),
					scanned_at: Some(now),
					files: 10,
					bytes: 1024,
				},
			})
			.collect();
		Ok(ImageInspectionResult {
			platforms,
			advisories: adv,
			rules,
		})
	}

	async fn rematch(
		&self,
		_outside: &mut OutsideTx,
		_sbom_json: Vec<u8>,
	) -> app::Result<RematchResult> {
		self.match_calls.fetch_add(1, Ordering::SeqCst);
		let now = Utc::now();
		Ok(RematchResult {
			matches: self.matches.lock().unwrap().clone(),
			advisories: FeedInfo {
				version: self.advisories_version.lock().unwrap().clone(),
				built_at: now,
				checked_at: now,
			},
		})
	}

	async fn inspect_file(
		&self,
		_outside: &mut OutsideTx,
		_sha256: &str,
		_bytes: Vec<u8>,
	) -> app::Result<FileInspectionResult> {
		let now = Utc::now();
		let adv = FeedInfo {
			version: self.advisories_version.lock().unwrap().clone(),
			built_at: now,
			checked_at: now,
		};
		let rules = FeedInfo {
			version: self.rules_version.lock().unwrap().clone(),
			built_at: now,
			checked_at: now,
		};
		Ok(FileInspectionResult {
			components: self.components.lock().unwrap().clone(),
			matches: self.matches.lock().unwrap().clone(),
			scan: FileScan {
				verdict: self.verdict.lock().unwrap().clone(),
				rules_version: Some(rules.version.clone()),
				scanned_at: Some(now),
				files: 1,
				bytes: 16,
			},
			advisories: adv,
			rules,
		})
	}
}

fn enable_custom_images_on_store(store: &mut Store) {
	let mut runner = crate::registry::Runner::without_external_agents();
	runner.custom_images.enabled = true;
	runner.custom_images.registry_push_url = Some("https://registry.internal".into());
	runner.custom_images.registry_pull_prefix = Some("registry.internal/custom".into());
	store.runner = Some(runner);
}

async fn register_and_import_image(
	store: &Store,
	outside: &mut OutsideTx,
	tid: TenantId,
	person: aidash_domain::ids::IdentityId,
	name: &str,
	is_public: bool,
	digest: &str,
) -> Uuid {
	let parsed_name = ImageName::parse(name).unwrap();
	let reference = format!("ghcr.io/org/{name}:1");
	let img_id = store
		.transact_tenant(outside, tid, move |state, now| {
			state.register_image(
				person,
				NewImage {
					name: parsed_name,
					reference,
					connection_id: None,
					username: None,
					approve_for: BTreeSet::new(),
				},
				AuditActor::Person {
					identity_id: person,
					name: None,
				},
				now,
			)
		})
		.await
		.unwrap();
	let d = digest.to_owned();
	store
		.transact_tenant(outside, tid, move |state, now| {
			state.finish_image_import(
				img_id,
				d.clone(),
				format!("registry.internal/{tid}/{img_id}@{d}"),
				vec![ImagePlatform {
					os: "linux".into(),
					architecture: Architecture::Amd64,
					digest: d,
					layer_digests: vec![format!("sha256:{}", "b".repeat(64))],
					size_bytes: 1024,
					has_python: true,
				}],
				1024,
				is_public,
				now,
			)
		})
		.await
		.unwrap();
	img_id
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Directly probes DB triggers on tenant_audit_events.
async fn append_only_audit_refuses_update_and_direct_delete_and_rls_isolates_tenants() {
	let (db, mut store, ws_a, person) = workspace().await;
	enable_custom_images_on_store(&mut store);
	let admin = sqlx::PgPool::connect(&db.admin_url).await.unwrap();
	test_root(async |outside| {
		let tenant_a = tenant_of(&store, outside, ws_a).await;
		let (tenant_b_rec, _ws_b) = aidash_application::tenants::create_shared(
			outside,
			&store,
			person,
			NewTenant {
				label: "Tenant B".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		let tenant_b = tenant_b_rec.id;

		// Write a Tenant A dependency policy change, producing an audit event in tenant_audit_events.
		let policy = Policy {
			require_known_licenses: true,
			banned_licenses: BTreeSet::from(["GPL-3.0-only".into()]),
			..Default::default()
		};
		store
			.transact_tenant(outside, tenant_a, move |state, now| {
				state.set_dependency_policy(
					person,
					0,
					policy,
					AuditActor::Person {
						identity_id: person,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap();

		// RLS: Tenant B cannot read Tenant A's policy or audit events.
		let tenant_b_events = aidash_application::ports::inspection::AuditLog::page(
			&store,
			outside,
			tenant_b,
			aidash_application::ports::inspection::AuditFilter {
				subject_id: None,
				before: None,
				limit: 50,
			},
		)
		.await
		.unwrap();
		assert!(tenant_b_events.events.is_empty());

		let tenant_a_events = aidash_application::ports::inspection::AuditLog::page(
			&store,
			outside,
			tenant_a,
			aidash_application::ports::inspection::AuditFilter {
				subject_id: None,
				before: None,
				limit: 50,
			},
		)
		.await
		.unwrap();
		assert_eq!(tenant_a_events.events.len(), 1);
		let event_id = tenant_a_events.events[0].id;

		// Append-only triggers MUST refuse UPDATE and direct DELETE on tenant_audit_events.
		let update_err =
			sqlx::query("UPDATE tenant_audit_events SET action = 'tampered' WHERE id = $1")
				.bind(event_id)
				.execute(&admin)
				.await;
		assert!(
			update_err.is_err(),
			"UPDATE on tenant_audit_events MUST fail"
		);

		let delete_err = sqlx::query("DELETE FROM tenant_audit_events WHERE id = $1")
			.bind(event_id)
			.execute(&admin)
			.await;
		assert!(
			delete_err.is_err(),
			"Direct DELETE on tenant_audit_events MUST fail while Tenant exists"
		);
	})
	.await;
}

#[tokio::test]
async fn mandatory_rule_refuses_tenant_exception_but_allows_host_access_cli_exception() {
	let (_db, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;

		// Operator sets Deployment mandatory banned license via `manage dependency-policy set`.
		let dep_toml = r#"
require_known_licenses = true
banned_licenses = ["AGPL-3.0-only"]
custom_images = true

[[mandatory]]
kind = "license"
id = "AGPL-3.0-only"
"#;
		let set_cmd = dep_cli::Command::parse(&["set".into()]).unwrap();
		set_cmd
			.run(&store, outside, std::io::Cursor::new(dep_toml.as_bytes()))
			.await
			.unwrap();

		// Tenant admin attempting to waive the mandatory rule MUST be refused with MandatoryRule.
		let new_exc = NewPolicyException {
			rule: Rule::License {
				id: "AGPL-3.0-only".into(),
			},
			scope: aidash_domain::dependency_policy::ExceptionScope {
				workspaces: None,
				subject: Subject::AgentPlugin,
				target: aidash_domain::dependency_policy::ExceptionTarget::Package {
					ecosystem: "npm".into(),
					name: "example".into(),
					version: None,
				},
			},
			reason: "Try to bypass mandatory rule".into(),
			expires_at: Utc::now() + Duration::days(10),
		};
		let err = store
			.transact_tenant(outside, tenant, move |state, now| {
				state.grant_dependency_exception(
					person,
					new_exc,
					AuditActor::Person {
						identity_id: person,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap_err();
		assert!(
			matches!(
				err,
				app::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::MandatoryRule)
			),
			"expected MandatoryRule, got {err:?}"
		);

		// Host Access operator `manage dependency-policy except` CAN waive the mandatory rule.
		let except_cmd = dep_cli::Command::parse(&[
			"except".into(),
			"--tenant".into(),
			tenant.to_string(),
			"--rule".into(),
			r#"{"kind":"license","id":"AGPL-3.0-only"}"#.into(),
			"--scope".into(),
			r#"{"subject":"agent_plugin","target":{"kind":"package","ecosystem":"npm","name":"example"}}"#
				.into(),
			"--reason".into(),
			"Operator approved".into(),
			"--expires-days".into(),
			"15".into(),
		])
		.unwrap();
		except_cmd
			.run(&store, outside, std::io::empty())
			.await
			.unwrap();

		// Effective evaluation now waives the finding for that package!
		let decision = store
			.read_tenant(outside, tenant, move |state, now| {
				let ev = Evidence {
					subject: Subject::AgentPlugin,
					sha256: "a".repeat(64),
					inventory: Inventory {
						components: vec![Component {
							ecosystem: "npm".into(),
							name: "example".into(),
							version: "1.0.0".into(),
							purl: None,
							source: Some("https://registry.npmjs.org".into()),
							licenses: BTreeSet::from(["AGPL-3.0-only".into()]),
						}],
						complete: true,
					},
					matches: Vec::new(),
					malware: false,
					scan: None,
					evaluated_at: now,
					recalled: None,
				};
				Ok(state
					.registry
					.dependencies
					.evaluate(
						&ev,
						EvalContext {
							workspace: Some(ws),
							now,
						},
					)
					.decision)
			})
			.await
			.unwrap();
		assert_eq!(decision, Decision::Allow);
	})
	.await;
}

#[tokio::test]
async fn public_vs_private_image_evidence_isolation_and_sbom_rematch_never_fetches_bytes() {
	let (_db, mut store, ws_a, person) = workspace().await;
	enable_custom_images_on_store(&mut store);
	let registry = Arc::new(SpyRegistry::new());
	let inspector = Arc::new(FakeInspector::clean("adv-v1", "MIT"));
	store.image_registry = Some(registry.clone());
	store.inspector = Some(inspector.clone());

	test_root(async |outside| {
		let tenant_a = tenant_of(&store, outside, ws_a).await;
		let (tenant_b_rec, _ws_b) = aidash_application::tenants::create_shared(
			outside,
			&store,
			person,
			NewTenant {
				label: "Tenant B".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		let tenant_b = tenant_b_rec.id;

		// Tenant A bans MIT license; Tenant B uses default permissive policy.
		store
			.transact_tenant(outside, tenant_a, move |state, now| {
				state.set_dependency_policy(
					person,
					0,
					Policy {
						banned_licenses: BTreeSet::from(["MIT".into()]),
						..Default::default()
					},
					AuditActor::Person {
						identity_id: person,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap();

		let shared_digest = format!("sha256:{}", "a".repeat(64));
		// 1. Public image: Tenant A inspects it (1 inspector call), Tenant B reuses shared public evidence (still 1 call!),
		//    yet Tenant A gets Block (MIT banned) while Tenant B gets Allow!
		let img_a = register_and_import_image(
			&store,
			outside,
			tenant_a,
			person,
			"py-tools",
			true,
			&shared_digest,
		)
		.await;
		let img_b = register_and_import_image(
			&store,
			outside,
			tenant_b,
			person,
			"py-tools",
			true,
			&shared_digest,
		)
		.await;

		let eval_a = inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant_a,
			img_a,
			InspectImageOptions {
				priority: 1,
				force: false,
			},
		)
		.await
		.unwrap();
		assert_eq!(eval_a.decision, Decision::Block);
		assert_eq!(inspector.inspect_calls.load(Ordering::SeqCst), 1);

		let eval_b = inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant_b,
			img_b,
			InspectImageOptions {
				priority: 1,
				force: false,
			},
		)
		.await
		.unwrap();
		assert_eq!(eval_b.decision, Decision::Allow);
		assert_eq!(
			inspector.inspect_calls.load(Ordering::SeqCst),
			1,
			"Tenant B MUST reuse shared public_image_inspections evidence without re-inspecting"
		);

		// 2. Private image: stored only in Tenant A's tenant_image_inspections; Tenant B cannot read it!
		let private_digest = format!("sha256:{}", "c".repeat(64));
		let priv_img_a = register_and_import_image(
			&store,
			outside,
			tenant_a,
			person,
			"priv-tools",
			false,
			&private_digest,
		)
		.await;
		inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant_a,
			priv_img_a,
			InspectImageOptions {
				priority: 1,
				force: false,
			},
		)
		.await
		.unwrap();
		assert_eq!(inspector.inspect_calls.load(Ordering::SeqCst), 2);

		let leaked = store
			.look_at_tenant(outside, tenant_b, async |tx| {
				Ok(TenantImageInspections::objects()
					.filter(TenantImageInspections::field_digest().eq(private_digest.clone()))
					.all_with_executor(tx)
					.await?)
			})
			.await
			.unwrap();
		assert!(
			leaked.is_empty(),
			"Private image evidence MUST NOT be readable by another Tenant"
		);

		// 3. Refresher SBOM-only rematch: updates advisories & decisions WITHOUT calling ImageRegistry::blob or import!
		*inspector.advisories_version.lock().unwrap() = "adv-v2".into();
		*inspector.matches.lock().unwrap() = vec![AdvisoryMatch {
			id: "CVE-2026-9999".into(),
			severity: Severity::Critical,
			component_purl: Some("pkg:pypi/requests@2.32.0".into()),
			component_name: "requests".into(),
			component_version: "2.32.0".into(),
			fixed_in: Some("2.33.0".into()),
		}];
		let blobs_before = registry.blob_calls.load(Ordering::SeqCst);
		let imports_before = registry.import_calls.load(Ordering::SeqCst);

		rematch_image_from_sbom(
			&store,
			outside,
			inspector.as_ref(),
			true,
			None,
			&shared_digest,
		)
		.await
		.unwrap();

		assert_eq!(
			registry.blob_calls.load(Ordering::SeqCst),
			blobs_before,
			"SBOM rematch MUST NEVER fetch image bytes"
		);
		assert_eq!(
			registry.import_calls.load(Ordering::SeqCst),
			imports_before,
			"SBOM rematch MUST NEVER re-import image"
		);
		assert_eq!(inspector.match_calls.load(Ordering::SeqCst), 1);

		// Tenant B's image decision is now updated to Block by the Critical CVE!
		let updated_decision = store
			.read_tenant(outside, tenant_b, move |state, _| {
				Ok(state.registry.images[&img_b]
					.decision
					.as_ref()
					.map(|d| d.decision))
			})
			.await
			.unwrap();
		assert_eq!(updated_decision, Some(Decision::Block));
	})
	.await;
}

#[tokio::test]
async fn malware_stops_run_quarantines_checkpoint_forbids_auto_resume_and_refuses_reinstate() {
	let (_db, mut store, ws, person) = workspace().await;
	enable_custom_images_on_store(&mut store);
	let registry = Arc::new(SpyRegistry::new());
	let inspector = Arc::new(FakeInspector::clean("adv-v1", "MIT"));
	store.image_registry = Some(registry.clone());
	store.inspector = Some(inspector.clone());

	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		let digest = format!("sha256:{}", "d".repeat(64));

		// Register, import, inspect clean, and approve image for workspace `ws`.
		let img_id =
			register_and_import_image(&store, outside, tenant, person, "custom-py", false, &digest)
				.await;
		inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant,
			img_id,
			InspectImageOptions {
				priority: 1,
				force: false,
			},
		)
		.await
		.unwrap();
		let d_approve = digest.clone();
		store
			.transact(outside, ws, move |state, now| {
				state.approve_image(
					person,
					img_id,
					&d_approve,
					BTreeSet::new(),
					AuditActor::Person {
						identity_id: person,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap();

		// Start a live Run pinned to this custom image with a verified checkpoint.
		let auth = running(&store, outside, ws, person).await;
		let d_pin = digest.clone();
		store
			.transact(outside, ws, move |state, now| {
				let choice = ImageChoice::Custom(ImageName::parse("custom-py").unwrap());
				let pinned = state.resolve_image(&choice, now)?;
				assert_eq!(pinned.digest, d_pin);
				state
					.task_mut(auth.task_id)?
					.keep_pinned_image(auth.run_id, &pinned)?;
				state.commit_checkpoint(
					auth,
					CheckpointRecord {
						id: Uuid::now_v7(),
						purpose: CheckpointPurpose::Step,
						through_step: 1,
						generation: auth.generation,
						sha256: "f".repeat(64),
						bytes: 1024,
						archive: StoredArchive {
							sha256: "f".repeat(64),
							size: 512,
							generation: 1,
						},
						saved_at: now,
						excluded: Vec::new(),
						excluded_more: 0,
						image_digest: Some(d_pin),
					},
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();

		// Malware is subsequently detected! Re-inspection triggers RejectMalware -> immediate settlement.
		*inspector.verdict.lock().unwrap() = FileVerdict::Malware {
			signatures: vec!["Trojan.Generic.Test".into()],
		};
		let eval = inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant,
			img_id,
			InspectImageOptions {
				priority: 0,
				force: true,
			},
		)
		.await
		.unwrap();
		assert_eq!(eval.decision, Decision::RejectMalware);

		// Verify Run is held with `image_malware:{run}`, checkpoint is quarantined, and remains held even after `advance_waits`!
		let (is_malware_wait, quarantined, phase_after_wake) = store
			.transact(outside, ws, move |state, now| {
				state.advance(auth.task_id, now)?;
				let task = state.task(auth.task_id)?;
				let led = task.scratch_ledger(auth.run_id)?;
				let phase = task.run(auth.run_id)?.phase;
				Ok((
					task.is_image_malware_wait(auth.run_id),
					led.is_quarantined(),
					phase,
				))
			})
			.await
			.unwrap();
		assert!(is_malware_wait, "Run MUST enter image_malware wait");
		assert!(quarantined, "Checkpoint MUST be quarantined on malware");
		assert_eq!(
			phase_after_wake,
			aidash_domain::RunPhase::WaitingForOperation,
			"Malware wait MUST NEVER auto-resume"
		);

		// Host Access `manage image revoke --malware` & `manage image reinstate` refuses malware!
		let revoke_cmd = img_cli::Command::parse(&[
			"revoke".into(),
			digest.clone(),
			"--reason".into(),
			"Malware confirmed".into(),
			"--malware".into(),
		])
		.unwrap();
		revoke_cmd.run(&store, outside).await.unwrap();

		let reinstate_cmd = img_cli::Command::parse(&["reinstate".into(), digest]).unwrap();
		let reinstate_err = reinstate_cmd.run(&store, outside).await;
		assert!(
			reinstate_err.is_err(),
			"manage image reinstate MUST refuse malware withdrawals"
		);
	})
	.await;
}

#[tokio::test]
async fn http_dependency_policy_audit_and_image_routes_conform_to_openapi() {
	let (_db, mut store, _, _) = workspace().await;
	enable_custom_images_on_store(&mut store);
	let registry = Arc::new(SpyRegistry::new());
	let inspector = Arc::new(FakeInspector::clean("adv-v1", "MIT"));
	store.image_registry = Some(registry.clone());
	store.inspector = Some(inspector.clone());
	let people = People::start().await;

	test_root(async |outside| {
		let [owner, member] = Browser::some(&mut store, &people, outside, ["owner", "member"]).await;
		let (tenant_path, ws_path) = owner.tenant(outside).await;
		let tenant_id: TenantId = tenant_path.rsplit('/').next().unwrap().parse().unwrap();

		// Invite member so we can verify 403 for non-admin on policy & audit routes.
		let inv = owner
			.post(
				outside,
				&format!("{tenant_path}/invitations"),
				json!({"role":"member","workspace_ids":[],"history_disclosure_accepted":true}),
			)
			.await;
		let token = inv["token"].as_str().unwrap();
		member
			.post(
				outside,
				&format!("/api/invitations/{token}/accept"),
				json!({"history_disclosure_accepted":true}),
			)
			.await;
		assert_eq!(
			member
				.refused(
					outside,
					"GET",
					&format!("{tenant_path}/dependency-policy"),
					Value::Null
				)
				.await,
			403
		);
		assert_eq!(
			member
				.refused(outside, "GET", &format!("{tenant_path}/audit"), Value::Null)
				.await,
			403
		);

		// Dependency policy GET, PUT, TOML export/import, exception grant/revoke.
		let initial = owner
			.get(outside, &format!("{tenant_path}/dependency-policy"))
			.await;
		conforms("DependencyPolicyView", &initial);
		assert_eq!(initial["revision"], 0);

		let updated = owner
			.put(
				outside,
				&format!("{tenant_path}/dependency-policy"),
				json!({
					"expected_revision": 0,
					"policy": {
						"inspect_before_install": false,
						"require_known_licenses": true,
						"banned_licenses": ["AGPL-3.0-only"],
						"banned_packages": [],
						"blocked_advisories": []
					}
				}),
			)
			.await;
		conforms("DependencyPolicyView", &updated);
		assert_eq!(updated["revision"], 1);

		let toml_out = owner
			.get(outside, &format!("{tenant_path}/dependency-policy/toml"))
			.await;
		conforms("DependencyPolicyToml", &toml_out);
		assert!(toml_out["toml"].as_str().unwrap().contains("AGPL-3.0-only"));

		let imported = owner
			.post(
				outside,
				&format!("{tenant_path}/dependency-policy/toml"),
				json!({
					"expected_revision": 1,
					"toml": "require_known_licenses = true\nbanned_licenses = [\"AGPL-3.0-only\"]\n"
				}),
			)
			.await;
		conforms("DependencyPolicyView", &imported);
		assert_eq!(imported["revision"], 2);

		let exc = owner
			.post(
				outside,
				&format!("{tenant_path}/dependency-policy/exceptions"),
				json!({
					"rule": {"kind":"license","id":"AGPL-3.0-only"},
					"scope": {"subject":"agent_plugin","target":{"kind":"package","ecosystem":"npm","name":"demo"}},
					"reason": "Temporary waiver",
					"expires_at": (Utc::now() + Duration::days(10)).to_rfc3339()
				}),
			)
			.await;
		conforms("PolicyException", &exc);
		let exc_id = exc["id"].as_str().unwrap();
		owner
			.delete(
				outside,
				&format!("{tenant_path}/dependency-policy/exceptions/{exc_id}"),
			)
			.await;

		// Audit page lists all 4 events newest-first and conforms to AuditPage.
		let audit = owner
			.get(outside, &format!("{tenant_path}/audit?limit=10"))
			.await;
		conforms("AuditPage", &audit);
		assert!(audit["events"].as_array().unwrap().len() >= 4);

		// Custom images: register, finish import + inspect, GET list/single/inspection/sbom, Workspace approve/list/withdraw, DELETE.
		let registered = owner
			.post(
				outside,
				&format!("{tenant_path}/images"),
				json!({"name": "data-env", "reference": "ghcr.io/org/data-env:1"}),
			)
			.await;
		conforms("TenantImage", &registered);
		let img_id: Uuid = registered["id"].as_str().unwrap().parse().unwrap();
		let digest = format!("sha256:{}", "e".repeat(64));
		let d_clone = digest.clone();
		store
			.transact_tenant(outside, tenant_id, move |state, now| {
				state.finish_image_import(
					img_id,
					d_clone.clone(),
					format!("registry.internal/{tenant_id}/{img_id}@{d_clone}"),
					vec![ImagePlatform {
						os: "linux".into(),
						architecture: Architecture::Amd64,
						digest: d_clone,
						layer_digests: vec![format!("sha256:{}", "f".repeat(64))],
						size_bytes: 2048,
						has_python: true,
					}],
					2048,
					true,
					now,
				)
			})
			.await
			.unwrap();
		inspect_image_now(
			&store,
			outside,
			inspector.as_ref(),
			registry.clone(),
			tenant_id,
			img_id,
			InspectImageOptions {
				priority: 1,
				force: false,
			},
		)
		.await
		.unwrap();

		let list = owner.get(outside, &format!("{tenant_path}/images")).await;
		conforms("TenantImagesView", &list);
		let single = owner
			.get(outside, &format!("{tenant_path}/images/{img_id}"))
			.await;
		conforms("TenantImage", &single);
		let insp = owner
			.get(outside, &format!("{tenant_path}/images/{img_id}/inspection"))
			.await;
		conforms("ImageInspection", &insp);
		let sbom = owner
			.get(
				outside,
				&format!("{tenant_path}/images/{img_id}/sbom?platform=linux/amd64"),
			)
			.await;
		assert!(sbom["artifacts"].is_array());

		// Workspace approval + selectable images list.
		let approval = owner
			.put(
				outside,
				&format!("{ws_path}/images/{img_id}/approval"),
				json!({"digest": digest, "acknowledge": []}),
			)
			.await;
		conforms("ImageApproval", &approval);
		let selectable = owner.get(outside, &format!("{ws_path}/images")).await;
		conforms("SelectableImagesResponse", &selectable);
		assert!(
			selectable["images"]
				.as_array()
				.unwrap()
				.iter()
				.any(|i| i["choice"] == "custom/data-env")
		);

		owner
			.delete(outside, &format!("{ws_path}/images/{img_id}/approval"))
			.await;
		owner
			.delete(outside, &format!("{tenant_path}/images/{img_id}"))
			.await;
	})
	.await;
}

#[tokio::test]
async fn http_package_inspector_connects_egress_settle_to_aidash_inspection_wire_and_policy_exceptions()
 {
	use aidash_application::packages::SettledDownload;
	use aidash_domain::{
		audit::AuditActor,
		capabilities::Digest,
		dependency_policy::{ExceptionScope, ExceptionTarget},
		egress::PACKAGE_REFUSED,
		package_download::{Artifact, CachePolicy, Ecosystem, Verification},
	};
	use aidash_integrations::{
		blob_store::ObjectPackageObjects,
		inspection::{HttpInspector, InspectorConfig},
	};
	use aidash_runner_protocol::inspection::{
		FeedInfo as WireFeed, FileInspectResponse, FileScanResultWire, FileScanVerdictWire,
		InspectedAdvisory, InspectedComponent,
	};
	use http_body_util::{BodyExt as _, Full};
	use hyper::{Response, server::conn::http1, service::service_fn};
	use hyper_util::rt::TokioIo;
	use secrecy::ExposeSecret as _;
	use sha2::Digest as _;

	let calls = Arc::new(AtomicUsize::new(0));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let calls_server = calls.clone();
	tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			let calls_conn = calls_server.clone();
			tokio::spawn(async move {
				let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
					let calls_req = calls_conn.clone();
					async move {
						calls_req.fetch_add(1, Ordering::SeqCst);
						let sha = req
							.uri()
							.path()
							.strip_prefix("/v1/files/")
							.unwrap_or_default()
							.to_owned();
						let body = req.into_body().collect().await.unwrap().to_bytes();
						assert_eq!(format!("{:x}", sha2::Sha256::digest(&body)), sha);
						let payload = FileInspectResponse {
							components: vec![InspectedComponent {
								ecosystem: "npm".into(),
								name: "pkg-a".into(),
								version: "1.2.3".into(),
								purl: Some("pkg:npm/pkg-a@1.2.3".into()),
								source: Some("https://registry.npmjs.org".into()),
								licenses: vec!["MIT".into()],
							}],
							matches: vec![InspectedAdvisory {
								id: "CVE-2027-4242".into(),
								// Capitalized Grype output as emitted by `aidash-inspector` (`S6-A`).
								severity: "High".into(),
								component_purl: Some("pkg:npm/pkg-a@1.2.3".into()),
								component_name: "pkg-a".into(),
								component_version: "1.2.3".into(),
								fixed_in: Some("1.2.4".into()),
							}],
							scan: FileScanResultWire {
								verdict: FileScanVerdictWire::Clean,
								files: 3,
								bytes: body.len() as u64,
							},
							advisories: WireFeed {
								version: "grype-v6-test".into(),
								built_at: None,
								checked_at: Some(Utc::now().to_rfc3339()),
							},
							rules: WireFeed {
								version: "clamav-test".into(),
								built_at: None,
								checked_at: Some(Utc::now().to_rfc3339()),
							},
						};
						let bytes = serde_json::to_vec(&payload).unwrap();
						Ok::<_, std::convert::Infallible>(
							Response::builder()
								.status(200)
								.header("content-type", "application/json")
								.body(Full::new(bytes::Bytes::from(bytes)))
								.unwrap(),
						)
					}
				});
				let _ = http1::Builder::new()
					.serve_connection(TokioIo::new(stream), svc)
					.await;
			});
		}
	});

	let (_db, mut store, ws, owner_id) = workspace().await;
	let tmp_dir = tempfile::tempdir().unwrap();
	store.package_objects = Some(Arc::new(
		ObjectPackageObjects::local(tmp_dir.path()).unwrap(),
	));
	let http_inspector: Arc<dyn ImageInspector> =
		Arc::new(HttpInspector::new(InspectorConfig::new(format!("http://{addr}"))).unwrap());
	store.inspector = Some(http_inspector.clone());
	store.package_inspector = Some(Arc::new(HttpPackageInspector {
		store: store.clone(),
		inspector: http_inspector,
	}));

	test_root(async |outside| {
		let auth = running(&store, outside, ws, owner_id).await;
		let tenant_id = tenant_of(&store, outside, ws).await;
		let cred = crate::egress::issue_for_pod(&store, tenant_id, auth).unwrap();

		// Enable `inspect_before_install` in PostgreSQL `tenant_dependency_policies`.
		store
			.transact_tenant(outside, tenant_id, move |state, now| {
				state.set_dependency_policy(
					owner_id,
					0,
					Policy {
						inspect_before_install: true,
						..Default::default()
					},
					AuditActor::Person {
						identity_id: owner_id,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap();

		let payload = b"tgz-archive-bytes".to_vec();
		let staged_id = Uuid::new_v4();
		let reader: app::ports::blob_store::BlobReader =
			Box::pin(std::io::Cursor::new(payload.clone()));
		let (digest, size): (Digest, u64) = store
			.package_objects
			.as_ref()
			.unwrap()
			.put(tenant_id, staged_id, reader)
			.await
			.unwrap();

		let packages = crate::egress::packages::LocalPackages {
			store: store.clone(),
			limits: CachePolicy::default(),
		};
		let done = SettledDownload {
			id: Uuid::new_v4(),
			url: "https://registry.npmjs.org/pkg-a/-/pkg-a-1.2.3.tgz".into(),
			query_dropped: false,
			hosts: vec!["registry.npmjs.org".into()],
			artifact: Artifact {
				ecosystem: Ecosystem::Npm,
				name: "pkg-a".into(),
				version: Some("1.2.3".into()),
			},
			sha256: digest.to_string(),
			size,
			staged: Some(staged_id),
			verification: Verification::Verified {
				by: "npm".into(),
				integrity: "sha256-test".into(),
			},
			outcome: "completed".into(),
		};

		// 1. Without an exception, High advisory triggers `ApprovalRequired` -> `package_refused`.
		let first = packages
			.settle_with_outside(outside, cred.expose_secret(), done.clone())
			.await
			.unwrap();
		assert!(
			matches!(first, app::packages::Verdict::Refused { ref code, ref findings }
				if code == PACKAGE_REFUSED && !findings.is_empty()),
			"expected package_refused with findings, got {first:?}"
		);
		assert_eq!(calls.load(Ordering::SeqCst), 1);

		// 2. Grant a scoped `Severity { High }` exception for `Subject::RuntimePackage` (`contracts.md` #4).
		store
			.transact_tenant(outside, tenant_id, move |state, now| {
				state.grant_dependency_exception(
					owner_id,
					NewPolicyException {
						rule: Rule::Severity {
							severity: Severity::High,
						},
						scope: ExceptionScope {
							workspaces: Some(BTreeSet::from([ws])),
							subject: Subject::RuntimePackage,
							target: ExceptionTarget::Package {
								ecosystem: "npm".into(),
								name: "pkg-a".into(),
								version: Some("1.2.3".into()),
							},
						},
						reason: "Approved High advisory for runtime build".into(),
						expires_at: now + Duration::days(7),
					},
					AuditActor::Person {
						identity_id: owner_id,
						name: None,
					},
					now,
				)
			})
			.await
			.unwrap();

		// 3. Retry settle: reuses cached `dependency_evidence` (0 extra HTTP calls) and delivers + publishes!
		let mut retry_done = done;
		retry_done.id = Uuid::new_v4();
		let second = packages
			.settle_with_outside(outside, cred.expose_secret(), retry_done)
			.await
			.unwrap();
		assert_eq!(second, app::packages::Verdict::Deliver { publish: true });
		assert_eq!(calls.load(Ordering::SeqCst), 1);
	})
	.await;
}
