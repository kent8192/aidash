//! Dependency & image inspection orchestration, background evidence refresher,
//! OCI import worker, and image upkeep services (ADR 0295).

use crate::{
	Error, Result, Store, database,
	database::scope::{DatabaseScope, SystemScan},
	models::*,
	store::{
		clock,
		registry::{files_of, image_from_row, write_audit_events},
		tenants,
	},
};
use aidash_application::{
	self as app, OutsideTx,
	images::{
		InspectionFreshness, InspectionLimits, InspectionNeed, MonthlyInspectionUsage,
		RegistrationAdmission, admit_registration, feeds_are_stale, next_need,
	},
	ports::{
		TenantRepository as _, WorkspaceRepository as _,
		inspection::{
			FeedInfo, ImageBlobs, ImageInspectionResult, ImageInspector, ImageRegistry,
			ImportRequest, InspectImageRequest, PlatformTarget,
		},
		tools::SessionScope,
	},
	registry::IMAGE_IMPORT,
};
use aidash_domain::{
	AuditEvent, TenantId, WorkspaceId,
	audit::{AuditAction, AuditActor},
	custom_image::{ImageSource, ImageStatus, TenantImage},
	dependency_policy::{
		Decision, EvalContext, Evaluation, Evidence, FileScan, FileVerdict, Inventory, Subject,
	},
	ids::ConnectionId,
};
use aidash_integrations::image_registry::auth::{RegistryCredentialSource, RegistrySecret};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::orm::Model;
use serde::{Deserialize, Serialize};
use serde_json::{Map, from_value, json, to_value};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
	time::Duration as StdDuration,
};
use tokio::sync::watch;
use uuid::Uuid;

const POLL_INTERVAL: StdDuration = StdDuration::from_secs(15);
const IMPORT_BACKOFF_MINUTES: [i64; 4] = [1, 5, 15, 60];
const MAX_IMPORT_ATTEMPTS: i32 = 5;
const BATCH_LIMIT: usize = 64;

/// Reserved nil Workspace ID used in `BlobStore` for shared public image SBOMs (`IN.md`).
pub(crate) fn public_sbom_workspace() -> WorkspaceId {
	WorkspaceId::from(Uuid::nil())
}

/// Stored OCI blob reader feeding [`ImageInspector::inspect_image`] from the Deployment registry.
pub(crate) struct StoreImageBlobs {
	pub registry: Arc<dyn ImageRegistry>,
	pub stored_reference: String,
}

#[async_trait]
impl ImageBlobs for StoreImageBlobs {
	async fn read_blob(&self, outside: &mut OutsideTx, digest: &str) -> app::Result<Vec<u8>> {
		self.registry
			.blob(outside, &self.stored_reference, digest)
			.await
	}
}

/// Adapts [`ImageInspector::inspect_file`] (`aidash-inspection/1`) to the Egress gateway's
/// [`aidash_application::packages::PackageInspector`] port, caching policy-free [`Evidence`]
/// by `(tenant_id, runtime_package, sha256)` in `dependency_evidence` (`EG6`–`EG8`, `PO7`).
pub(crate) struct HttpPackageInspector {
	pub store: Store,
	pub inspector: Arc<dyn ImageInspector>,
}

#[async_trait]
impl app::packages::PackageInspector for HttpPackageInspector {
	async fn inspect(
		&self,
		tenant: TenantId,
		artifact: &aidash_domain::package_download::Artifact,
		sha256: &aidash_domain::capabilities::Digest,
		mut body: app::ports::blob_store::BlobReader,
	) -> app::Result<Evidence> {
		use tokio::io::AsyncReadExt as _;
		const MAX_PACKAGE_BYTES: usize = 2 * (1 << 30);

		let store = self.store.clone();
		let inspector = self.inspector.clone();
		let sha_hex = sha256.to_string();
		let artifact = artifact.clone();

		let mut bytes = Vec::new();
		let mut chunk = [0u8; 64 * 1024];
		loop {
			let n = body
				.read(&mut chunk)
				.await
				.map_err(|e| app::Error::Port(Box::new(e)))?;
			if n == 0 {
				break;
			}
			if bytes.len().saturating_add(n) > MAX_PACKAGE_BYTES {
				return Err(app::Error::Invalid(
					"package exceeds maximum inspection size".into(),
				));
			}
			bytes.extend_from_slice(&chunk[..n]);
		}

		database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				let now = db_now(&store, outside).await?;
				let subject_str = Subject::RuntimePackage.as_str().to_owned();
				let sha_lookup = sha_hex.clone();
				let cached = store
					.pool
					.atomic_read_only_with(
						outside,
						&DatabaseScope::Tenant(tenant.get()),
						async move |tx| {
							Ok(DependencyEvidence::objects()
								.filter(DependencyEvidence::field_tenant_id().eq(tenant.get()))
								.filter(DependencyEvidence::field_subject().eq(subject_str))
								.filter(DependencyEvidence::field_sha256().eq(sha_lookup))
								.all_with_executor(tx)
								.await?
								.pop())
						},
					)
					.await
					.ok()
					.flatten();
				if let Some(row) = cached
					&& let Ok(ev) = from_value::<Evidence>(row.evidence)
					&& now < ev.evaluated_at + aidash_domain::dependency_policy::EVIDENCE_MAX_AGE
				{
					return Ok(ev);
				}

				let res = inspector.inspect_file(outside, &sha_hex, bytes).await?;
				let mut components = res.components;
				if components.is_empty() {
					components.push(aidash_domain::dependency_policy::Component {
						ecosystem: artifact.ecosystem.as_str().to_owned(),
						name: artifact.name.clone(),
						version: artifact.version.clone().unwrap_or_else(|| "0.0.0".into()),
						purl: None,
						source: None,
						licenses: BTreeSet::from([
							aidash_domain::dependency_policy::UNKNOWN_LICENSE.to_owned(),
						]),
					});
				}
				let malware = matches!(res.scan.verdict, FileVerdict::Malware { .. });
				let complete = matches!(
					res.scan.verdict,
					FileVerdict::Clean | FileVerdict::Malware { .. }
				);
				let mut scan = res.scan;
				scan.scanned_at = Some(now);
				let evidence = Evidence {
					subject: Subject::RuntimePackage,
					sha256: sha_hex,
					inventory: Inventory {
						components,
						complete,
					},
					matches: res.matches,
					malware,
					scan: Some(scan),
					evaluated_at: now,
					recalled: None,
				};
				let _ =
					evaluate_and_record_evidence(&store, outside, tenant, None, &evidence).await;
				Ok(evidence)
			})
		})
		.await
		.map_err(|e| app::Error::Internal(e.to_string()))?
	}
}

/// Resolves active `image_import`-only Connection credentials for [`OciImageRegistry`].
pub(crate) struct StoreRegistryCredentials {
	pub store: Store,
}

