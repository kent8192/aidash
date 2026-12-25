use super::*;
use crate::{Error, Result};
use aidash_domain::{
	apps::{
		AppManifest, AppSource, CdnDependency, DEFAULT_CDN_ALLOWLIST, MANIFEST_SCHEMA_VERSION,
		PlacementScopeKind, ServingVersionDecision, ViewerAccess,
	},
	nodes::NodeName,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Default)]
struct FakePlacementRepo {
	approval: Option<AppApproval>,
	records: BTreeMap<Uuid, PlacementRecord>,
	audits: Vec<PlacementAuditDelta>,
	allow_manage: bool,
	allow_always_on: bool,
}

#[async_trait]
impl PlacementRepository for FakePlacementRepo {
	async fn require_manage(
		&self,
		_tenant: &str,
		_scope: PlacementScopeKind,
		_node: Option<&NodeName>,
		_actor: &str,
	) -> Result<()> {
		if self.allow_manage {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		}
	}

	async fn require_always_on(&self, _tenant: &str, _actor: &str) -> Result<()> {
		if self.allow_always_on {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		}
	}

	async fn load_approval(&self, _tenant: &str, _app_id: &str) -> Result<AppApproval> {
		self.approval
			.clone()
			.ok_or_else(|| Error::NotFound("approval not found".into()))
	}

	async fn get(&self, tenant: &str, placement_id: Uuid) -> Result<Option<PlacementRecord>> {
		Ok(self
			.records
			.get(&placement_id)
			.filter(|record| record.spec.tenant == tenant)
			.cloned())
	}

	async fn save(&mut self, record: &PlacementRecord, audit: &PlacementAuditDelta) -> Result<()> {
		self.records.insert(record.spec.id, record.clone());
		self.audits.push(audit.clone());
		Ok(())
	}

	async fn delete(
		&mut self,
		_tenant: &str,
		placement_id: Uuid,
		audit: &PlacementAuditDelta,
	) -> Result<()> {
		self.records.remove(&placement_id);
		self.audits.push(audit.clone());
		Ok(())
	}
}

#[derive(Default)]
struct FakeServingRepo {
	versions: BTreeMap<Uuid, AppVersionRecord>,
	current: Option<Uuid>,
	allow_approver: bool,
	audits: Vec<ServingAuditEvent>,
}

#[async_trait]
impl ServingVersionRepository for FakeServingRepo {
	async fn require_approver(&self, _tenant: &str, _app_id: &str, _actor: &str) -> Result<()> {
		if self.allow_approver {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		}
	}

	async fn current_serving(
		&self,
		_tenant: &str,
		_app_id: &str,
	) -> Result<Option<AppVersionRecord>> {
		Ok(self.current.and_then(|id| self.versions.get(&id).cloned()))
	}

	async fn get_version(
		&self,
		_tenant: &str,
		_app_id: &str,
		version_id: Uuid,
	) -> Result<Option<AppVersionRecord>> {
		Ok(self.versions.get(&version_id).cloned())
	}

	async fn set_serving(
		&mut self,
		_tenant: &str,
		_app_id: &str,
		version_id: Option<Uuid>,
		_decision: &ServingVersionDecision,
		audit: &ServingAuditEvent,
	) -> Result<()> {
		self.current = version_id;
		self.audits.push(audit.clone());
		Ok(())
	}

	async fn mark_withdrawn(
		&mut self,
		_tenant: &str,
		_app_id: &str,
		version_id: Uuid,
		_reason: &str,
		decision: Option<&ServingVersionDecision>,
		audit: Option<&ServingAuditEvent>,
	) -> Result<()> {
		if let Some(version) = self.versions.get_mut(&version_id) {
			version.withdrawn = true;
		}
		if decision.is_some() {
			self.current = None;
		}
		if let Some(audit) = audit {
			self.audits.push(audit.clone());
		}
		Ok(())
	}
}

struct FakePackageStore {
	allowlist: Vec<String>,
	manifest: AppManifest,
	files: Vec<String>,
}

#[async_trait]
impl PackageStore for FakePackageStore {
	fn cdn_allowlist(&self) -> &[String] {
		&self.allowlist
	}

