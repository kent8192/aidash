//! Native descriptor admission and system seeding on disposable PostgreSQL.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_domain::{registry::bindings::QualifiedRef, tool::providers::ToolDescriptor};
use aidash_server::database::test_root;
use aidash_server::{
	apps::registry::{models::Definition, services::states::DefinitionKind},
	registry::{Entry, Registry, Search},
	store::Store,
};
#[allow(unused_imports)]
use aidash_server_test_support::endpoint as support;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
use native_database::{DatabaseFixture, database};
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::{Value, json};

async fn registry(database: &DatabaseFixture) -> Registry {
	let pool = database.connection.clone().into_postgres().unwrap();
	support::tenant_root_in(&pool, "acme").await;
	let store = Store::from_pool(
		pool,
		aidash_domain::nodes::DeploymentId::parse("aidash://node").unwrap(),
	)
	.await
	.unwrap();
	Registry::new(store.pool.clone(), &store.deployment).unwrap()
}

#[rstest]
#[tokio::test]
async fn database_accepts_every_host_operation_and_its_exact_lifecycle(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let groups = aidash_application::registry::system::packages::declarations(
		&aidash_server::bootstrap::registry_validation(),
		"aidash://node",
	)
	.unwrap();
	let mut operations = groups
		.into_iter()
		.flat_map(|group| group.operations)
		.collect::<Vec<_>>();
	operations.sort_by_key(|entry| entry.config.get("lifecycle").is_some());
	let mut connection = database.lease.handle();
	for entry in operations {
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		descriptor.validate().unwrap();
		let definition = Definition::build()
			.tenant("acme")
			.id(&entry.id)
			.version(&entry.version)
			.kind(DefinitionKind::Tool)
			.metadata(serde_json::to_value(&entry).unwrap().into())
			.pre_0138_metadata(None)
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &definition)
			.await
			.unwrap_or_else(|error| {
				panic!(
					"Host operation {} rejected: {error}; descriptor: {:?}",
					descriptor.operation, entry.config
				)
			});
		if descriptor.lifecycle.is_some() {
			for (index, mutation) in ["same-reference", "foreign-origin", "extra-key"]
				.into_iter()
				.enumerate()
			{
				let mut invalid = entry.clone();
				invalid.id = format!("invalid-{}-{index}", descriptor.operation);
				match mutation {
					"same-reference" => {
						invalid.config["lifecycle"]["cancel"] =
							invalid.config["lifecycle"]["poll"].clone()
					}
					"foreign-origin" => {
						invalid.config["lifecycle"]["poll"]["registry_deployment"] =
							json!("aidash://foreign")
					}
					_ => invalid.config["lifecycle"]["extra"] = json!(true),
				}
				let definition = Definition::build()
					.tenant("acme")
					.id(&invalid.id)
					.version(&invalid.version)
					.kind(DefinitionKind::Tool)
					.metadata(serde_json::to_value(&invalid).unwrap().into())
					.pre_0138_metadata(None)
					.finish();
				let error = Definition::objects()
					.create_with_conn(&mut connection, &definition)
					.await
					.unwrap_err();
				assert!(
					error.to_string().contains("registry_tool_config"),
					"{mutation}: {error}"
				);
			}
		}
	}
}
/// The physical Registry guard must admit the personal OAuth transport contract,
/// even when data reaches the ORM without domain deserialization.
#[rstest]
#[tokio::test]
async fn database_admits_personal_transports_and_rejects_invalid_connection_fields(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	for transport in ["http", "mcp"] {
		let mut config = json!({"transport":transport,"endpoint":"https://example.com/mcp","replay":"read_only","secret_owner":"personal"});
		if transport == "mcp" {
			config["tool_name"] = json!("search");
			config["scopes"] = json!(["files:read"]);
		}
		let entry: Entry = serde_json::from_value(json!({
            "id":format!("personal-{transport}"),"version":"1.0.0","kind":"tool",
            "name":{"en":"Search"},"description":{"en":"Personal search"},
            "config":{"registry_deployment":"aidash://node","provider":format!("integration.{transport}@1"),"operation":"invoke","default_alias":"search","tier":"integration","transport":config}
        })).unwrap();
		// Register and read the actual persisted descriptor, including declared scopes.
		for (index, owner) in [Some("personal"), Some("any"), None]
			.into_iter()
			.enumerate()
		{
			let mut valid = entry.clone();
			valid.id = format!("valid-{transport}-{index}");
			if let Some(owner) = owner {
				valid.config["transport"]["secret_owner"] = json!(owner);
			} else {
				valid.config["transport"]
					.as_object_mut()
					.unwrap()
					.remove("secret_owner");
			}
			test_root(async |outside| registry.register(outside, &tenant, valid.clone()).await)
				.await
				.unwrap();
			assert_eq!(
				aidash_server::database::test_root(async |outside| registry
					.get(outside, &tenant, &valid.id, &valid.version)
					.await)
				.await
				.unwrap()
				.config,
				valid.config
			);
		}
		// Deliberately bypass domain validation so rejection must come from the DB.
		let mut invalid_fields = vec![
			("unknown-owner", "secret_owner", json!("shared")),
			("null-owner", "secret_owner", json!(null)),
			("numeric-owner", "secret_owner", json!(1)),
			("unknown-field", "credentials", json!("forbidden")),
		];
		if transport == "mcp" {
			invalid_fields.extend([
				("empty-scope", "scopes", json!([""])),
				("blank-scope", "scopes", json!([" "])),
				("non-string-scope", "scopes", json!([1])),
				("scalar-scopes", "scopes", json!("files:read")),
				("null-scopes", "scopes", json!(null)),
			]);
		} else {
			invalid_fields.push(("http-scopes", "scopes", json!(["files:read"])));
		}
		let mut connection = database.lease.handle();
		for (name, field, value) in invalid_fields {
			let mut invalid = entry.clone();
			invalid.id = format!("invalid-{transport}-{name}");
			invalid.config["transport"][field] = value;
			let definition = Definition::build()
				.tenant("acme")
				.id(&invalid.id)
				.version(&invalid.version)
				.kind(DefinitionKind::Tool)
				.metadata(serde_json::to_value(&invalid).unwrap().into())
				.pre_0138_metadata(None)
				.finish();
			let error = Definition::objects()
				.create_with_conn(&mut connection, &definition)
				.await
				.unwrap_err();
			assert!(
				error.to_string().contains("registry_tool_config"),
				"{transport}/{name}: {error}"
			);
		}
	}
}