#[async_trait]
impl RegistryCredentialSource for StoreRegistryCredentials {
	async fn resolve(
		&self,
		outside: &mut OutsideTx,
		tenant_id: TenantId,
		connection_id: ConnectionId,
	) -> app::Result<RegistrySecret> {
		let (destinations, account) = self
			.store
			.read_tenant(outside, tenant_id, move |state, _| {
				let conn = state.registry.connection(connection_id)?;
				if !conn.is_active() {
					return Err(app::Error::Invalid(
						"Registry Connection is not active".into(),
					));
				}
				if conn.scope.operations.len() != 1 || !conn.scope.operations.contains(IMAGE_IMPORT)
				{
					return Err(app::Error::Invalid(
						"Connection must allow only the `image_import` operation".into(),
					));
				}
				Ok((conn.scope.destinations.clone(), conn.account.clone()))
			})
			.await?;
		let first_dest = destinations
			.iter()
			.next()
			.cloned()
			.ok_or_else(|| app::Error::Invalid("Connection has no destinations".into()))?;
		let (_, secret) = crate::identity::credential(
			&self.store,
			outside,
			tenant_id,
			connection_id,
			&first_dest,
		)
		.await?;
		Ok(RegistrySecret {
			destinations,
			username: account,
			secret,
		})
	}
}

/// Persisted policy-free inspection payload inside `public_image_inspections` and
/// `tenant_image_inspections`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct StoredImageEvidence {
	pub platforms: Vec<StoredPlatformEvidence>,
	#[serde(default)]
	pub advisories: Option<FeedInfo>,
	#[serde(default)]
	pub rules: Option<FeedInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredPlatformEvidence {
	pub os: String,
	pub arch: String,
	pub sbom_sha256: String,
	pub sbom_bytes: u64,
	#[serde(default)]
	pub components: Vec<aidash_domain::dependency_policy::Component>,
	#[serde(default)]
	pub matches: Vec<aidash_domain::dependency_policy::AdvisoryMatch>,
	pub scan: FileScan,
}

impl StoredImageEvidence {
	pub fn to_domain_evidence(
		&self,
		subject: Subject,
		digest: &str,
		evaluated_at: DateTime<Utc>,
	) -> Evidence {
		let mut components = Vec::new();
		let mut matches = Vec::new();
		let mut malware = false;
		let mut incomplete: Option<String> = None;
		let mut total_files = 0u64;
		let mut total_bytes = 0u64;
		let mut signatures = Vec::new();

		for p in &self.platforms {
			components.extend(p.components.iter().cloned());
			matches.extend(p.matches.iter().cloned());
			total_files = total_files.saturating_add(p.scan.files);
			total_bytes = total_bytes.saturating_add(p.scan.bytes);
			match &p.scan.verdict {
				FileVerdict::Malware { signatures: sigs } => {
					malware = true;
					signatures.extend(sigs.iter().cloned());
				}
				FileVerdict::Incomplete { reason } => {
					if incomplete.is_none() {
						incomplete = Some(reason.clone());
					}
				}
				FileVerdict::NotScanned => {
					if incomplete.is_none() {
						incomplete = Some("file scan has not completed".into());
					}
				}
				FileVerdict::Clean => {}
			}
		}

		let verdict = if malware {
			FileVerdict::Malware { signatures }
		} else if let Some(reason) = incomplete {
			FileVerdict::Incomplete { reason }
		} else {
			FileVerdict::Clean
		};

		Evidence {
			subject,
			sha256: digest.to_owned(),
			inventory: Inventory {
				components,
				complete: !self.platforms.is_empty(),
			},
			matches,
			malware,
			scan: Some(FileScan {
				verdict,
				rules_version: self.rules.as_ref().map(|r| r.version.clone()),
				scanned_at: self
					.platforms
					.iter()
					.filter_map(|p| p.scan.scanned_at)
					.min(),
				files: total_files,
				bytes: total_bytes,
			}),
			evaluated_at,
			recalled: None,
		}
	}

	pub fn overall_verdict_str(&self) -> &'static str {
		if self
			.platforms
			.iter()
			.any(|p| matches!(p.scan.verdict, FileVerdict::Malware { .. }))
		{
			"malware"
		} else if self
			.platforms
			.iter()
			.any(|p| matches!(p.scan.verdict, FileVerdict::Incomplete { .. }))
		{
			"incomplete"
		} else if self.platforms.is_empty()
			|| self
				.platforms
				.iter()
				.any(|p| matches!(p.scan.verdict, FileVerdict::NotScanned))
		{
			"not_scanned"
		} else {
			"clean"
		}
	}
}

/// Read the authoritative PostgreSQL clock so persisted evidence and freshness timestamps
/// never skew ahead of `clock(tx)` across container or pod boundaries.
async fn db_now(store: &Store, outside: &mut OutsideTx) -> Result<DateTime<Utc>> {
	store
		.pool
		.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| clock(tx).await)
		.await
}

