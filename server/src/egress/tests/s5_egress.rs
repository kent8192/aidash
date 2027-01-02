//! ADR 0295 Slice S5 server integration tests (EG.md §9):
//! - Standalone gateway (`RemoteScopes`) under real `aidash_egress` PostgreSQL login
//! - Credential separation (`aidash-run-v1` vs `aidash-harness-v1` `vendor_hosts`)
//! - Cache hit permission recheck (source + redirect hosts) and cross-Tenant isolation
//! - LRU eviction, 30-day idle expiry, hourly sweep, orphan cleanup, and Tenant delete purge
//! - Storage outage fallback to upstream `Miss`
//! - Concurrent `settle` deduplication for identical URL
//! - Inspection-mode fail-closed behavior (`package_inspection_unavailable`) and policy verdicts
//! - `.deb` download `source_url` matching ignoring Debian version epochs
use super::*;
use crate::{
	database::{
		native::{Pool, query},
		scope::DatabaseScope,
		test_database::with_login,
		test_root,
	},
	egress::{
		packages::{LocalPackages, sweep_idle_cache},
		remote::RemoteScopes,
	},
	models::PackageCacheEntries,
};
use aidash_application::{
	egress::{
		ConnectionRecord, Direction, EgressScopes, ExternalAdmission, RefusalTally, RequestTimes,
	},
	packages::{
		OpenDownload, Opened, PackageAuthority, PackageHistory, PackageInspector, PackageObjects,
		SettledDownload, Verdict,
	},
	ports::blob_store::BlobReader,
	tenants::TenantDirectory,
};
use aidash_domain::{
	AgentEngine, OsPackageChange, OsPackageManager, PackageChangeKind, WorkspaceId,
	capabilities::Digest,
	dependency_policy::{
		AdvisoryMatch, Ban, Component, Evidence, FileScan, FileVerdict, Inventory, Policy,
		Severity, Subject,
	},
	egress::{AllowedHosts, INSPECTION_UNAVAILABLE, PACKAGE_REFUSED},
	external_agent::Harness,
	package_download::{Artifact, CachePolicy, Ecosystem, Verification},
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use aidash_integrations::{
	blob_store::ObjectPackageObjects,
	egress::{ServiceDispatch, ServiceRequest},
};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};
use tokio::net::TcpListener;
use uuid::Uuid;

fn sha256_hex(bytes: &[u8]) -> String {
	format!("{:x}", Sha256::digest(bytes))
}

struct FailingObjects;

#[async_trait]
impl PackageObjects for FailingObjects {
	async fn put(&self, _: TenantId, _: Uuid, _: BlobReader) -> Result<(Digest, u64)> {
		Err(Error::Unavailable("object store down".into()))
	}
	async fn get(&self, _: TenantId, _: Uuid) -> Result<Option<BlobReader>> {
		Err(Error::Unavailable("object store down".into()))
	}
	async fn delete(&self, _: TenantId, _: Uuid) -> Result<()> {
		Err(Error::Unavailable("object store down".into()))
	}
	async fn list_older_than(&self, _: TenantId, _: chrono::DateTime<Utc>) -> Result<Vec<Uuid>> {
		Err(Error::Unavailable("object store down".into()))
	}
	async fn delete_tenant(&self, _: TenantId) -> Result<()> {
		Err(Error::Unavailable("object store down".into()))
	}
}

type EvidenceBuilder = dyn Fn(&Artifact, &Digest) -> Result<Evidence> + Send + Sync;

struct FixedInspector {
	evidence: Arc<EvidenceBuilder>,
}

#[async_trait]
impl PackageInspector for FixedInspector {
	async fn inspect(
		&self,
		_: TenantId,
		artifact: &Artifact,
		sha256: &Digest,
		_body: BlobReader,
	) -> Result<Evidence> {
		(self.evidence)(artifact, sha256)
	}
}

fn npm_artifact(name: &str, version: &str) -> Artifact {
	Artifact {
		ecosystem: Ecosystem::Npm,
		name: name.into(),
		version: Some(version.into()),
	}
}