#[rstest]
#[tokio::test]
async fn registry_accepts_context_sources_and_rejects_retired_memory_descriptors(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	for (kind, adapter) in [
		("memory", "conversation_memory"),
		("source", "workspace_retrieval"),
	] {
		let entry: Entry = serde_json::from_value(json!({
			"id":format!("descriptor-{kind}"),"version":"1.0.0","kind":kind,
			"name":{"en":"Context descriptor"},"description":{"en":"Context descriptor"},
			"config":{"schema_version":1,"source":{"adapter":adapter}}
		}))
		.unwrap();
		let result = test_root(async |outside| {
			registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					entry.clone(),
				)
				.await
		})
		.await;
		if kind == "memory" {
			let error = result.unwrap_err();
			assert!(
				error
					.to_string()
					.contains("unsupported Registry kind memory"),
				"{error}"
			);
			continue;
		}
		let saved = result.unwrap();
		assert_eq!(saved.config, entry.config);
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					&saved.id,
					&saved.version
				)
				.await)
			.await
			.unwrap(),
			saved
		);
		let mut ambiguous = entry;
		ambiguous.id = format!("ambiguous-{kind}");
		ambiguous.config["engine"] = json!("hindsight_rust");
		assert!(
			test_root(async |outside| registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					ambiguous
				)
				.await)
			.await
			.is_err()
		);
	}
}