/// Evaluate policy-free [`Evidence`] under a Tenant's current [`DependencyPolicy`], store the
/// result in `dependency_evidence`, and append a `dependency.decision` audit event ONLY when
/// the decision for `(subject, sha256)` changes (`PO.md`).
pub(crate) async fn evaluate_and_record_evidence(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	workspace: Option<WorkspaceId>,
	evidence: &Evidence,
) -> app::Result<Evaluation> {
	let subject_str = evidence.subject.as_str().to_owned();
	let sha256 = evidence.sha256.clone();
	let mut ev_clone = evidence.clone();
	store
		.in_tenant(outside, tenant, async |tx| {
			let (state, now) = tenants::load(tx, tenant).await?;
			ev_clone.evaluated_at = now;
			let policy = &state.registry.dependencies;
			let eval = policy.evaluate(&ev_clone, EvalContext { workspace, now });
			let policy_sha = policy.policy_sha256();
			let existing = DependencyEvidence::objects()
				.filter(DependencyEvidence::field_tenant_id().eq(tenant.get()))
				.filter(DependencyEvidence::field_subject().eq(subject_str.clone()))
				.filter(DependencyEvidence::field_sha256().eq(sha256.clone()))
				.all_with_executor(tx)
				.await?
				.pop();
			let decision_changed = existing
				.as_ref()
				.is_none_or(|row| row.decision != eval.decision.as_str());
			let row = DependencyEvidence {
				tenant_id: tenant.get(),
				subject: subject_str.clone(),
				sha256: sha256.clone(),
				evidence: to_value(&ev_clone)?,
				decision: eval.decision.as_str().to_owned(),
				findings: to_value(&eval.findings)?,
				policy_sha256: policy_sha,
				evaluated_at: ev_clone.evaluated_at,
				valid_until: eval.valid_until,
				claimed_until: None,
			};
			if existing.is_some() {
				row.put(tx).await?;
			} else {
				row.add(tx).await?;
			}
			if decision_changed {
				let event = AuditEvent::record(
					tenant,
					workspace,
					AuditActor::System {
						name: Some("dependency-policy".into()),
					},
					AuditAction::DependencyDecision,
					json!({ "kind": subject_str, "digest": sha256 }),
					Map::from_iter([
						("decision".into(), json!(eval.decision.as_str())),
						("finding_count".into(), json!(eval.findings.len())),
					]),
					now,
				)?;
				write_audit_events(tx, tenant, &[event]).await?;
			}
			Ok(eval)
		})
		.await
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InspectImageOptions {
	pub(crate) priority: i32,
	pub(crate) force: bool,
}

/// Inspect one registered custom image (`is_public` selects global vs Tenant-private evidence),
/// evaluate against the Tenant's policy, apply Personal Tenant `approve_for` auto-approval on
/// clean `Allow`, and immediately settle Workspaces + stop Pods on malware (`IM25`, `IM26`, `IM39`).
pub(crate) async fn inspect_image_now(
	store: &Store,
	outside: &mut OutsideTx,
	inspector: &dyn ImageInspector,
	registry: Arc<dyn ImageRegistry>,
	tenant_id: TenantId,
	image_id: Uuid,
	options: InspectImageOptions,
) -> app::Result<Evaluation> {
	let InspectImageOptions { priority, force } = options;
	let image: TenantImage = store
		.read_tenant(outside, tenant_id, move |state, _| {
			state
				.registry
				.images
				.get(&image_id)
				.cloned()
				.ok_or_else(|| app::Error::NotFound("Image".into()))
		})
		.await?;
	let digest = image
		.digest
		.clone()
		.ok_or_else(|| app::Error::Conflict("Image has not resolved a digest yet".into()))?;
	let stored_reference = image
		.stored_reference
		.clone()
		.ok_or_else(|| app::Error::Conflict("Image has not been imported yet".into()))?;

	// For public images, reuse fresh shared public evidence when available (`IM39`).
	let mut stored_evidence: Option<(StoredImageEvidence, DateTime<Utc>)> = None;
	if image.is_public && !force {
		let existing = store
			.pool
			.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
				let now = clock(tx).await?;
				let row = PublicImageInspections::objects()
					.filter(PublicImageInspections::field_digest().eq(digest.clone()))
					.all_with_executor(tx)
					.await?
					.pop();
				Ok::<_, Error>((row, now))
			})
			.await?;
		if let (Some(row), now) = existing
			&& row.scan_verdict != "not_scanned"
			&& row
				.matched_at
				.is_some_and(|at| at <= now && now - at < Duration::hours(24))
		{
			let ev: StoredImageEvidence = from_value(row.evidence).unwrap_or_default();
			stored_evidence = Some((ev, row.matched_at.unwrap_or(now)));
		}
	}

	let (evidence_doc, evaluated_at) = if let Some(reused) = stored_evidence {
		reused
	} else {
		let targets: Vec<PlatformTarget> = image
			.platforms
			.iter()
			.map(|p| PlatformTarget {
				os: p.os.clone(),
				arch: p.architecture.as_str().to_owned(),
				manifest_digest: p.digest.clone(),
				layer_digests: p.layer_digests.clone(),
			})
			.collect();
		let blobs = StoreImageBlobs {
			registry,
			stored_reference,
		};
		let result: ImageInspectionResult = inspector
			.inspect_image(
				outside,
				InspectImageRequest {
					operation: Uuid::now_v7(),
					image_digest: digest.clone(),
					platforms: targets,
					files: true,
					inventory: true,
					priority,
				},
				&blobs,
			)
			.await?;
		let sbom_ws = if image.is_public {
			public_sbom_workspace()
		} else {
			files_of(tenant_id)
		};
		let mut sbom_keys = BTreeMap::new();
		let mut stored_platforms = Vec::new();
		for p in result.platforms {
			if let Some(sbom_bytes) = p.sbom_json {
				let kept = outside
					.exclusive(async || {
						store
							.blobs
							.put_stream(sbom_ws, Box::pin(std::io::Cursor::new(sbom_bytes)))
							.await
					})
					.await?;
				sbom_keys.insert(format!("{}/{}", p.os, p.arch), kept.digest.to_string());
			}
			stored_platforms.push(StoredPlatformEvidence {
				os: p.os,
				arch: p.arch,
				sbom_sha256: p.sbom_sha256,
				sbom_bytes: p.sbom_bytes,
				components: p.components,
				matches: p.matches,
				scan: p.scan,
			});
		}
		let doc = StoredImageEvidence {
			platforms: stored_platforms,
			advisories: Some(result.advisories.clone()),
			rules: Some(result.rules.clone()),
		};
		let verdict = doc.overall_verdict_str().to_owned();
		let adv_ver = Some(result.advisories.version.clone());
		let rules_ver = Some(result.rules.version.clone());
		let ev_json = to_value(&doc)?;
		let sbom_json = to_value(&sbom_keys)?;

		let recorded_at = if image.is_public {
			store
				.pool
				.atomic_with(outside, &DatabaseScope::Global, async |tx| {
					let now = clock(tx).await?;
					let existing = PublicImageInspections::objects()
						.filter(PublicImageInspections::field_digest().eq(digest.clone()))
						.all_with_executor(tx)
						.await?
						.pop();
					let row = PublicImageInspections {
						digest: digest.clone(),
						advisories_version: adv_ver.clone(),
						rules_version: rules_ver.clone(),
						scan_verdict: verdict.clone(),
						evidence: ev_json.clone(),
						sbom_keys: sbom_json.clone(),
						matched_at: Some(now),
						scanned_at: Some(now),
						claimed_until: None,
						created_at: existing.as_ref().map_or(now, |r| r.created_at),
						updated_at: now,
					};
					if existing.is_some() {
						row.put(tx).await?;
					} else {
						row.add(tx).await?;
					}
					Ok::<_, Error>(now)
				})
				.await?
		} else {
			store
				.in_tenant(outside, tenant_id, async |tx| {
					let now = clock(tx).await?;
					let existing = TenantImageInspections::objects()
						.filter(TenantImageInspections::field_tenant_id().eq(tenant_id.get()))
						.filter(TenantImageInspections::field_digest().eq(digest.clone()))
						.all_with_executor(tx)
						.await?
						.pop();
					let row = TenantImageInspections {
						tenant_id: tenant_id.get(),
						digest: digest.clone(),
						advisories_version: adv_ver.clone(),
						rules_version: rules_ver.clone(),
						scan_verdict: verdict.clone(),
						evidence: ev_json.clone(),
						sbom_keys: sbom_json.clone(),
						matched_at: Some(now),
						scanned_at: Some(now),
						claimed_until: None,
						created_at: existing.as_ref().map_or(now, |r| r.created_at),
						updated_at: now,
					};
					if existing.is_some() {
						row.put(tx).await?;
					} else {
						row.add(tx).await?;
					}
					Ok(now)
				})
				.await?
		};
		(doc, recorded_at)
	};

	let domain_evidence =
		evidence_doc.to_domain_evidence(Subject::CustomImage, &digest, evaluated_at);
	let (evaluation, needs_settle, approve_for, registered_by) = apply_image_evaluation(
		store,
		outside,
		tenant_id,
		image_id,
		&digest,
		&domain_evidence,
	)
	.await?;

	// Personal Tenant one-action register+approve on clean Allow (`IM25`).
	if evaluation.decision == Decision::Allow
		&& evaluation.high_ids.is_empty()
		&& !approve_for.is_empty()
	{
		for ws in approve_for {
			let d = digest.clone();
			let _ = store
				.transact(outside, ws, move |state, now| {
					state.approve_image(
						registered_by,
						image_id,
						&d,
						BTreeSet::new(),
						AuditActor::Person {
							identity_id: registered_by,
							name: None,
						},
						now,
					)?;
					Ok(())
				})
				.await;
		}
	}

	if needs_settle {
		store.settle_tenant(outside, tenant_id).await?;
		stop_withdrawn_pods_for_tenant(store, outside, tenant_id).await?;
	}
	Ok(evaluation)
}