	async fn load_manifest(&self, _package_ref: &str) -> Result<(AppManifest, Vec<String>)> {
		Ok((self.manifest.clone(), self.files.clone()))
	}
}

fn sample_approval() -> AppApproval {
	AppApproval {
		app_id: "acme.tracker".into(),
		source: AppSource::Marketplace,
		version_id: Uuid::now_v7(),
		version: "1.0.0".into(),
		approved: true,
		withdrawn: false,
		settings_schema: json!({
			"type": "object",
			"required": ["collection"],
			"additionalProperties": false,
			"properties": {
				"collection": { "type": "string", "minLength": 1 }
			}
		}),
		viewer_access: ViewerAccess::AllMembers,
		allowed_nodes: None,
	}
}

#[tokio::test]
async fn placement_lifecycle_validates_schema_narrowing_and_records_audit_delta() {
	let now = Utc::now();
	let node = NodeName::parse("calm-river-abcd1234").unwrap();
	let mut repo = FakePlacementRepo {
		approval: Some(sample_approval()),
		allow_manage: true,
		allow_always_on: false,
		..Default::default()
	};

	let bad_settings = create_placement(
		&mut repo,
		CreatePlacementInput {
			tenant: "acme".into(),
			app_id: "acme.tracker".into(),
			scope: PlacementScopeKind::Node,
			node: Some(node.clone()),
			name: "Invoices".into(),
			pinned: false,
			always_on: false,
			settings: json!({}),
			viewer_access: ViewerAccess::AllMembers,
			allowed_nodes: None,
			actor: "alice".into(),
		},
		now,
	)
	.await;
	assert!(matches!(bad_settings, Err(Error::Invalid(_))));
	assert!(repo.audits.is_empty());

	let (created, create_audit) = create_placement(
		&mut repo,
		CreatePlacementInput {
			tenant: "acme".into(),
			app_id: "acme.tracker".into(),
			scope: PlacementScopeKind::Node,
			node: Some(node),
			name: "Invoices".into(),
			pinned: false,
			always_on: false,
			settings: json!({ "collection": "invoices" }),
			viewer_access: ViewerAccess::Restricted {
				subjects: BTreeSet::from(["alice".into()]),
				groups: BTreeSet::new(),
			},
			allowed_nodes: None,
			actor: "alice".into(),
		},
		now,
	)
	.await
	.unwrap();
	assert_eq!(create_audit.action, PlacementAuditAction::Created);
	assert!(create_audit.before.is_none());
	assert!(create_audit.after.is_some());

	let (updated, update_audit) = update_placement(
		&mut repo,
		UpdatePlacementInput {
			placement_id: created.spec.id,
			tenant: "acme".into(),
			name: Some("Q4 Invoices".into()),
			pinned: Some(true),
			always_on: None,
			settings: Some(json!({ "collection": "q4-invoices" })),
			viewer_access: None,
			allowed_nodes: None,
			actor: "bob".into(),
		},
		now,
	)
	.await
	.unwrap();
	assert_eq!(updated.spec.name, "Q4 Invoices");
	assert_eq!(update_audit.action, PlacementAuditAction::Updated);
	assert_eq!(update_audit.before.unwrap().name, "Invoices");
	assert_eq!(update_audit.after.unwrap().name, "Q4 Invoices");

	let denied_always_on = update_placement(
		&mut repo,
		UpdatePlacementInput {
			placement_id: created.spec.id,
			tenant: "acme".into(),
			name: None,
			pinned: None,
			always_on: Some(true),
			settings: None,
			viewer_access: None,
			allowed_nodes: None,
			actor: "bob".into(),
		},
		now,
	)
	.await;
	assert!(matches!(denied_always_on, Err(Error::ForbiddenBecause(_))));

	let removed = remove_placement(
		&mut repo,
		RemovePlacementInput {
			placement_id: created.spec.id,
			tenant: "acme".into(),
			actor: "alice".into(),
		},
		now,
	)
	.await
	.unwrap();
	assert_eq!(removed.action, PlacementAuditAction::Removed);
	assert!(removed.after.is_none());
	assert!(repo.records.is_empty());
}

