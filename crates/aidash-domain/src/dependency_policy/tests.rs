use super::*;
use crate::agent_plugin::{self, PluginFile, PluginSource};
use crate::ids::{IdentityId, WorkspaceId};
use chrono::Duration;
use uuid::Uuid;

fn sample_component() -> Component {
	Component {
		ecosystem: "npm".into(),
		name: "renderer".into(),
		version: "2.0.0".into(),
		purl: Some("pkg:npm/renderer@2.0.0".into()),
		source: Some("https://registry.npmjs.org".into()),
		licenses: BTreeSet::from(["MIT".into()]),
	}
}

fn sample_evidence(subject: Subject, now: DateTime<Utc>) -> Evidence {
	Evidence {
		subject,
		sha256: if subject.is_image() {
			format!("sha256:{}", "a".repeat(64))
		} else {
			"a".repeat(64)
		},
		inventory: Inventory {
			components: vec![sample_component()],
			complete: true,
		},
		matches: Vec::new(),
		malware: false,
		scan: subject.is_image().then_some(FileScan {
			verdict: FileVerdict::Clean,
			rules_version: Some("rules-1".into()),
			scanned_at: Some(now),
			files: 10,
			bytes: 1024,
		}),
		evaluated_at: now,
		recalled: None,
	}
}

#[test]
fn deployment_policy_flat_toml_rejects_unknown_fields_and_validates_mandatory() {
	let parsed = DeploymentPolicy::parse(
		r#"
inspect_before_install = true
custom_images = false
allowed_sources = ["https://registry.npmjs.org"]
banned_licenses = ["GPL-3.0-only"]
[[banned_packages]]
ecosystem = "npm"
name = "renderer"
semver = "<2.0.0"
[[mandatory]]
kind = "license"
id = "GPL-3.0-only"
[[mandatory]]
kind = "severity"
severity = "critical"
"#,
	)
	.unwrap();
	assert!(!parsed.custom_images);
	assert!(parsed.rules.inspect_before_install);
	assert_eq!(parsed.mandatory.len(), 2);

	let exported = parsed.export().unwrap();
	assert_eq!(DeploymentPolicy::parse(&exported).unwrap(), parsed);

	// Unknown field refused (flat wire struct with deny_unknown_fields).
	assert!(DeploymentPolicy::parse("custom_image = false").is_err());
	// Tenant Policy refuses deployment-only fields.
	assert!(Policy::parse("custom_images = false").is_err());
	assert!(Policy::parse("mandatory = []").is_err());
	// Mandatory rule absent from rules is refused.
	assert!(
		DeploymentPolicy::parse(
			r#"
[[mandatory]]
kind = "license"
id = "AGPL-3.0-only"
"#
		)
		.is_err()
	);
}

#[test]
fn source_normalization_enforces_canonical_https_origin() {
	assert_eq!(
		normalize_source("https://Registry.Npmjs.Org:443").unwrap(),
		"https://registry.npmjs.org"
	);
	assert_eq!(
		normalize_source("https://mirror.example.com:8443").unwrap(),
		"https://mirror.example.com:8443"
	);
	assert!(normalize_source("http://registry.npmjs.org").is_err());
	assert!(normalize_source("https://user:pass@registry.npmjs.org").is_err());
	assert!(normalize_source("https://registry.npmjs.org/subpath").is_err());
	assert!(normalize_source("https://registry.npmjs.org?a=1").is_err());
	assert!(normalize_source("https://registry.npmjs.org#frag").is_err());
}

#[test]
fn mandatory_rule_cannot_be_waived_by_tenant_admin_but_can_by_deployment() {
	let now = Utc::now();
	let ws = WorkspaceId::from(Uuid::new_v4());
	let admin = IdentityId::from(Uuid::new_v4());
	let license_rule = Rule::License {
		id: "GPL-3.0-only".into(),
	};
	let deployment = DeploymentPolicy {
		rules: Policy {
			banned_licenses: BTreeSet::from(["GPL-3.0-only".into()]),
			..Policy::default()
		},
		mandatory: BTreeSet::from([license_rule.clone()]),
		custom_images: true,
	};
	let mut ev = sample_evidence(Subject::CustomImage, now);
	ev.inventory.components[0]
		.licenses
		.insert("GPL-3.0-only".into());

	let tenant_exception = PolicyException::create(
		Uuid::new_v4(),
		NewPolicyException {
			rule: license_rule.clone(),
			scope: ExceptionScope {
				workspaces: Some(BTreeSet::from([ws])),
				subject: Subject::CustomImage,
				target: ExceptionTarget::Digest {
					sha256: ev.sha256.clone(),
				},
			},
			reason: "Temporary waiver".into(),
			expires_at: now + Duration::days(7),
		},
		Approver::Person { identity_id: admin },
		now,
	)
	.unwrap();

	let policy = DependencyPolicy {
		deployment: deployment.clone(),
		tenant: Policy::default(),
		exceptions: BTreeMap::from([(tenant_exception.id, tenant_exception)]),
		revision: 1,
	};
	let eval = policy.evaluate(
		&ev,
		EvalContext {
			workspace: Some(ws),
			now,
		},
	);
	assert_eq!(eval.decision, Decision::Block);
	assert!(eval.findings.iter().all(|f| f.waived_by.is_none()));

	// Deployment approver waives the mandatory rule.
	let dep_exception = PolicyException::create(
		Uuid::new_v4(),
		NewPolicyException {
			rule: license_rule,
			scope: ExceptionScope {
				workspaces: None,
				subject: Subject::CustomImage,
				target: ExceptionTarget::Digest {
					sha256: ev.sha256.clone(),
				},
			},
			reason: "Deployment exception".into(),
			expires_at: now + Duration::days(7),
		},
		Approver::Deployment { name: "ops".into() },
		now,
	)
	.unwrap();
	let dep_id = dep_exception.id;
	let policy_with_dep = DependencyPolicy {
		deployment,
		tenant: Policy::default(),
		exceptions: BTreeMap::from([(dep_id, dep_exception)]),
		revision: 1,
	};
	let eval = policy_with_dep.evaluate(
		&ev,
		EvalContext {
			workspace: Some(ws),
			now,
		},
	);
	assert_eq!(eval.decision, Decision::Allow);
	assert!(eval.findings.iter().any(|f| f.waived_by == Some(dep_id)));
}