#[rstest]
#[tokio::test]
async fn system_seed_is_discoverable_idempotent_and_rejects_owner_mutation(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let listed = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search {
					kind: Some("tool".into()),
					..Default::default()
				},
			)
			.await
	})
	.await
	.unwrap();
	let operations = aidash_application::registry::system::operations().collect::<Vec<_>>();
	let validation = aidash_server::bootstrap::registry_validation();
	use aidash_application::registry::system::{packages, pinned_declarations};
	let mut expected = pinned_declarations(&validation, "aidash://node")
		.unwrap()
		.filter(|entry| entry.kind == "tool")
		.map(|entry| (entry.id, entry.version))
		.collect::<std::collections::BTreeSet<_>>();
	for group in packages::offered(&validation, &validation, "aidash://node").unwrap() {
		for entry in packages::legacy_entries("aidash://node", &group)
			.unwrap()
			.into_iter()
			.chain(group.operations)
			.filter(|entry| entry.kind == "tool")
		{
			expected.insert((entry.id, entry.version));
		}
	}
	// The bundled Script tools of the built-in apps (#1657 d30).
	use aidash_server::apps::tenant_apps::builtins;
	expected.extend(
		builtins::bundled_tool_entries(builtins::shipped().unwrap(), "aidash://node")
			.unwrap()
			.into_iter()
			.map(|entry| (entry.id, entry.version)),
	);
	expected.remove(&(
		"provider.openrouter.experimental__search_models".into(),
		"1.0.0".into(),
	));
	// Historical Conductors can pin these versions even on fresh installations.
	for version in ["1.1.0", "1.2.0", "1.3.0"] {
		assert!(expected.contains(&("aidash.agent_discover".into(), version.into())));
	}
	let listed = listed
		.into_iter()
		.map(|entry| (entry.id, entry.version))
		.collect::<std::collections::BTreeSet<_>>();
	assert_eq!(listed, expected);
	for operation in operations {
		let identity = QualifiedRef::builtin("aidash://node", operation);
		let entry = aidash_server::database::test_root(async |outside| {
			registry
				.get(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					&identity.id,
					&identity.version,
				)
				.await
		})
		.await
		.unwrap();
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert_eq!(descriptor.operation, operation);
		assert!(entry.tags.iter().any(|tag| tag == "system"));
		assert!(
			test_root(async |outside| registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					entry
				)
				.await)
			.await
			.is_err()
		);
	}
	let definitions = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search::default(),
			)
			.await
	})
	.await
	.unwrap()
	.len();
	let invalid:Entry=serde_json::from_value(json!({"id":"unsupported","version":"1.0.0","kind":"tool","name":{"en":"Test"},"description":{"en":"Test"},"config":{"registry_deployment":"aidash://node","provider":"integration.http@2","operation":"invoke","default_alias":"lookup","tier":"integration","transport":{"transport":"http","endpoint":"https://example.invalid","replay":"unsafe"}}})).unwrap();
	assert!(
		test_root(async |outside| registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				invalid
			)
			.await)
		.await
		.is_err()
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search::default()
			)
			.await)
		.await
		.unwrap()
		.len(),
		definitions
	);
}
#[rstest]
#[tokio::test]
async fn existing_workspace_tool_versions_are_preserved_when_seeding_attachment_tools(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	let old = aidash_application::registry::system::legacy_workspace_entries(
		&aidash_server::bootstrap::registry_validation(),
		"aidash://node",
	)
	.unwrap();
	let mut connection = database.lease.handle();
	for entry in &old {
		let definition = Definition::build()
			.tenant("acme")
			.id(&entry.id)
			.version(&entry.version)
			.kind(DefinitionKind::Tool)
			.metadata(serde_json::to_value(entry).unwrap().into())
			.pre_0138_metadata(None)
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &definition)
			.await
			.unwrap();
	}
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	for entry in old {
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(outside, &tenant, &entry.id, &entry.version)
				.await)
			.await
			.unwrap(),
			entry
		);
		// workspace_search went from 1.0.0 straight to 1.1.0 (#622 part 2).
		let next = if entry.id == "aidash.workspace_search" {
			"1.1.0"
		} else {
			"1.0.1"
		};
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(outside, &tenant, &entry.id, next)
				.await)
			.await
			.unwrap()
			.version,
			next
		);
	}
	let current = aidash_server::database::test_root(async |outside| {
		registry
			.get(outside, &tenant, "aidash.workspace_read", "1.1.0")
			.await
	})
	.await
	.unwrap();
	assert!(
		current.schema["properties"]["kind"]["enum"]
			.as_array()
			.unwrap()
			.contains(&json!("file"))
	);
	assert!(
		current.schema["properties"]["kind"]["enum"]
			.as_array()
			.unwrap()
			.contains(&json!("attachment"))
	);
}