#[tokio::test]
async fn serving_version_switches_rolls_back_and_withdraws_without_fallback() {
	let now = Utc::now();
	let v1 = Uuid::now_v7();
	let v2 = Uuid::now_v7();
	let mut repo = FakeServingRepo {
		versions: BTreeMap::from([
			(
				v1,
				AppVersionRecord {
					version_id: v1,
					tenant: "acme".into(),
					app_id: "acme.tracker".into(),
					source: AppSource::Marketplace,
					version: "1.0.0".into(),
					approved: true,
					withdrawn: false,
				},
			),
			(
				v2,
				AppVersionRecord {
					version_id: v2,
					tenant: "acme".into(),
					app_id: "acme.tracker".into(),
					source: AppSource::Marketplace,
					version: "2.0.0".into(),
					approved: true,
					withdrawn: false,
				},
			),
		]),
		current: Some(v1),
		allow_approver: true,
		audits: Vec::new(),
	};

	let (_, switch_audit) = switch_serving_version(
		&mut repo,
		SwitchServingVersionInput {
			tenant: "acme".into(),
			app_id: "acme.tracker".into(),
			target_version_id: v2,
			actor: "admin".into(),
		},
		now,
	)
	.await
	.unwrap();
	assert_eq!(switch_audit.action, ServingAuditAction::Switched);
	assert_eq!(repo.current, Some(v2));

	let (_, rollback_audit) = switch_serving_version(
		&mut repo,
		SwitchServingVersionInput {
			tenant: "acme".into(),
			app_id: "acme.tracker".into(),
			target_version_id: v1,
			actor: "admin".into(),
		},
		now,
	)
	.await
	.unwrap();
	assert_eq!(rollback_audit.action, ServingAuditAction::RolledBack);
	assert_eq!(repo.current, Some(v1));

	let withdrawn = withdraw_version(
		&mut repo,
		WithdrawVersionInput {
			tenant: "acme".into(),
			app_id: "acme.tracker".into(),
			version_id: v1,
			reason: "recalled".into(),
			actor: "admin".into(),
		},
		now,
	)
	.await
	.unwrap()
	.unwrap();
	assert!(matches!(
		withdrawn.0,
		ServingVersionDecision::Unavailable { .. }
	));
	assert_eq!(withdrawn.1.action, ServingAuditAction::Withdrawn);
	assert_eq!(repo.current, None);
}

#[tokio::test]
async fn marketplace_package_validation_rejects_builtin_source_and_computes_digest() {
	let manifest = AppManifest {
		schema_version: MANIFEST_SCHEMA_VERSION,
		id: "acme.tracker".into(),
		version: "1.0.0".into(),
		name: "Tracker".into(),
		description: String::new(),
		source: AppSource::Marketplace,
		entry: "server.ts".into(),
		static_dir: "static".into(),
		declared_effects: vec!["records:read".into()],
		agents: Vec::new(),
		bundled_tools: Vec::new(),
		cdn_dependencies: vec![CdnDependency {
			name: "htmx.org".into(),
			version: "2.0.4".into(),
			url: "https://cdn.jsdelivr.net/npm/htmx.org@2.0.4/dist/htmx.min.js".into(),
			integrity: "sha384-HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+"
				.into(),
			crossorigin: Some("anonymous".into()),
		}],
		duty_templates: Vec::new(),
		settings_schema: json!({ "type": "object" }),
	};
	let store = FakePackageStore {
		allowlist: DEFAULT_CDN_ALLOWLIST
			.iter()
			.map(|host| (*host).to_owned())
			.collect(),
		manifest: manifest.clone(),
		files: vec!["app.json".into(), "server.ts".into()],
	};
	let validated = validate_marketplace_package(&store, "acme.tracker@1.0.0")
		.await
		.unwrap();
	assert_eq!(validated.manifest_digest.len(), 64);
	assert!(validated.effective_effects.allows_records_read());

	let mut builtin = manifest;
	builtin.source = AppSource::Builtin;
	let wrong_source = FakePackageStore {
		allowlist: store.allowlist,
		manifest: builtin,
		files: store.files,
	};
	assert!(
		validate_marketplace_package(&wrong_source, "acme.tracker@1.0.0")
			.await
			.is_err()
	);
}