#[test]
fn unknown_license_displays_without_blocking_unless_required() {
	let now = Utc::now();
	let mut ev = sample_evidence(Subject::CustomImage, now);
	ev.inventory.components[0].licenses = BTreeSet::from([UNKNOWN_LICENSE.into()]);

	let relaxed = DependencyPolicy::default();
	let res = relaxed.evaluate(
		&ev,
		EvalContext {
			workspace: None,
			now,
		},
	);
	assert_eq!(res.decision, Decision::Allow);
	assert!(
		res.findings
			.iter()
			.any(|f| matches!(f.reason, FindingReason::UnknownLicense))
	);

	let strict = DependencyPolicy {
		tenant: Policy {
			require_known_licenses: true,
			..Policy::default()
		},
		..DependencyPolicy::default()
	};
	let res = strict.evaluate(
		&ev,
		EvalContext {
			workspace: None,
			now,
		},
	);
	assert_eq!(res.decision, Decision::Block);
}

#[test]
fn malware_recall_incomplete_and_stale_are_never_waivable() {
	let now = Utc::now();
	let policy = DependencyPolicy::default();

	let mut malware = sample_evidence(Subject::CustomImage, now);
	malware.malware = true;
	assert_eq!(
		policy
			.require(
				&malware,
				EvalContext {
					workspace: None,
					now
				}
			)
			.unwrap_err(),
		DependencyRefusal::Malware
	);

	let mut recalled = sample_evidence(Subject::Marketplace, now);
	recalled.recalled = Some("security recall".into());
	assert_eq!(
		policy
			.require(
				&recalled,
				EvalContext {
					workspace: None,
					now
				}
			)
			.unwrap_err(),
		DependencyRefusal::Blocked
	);

	let stale = sample_evidence(Subject::AgentPlugin, now - Duration::hours(24));
	assert_eq!(
		policy
			.require(
				&stale,
				EvalContext {
					workspace: None,
					now
				}
			)
			.unwrap_err(),
		DependencyRefusal::EvidenceStale
	);

	let mut incomplete = sample_evidence(Subject::CustomImage, now);
	incomplete.scan = Some(FileScan {
		verdict: FileVerdict::Incomplete {
			reason: "file over 2GB".into(),
		},
		rules_version: None,
		scanned_at: Some(now),
		files: 1,
		bytes: 100,
	});
	assert_eq!(
		policy
			.require(
				&incomplete,
				EvalContext {
					workspace: None,
					now
				}
			)
			.unwrap_err(),
		DependencyRefusal::Blocked
	);
}

#[test]
fn exception_bounds_enforce_ninety_day_max_and_no_inspect_waiver() {
	let now = Utc::now();
	let approver = Approver::Person {
		identity_id: Uuid::new_v4().into(),
	};
	let scope = ExceptionScope {
		workspaces: None,
		subject: Subject::AgentPlugin,
		target: ExceptionTarget::Digest {
			sha256: "a".repeat(64),
		},
	};
	assert!(
		PolicyException::create(
			Uuid::new_v4(),
			NewPolicyException {
				rule: Rule::InspectBeforeInstall,
				scope: scope.clone(),
				reason: "skip".into(),
				expires_at: now + Duration::days(1),
			},
			approver.clone(),
			now,
		)
		.is_err()
	);
	assert!(
		PolicyException::create(
			Uuid::new_v4(),
			NewPolicyException {
				rule: Rule::Severity {
					severity: Severity::High,
				},
				scope,
				reason: "too long".into(),
				expires_at: now + Duration::days(MAX_EXCEPTION_DAYS + 1),
			},
			approver,
			now,
		)
		.is_err()
	);
}