/// Constraint DDL needs the table owner; the server role holds only DML.
async fn owner_ddl(database: &DatabaseFixture, sql: &str) {
	let owner = sqlx::PgPool::connect(&database.owner_url).await.unwrap();
	sqlx::raw_sql(sql).execute(&owner).await.unwrap();
	owner.close().await;
}

/// The present descriptor check, `NOT VALID` included, to put back as it was.
async fn tool_config_check(database: &DatabaseFixture) -> String {
	let owner = sqlx::PgPool::connect(&database.owner_url).await.unwrap();
	let check: String = sqlx::query_scalar(
		"SELECT pg_get_constraintdef(oid) FROM pg_constraint
		 WHERE conrelid = 'public.registry'::regclass AND conname = 'registry_tool_config'",
	)
	.fetch_one(&owner)
	.await
	.unwrap();
	owner.close().await;
	assert!(check.ends_with("NOT VALID"), "{check}");
	check
}

/// Tools that `develop` deployed and that no build declares any more (ADR 0250).
const RETIRED_READERS: [&str; 3] = [
	"aidash.skill_list",
	"aidash.skill_load",
	"aidash.skill_read",
];

#[rstest]
#[tokio::test]
async fn develop_system_tools_survive_upgrade_seeding(#[future] database: DatabaseFixture) {
	let database = database.await;
	let registry = registry(&database).await;
	let fixture = include_str!("../../../../../tests/fixtures/builtin_seed_develop_7abdf5.json")
		.replace("aidash://local", "aidash://node");
	let entries: Vec<Value> = serde_json::from_str(&fixture).unwrap();
	let entries = entries.into_iter().filter_map(|mut entry| {
		// Node Drives retired the artifact tool (ADR 0160); its descriptor
		// no longer passes the Registry contract.
		if entry["kind"] != "tool" || entry["config"]["provider"] == "core.artifacts@1" {
			return None;
		}
		entry.as_object_mut().unwrap().remove("skills");
		Some(serde_json::from_value::<Entry>(entry).unwrap())
	});
	// The snapshot uses a test catalog for native file and Skill tools. Its
	// rows are the declarations develop actually deployed, so resolve them
	// through every pinned declaration, including the versions that changed
	// afterwards (skill_read moved to 1.1.0, the file tools to 1.2.0).
	let validation = aidash_server::bootstrap::registry_validation();
	let native: Vec<_> =
		aidash_application::registry::system::pinned_declarations(&validation, "aidash://node")
			.unwrap()
			.collect();
	let entries = entries
		.into_iter()
		.map(|entry| {
			if entry
				.description
				.get("en")
				.is_some_and(|text| text.starts_with("Native "))
			{
				match native
					.iter()
					.find(|current| current.id == entry.id && current.version == entry.version)
				{
					Some(current) => current.clone(),
					// This build no longer declares the skill readers (ADR 0250). An
					// upgraded deployment still holds their rows as it wrote them.
					None if RETIRED_READERS.contains(&entry.id.as_str()) => entry,
					None => panic!("missing deployed tool {}@{}", entry.id, entry.version),
				}
			} else {
				entry
			}
		})
		.collect::<Vec<_>>();
	let mut connection = database.lease.handle();
	// A deployed database held these rows before registry/0068 added its NOT
	// VALID check and before registry/0145 retired the Skill readers from the
	// descriptor check, so write them the way an upgrade meets them: with the
	// checks absent, then restored without validating existing rows.
	let tool_config = tool_config_check(&database).await;
	owner_ddl(
		&database,
		"ALTER TABLE public.registry DROP CONSTRAINT registry_tool_config",
	)
	.await;
	owner_ddl(
		&database,
		include_str!(
			"../../../../migrations/registry/sql/backward/0068_reject_new_compaction_deciders.sql"
		),
	)
	.await;
	for entry in &entries {
		let definition = Definition::build()
			.tenant("acme")
			.id(&entry.id)
			.version(&entry.version)
			.kind(DefinitionKind::Tool)
			.metadata(serde_json::to_value(entry).unwrap().into())
			.pre_0138_metadata(None)
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &definition)
			.await
			.unwrap();
	}
	owner_ddl(
		&database,
		include_str!(
			"../../../../migrations/registry/sql/forward/0068_reject_new_compaction_deciders.sql"
		),
	)
	.await;
	owner_ddl(
		&database,
		&format!("ALTER TABLE public.registry ADD CONSTRAINT registry_tool_config {tool_config}"),
	)
	.await;
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	for entry in &entries {
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(outside, &tenant, &entry.id, &entry.version)
				.await)
			.await
			.unwrap(),
			*entry
		);
	}
	// The Scratch Space file declarations moved these past 1.1.0 (#1020), and
	// subnode_task gained its Goal and Task Model fields (#1020, #1154).
	for (operation, version) in [
		("subnode_task", "1.4.0"),
		("workspace_message", "1.2.0"),
		("workspace_search", "1.2.0"),
	] {
		let current = QualifiedRef::builtin("aidash://node", operation);
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(outside, &tenant, &current.id, &current.version)
				.await)
			.await
			.unwrap()
			.version,
			version
		);
	}
}