async fn apply_image_evaluation(
	store: &Store,
	outside: &mut OutsideTx,
	tenant_id: TenantId,
	image_id: Uuid,
	digest: &str,
	evidence: &Evidence,
) -> app::Result<(
	Evaluation,
	bool,
	BTreeSet<WorkspaceId>,
	aidash_domain::ids::IdentityId,
)> {
	let digest_owned = digest.to_owned();
	let ev_clone = evidence.clone();
	store
		.in_tenant(outside, tenant_id, async |tx| {
			let (mut state, now) = tenants::load(tx, tenant_id).await?;
			let before = state.clone();
			let eval = state.registry.dependencies.evaluate(
				&ev_clone,
				EvalContext {
					workspace: None,
					now,
				},
			);
			let policy_sha = state.registry.dependencies.policy_sha256();
			let needs_settle = state.record_image_evaluation(image_id, &eval, now)?;
			let (approve_for, registered_by) = state
				.registry
				.images
				.get(&image_id)
				.map(|img| (img.approve_for.clone(), img.registered_by))
				.ok_or_else(|| Error::NotFound("Image".into()))?;
			tenants::save(tx, &before, &state, now).await?;

			let existing = TenantImageDecisions::objects()
				.filter(TenantImageDecisions::field_tenant_id().eq(tenant_id.get()))
				.filter(TenantImageDecisions::field_image_id().eq(image_id))
				.filter(TenantImageDecisions::field_digest().eq(digest_owned.clone()))
				.all_with_executor(tx)
				.await?
				.pop();
			let decision_row = TenantImageDecisions {
				tenant_id: tenant_id.get(),
				image_id,
				digest: digest_owned.clone(),
				decision: eval.decision.as_str().to_owned(),
				findings: to_value(&eval.findings)?,
				high_ids: to_value(&eval.high_ids)?,
				policy_sha256: policy_sha,
				evaluated_at: now,
				valid_until: eval.valid_until,
			};
			if existing.is_some() {
				decision_row.put(tx).await?;
			} else {
				decision_row.add(tx).await?;
			}
			Ok((eval, needs_settle, approve_for, registered_by))
		})
		.await
}

/// Rematch an already-inspected image against updated advisories using ONLY its stored SBOMs
/// (never fetches image bytes from source or stored registries, `IN2`/`IN5`).
pub(crate) async fn rematch_image_from_sbom(
	store: &Store,
	outside: &mut OutsideTx,
	inspector: &dyn ImageInspector,
	is_public: bool,
	tenant_id: Option<TenantId>,
	digest: &str,
) -> app::Result<bool> {
	let sbom_ws = if is_public {
		public_sbom_workspace()
	} else {
		files_of(tenant_id.ok_or_else(|| app::Error::Invalid("Missing tenant_id".into()))?)
	};
	let (mut doc, sbom_keys): (StoredImageEvidence, BTreeMap<String, String>) = if is_public {
		let row = store
			.pool
			.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
				Ok::<_, Error>(
					PublicImageInspections::objects()
						.filter(PublicImageInspections::field_digest().eq(digest.to_owned()))
						.all_with_executor(tx)
						.await?
						.pop(),
				)
			})
			.await?;
		let Some(row) = row else {
			return Ok(false);
		};
		(
			from_value(row.evidence).unwrap_or_default(),
			from_value(row.sbom_keys).unwrap_or_default(),
		)
	} else {
		let tid = tenant_id.unwrap();
		let row = store
			.look_at_tenant(outside, tid, async |tx| {
				Ok(TenantImageInspections::objects()
					.filter(TenantImageInspections::field_tenant_id().eq(tid.get()))
					.filter(TenantImageInspections::field_digest().eq(digest.to_owned()))
					.all_with_executor(tx)
					.await?
					.pop())
			})
			.await?;
		let Some(row) = row else {
			return Ok(false);
		};
		(
			from_value(row.evidence).unwrap_or_default(),
			from_value(row.sbom_keys).unwrap_or_default(),
		)
	};

	if sbom_keys.is_empty() {
		return Ok(false);
	}
	let mut latest_advisories: Option<FeedInfo> = None;
	for plat in &mut doc.platforms {
		let key_name = format!("{}/{}", plat.os, plat.arch);
		let Some(blob_key) = sbom_keys.get(&key_name) else {
			continue;
		};
		let Ok(parsed_key) = blob_key.parse::<aidash_domain::capabilities::Digest>() else {
			continue;
		};
		let sbom_bytes = outside
			.exclusive(async || {
				let Some(mut reader) = store.blobs.get(sbom_ws, parsed_key, None).await? else {
					return Ok::<_, app::Error>(None);
				};
				let mut buf = Vec::new();
				tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut buf)
					.await
					.map_err(|e| app::Error::Port(Box::new(e)))?;
				Ok(Some(buf))
			})
			.await?;
		let Some(sbom_bytes) = sbom_bytes else {
			continue;
		};
		let rematch = inspector.rematch(outside, sbom_bytes).await?;
		plat.matches = rematch.matches;
		latest_advisories = Some(rematch.advisories);
	}

	let recorded_at = if let Some(adv) = latest_advisories {
		doc.advisories = Some(adv.clone());
		let ev_json = to_value(&doc)?;
		if is_public {
			store
				.pool
				.atomic_with(outside, &DatabaseScope::Global, async |tx| {
					let now = clock(tx).await?;
					if let Some(mut row) = PublicImageInspections::objects()
						.filter(PublicImageInspections::field_digest().eq(digest.to_owned()))
						.all_with_executor(tx)
						.await?
						.pop()
					{
						row.advisories_version = Some(adv.version.clone());
						row.evidence = ev_json.clone();
						row.matched_at = Some(now);
						row.claimed_until = None;
						row.updated_at = now;
						row.put(tx).await?;
					}
					Ok::<_, Error>(now)
				})
				.await?
		} else if let Some(tid) = tenant_id {
			store
				.in_tenant(outside, tid, async |tx| {
					let now = clock(tx).await?;
					if let Some(mut row) = TenantImageInspections::objects()
						.filter(TenantImageInspections::field_tenant_id().eq(tid.get()))
						.filter(TenantImageInspections::field_digest().eq(digest.to_owned()))
						.all_with_executor(tx)
						.await?
						.pop()
					{
						row.advisories_version = Some(adv.version.clone());
						row.evidence = ev_json.clone();
						row.matched_at = Some(now);
						row.claimed_until = None;
						row.updated_at = now;
						row.put(tx).await?;
					}
					Ok(now)
				})
				.await?
		} else {
			db_now(store, outside).await?
		}
	} else {
		db_now(store, outside).await?
	};

	// Re-evaluate every active TenantImage matching this digest under each Tenant's policy.
	let affected: Vec<(TenantId, Uuid)> = store
		.pool
		.atomic_read_only_with(
			outside,
			&DatabaseScope::System(SystemScan::DueInspections),
			async |tx| {
				let rows = TenantImages::objects()
					.filter(TenantImages::field_digest().eq(Some(digest.to_owned())))
					.all_with_executor(tx)
					.await?;
				Ok::<_, Error>(
					rows.into_iter()
						.filter(|r| {
							r.removed_at.is_none()
								&& r.is_public == is_public
								&& tenant_id.is_none_or(|t| t.get() == r.tenant_id)
						})
						.map(|r| (r.tenant_id.into(), r.id))
						.collect(),
				)
			},
		)
		.await?;
	let domain_ev = doc.to_domain_evidence(Subject::CustomImage, digest, recorded_at);
	for (tid, img_id) in affected {
		let (_, needs_settle, _, _) =
			apply_image_evaluation(store, outside, tid, img_id, digest, &domain_ev).await?;
		if needs_settle {
			store.settle_tenant(outside, tid).await?;
			stop_withdrawn_pods_for_tenant(store, outside, tid).await?;
		}
	}
	Ok(true)
}