fn test_package_objects(store: &Store) -> Arc<ObjectPackageObjects> {
	Arc::new(ObjectPackageObjects::local(store.test_root.as_ref().unwrap().path()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_scopes_with_real_aidash_egress_login_completes_resolve_debit_record_service_and_packages()
 {
	let mut rig = Rig::start().await;
	let objects = test_package_objects(&rig.store);
	rig.store.package_objects = Some(objects.clone());

	// Start the real server HTTP listener serving `POST /internal/egress/v1/`.
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let server_addr = listener.local_addr().unwrap();
	let (stop_tx, stop_rx) = watch::channel(false);
	let server_store = rig.store.clone();
	let server_task = tokio::spawn(async move {
		let _ = crate::http::serve(server_store, listener, stop_rx, false).await;
	});

	// Build a standalone gateway Store connected with the real `aidash_egress` PostgreSQL login
	// (no table grants on `tenants`, `package_cache_entries`, or `run_package_events`).
	let egress_pool = Pool::from(
		sqlx::postgres::PgPoolOptions::new()
			.max_connections(2)
			.connect(&with_login(&rig._db.url, "aidash_egress"))
			.await
			.unwrap(),
	);
	let mut egress_store = Store::new(egress_pool.clone(), rig.store.blobs.clone());
	egress_store.identity = rig.store.identity.clone();
	egress_store.package_objects = Some(objects.clone());

	// Prove direct DB access via DurableScopes fails under `aidash_egress` (EG1).
	let direct = DurableScopes {
		store: egress_store.clone(),
		tools: None,
	};
	let direct_err = direct
		.resolve(rig.credential.expose_secret())
		.await
		.expect_err("aidash_egress login must not read tenants directly");
	assert!(
		!matches!(direct_err, Error::Unauthorized),
		"expected DB privilege refusal, got {direct_err}"
	);

	// Prove invalid service proof is rejected on `/internal/egress/v1/` with HTTP 401.
	let bad_proof = reqwest::Client::new()
		.post(format!("http://{server_addr}{ROUTES}"))
		.header(crate::internal::PROOF, "0.bad")
		.json(&json!({"ask": "resolve", "credential": rig.credential.expose_secret()}))
		.send()
		.await
		.unwrap();
	assert_eq!(bad_proof.status(), http::StatusCode::UNAUTHORIZED);

	// Standalone RemoteScopes using `aidash_egress` store completes every operation via HTTP!
	let remote = RemoteScopes::new(egress_store, format!("http://{server_addr}")).unwrap();
	let tenant = test_root(async |outside| {
		crate::testing::tenant_of(&rig.store, outside, rig.auth.workspace_id).await
	})
	.await;
	let pod_cred = issue_for_pod(&rig.store, tenant, rig.auth).unwrap();
	let cred = pod_cred.expose_secret();

	let resolved = remote.resolve(cred).await.unwrap();
	assert_eq!(resolved.tenant_id, tenant);
	assert_eq!(resolved.id.workspace_id, rig.auth.workspace_id);
	assert_eq!(resolved.id.run_id, rig.auth.run_id);
	assert!(resolved.vendor_hosts.is_empty());

	remote.admit_connection(&resolved).await.unwrap();
	let checked = remote.check_active(&resolved, cred).await.unwrap();
	assert_eq!(checked.id, resolved.id);

	let conn_id = Uuid::new_v4();
	let today = Utc::now().date_naive();
	remote
		.record(ConnectionRecord {
			execution_generation: resolved.execution_generation,
			admission_ms: Some(1),
			settle_ms: None,
			id: conn_id,
			scope: resolved.id,
			host: "registry.npmjs.org".into(),
			port: 443,
			sent_bytes: 0,
			received_bytes: 0,
			duration_ms: 0,
			outcome: "unsettled".into(),
			error: None,
			wait_ms: Some(0),
		})
		.await
		.unwrap();
	remote
		.debit(&resolved, Direction::Received, 4096, today, conn_id)
		.await
		.unwrap();
	remote
		.report_forwarded(&resolved, conn_id, Direction::Received, 2048, today)
		.await
		.unwrap();
	remote
		.refund(&resolved, Direction::Received, 2048, today)
		.await
		.unwrap();
	remote
		.record(ConnectionRecord {
			execution_generation: resolved.execution_generation,
			admission_ms: Some(1),
			settle_ms: Some(1),
			id: conn_id,
			scope: resolved.id,
			host: "registry.npmjs.org".into(),
			port: 443,
			sent_bytes: 0,
			received_bytes: 2048,
			duration_ms: 10,
			outcome: "completed".into(),
			error: None,
			wait_ms: Some(0),
		})
		.await
		.unwrap();
	remote
		.record_refusals(vec![RefusalTally {
			execution_generation: resolved.execution_generation,
			scope: resolved.id,
			minute: Utc::now(),
			host: "blocked.example".into(),
			reason: "egress_host_forbidden".into(),
			count: 1,
		}])
		.await
		.unwrap();
	remote.notify_many_hosts(&resolved.id, 120).await.unwrap();

	// External service dispatch + admit_external (sealed transit) + RemoteMeter over wire!
	let req = ServiceRequest {
		service: rig.connection.to_string(),
		method: "POST".into(),
		path: "/items".into(),
		query_digest: None,
		headers_digest: "h".into(),
		content_length: Some(0),
	};
	let _op = rig
		.reserve(
			"POST",
			req.target(),
			serde_json::to_value(ServiceArguments {
				request: req.clone(),
				upload: vec![],
			})
			.unwrap(),
		)
		.await;
	let permit = remote.dispatch(&resolved, &req).await.unwrap();
	let ExternalAdmission::Admitted(admitted) = remote
		.admit_external(cred, &rig.connection.to_string(), permit)
		.await
		.unwrap()
	else {
		panic!("expected Admitted external service over RemoteScopes");
	};
	assert_eq!(
		admitted
			.credential
			.as_ref()
			.map(ExposeSecret::expose_secret),
		Some(SECRET)
	);
	admitted.meter.check_active().await.unwrap();
	admitted
		.meter
		.charge(Direction::Received, 512)
		.await
		.unwrap();
	admitted
		.meter
		.finish(
			200,
			RequestTimes {
				duration_ms: 5,
				admission_ms: 1,
				settle_ms: 1,
			},
			None,
		)
		.await
		.unwrap();

	// PackageAuthority over wire: Miss -> staged put -> settle (publish=true) -> Hit -> broken -> Miss!
	let pkg_url = "https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz".to_owned();
	let artifact = npm_artifact("lodash", "4.17.21");
	let open1 = remote
		.open(
			cred,
			OpenDownload {
				id: Uuid::new_v4(),
				url: pkg_url.clone(),
				query_dropped: false,
				artifact: artifact.clone(),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(open1, Opened::Miss);

	let body = b"remote-scopes-verified-tarball";
	let staged_id = Uuid::new_v4();
	let (digest, size) = objects
		.put(
			tenant,
			staged_id,
			Box::pin(std::io::Cursor::new(body.to_vec())),
		)
		.await
		.unwrap();
	let verdict = remote
		.settle(
			cred,
			SettledDownload {
				id: Uuid::new_v4(),
				url: pkg_url.clone(),
				query_dropped: false,
				hosts: vec!["registry.npmjs.org".into()],
				artifact: artifact.clone(),
				sha256: digest.to_string(),
				size,
				staged: Some(staged_id),
				verification: Verification::verified("npm_registry", format!("sha256:{digest}")),
				outcome: "downloaded".into(),
			},
		)
		.await
		.unwrap();
	assert_eq!(verdict, Verdict::Deliver { publish: true });

	let hit = remote
		.open(
			cred,
			OpenDownload {
				id: Uuid::new_v4(),
				url: pkg_url.clone(),
				query_dropped: false,
				artifact: artifact.clone(),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert!(matches!(hit, Opened::Hit { entry, .. } if entry == staged_id));

	remote.broken(cred, staged_id).await.unwrap();
	let after_broken = remote
		.open(
			cred,
			OpenDownload {
				id: Uuid::new_v4(),
				url: pkg_url,
				query_dropped: false,
				artifact,
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(after_broken, Opened::Miss);
	assert!(objects.get(tenant, staged_id).await.unwrap().is_none());

	let events = test_root(async |outside| {
		rig.store
			.downloads(outside, rig.auth.workspace_id, rig.auth.run_id, None, 20)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(events.len(), 1);
	assert_eq!(events[0].kind, "downloaded");
	assert_eq!(events[0].name, "lodash");

	let _ = stop_tx.send(true);
	let _ = server_task.await;
	egress_pool.close().await;
}

#[tokio::test]
async fn harness_credential_gets_vendor_hosts_while_run_credential_does_not() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.runner = Some(crate::registry::Runner::with_gateway_only());
	let (tenant, auth) = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let connection = Uuid::new_v4().into();
		crate::testing::connect(
			&store,
			outside,
			ws,
			connection,
			"api.anthropic.com",
			aidash_application::registry::INFERENCE,
		)
		.await;
		let agent = crate::testing::in_tenant(&store, outside, ws, |state, now| {
			let agent = NewSpecialist {
				agent: AgentRef {
					agent_id: "claude-acp".into(),
					agent_version: "1.0.0".into(),
				},
				name: "Claude ACP".into(),
				instructions: "Check harness separation.".into(),
				engine: AgentEngine::ExternalAcp {
					harness: Harness::ClaudeCode,
					model: None,
					connection_id: Some(connection),
				},
				uses: Default::default(),
			};
			state.register_agent(person, agent, now)
		})
		.await;
		let auth = store
			.transact(outside, ws, |state, now| {
				// Workspace allows NO public hosts at all.
				state.workspace.network = AllowedHosts::none();
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "ACP".into(),
						goal: GoalText::parse("Check harness separation")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant, auth)
	})
	.await;

	let run_cred = issue_for_pod(&store, tenant, auth).unwrap();
	let harness_cred = issue_for_harness(&store, tenant, auth).unwrap();
	assert!(
		run_cred
			.expose_secret()
			.starts_with("aidash-run-v1.egress.")
	);
	assert!(
		harness_cred
			.expose_secret()
			.starts_with("aidash-harness-v1.egress.")
	);

	let (run_scope, harness_scope) = test_root(async |outside| {
		let (_, run_scope) = resolve(&store, outside, run_cred.expose_secret())
			.await
			.unwrap();
		let (_, harness_scope) = resolve(&store, outside, harness_cred.expose_secret())
			.await
			.unwrap();
		(run_scope, harness_scope)
	})
	.await;

	assert_eq!(run_scope.allowed_hosts, AllowedHosts::none());
	assert!(run_scope.vendor_hosts.is_empty());
	assert!(run_scope.permits_host("api.anthropic.com").is_err());

	assert_eq!(harness_scope.allowed_hosts, AllowedHosts::none());
	assert!(
		harness_scope
			.vendor_hosts
			.iter()
			.any(|h| h == "api.anthropic.com")
	);
	assert!(harness_scope.permits_host("api.anthropic.com").is_ok());
	assert!(harness_scope.permits_host("example.com").is_err());
}

#[tokio::test]
async fn cache_hit_refused_after_workspace_removes_source_or_redirect_host_and_isolated_by_tenant()
{
	let (db, mut store, ws_a, person_a) = crate::testing::workspace().await;
	let objects = test_package_objects(&store);
	store.package_objects = Some(objects.clone());
	let scope_b = db.workspace("other").await;
	let tenant_b = TenantId::from(scope_b.tenant().unwrap());
	let ws_b = WorkspaceId::from(scope_b.workspace().unwrap());

	let (tenant_a, auth_a, auth_b) = test_root(async |outside| {
		let tenant_a = crate::testing::tenant_of(&store, outside, ws_a).await;
		let agent_a = crate::testing::hire(&store, outside, ws_a, "a", "prompt").await;
		let auth_a = store
			.transact(outside, ws_a, |state, now| {
				state.workspace.network = AllowedHosts {
					hosts: vec!["registry.npmjs.org".into(), "cdn.example.com".into()],
					allow_all: false,
				};
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws_a,
						requester: person_a,
						title: "A".into(),
						goal: GoalText::parse("Install")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent_a],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();

		// Second independent Tenant B.
		let person_b = crate::testing::in_tenant(&store, outside, ws_b, |state, _| {
			Ok(state.tenant.owner_identity_id)
		})
		.await;
		let agent_b = crate::testing::hire(&store, outside, ws_b, "b", "prompt").await;
		let auth_b = store
			.transact(outside, ws_b, |state, now| {
				state.workspace.network = AllowedHosts::default();
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws_b,
						requester: person_b,
						title: "B".into(),
						goal: GoalText::parse("Install")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent_b],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant_a, auth_a, auth_b)
	})
	.await;

	let cred_a = issue_for_pod(&store, tenant_a, auth_a).unwrap();
	let cred_b = issue_for_pod(&store, tenant_b, auth_b).unwrap();
	let packages = LocalPackages {
		store: store.clone(),
		limits: CachePolicy::default(),
	};

	let url = "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz".to_owned();
	let artifact = npm_artifact("left-pad", "1.3.0");
	let staged = Uuid::new_v4();
	let (digest, size) = objects
		.put(
			tenant_a,
			staged,
			Box::pin(std::io::Cursor::new(b"left-pad-bytes".to_vec())),
		)
		.await
		.unwrap();
	let settled = packages
		.settle(
			cred_a.expose_secret(),
			SettledDownload {
				id: Uuid::new_v4(),
				url: url.clone(),
				query_dropped: false,
				hosts: vec!["registry.npmjs.org".into(), "cdn.example.com".into()],
				artifact: artifact.clone(),
				sha256: digest.to_string(),
				size,
				staged: Some(staged),
				verification: Verification::verified("npm_registry", format!("sha256:{digest}")),
				outcome: "downloaded".into(),
			},
		)
		.await
		.unwrap();
	assert_eq!(settled, Verdict::Deliver { publish: true });

	// Tenant A hits when both source and redirect host are allowed.
	let hit = packages
		.open(
			cred_a.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url: url.clone(),
				query_dropped: false,
				artifact: artifact.clone(),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert!(matches!(hit, Opened::Hit { entry, .. } if entry == staged));

	// Tenant B NEVER shares Tenant A's cache entry!
	let other_tenant = packages
		.open(
			cred_b.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url: url.clone(),
				query_dropped: false,
				artifact: artifact.clone(),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(other_tenant, Opened::Miss);

	// Remove the redirect host (`cdn.example.com`) from Workspace A -> Hit MUST be refused (not Miss!).
	test_root(async |outside| {
		store
			.transact(outside, ws_a, |state, _| {
				state.workspace.network = AllowedHosts {
					hosts: vec!["registry.npmjs.org".into()],
					allow_all: false,
				};
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
	let refused_redirect = packages
		.open(
			cred_a.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url: url.clone(),
				query_dropped: false,
				artifact: artifact.clone(),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(
		refused_redirect,
		Opened::Refused {
			code: "egress_host_forbidden".into()
		}
	);
}

#[tokio::test]
async fn lru_eviction_idle_expiry_sweep_and_tenant_delete_purge() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	let objects = test_package_objects(&store);
	store.package_objects = Some(objects.clone());

	let (tenant, auth) = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let agent = crate::testing::hire(&store, outside, ws, "a", "prompt").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "LRU".into(),
						goal: GoalText::parse("Cache")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant, auth)
	})
	.await;

	let cred = issue_for_pod(&store, tenant, auth).unwrap();
	let limits = CachePolicy {
		max_bytes: 100,
		idle_days: 30,
	};
	let packages = LocalPackages {
		store: store.clone(),
		limits,
	};

	let put_and_settle = |name: &str, bytes: Vec<u8>| {
		let objects = objects.clone();
		let packages = packages.clone();
		let cred_str = cred.expose_secret().to_owned();
		let name = name.to_owned();
		async move {
			let id = Uuid::new_v4();
			let (digest, size) = objects
				.put(tenant, id, Box::pin(std::io::Cursor::new(bytes)))
				.await
				.unwrap();
			let url = format!("https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz");
			let verdict = packages
				.settle(
					&cred_str,
					SettledDownload {
						id: Uuid::new_v4(),
						url: url.clone(),
						query_dropped: false,
						hosts: vec!["registry.npmjs.org".into()],
						artifact: npm_artifact(&name, "1.0.0"),
						sha256: digest.to_string(),
						size,
						staged: Some(id),
						verification: Verification::verified(
							"npm_registry",
							format!("sha256:{digest}"),
						),
						outcome: "downloaded".into(),
					},
				)
				.await
				.unwrap();
			assert_eq!(verdict, Verdict::Deliver { publish: true });
			(id, url)
		}
	};

	// Insert A (60B), then B (40B) -> total 100B (fits).
	let (id_a, _url_a) = put_and_settle("pkg-a", vec![b'a'; 60]).await;
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	let (id_b, url_b) = put_and_settle("pkg-b", vec![b'b'; 40]).await;
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	// Insert C (50B) -> must evict oldest A (60B) from DB and PackageObjects!
	let (id_c, _url_c) = put_and_settle("pkg-c", vec![b'c'; 50]).await;

	assert!(objects.get(tenant, id_a).await.unwrap().is_none());
	assert!(objects.get(tenant, id_b).await.unwrap().is_some());
	assert!(objects.get(tenant, id_c).await.unwrap().is_some());

	// Age B beyond 30 days -> open() treats B as expired (Miss), and hourly sweep deletes B!
	test_root(async |outside| {
		let scope = DatabaseScope::Tenant(tenant.get());
		store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				query(
					"UPDATE package_cache_entries SET last_used_at = now() - interval '31 days' WHERE id = $1",
				)
				.bind(id_b)
				.execute(tx)
				.await?;
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;

	let expired_open = packages
		.open(
			cred.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url: url_b,
				query_dropped: false,
				artifact: npm_artifact("pkg-b", "1.0.0"),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(expired_open, Opened::Miss);

	let swept =
		test_root(async |outside| sweep_idle_cache(&store, outside, limits).await.unwrap()).await;
	assert_eq!(swept, 1);
	assert!(objects.get(tenant, id_b).await.unwrap().is_none());
	assert!(objects.get(tenant, id_c).await.unwrap().is_some());

	// Deleting the Tenant purges remaining `package-cache/{sha256(tenant)}/` objects!
	test_root(async |outside| {
		store.delete_tenant(outside, tenant, person).await.unwrap();
	})
	.await;
	assert!(objects.get(tenant, id_c).await.unwrap().is_none());
}

#[tokio::test]
async fn storage_outage_falls_back_to_miss_and_concurrent_settle_publishes_once() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	let objects = test_package_objects(&store);
	store.package_objects = Some(objects.clone());

	let (tenant, auth) = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let agent = crate::testing::hire(&store, outside, ws, "a", "prompt").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Race".into(),
						goal: GoalText::parse("Concurrent")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant, auth)
	})
	.await;

	let cred = issue_for_pod(&store, tenant, auth).unwrap();
	let packages = LocalPackages {
		store: store.clone(),
		limits: CachePolicy::default(),
	};

	// Concurrent settle of the exact same URL: exactly 1 publishes, all others get publish=false.
	let url = "https://registry.npmjs.org/zod/-/zod-3.24.0.tgz".to_owned();
	let body = b"zod-bytes".to_vec();
	let body_len = body.len() as u64;
	let digest_hex = sha256_hex(&body);
	let mut handles = Vec::new();
	for _ in 0..6 {
		let staged = Uuid::new_v4();
		objects
			.put(tenant, staged, Box::pin(std::io::Cursor::new(body.clone())))
			.await
			.unwrap();
		let packages = packages.clone();
		let cred_str = cred.expose_secret().to_owned();
		let url = url.clone();
		let digest_hex = digest_hex.clone();
		handles.push(tokio::spawn(async move {
			packages
				.settle(
					&cred_str,
					SettledDownload {
						id: Uuid::new_v4(),
						url,
						query_dropped: false,
						hosts: vec!["registry.npmjs.org".into()],
						artifact: npm_artifact("zod", "3.24.0"),
						sha256: digest_hex.clone(),
						size: body_len,
						staged: Some(staged),
						verification: Verification::verified(
							"npm_registry",
							format!("sha256:{digest_hex}"),
						),
						outcome: "downloaded".into(),
					},
				)
				.await
				.unwrap()
		}));
	}
	let mut winners = 0usize;
	for handle in handles {
		if matches!(handle.await.unwrap(), Verdict::Deliver { publish: true }) {
			winners += 1;
		}
	}
	assert_eq!(winners, 1, "exactly one concurrent settle must publish");

	let count = test_root(async |outside| {
		store
			.pool
			.atomic_read_only_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				Ok(PackageCacheEntries::rows(tx, tenant.get()).await?.len())
			})
			.await
			.unwrap()
	})
	.await;
	assert_eq!(count, 1);

	// Storage outage under inspection mode falls back to Miss on open() when cache object cannot be read.
	let mut outage_store = store.clone();
	outage_store.package_objects = Some(Arc::new(FailingObjects));
	outage_store.package_policy = Some(Arc::new(|_| Policy {
		inspect_before_install: true,
		..Default::default()
	}));
	outage_store.package_inspector = Some(Arc::new(FixedInspector {
		evidence: Arc::new(|_, sha| {
			Ok(Evidence {
				subject: Subject::RuntimePackage,
				sha256: sha.to_string(),
				inventory: Inventory {
					components: vec![Component {
						ecosystem: "npm".into(),
						name: "zod".into(),
						version: "3.24.0".into(),
						purl: None,
						source: Some("https://registry.npmjs.org".into()),
						licenses: BTreeSet::from(["MIT".into()]),
					}],
					complete: true,
				},
				matches: vec![],
				malware: false,
				scan: Some(FileScan {
					verdict: FileVerdict::Clean,
					rules_version: Some("test-1".into()),
					scanned_at: Some(Utc::now()),
					files: 1,
					bytes: 16,
				}),
				evaluated_at: Utc::now(),
				recalled: None,
			})
		}),
	}));
	let outage_packages = LocalPackages {
		store: outage_store,
		limits: CachePolicy::default(),
	};
	let opened = outage_packages
		.open(
			cred.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url,
				query_dropped: false,
				artifact: npm_artifact("zod", "3.24.0"),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(opened, Opened::Miss);
}

#[tokio::test]
async fn inspection_mode_fails_closed_without_inspector_and_enforces_policy_findings() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	let objects = test_package_objects(&store);
	store.package_objects = Some(objects.clone());
	store.package_policy = Some(Arc::new(|_| Policy {
		inspect_before_install: true,
		banned_licenses: BTreeSet::from(["GPL-3.0-only".into()]),
		banned_packages: vec![Ban {
			ecosystem: "npm".into(),
			name: "evil-pkg".into(),
			version: None,
			semver: None,
		}],
		..Default::default()
	}));

	let (tenant, auth) = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let agent = crate::testing::hire(&store, outside, ws, "a", "prompt").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Inspect".into(),
						goal: GoalText::parse("Enforce")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant, auth)
	})
	.await;
	let cred = issue_for_pod(&store, tenant, auth).unwrap();

	// 1) Prescreen refuses banned package before downloading.
	let no_inspector = LocalPackages {
		store: store.clone(),
		limits: CachePolicy::default(),
	};
	let banned_open = no_inspector
		.open(
			cred.expose_secret(),
			OpenDownload {
				id: Uuid::new_v4(),
				url: "https://registry.npmjs.org/evil-pkg/-/evil-pkg-1.0.0.tgz".into(),
				query_dropped: false,
				artifact: npm_artifact("evil-pkg", "1.0.0"),
				cacheable: true,
			},
		)
		.await
		.unwrap();
	assert_eq!(
		banned_open,
		Opened::Refused {
			code: PACKAGE_REFUSED.into()
		}
	);

	// 2) Without a PackageInspector, settle fails closed with `package_inspection_unavailable`.
	let staged = Uuid::new_v4();
	let (digest, size) = objects
		.put(
			tenant,
			staged,
			Box::pin(std::io::Cursor::new(b"clean-bytes".to_vec())),
		)
		.await
		.unwrap();
	let settled = no_inspector
		.settle(
			cred.expose_secret(),
			SettledDownload {
				id: Uuid::new_v4(),
				url: "https://registry.npmjs.org/ok/-/ok-1.0.0.tgz".into(),
				query_dropped: false,
				hosts: vec!["registry.npmjs.org".into()],
				artifact: npm_artifact("ok", "1.0.0"),
				sha256: digest.to_string(),
				size,
				staged: Some(staged),
				verification: Verification::Unverifiable,
				outcome: "downloaded".into(),
			},
		)
		.await
		.unwrap();
	assert_eq!(
		settled,
		Verdict::Refused {
			code: INSPECTION_UNAVAILABLE.into(),
			findings: vec![]
		}
	);

	// 3) With inspector reporting a banned license + Critical advisory -> `package_refused` with findings.
	store.package_inspector = Some(Arc::new(FixedInspector {
		evidence: Arc::new(|artifact, sha| {
			let version = artifact.version.clone().unwrap_or_else(|| "1.0.0".into());
			Ok(Evidence {
				subject: Subject::RuntimePackage,
				sha256: sha.to_string(),
				inventory: Inventory {
					components: vec![Component {
						ecosystem: artifact.ecosystem.as_str().into(),
						name: artifact.name.clone(),
						version: version.clone(),
						purl: None,
						source: Some("https://registry.npmjs.org".into()),
						licenses: BTreeSet::from(["GPL-3.0-only".into()]),
					}],
					complete: true,
				},
				matches: vec![AdvisoryMatch {
					id: "GHSA-crit-1".into(),
					severity: Severity::Critical,
					component_purl: None,
					component_name: artifact.name.clone(),
					component_version: version,
					fixed_in: None,
				}],
				malware: false,
				scan: Some(FileScan {
					verdict: FileVerdict::Clean,
					rules_version: Some("test-1".into()),
					scanned_at: Some(Utc::now()),
					files: 1,
					bytes: 16,
				}),
				evaluated_at: Utc::now(),
				recalled: None,
			})
		}),
	}));
	let with_inspector = LocalPackages {
		store: store.clone(),
		limits: CachePolicy::default(),
	};
	let refused = with_inspector
		.settle(
			cred.expose_secret(),
			SettledDownload {
				id: Uuid::new_v4(),
				url: "https://registry.npmjs.org/ok/-/ok-1.0.0.tgz".into(),
				query_dropped: false,
				hosts: vec!["registry.npmjs.org".into()],
				artifact: npm_artifact("ok", "1.0.0"),
				sha256: digest.to_string(),
				size,
				staged: Some(staged),
				verification: Verification::Unverifiable,
				outcome: "downloaded".into(),
			},
		)
		.await
		.unwrap();
	assert!(
		matches!(refused, Verdict::Refused { ref code, ref findings } if code == PACKAGE_REFUSED && !findings.is_empty())
	);
}

#[tokio::test]
async fn deb_download_source_url_matches_os_package_change_ignoring_epoch() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	let (tenant, auth) = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let agent = crate::testing::hire(&store, outside, ws, "a", "prompt").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Deb".into(),
						goal: GoalText::parse("Install git")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				Ok(state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap())
			})
			.await
			.unwrap();
		(tenant, auth)
	})
	.await;
	let cred = issue_for_pod(&store, tenant, auth).unwrap();
	let packages = LocalPackages {
		store: store.clone(),
		limits: CachePolicy::default(),
	};
	let deb_url =
		"https://deb.debian.org/debian/pool/main/g/git/git_2.39.5-0+deb12u1_amd64.deb".to_owned();
	let body = b"deb-bytes";
	packages
		.settle(
			cred.expose_secret(),
			SettledDownload {
				id: Uuid::new_v4(),
				url: deb_url.clone(),
				query_dropped: false,
				hosts: vec!["deb.debian.org".into()],
				artifact: Artifact {
					ecosystem: Ecosystem::Deb,
					name: "git".into(),
					version: Some("2.39.5-0+deb12u1".into()),
				},
				sha256: sha256_hex(body),
				size: body.len() as u64,
				staged: None,
				verification: Verification::Unverifiable,
				outcome: "downloaded".into(),
			},
		)
		.await
		.unwrap();

	let sources: BTreeMap<(String, String), String> =
		test_root(async |outside| store.deb_download_sources(outside, auth).await.unwrap()).await;
	let mut changes = vec![
		OsPackageChange {
			change: PackageChangeKind::Installed,
			manager: OsPackageManager::Dpkg,
			name: "git".into(),
			previous: None,
			version: Some("1:2.39.5-0+deb12u1".into()), // epoch included in dpkg status
			source: None,
			at: Utc::now(),
		},
		OsPackageChange {
			change: PackageChangeKind::Installed,
			manager: OsPackageManager::Dpkg,
			name: "local-only".into(),
			previous: None,
			version: Some("1.0-1".into()),
			source: None,
			at: Utc::now(),
		},
	];
	crate::worker::pod_tools::enrich_deb_sources(&mut changes, &sources);
	assert_eq!(changes[0].source.as_deref(), Some(deb_url.as_str()));
	assert_eq!(changes[1].source, None);
}