#[rstest]
#[tokio::test]
async fn tenant_seed_lists_mail_reads_and_drafts_without_any_send_operation(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::tool::{ToolConfig, ToolEffect};
	use std::collections::{BTreeMap, BTreeSet};

	let database = database.await;
	let registry = registry(&database).await;
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entries = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&tenant,
				&Search {
					kind: Some("tool".into()),
					tag: Some("preinstalled".into()),
					..Search::default()
				},
			)
			.await
	})
	.await
	.unwrap();

	let mut endpoints = BTreeSet::new();
	let mut mail = BTreeMap::new();
	let mut internal = BTreeSet::new();
	for entry in entries {
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
		assert!(descriptor.is_preinstalled());
		if matches!(
			descriptor.preinstalled(),
			Some(aidash_domain::tool::preinstalled::Preinstalled::Internal(_))
		) {
			assert!(aidash_application::registry::system::approval_exempt(
				&entry
			));
			assert!(!aidash_application::registry::system::is_external_preinstalled(&entry));
			assert!(descriptor.transport.is_none());
			let contract = descriptor
				.declared_contract(QualifiedRef::builtin(
					"aidash://node",
					&descriptor.operation,
				))
				.unwrap();
			assert!(!contract.behavior.tenant_tool_call());
			assert!(internal.insert(entry.id));
			continue;
		}
		if descriptor.provider == aidash_domain::tool::preinstalled::WEB_REQUEST_PROVIDER {
			assert!(descriptor.transport.is_none());
			continue;
		}
		let contract = descriptor
			.declared_contract(QualifiedRef {
				registry_deployment: descriptor.registry_deployment.clone(),
				id: entry.id,
				version: entry.version,
			})
			.unwrap();
		let Some(ToolConfig::Mcp {
			endpoint,
			tool_name,
			..
		}) = descriptor.transport
		else {
			panic!("expected a fixed remote MCP operation");
		};
		if endpoint == "https://gmailmcp.googleapis.com/mcp/v1" {
			assert!(mail.insert(tool_name, contract.behavior.effect).is_none());
		}
		endpoints.insert(endpoint);
	}
	assert_eq!(
		internal,
		[
			"aidash.memory_list",
			"aidash.memory_grep",
			"aidash.memory_read",
			"aidash.memory_amend"
		]
		.map(String::from)
		.into_iter()
		.collect()
	);
	assert_eq!(
		endpoints,
		[
			"https://api.githubcopilot.com/mcp/",
			"https://api.perplexity.ai/mcp",
			"https://calendarmcp.googleapis.com/mcp/v1",
			"https://drivemcp.googleapis.com/mcp/v1",
			"https://gmailmcp.googleapis.com/mcp/v1",
			"https://mcp.exa.ai/mcp",
			"https://mcp.notion.com/mcp",
			"https://mcp.parallel.ai/mcp",
			"https://mcp.slack.com/mcp",
		]
		.map(str::to_owned)
		.into_iter()
		.collect()
	);
	assert_eq!(
		mail,
		BTreeMap::from([
			(
				"create_draft".into(),
				ToolEffect::Unsafe(aidash_domain::tool::Settles::Person)
			),
			("get_draft".into(), ToolEffect::ReadOnly),
			("get_message".into(), ToolEffect::ReadOnly),
			("get_thread".into(), ToolEffect::ReadOnly),
			("list_drafts".into(), ToolEffect::ReadOnly),
			("search_threads".into(), ToolEffect::ReadOnly),
		])
	);
}