/// Immediately settle every Tenant with live Runs or images referencing `digest` after a
/// Deployment-wide withdrawal (`manage image revoke|retire`), and stop Pods when required.
pub(crate) async fn settle_digest_withdrawal(
	store: &Store,
	outside: &mut OutsideTx,
	digest: &str,
	stop_pods: bool,
) -> app::Result<usize> {
	let affected_workspaces: Vec<(TenantId, WorkspaceId)> = store
		.pool
		.atomic_read_only_with(
			outside,
			&DatabaseScope::System(SystemScan::ImageUpkeep),
			async |tx| {
				let runs = TaskRuns::objects()
					.defer(&["context_state"])
					.filter(TaskRuns::field_image_digest().eq(Some(digest.to_owned())))
					.all_with_executor(tx)
					.await?;
				let mut ws_ids = BTreeSet::new();
				for r in runs {
					if !matches!(
						r.phase.as_str(),
						"retired" | "completed" | "stopped" | "failed"
					) {
						ws_ids.insert(r.workspace_id);
					}
				}
				let mut pairs = Vec::new();
				for ws_id in ws_ids {
					if let Some(tid) = crate::database::scope::workspace_tenant(tx, ws_id).await? {
						pairs.push((tid.into(), ws_id.into()));
					}
				}
				Ok::<_, Error>(pairs)
			},
		)
		.await?;

	let mut tenants_seen = BTreeSet::new();
	for (tid, ws_id) in &affected_workspaces {
		tenants_seen.insert(*tid);
		let _ = store
			.transact(outside, *ws_id, |state, now| {
				state.apply_tenant_changes(now)
			})
			.await;
	}
	if stop_pods {
		for tid in tenants_seen {
			stop_withdrawn_pods_for_tenant(store, outside, tid).await?;
		}
	}
	Ok(affected_workspaces.len())
}

/// Confirm Pod retirement (`discard: true`) for Runs waiting on `image_revoked:` or
/// `image_malware:` whose `pinned_image.stopped_at` is still `None`.
pub(crate) async fn stop_withdrawn_pods_for_tenant(
	store: &Store,
	outside: &mut OutsideTx,
	tenant_id: TenantId,
) -> app::Result<()> {
	let workspaces = store
		.read_tenant(outside, tenant_id, |state, _| {
			Ok(state.workspaces.keys().copied().collect::<Vec<_>>())
		})
		.await?;
	for ws in workspaces {
		stop_withdrawn_pods_for_workspace(store, outside, ws).await?;
	}
	Ok(())
}

async fn stop_withdrawn_pods_for_workspace(
	store: &Store,
	outside: &mut OutsideTx,
	workspace: WorkspaceId,
) -> app::Result<()> {
	let pending: Vec<(
		aidash_domain::TaskId,
		aidash_domain::RunId,
		aidash_domain::ExecutionGeneration,
	)> = store
		.read_workspace(outside, workspace, |state, _| {
			let mut out = Vec::new();
			for (&task_id, task) in &state.tasks {
				for (&run_id, run) in &task.runs {
					if (task.is_image_revoked_wait(run_id) || task.is_image_malware_wait(run_id))
						&& task
							.pinned_image(run_id)?
							.is_some_and(|p| p.stopped_at.is_none())
					{
						out.push((task_id, run_id, run.execution_generation));
					}
				}
			}
			Ok(out)
		})
		.await?;
	for (task_id, run_id, exec_gen) in pending {
		if let Some(runner) = crate::registry::Runner::for_agents(store).await?
			&& let Ok(Some(pod)) = store.find_pod_by_run(outside, run_id).await
		{
			let auth = aidash_domain::RunAuthority {
				workspace_id: workspace,
				task_id,
				run_id,
				generation: exec_gen,
			};
			let lease = crate::registry::pod_lease_for(
				SessionScope::Run(auth),
				pod.pod_generation,
				Utc::now() + Duration::seconds(30),
			);
			let _ = runner
				.http
				.pod(&lease)
				.retire_discard(outside, pod.pod_generation, Some("image_withdrawn"))
				.await;
		}
		let _ = store
			.transact_task(outside, workspace, task_id, move |state, now| {
				state.mark_image_pod_stopped(task_id, run_id, now)
			})
			.await;
	}
	Ok(())
}