#[test]
fn prescreen_evaluates_sources_and_package_bans_with_pep503_normalization() {
	let policy = DependencyPolicy {
		deployment: DeploymentPolicy {
			rules: Policy {
				allowed_sources: Some(BTreeSet::from(["https://pypi.org".into()])),
				banned_packages: vec![Ban {
					ecosystem: "pypi".into(),
					name: "My_Pkg".into(),
					version: None,
					semver: Some("<2.0.0".into()),
				}],
				..Policy::default()
			},
			..DeploymentPolicy::default()
		},
		tenant: Policy {
			banned_packages: vec![Ban {
				ecosystem: "npm".into(),
				name: "evil".into(),
				version: None,
				semver: None,
			}],
			..Policy::default()
		},
		..DependencyPolicy::default()
	};
	assert!(
		policy
			.prescreen("pypi", "my-pkg", Some("2.1.0"), "https://pypi.org")
			.is_empty()
	);
	assert_eq!(
		policy
			.prescreen("pypi", "my.pkg", Some("1.5.0"), "https://pypi.org")
			.len(),
		1
	);
	assert_eq!(
		policy
			.prescreen("npm", "evil", None, "https://registry.npmjs.org")
			.len(),
		2 // source + wildcard ban
	);
	assert!(policy.package_host_denied("registry.npmjs.org"));
	assert!(!policy.package_host_denied("pypi.org"));
	assert!(!policy.package_host_denied("api.example.com"));
}

#[test]
fn plugin_inventory_includes_plugin_and_parses_npm_uv_and_requirements_locks() {
	let manifest = serde_json::to_vec(&serde_json::json!({
		"$schema": agent_plugin::PLUGIN_SCHEMA,
		"name": "sample-plugin",
		"version": "1.0.0",
	}))
	.unwrap();
	let skill = b"---\nname: hello\ndescription: hi\n---\nHello\n";
	let npm_lock = br#"{
		"lockfileVersion": 3,
		"packages": {
			"": {"name": "sample-plugin", "version": "1.0.0"},
			"node_modules/left-pad": {
				"version": "1.3.0",
				"resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
				"license": "WTFPL"
			}
		}
	}"#;
	let uv_lock = br#"
version = 1
[[package]]
name = "Requests_Toolbelt"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
"#;
	let reqs = b"urllib3==2.2.1 \\\n  --hash=sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";

	let files = vec![
		PluginFile {
			path: "plugin.json".into(),
			bytes: manifest.to_vec(),
		},
		PluginFile {
			path: "skills/hello/SKILL.md".into(),
			bytes: skill.to_vec(),
		},
		PluginFile {
			path: "package-lock.json".into(),
			bytes: npm_lock.to_vec(),
		},
		PluginFile {
			path: "uv.lock".into(),
			bytes: uv_lock.to_vec(),
		},
		PluginFile {
			path: "requirements.txt".into(),
			bytes: reqs.to_vec(),
		},
	];
	let loaded = agent_plugin::load(&files).unwrap();
	let source = PluginSource::authored(&files);
	let inv = plugin_inventory(&loaded, &files, &source);
	assert!(inv.complete);
	assert_eq!(inv.components[0].ecosystem, "agent-plugin");
	assert_eq!(inv.components[0].name, "sample-plugin");
	assert!(
		inv.components
			.iter()
			.any(|c| c.ecosystem == "npm" && c.name == "left-pad" && c.licenses.contains("WTFPL"))
	);
	assert!(
		inv.components
			.iter()
			.any(|c| c.ecosystem == "pypi" && c.name == "requests-toolbelt")
	);
	assert!(
		inv.components
			.iter()
			.any(|c| c.ecosystem == "pypi" && c.name == "urllib3" && c.version == "2.2.1")
	);

	// Skills-only plugin without lockfiles is still complete.
	let skills_only = vec![
		PluginFile {
			path: "plugin.json".into(),
			bytes: manifest.to_vec(),
		},
		PluginFile {
			path: "skills/hello/SKILL.md".into(),
			bytes: skill.to_vec(),
		},
	];
	let loaded_only = agent_plugin::load(&skills_only).unwrap();
	let inv_only = plugin_inventory(
		&loaded_only,
		&skills_only,
		&PluginSource::authored(&skills_only),
	);
	assert!(inv_only.complete);
	assert_eq!(inv_only.components.len(), 1);

	// Manifest without lockfile marks inventory incomplete.
	let mut unlocked = skills_only.clone();
	unlocked.push(PluginFile {
		path: "package.json".into(),
		bytes: br#"{"dependencies":{"lodash":"^4.17.21"}}"#.to_vec(),
	});
	let loaded_unlocked = agent_plugin::load(&unlocked).unwrap();
	let inv_unlocked = plugin_inventory(
		&loaded_unlocked,
		&unlocked,
		&PluginSource::authored(&unlocked),
	);
	assert!(!inv_unlocked.complete);
}