#[rstest]
#[tokio::test]
async fn startup_upgrades_stored_system_declarations_without_changing_tenant_access(
	database: native_database::DatabaseFuture,
	#[from(support::endpoint)]
	#[with("aidash://node", database.clone())]
	upgrade: support::EndpointFuture,
	#[from(support::endpoint)]
	#[with("aidash://node", database.clone())]
	restart: support::EndpointFuture,
) {
	use aidash_application::registry::system;
	use aidash_server::{Error, authorization::Authorization};

	let database = database.await;
	let registry = registry(&database).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let authorization = Authorization {
		pool: database.connection.clone().into_postgres().unwrap().into(),
	};
	let mut policy = serde_json::from_value(json!({
		"tenant":"acme", "subjects":{"reader":{"kind":"user"},"other":{"kind":"user"}},
		"policies":[{"id":"read","effect":"allow","subjects":{"ids":["reader"]},
			"actions":["registry.read"],"resources":{"kinds":["*"]}}]
	}))
	.unwrap();
	system::install_subjects(
		&mut policy,
		&aidash_domain::nodes::NodeAddress::derived("aidash://node", "acme"),
	);
	let original = authorization
		.replace("acme", 0, policy, "fixture")
		.await
		.unwrap();
	let skill = test_root(async |outside| {
		registry
			.register(
				outside,
				&tenant,
				serde_json::from_value(json!({
					"id":"tenant-guide","version":"1.0.0","kind":"skill",
					"name":{"en":"Tenant guide"},"description":{"en":"Tenant instructions"},
					"config":{"instructions":"Check the document."}
				}))
				.unwrap(),
			)
			.await
	})
	.await
	.unwrap();

	// The Drive snapshot reader (#1306), pre-usage Generation limits (#1362),
	// guide from 36b7871701 (#1489) and discovery schema before 310fcf388b.
	let history: Vec<Entry> = serde_json::from_str(include_str!(
		"../../../../../tests/fixtures/registry_seed_history.json"
	))
	.unwrap();
	let mut connection = database.lease.handle();
	for old in &history {
		let row = Definition::build()
			.tenant("acme")
			.id(&old.id)
			.version(&old.version)
			.kind(serde_json::from_value::<DefinitionKind>(json!(old.kind)).unwrap())
			.metadata(serde_json::to_value(old).unwrap().into())
			.pre_0138_metadata(None)
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &row)
			.await
			.unwrap();
	}
	let build: Vec<_> = system::pinned_declarations(
		&aidash_server::bootstrap::registry_validation(),
		"aidash://node",
	)
	.unwrap()
	.collect();

	let guide = build
		.iter()
		.find(|entry| entry.id == system::conductor::GUIDE && entry.version == "0.1.4")
		.unwrap();
	let guide_path = format!("/api/registry/{}/{}", guide.id, guide.version);

	// Each lazy endpoint starts a new application against the same database.
	for startup in [upgrade, restart] {
		let app = startup.await;
		for old in &history {
			let expected = build
				.iter()
				.find(|entry| entry.id == old.id && entry.version == old.version)
				.unwrap();
			if old.id == "aidash.agent_discover" {
				assert_eq!(old, expected);
			} else {
				assert_ne!(old, expected, "fixture must exercise drift for {}", old.id);
			}
			let persisted = aidash_server::database::test_root(async |outside| {
				app.runtime
					.registry
					.get(outside, &tenant, &old.id, &old.version)
					.await
			})
			.await
			.unwrap();
			assert_eq!(&persisted, expected);
		}
		assert_eq!(
			aidash_server::database::test_root(async |outside| authorization
				.snapshot(outside, "acme")
				.await)
			.await
			.unwrap()
			.revision,
			original.revision
		);
		for (subject, status) in [("reader", 200), ("other", 403)] {
			let token = support::subject_credential(&app.runtime.store, "acme", subject).await;
			app.anonymous
				.set_header("Authorization", &format!("Bearer {token}"))
				.await
				.unwrap();
			let response = app.anonymous.get(&guide_path).await.unwrap();
			let body = support::assert_json(response, status);
			if status == 200 {
				assert_eq!(body["version"], guide.version);
				assert_eq!(body["config"], guide.config);
			}
		}
	}
	let mut changed = skill.clone();
	changed.config["instructions"] = json!("Replace the document.");
	assert!(matches!(
		test_root(async |outside| registry.register(outside, &tenant, changed).await).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(
		aidash_server::database::test_root(async |outside| registry
			.get(outside, &tenant, &skill.id, &skill.version)
			.await)
		.await
		.unwrap(),
		skill
	);
}

#[rstest]
#[tokio::test]
async fn system_seed_restores_the_builds_reserved_bytes(#[future] database: DatabaseFixture) {
	let database = database.await;
	let registry = registry(&database).await;
	let built = aidash_application::registry::system::entries(
		&aidash_server::bootstrap::registry_validation(),
		"aidash://node",
	)
	.unwrap()
	.into_iter()
	.find(|entry| entry.id == "aidash.workspace_read")
	.unwrap();
	let mut forged = built.clone();
	forged.name.insert("en".into(), "Forged".into());
	let definition = Definition::build()
		.tenant("acme")
		.id(&forged.id)
		.version(&forged.version)
		.kind(DefinitionKind::Tool)
		.metadata(serde_json::to_value(&forged).unwrap().into())
		.pre_0138_metadata(None)
		.finish();
	let mut connection = database.lease.handle();
	Definition::objects()
		.create_with_conn(&mut connection, &definition)
		.await
		.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let entries = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search::default(),
			)
			.await
	})
	.await
	.unwrap();
	assert!(entries.len() > 1);
	assert_eq!(
		entries
			.iter()
			.find(|entry| entry.id == built.id && entry.version == built.version),
		Some(&built)
	);
}
#[rstest]
#[tokio::test]
async fn bundle_members_must_exist_and_database_accepts_the_new_kind(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	let mut bundle:Entry=serde_json::from_value(json!({"id":"package","version":"1.0.0","kind":"bundle","name":{"en":"Test"},"description":{"en":"Test"},"config":{"members":[{"registry_deployment":"aidash://node","id":"aidash.workspace_read","version":"1.0.0"}]}})).unwrap();
	assert!(
		test_root(async |outside| registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				bundle.clone()
			)
			.await)
		.await
		.is_err()
	);
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let saved = test_root(async |outside| {
		registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				bundle.clone(),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(saved.kind, "bundle");
	assert_eq!(
		aidash_server::database::test_root(async |outside| registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&saved.id,
				&saved.version
			)
			.await)
		.await
		.unwrap(),
		saved
	);
	bundle.id = "foreign-package".into();
	bundle.config["members"][0]["registry_deployment"] = json!("aidash://foreign");
	assert!(
		test_root(async |outside| registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				bundle
			)
			.await)
		.await
		.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn bundle_member_id_ambiguity_is_rejected_by_registration_and_database(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let registry = registry(&database).await;
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let member = QualifiedRef::builtin("aidash://node", "workspace_read");
	for (index, (node, version)) in [("aidash://node", "2.0.0"), ("aidash://foreign", "1.0.0")]
		.into_iter()
		.enumerate()
	{
		let duplicate = QualifiedRef {
			registry_deployment: node.into(),
			version: version.into(),
			..member.clone()
		};
		let bundle: Entry = serde_json::from_value(json!({"id":format!("ambiguous-{index}"),"version":"1.0.0","kind":"bundle","name":{"en":"Test"},"description":{"en":"Test"},"config":{"members":[member,duplicate]}})).unwrap();
		assert!(
			test_root(async |outside| registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					bundle.clone()
				)
				.await)
			.await
			.is_err()
		);
		let definition = Definition::build()
			.tenant("acme")
			.id(&bundle.id)
			.version(&bundle.version)
			.kind(DefinitionKind::Bundle)
			.metadata(serde_json::to_value(&bundle).unwrap().into())
			.pre_0138_metadata(None)
			.finish();
		let mut connection = database.lease.handle();
		let error = Definition::objects()
			.create_with_conn(&mut connection, &definition)
			.await
			.unwrap_err();
		assert!(
			error.to_string().contains("registry_bundle_config"),
			"{error}"
		);
	}
}