/// One pass of the background dependency/image refresher (`IN2`-`IN7`, `PO13`).
pub(crate) async fn refresh_pass(store: &Store, outside: &mut OutsideTx) -> Result<()> {
	let now = db_now(store, outside).await?;
	let recheck_hours = store
		.runner
		.as_ref()
		.map_or(12, crate::registry::Runner::recheck_hours);
	let reserved_slots = store
		.runner
		.as_ref()
		.map_or(1, crate::registry::Runner::reserved_slots);

	// 1. Refresh public & private image inspections if an inspector is configured.
	if let Some(inspector) = &store.inspector {
		match inspector.status(outside).await {
			Ok(status) => {
				if feeds_are_stale(&status, now) {
					tracing::warn!(
						advisories_checked = %status.advisories.checked_at,
						rules_checked = %status.rules.checked_at,
						"Inspector feeds are stale; skipping scheduled rematch so 24h evidence freshness is not falsely extended"
					);
				} else {
					let dormant_days = store.image_settings().dormant_days;
					let routine_slot_available = status.slots.total == 0
						|| status.slots.busy < status.slots.total.saturating_sub(reserved_slots);
					// Collect active (non-dormant) digests first so dormant images pause monitoring (`IM40`).
					let active_digests: BTreeSet<(bool, Option<TenantId>, String)> = store
						.pool
						.atomic_read_only_with(
							outside,
							&DatabaseScope::System(SystemScan::DueInspections),
							async |tx| {
								let live_run_digests: BTreeSet<String> = TaskRuns::objects()
									.defer(&["context_state"])
									.all_with_executor(tx)
									.await?
									.into_iter()
									.filter(|r| {
										!matches!(
											r.phase.as_str(),
											"retired" | "completed" | "stopped" | "failed"
										)
									})
									.filter_map(|r| r.image_digest)
									.collect();
								let imgs =
									TenantImages::objects().all().all_with_executor(tx).await?;
								let mut active = BTreeSet::new();
								for row in imgs {
									if row.removed_at.is_some() {
										continue;
									}
									let Ok(img) = image_from_row(row) else {
										continue;
									};
									let Some(digest) = img.digest.clone() else {
										continue;
									};
									let has_live = live_run_digests.contains(&digest);
									if !img.is_dormant(now, dormant_days, has_live) {
										let tid = (!img.is_public).then_some(img.tenant_id);
										active.insert((img.is_public, tid, digest));
									}
								}
								Ok::<_, Error>(active)
							},
						)
						.await?;

					// Refresh public image inspections due for advisory rematch or file rescan.
					let public_rows = store
						.pool
						.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
							Ok::<_, Error>(
								PublicImageInspections::objects()
									.all()
									.all_with_executor(tx)
									.await?,
							)
						})
						.await?;
					let mut handled = 0usize;
					for row in public_rows {
						if handled >= BATCH_LIMIT {
							break;
						}
						if !active_digests.contains(&(true, None, row.digest.clone())) {
							continue;
						}
						if row.claimed_until.is_some_and(|until| until > now) {
							continue;
						}
						let need = next_need(
							InspectionFreshness {
								advisories_version: row.advisories_version.as_deref(),
								matched_at: row.matched_at,
								rules_version: row.rules_version.as_deref(),
								scanned_at: row.scanned_at,
								scan_verdict: &row.scan_verdict,
							},
							recheck_hours,
							&status,
							now,
						);
						if let Some(need) = need {
							handled += 1;
							match need {
								InspectionNeed::Advisories => {
									let _ = rematch_image_from_sbom(
										store,
										outside,
										inspector.as_ref(),
										true,
										None,
										&row.digest,
									)
									.await;
								}
								InspectionNeed::Files => {
									if !routine_slot_available {
										continue;
									}
									// Rescan stored bytes from Deployment registry (never source registry).
									if let Some(registry) = &store.image_registry
										&& let Ok(Some((tid, img_id))) = find_any_image_for_digest(
											store,
											outside,
											&row.digest,
											true,
										)
										.await
									{
										let _ = inspect_image_now(
											store,
											outside,
											inspector.as_ref(),
											registry.clone(),
											tid,
											img_id,
											InspectImageOptions {
												priority: 2,
												force: true,
											},
										)
										.await;
									}
								}
							}
						}
					}

					// Refresh private Tenant image inspections.
					let private_rows = store
						.pool
						.atomic_read_only_with(
							outside,
							&DatabaseScope::System(SystemScan::DueInspections),
							async |tx| {
								Ok::<_, Error>(
									TenantImageInspections::objects()
										.all()
										.all_with_executor(tx)
										.await?,
								)
							},
						)
						.await?;
					for row in private_rows {
						if handled >= BATCH_LIMIT {
							break;
						}
						let tid: TenantId = row.tenant_id.into();
						if !active_digests.contains(&(false, Some(tid), row.digest.clone())) {
							continue;
						}
						if row.claimed_until.is_some_and(|until| until > now) {
							continue;
						}
						let need = next_need(
							InspectionFreshness {
								advisories_version: row.advisories_version.as_deref(),
								matched_at: row.matched_at,
								rules_version: row.rules_version.as_deref(),
								scanned_at: row.scanned_at,
								scan_verdict: &row.scan_verdict,
							},
							recheck_hours,
							&status,
							now,
						);
						if let Some(need) = need {
							handled += 1;
							match need {
								InspectionNeed::Advisories => {
									let _ = rematch_image_from_sbom(
										store,
										outside,
										inspector.as_ref(),
										false,
										Some(tid),
										&row.digest,
									)
									.await;
								}
								InspectionNeed::Files => {
									if let Some(registry) = &store.image_registry
										&& let Ok(Some((_, img_id))) = find_any_image_for_digest(
											store,
											outside,
											&row.digest,
											false,
										)
										.await
									{
										let _ = inspect_image_now(
											store,
											outside,
											inspector.as_ref(),
											registry.clone(),
											tid,
											img_id,
											InspectImageOptions {
												priority: 2,
												force: true,
											},
										)
										.await;
									}
								}
							}
						}
					}
				}
			}
			Err(err) => {
				tracing::warn!(%err, "Inspector status probe failed during refresh pass");
			}
		}
	}

	// 2. Refresh due `dependency_evidence` rows (Agent Plugins, Marketplace, Scripts) and apply
	// Marketplace recalls (`PO.md`).
	let due_before = now - Duration::hours(recheck_hours);
	let due_evidence = store
		.pool
		.atomic_read_only_with(
			outside,
			&DatabaseScope::System(SystemScan::DueInspections),
			async |tx| {
				let rows = DependencyEvidence::objects()
					.all()
					.all_with_executor(tx)
					.await?;
				Ok::<_, Error>(
					rows.into_iter()
						.filter(|r| {
							r.evaluated_at <= due_before && r.claimed_until.is_none_or(|u| u <= now)
						})
						.take(BATCH_LIMIT)
						.collect::<Vec<_>>(),
				)
			},
		)
		.await?;
	for row in due_evidence {
		let tid: TenantId = row.tenant_id.into();
		let Ok(mut ev) = from_value::<Evidence>(row.evidence) else {
			continue;
		};
		// Check Marketplace recalls if configured for this Tenant.
		if let Ok(client) = crate::registry::plugins::marketplace_client(tid).await
			&& let Ok(recalls) = outside.exclusive(async || client.recalls().await).await
			&& let Some(recall) = recalls.into_iter().find(|r| {
				let plugin_id_str = r.plugin_id.to_string();
				let recall_digest = r.digest.strip_prefix("sha256:").unwrap_or(&r.digest);
				ev.inventory
					.components
					.iter()
					.any(|c| c.name == plugin_id_str && c.version == r.version)
					|| ev.sha256 == recall_digest
			}) {
			ev.recalled = Some(recall.reason);
		}
		ev.evaluated_at = now;
		let _ = evaluate_and_record_evidence(store, outside, tid, None, &ev).await;
	}
	Ok(())
}

async fn find_any_image_for_digest(
	store: &Store,
	outside: &mut OutsideTx,
	digest: &str,
	is_public: bool,
) -> Result<Option<(TenantId, Uuid)>> {
	store
		.pool
		.atomic_read_only_with(
			outside,
			&DatabaseScope::System(SystemScan::DueInspections),
			async |tx| {
				let rows = TenantImages::objects()
					.filter(TenantImages::field_digest().eq(Some(digest.to_owned())))
					.all_with_executor(tx)
					.await?;
				Ok(rows
					.into_iter()
					.find(|r| r.removed_at.is_none() && r.is_public == is_public)
					.map(|r| (r.tenant_id.into(), r.id)))
			},
		)
		.await
}