#[rstest]
#[tokio::test]
async fn restart_seed_retains_definitions_during_pending_transaction_recovery(
	#[future] database: DatabaseFixture,
) {
	use aidash_server::apps::federation::transactions::models::{
		AtomicGate, AtomicParticipant, states::AtomicParticipantPhase,
	};
	let database = database.await;
	let registry = registry(&database).await;
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let original = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search::default(),
			)
			.await
	})
	.await
	.unwrap();
	let mut connection = database.lease.handle();
	let participant = AtomicParticipant::build()
		.coordinator("aidash://node")
		.digest("restart-seed-fixture")
		.manifest(json!({}).into())
		.phase(AtomicParticipantPhase::Reserved)
		.finish();
	AtomicParticipant::objects()
		.create_with_conn(&mut connection, &participant)
		.await
		.unwrap();
	let mut gate = AtomicGate::objects()
		.filter(AtomicGate::field_singleton().eq(true))
		.get_with_db(&mut connection)
		.await
		.unwrap();
	gate.transaction_id = Some(participant.id);
	AtomicGate::objects()
		.update_with_conn(&mut connection, &gate)
		.await
		.unwrap();
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		test_root(async |outside| registry.seed_system(outside).await),
	)
	.await
	.expect("restart seeding must not wait on the transaction write gate")
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search::default()
			)
			.await)
		.await
		.unwrap(),
		original
	);
	let retained = AtomicGate::objects()
		.filter(AtomicGate::field_singleton().eq(true))
		.get_with_db(&mut connection)
		.await
		.unwrap();
	assert_eq!(retained.transaction_id, gate.transaction_id);
}

#[rstest]
#[case::worker("/agents/aidash.secretary@")]
#[case::pinned_conductor("/agents/aidash.conductor@0.1.5")]
#[tokio::test]
async fn seed_system_reinstalls_missing_builtin_agent_subjects_when_configurator_unchanged(
	#[future] database: DatabaseFixture,
	#[case] subject_key: &str,
) {
	let database = database.await;
	let registry = registry(&database).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: database.connection.clone().into_postgres().unwrap().into(),
	};
	// `seed_system` passes over a Tenant without a policy. Like
	// `tenants::create`, the first policy holds every built-in Agent subject.
	let mut bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
		"tenant":"acme",
		"subjects":{"alice":{"kind":"user"}},
		"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]
	}))
	.unwrap();
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&aidash_domain::nodes::DeploymentId::parse("aidash://node")
			.unwrap()
			.node(aidash_domain::nodes::NodeName::derived("acme")),
	);
	authorization
		.replace(tenant.as_str(), 0, bundle, "fixture")
		.await
		.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();

	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, tenant.as_str()).await
	})
	.await
	.unwrap();
	let missing_subject = snapshot
		.bundle
		.subjects
		.keys()
		.find(|subject| subject.contains(subject_key))
		.cloned()
		.expect("built-in subject installed");
	let mut edited = snapshot.bundle.clone();
	edited.subjects.remove(&missing_subject);
	authorization
		.replace(tenant.as_str(), snapshot.revision, edited, "upgrade-test")
		.await
		.unwrap();

	// The latest Conductor and Configurator are still present. Startup also
	// repairs a single missing subject for a worker or a pinned Conductor.
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let after = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, tenant.as_str()).await
	})
	.await
	.unwrap();
	assert!(
		after.bundle.subjects.contains_key(&missing_subject),
		"missing built-in agent subject {missing_subject} should be reinstalled"
	);
}