/// One pass of the background custom image import & upkeep service (`IM13`-`IM40`).
pub(crate) async fn image_upkeep_pass(store: &Store, outside: &mut OutsideTx) -> Result<()> {
	let now = db_now(store, outside).await?;
	let month_key = now.format("%Y-%m").to_string();
	let settings = store.image_settings();
	let limits = store.runner.as_ref().map_or_else(
		InspectionLimits::default,
		crate::registry::Runner::inspection_limits,
	);

	// 1. Process due custom image imports & held registrations.
	if let Some(registry) = &store.image_registry {
		let candidates = store
			.pool
			.atomic_read_only_with(
				outside,
				&DatabaseScope::System(SystemScan::ImageUpkeep),
				async |tx| {
					let rows = TenantImages::objects().all().all_with_executor(tx).await?;
					Ok::<_, Error>(
						rows.into_iter()
							.filter(|r| {
								r.removed_at.is_none()
									&& matches!(r.status.as_str(), "importing" | "held")
									&& r.import_lease_until.is_none_or(|u| u <= now)
									&& r.import_next_attempt_at.is_none_or(|u| u <= now)
							})
							.take(8)
							.collect::<Vec<_>>(),
					)
				},
			)
			.await?;

		for row in candidates {
			let tid: TenantId = row.tenant_id.into();
			let img_id = row.id;
			let claimed: Option<(TenantImage, i32)> = store
				.in_tenant(outside, tid, async |tx| {
					let (mut state, tx_now) = tenants::load(tx, tid).await?;
					let usage_row = TenantInspectionUsage::objects()
						.filter(TenantInspectionUsage::field_tenant_id().eq(tid.get()))
						.filter(TenantInspectionUsage::field_month().eq(month_key.clone()))
						.all_with_executor(tx)
						.await?
						.pop();
					let concurrent = state
						.registry
						.images
						.values()
						.filter(|i| {
							i.removed_at.is_none() && matches!(i.status, ImageStatus::Inspecting)
						})
						.count() as u32;
					let usage = MonthlyInspectionUsage {
						registrations: usage_row
							.as_ref()
							.and_then(|u| u32::try_from(u.registrations).ok())
							.unwrap_or(0),
						bytes: usage_row
							.as_ref()
							.and_then(|u| u64::try_from(u.bytes).ok())
							.unwrap_or(0),
						concurrent,
					};
					match admit_registration(
						usage,
						limits,
						0,
						state.storage_used_bytes,
						settings.storage_quota_bytes,
					) {
						Ok(RegistrationAdmission::Admitted) => {
							let Some(mut db_row) = TenantImages::objects()
								.filter(TenantImages::field_tenant_id().eq(tid.get()))
								.filter(TenantImages::field_id().eq(img_id))
								.all_with_executor(tx)
								.await?
								.pop()
							else {
								return Ok(None);
							};
							if db_row.removed_at.is_some()
								|| db_row.import_lease_until.is_some_and(|u| u > tx_now)
							{
								return Ok(None);
							}
							db_row.status = "importing".into();
							db_row.status_detail = None;
							db_row.import_attempts += 1;
							db_row.import_lease_until = Some(tx_now + Duration::minutes(10));
							let attempt = db_row.import_attempts;
							db_row.put(tx).await?;
							Ok(Some((image_from_row(db_row)?, attempt)))
						}
						Ok(RegistrationAdmission::Held(reason)) => {
							let before = state.clone();
							state.hold_image(img_id, reason)?;
							tenants::save(tx, &before, &state, tx_now).await?;
							if let Some(mut db_row) = TenantImages::objects()
								.filter(TenantImages::field_tenant_id().eq(tid.get()))
								.filter(TenantImages::field_id().eq(img_id))
								.all_with_executor(tx)
								.await?
								.pop()
							{
								db_row.import_next_attempt_at = Some(tx_now + Duration::minutes(5));
								db_row.put(tx).await?;
							}
							Ok(None)
						}
						Err(err) => {
							let before = state.clone();
							state.fail_image_import(img_id, err.to_string(), true, tx_now)?;
							tenants::save(tx, &before, &state, tx_now).await?;
							Ok(None)
						}
					}
				})
				.await?;

			let Some((img, attempt)) = claimed else {
				continue;
			};
			let ImageSource::Registry {
				reference,
				connection_id,
				username,
			} = img.source;
			let import_result = registry
				.import(
					outside,
					ImportRequest {
						tenant_id: tid,
						image_id: img_id,
						reference,
						connection_id,
						username,
						max_image_bytes: settings.max_image_bytes,
						allowed_architectures: store
							.runner
							.as_ref()
							.map(|r| r.allowed_architectures())
							.unwrap_or_else(|| {
								vec![
									aidash_domain::custom_image::Architecture::Amd64,
									aidash_domain::custom_image::Architecture::Arm64,
								]
							}),
					},
				)
				.await;
			match import_result {
				Ok(imported) => {
					let imported_size = imported.size_bytes;
					let finished = store
						.in_tenant(outside, tid, async |tx| {
							let (mut state, tx_now) = tenants::load(tx, tid).await?;
							let before = state.clone();
							state.finish_image_import(
								img_id,
								imported.digest.clone(),
								imported.stored_reference.clone(),
								imported.platforms.clone(),
								imported_size,
								imported.is_public,
								tx_now,
							)?;
							tenants::save(tx, &before, &state, tx_now).await?;
							// Clear import lease & increment monthly inspection usage.
							if let Some(mut db_row) = TenantImages::objects()
								.filter(TenantImages::field_tenant_id().eq(tid.get()))
								.filter(TenantImages::field_id().eq(img_id))
								.all_with_executor(tx)
								.await?
								.pop()
							{
								db_row.import_lease_until = None;
								db_row.import_next_attempt_at = None;
								db_row.put(tx).await?;
							}
							let existing_usage = TenantInspectionUsage::objects()
								.filter(TenantInspectionUsage::field_tenant_id().eq(tid.get()))
								.filter(TenantInspectionUsage::field_month().eq(month_key.clone()))
								.all_with_executor(tx)
								.await?
								.pop();
							let next_usage = TenantInspectionUsage {
								tenant_id: tid.get(),
								month: month_key.clone(),
								registrations: existing_usage
									.as_ref()
									.map_or(1, |u| u.registrations.saturating_add(1)),
								bytes: existing_usage.as_ref().map_or(
									i64::try_from(imported_size).unwrap_or(i64::MAX),
									|u| {
										u.bytes.saturating_add(
											i64::try_from(imported_size).unwrap_or(i64::MAX),
										)
									},
								),
								updated_at: tx_now,
							};
							if existing_usage.is_some() {
								next_usage.put(tx).await?;
							} else {
								next_usage.add(tx).await?;
							}
							Ok(())
						})
						.await;
					if finished.is_ok()
						&& let Some(inspector) = &store.inspector
					{
						let _ = inspect_image_now(
							store,
							outside,
							inspector.as_ref(),
							registry.clone(),
							tid,
							img_id,
							InspectImageOptions {
								priority: 1,
								force: false,
							},
						)
						.await;
					}
				}
				Err(err) => {
					let permanent = matches!(
						err,
						app::Error::Invalid(_)
							| app::Error::Unprocessable(_)
							| app::Error::NotFound(_)
							| app::Error::Unauthorized
							| app::Error::ForbiddenBecause(_)
					);
					if permanent || attempt >= MAX_IMPORT_ATTEMPTS {
						let _ = store
							.transact_tenant(outside, tid, move |state, tx_now| {
								state.fail_image_import(img_id, err.to_string(), permanent, tx_now)
							})
							.await;
					} else {
						let delay_mins = IMPORT_BACKOFF_MINUTES
							.get((attempt.saturating_sub(1)) as usize)
							.copied()
							.unwrap_or(60);
						let _ = store
							.in_tenant(outside, tid, async |tx| {
								if let Some(mut db_row) = TenantImages::objects()
									.filter(TenantImages::field_tenant_id().eq(tid.get()))
									.filter(TenantImages::field_id().eq(img_id))
									.all_with_executor(tx)
									.await?
									.pop()
								{
									let tx_now = clock(tx).await?;
									db_row.import_lease_until = None;
									db_row.import_next_attempt_at =
										Some(tx_now + Duration::minutes(delay_mins));
									db_row.put(tx).await?;
								}
								Ok(())
							})
							.await;
					}
				}
			}
		}
	}

	// 2. Act on expired 7-day retirement grace periods (`IM32`).
	let expired_retirements: Vec<String> = store
		.pool
		.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
			let rows = ImageWithdrawals::objects()
				.all()
				.all_with_executor(tx)
				.await?;
			Ok::<_, Error>(
				rows.into_iter()
					.filter(|r| {
						r.reinstated_at.is_none()
							&& r.kind == "retired"
							&& r.grace_until.is_some_and(|g| g <= now)
					})
					.map(|r| r.digest)
					.collect(),
			)
		})
		.await?;
	for digest in expired_retirements {
		let _ = settle_digest_withdrawal(store, outside, &digest, true).await;
	}

	// 3. Stop any remaining unstopped Pods on withdrawn Runs (`IM33`, `IM34`).
	let waiting_workspaces: Vec<WorkspaceId> = store
		.pool
		.atomic_read_only_with(
			outside,
			&DatabaseScope::System(SystemScan::ImageUpkeep),
			async |tx| {
				let runs = TaskRuns::objects()
					.defer(&["context_state"])
					.filter(TaskRuns::field_phase().eq("waiting_for_operation".to_owned()))
					.all_with_executor(tx)
					.await?;
				let mut ws = BTreeSet::new();
				for r in runs {
					if r.wait_key.as_deref().is_some_and(|k| {
						k.starts_with("image_revoked:") || k.starts_with("image_malware:")
					}) {
						ws.insert(r.workspace_id.into());
					}
				}
				Ok::<_, Error>(ws.into_iter().collect())
			},
		)
		.await?;
	for ws in waiting_workspaces {
		let _ = stop_withdrawn_pods_for_workspace(store, outside, ws).await;
	}

	// 4. Delete unreferenced stored image bytes when no live Run or checkpoint references them (`IM37`).
	if let Some(registry) = &store.image_registry {
		let (deletable, live_digests) = store
			.pool
			.atomic_read_only_with(
				outside,
				&DatabaseScope::System(SystemScan::ImageUpkeep),
				async |tx| {
					let live_runs = TaskRuns::objects()
						.defer(&["context_state"])
						.all_with_executor(tx)
						.await?;
					let mut referenced = BTreeSet::new();
					for r in live_runs {
						if !matches!(
							r.phase.as_str(),
							"retired" | "completed" | "stopped" | "failed"
						) && let Some(d) = r.image_digest
						{
							referenced.insert(d);
						}
					}
					let candidates: Vec<(TenantId, Uuid, String, String)> = TenantImages::objects()
						.all()
						.all_with_executor(tx)
						.await?
						.into_iter()
						.filter(|r| {
							r.bytes_deleted_at.is_none()
								&& (r.removed_at.is_some() || r.status == "rejected")
								&& r.stored_reference.is_some()
								&& r.digest.is_some()
						})
						.map(|r| {
							(
								r.tenant_id.into(),
								r.id,
								r.digest.unwrap(),
								r.stored_reference.unwrap(),
							)
						})
						.collect();
					Ok::<_, Error>((candidates, referenced))
				},
			)
			.await?;
		for (tid, img_id, digest, stored_ref) in deletable {
			if live_digests.contains(&digest) {
				continue;
			}
			// Also check retained checkpoints across the Tenant's Workspaces before deleting.
			let checkpoint_refs = tenant_checkpoint_references_digest(store, outside, tid, &digest)
				.await
				.unwrap_or(true);
			if checkpoint_refs {
				continue;
			}
			if registry.delete(outside, &stored_ref).await.is_ok() {
				let _ = store
					.in_tenant(outside, tid, async |tx| {
						if let Some(mut row) = TenantImages::objects()
							.filter(TenantImages::field_tenant_id().eq(tid.get()))
							.filter(TenantImages::field_id().eq(img_id))
							.all_with_executor(tx)
							.await?
							.pop()
						{
							row.bytes_deleted_at = Some(clock(tx).await?);
							row.put(tx).await?;
						}
						Ok(())
					})
					.await;
			}
		}
	}
	Ok(())
}

async fn tenant_checkpoint_references_digest(
	store: &Store,
	outside: &mut OutsideTx,
	tenant_id: TenantId,
	digest: &str,
) -> app::Result<bool> {
	let workspaces = store
		.read_tenant(outside, tenant_id, |state, _| {
			Ok(state.workspaces.keys().copied().collect::<Vec<_>>())
		})
		.await?;
	for ws in workspaces {
		let d = digest.to_owned();
		let found = store
			.read_workspace(outside, ws, move |state, _| {
				for task in state.tasks.values() {
					for (&run_id, run) in &task.runs {
						if run.phase.has_ended() {
							continue;
						}
						if let Ok(ledger) = task.scratch_ledger(run_id)
							&& ledger.referenced_image_digests().contains(&d)
						{
							return Ok(true);
						}
					}
				}
				Ok(false)
			})
			.await?;
		if found {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Always-on Server-role service refreshing dependency evidence and image SBOM matches.
pub async fn serve_refresher(store: Store, stop: watch::Receiver<bool>) -> Result<()> {
	let shutdown = stop.clone();
	database::run_service("dependency refresher", move |outside| {
		let (store, mut stop) = (store.clone(), shutdown.clone());
		Box::pin(async move {
			while !*stop.borrow() {
				if let Err(error) = refresh_pass(&store, outside).await {
					tracing::warn!(%error, "Dependency evidence refresh pass failed");
				}
				outside
					.settle()
					.await
					.map_err(aidash_application::Error::from)?;
				outside
					.require_disposed("the next pass")
					.map_err(aidash_application::Error::from)?;
				tokio::select! {
					_ = stop.changed() => break,
					_ = tokio::time::sleep(POLL_INTERVAL) => {},
				}
			}
			Ok(())
		})
	})
	.await
}

/// Always-on Server-role service running OCI imports, retirement grace expiry, Pod stops, and GC.
pub async fn serve_image_upkeep(store: Store, stop: watch::Receiver<bool>) -> Result<()> {
	let shutdown = stop.clone();
	database::run_service("image upkeep", move |outside| {
		let (store, mut stop) = (store.clone(), shutdown.clone());
		Box::pin(async move {
			while !*stop.borrow() {
				if let Err(error) = image_upkeep_pass(&store, outside).await {
					tracing::warn!(%error, "Image upkeep pass failed");
				}
				outside
					.settle()
					.await
					.map_err(aidash_application::Error::from)?;
				outside
					.require_disposed("the next pass")
					.map_err(aidash_application::Error::from)?;
				tokio::select! {
					_ = stop.changed() => break,
					_ = tokio::time::sleep(POLL_INTERVAL) => {},
				}
			}
			Ok(())
		})
	})
	.await
}

#[cfg(test)]
mod tests;
