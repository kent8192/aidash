//! Tenant-shared verified package cache, dependency-policy prescreening/inspection
//! gating, and `run_package_events` download recording (ADR 0295 Slice S5).
use crate::{
	Error, Store,
	database::{
		lock_order::{self, SortedIds, lock_rows},
		provider_io::try_isolated_root,
		scope::{self, DatabaseScope},
	},
	models::PackageCacheEntries,
	store::clock,
};
use aidash_application::{
	self as app, OutsideTx,
	packages::{OpenDownload, Opened, PackageAuthority, SettledDownload, Verdict},
};
use aidash_domain::{
	RunAuthority, TenantId,
	capabilities::Digest,
	dependency_policy::{Decision, DependencyPolicy, EvalContext, Finding, Policy, Subject},
	egress::{DEFAULT_ALLOWED_HOSTS, INSPECTION_UNAVAILABLE, PACKAGE_REFUSED, SOURCE_FORBIDDEN},
	package_download::{Artifact, CachePolicy, Ecosystem, Verification, victims},
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	query::{Alias, Expr, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use uuid::Uuid;

const TOUCH_INTERVAL_SECONDS: i64 = 60;
const ORPHAN_STAGED_HOURS: i64 = 24;
const SWEEP_TENANT_BATCH: i32 = 100;
const MAX_SOURCE_URL_CHARS: usize = 2048;

/// Parse Tenant package cache configuration from environment variables.
/// `AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT=0` turns the cache off.
pub(crate) fn cache_policy() -> app::Result<CachePolicy> {
	let max_bytes = match std::env::var("AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT") {
		Ok(value) => value
			.trim()
			.parse::<u64>()
			.ok()
			.filter(|bytes| *bytes <= i64::MAX as u64)
			.ok_or_else(|| {
				app::Error::Invalid(
					"AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT must be a non-negative integer".into(),
				)
			})?,
		Err(std::env::VarError::NotPresent) => CachePolicy::DEFAULT_MAX_BYTES,
		Err(error) => return Err(app::Error::Invalid(error.to_string())),
	};
	let idle_days = match std::env::var("AIDASH_PACKAGE_CACHE_IDLE_DAYS") {
		Ok(value) => value
			.trim()
			.parse::<u32>()
			.ok()
			.filter(|days| (1..=3650).contains(days))
			.ok_or_else(|| {
				app::Error::Invalid(
					"AIDASH_PACKAGE_CACHE_IDLE_DAYS must be an integer from 1 to 3650".into(),
				)
			})?,
		Err(std::env::VarError::NotPresent) => CachePolicy::DEFAULT_IDLE_DAYS,
		Err(error) => return Err(app::Error::Invalid(error.to_string())),
	};
	Ok(CachePolicy {
		max_bytes,
		idle_days,
	})
}

/// Package hosts blocked by the Tenant's effective dependency policy `allowed_sources`.
pub(crate) fn denied_hosts_from_policy(policy: &Policy) -> BTreeSet<String> {
	let Some(allowed) = &policy.allowed_sources else {
		return BTreeSet::new();
	};
	let mut denied = BTreeSet::new();
	for &host in DEFAULT_ALLOWED_HOSTS {
		let host_allowed = allowed.iter().any(|entry| {
			let entry = entry.trim();
			if entry.eq_ignore_ascii_case(host) {
				return true;
			}
			reqwest::Url::parse(entry)
				.ok()
				.and_then(|url| url.host_str().map(|h| h.eq_ignore_ascii_case(host)))
				.unwrap_or(false)
		});
		if !host_allowed {
			denied.insert(host.to_ascii_lowercase());
		}
	}
	denied
}

fn source_origin(url: &str) -> Option<(String, String)> {
	let parsed = reqwest::Url::parse(url).ok()?;
	let host = parsed.host_str()?.to_ascii_lowercase();
	let origin = parsed.origin().ascii_serialization();
	Some((host, origin))
}

fn decision_label(decision: Decision) -> &'static str {
	match decision {
		Decision::Allow => "allow",
		Decision::ApprovalRequired => "approval_required",
		Decision::Block => "block",
		Decision::RejectMalware => "reject_malware",
	}
}

fn valid_sha256(value: &str) -> Option<String> {
	let lower = value.to_ascii_lowercase();
	if lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
		Some(lower)
	} else {
		None
	}
}

#[allow(clippy::too_many_arguments)]
async fn insert_package_event(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	id: Uuid,
	change: &str,
	artifact: &Artifact,
	source_url: &str,
	query_dropped: bool,
	sha256: Option<&str>,
	size_bytes: Option<u64>,
	cache_hit: bool,
	verified: bool,
	decision: Option<&str>,
	findings: &[Finding],
) -> app::Result<()> {
	let ws = auth.workspace_id;
	let ecosystem = artifact.ecosystem.as_str().to_owned();
	let package_name = artifact.name.clone();
	let version = artifact.version.clone();
	let source_url = source_url.to_owned();
	let sha256 = sha256.and_then(valid_sha256);
	let size_bytes = size_bytes.and_then(|n| i64::try_from(n).ok());
	let decision = decision.map(str::to_owned);
	let findings_json = serde_json::to_value(findings)?;
	let change = change.to_owned();
	store
		.workspace_tx(outside, ws, async move |tx| {
			let now = clock(tx).await?;
			// orm-query-exception: idempotent ON CONFLICT (id) DO NOTHING insert without holding the Workspace lock.
			let (sql, args) = Query::insert()
				.into_table(Alias::new("run_package_events"))
				.columns([
					Alias::new("id"),
					Alias::new("workspace_id"),
					Alias::new("task_id"),
					Alias::new("run_id"),
					Alias::new("change"),
					Alias::new("manager"),
					Alias::new("package_name"),
					Alias::new("previous_version"),
					Alias::new("version"),
					Alias::new("source"),
					Alias::new("recorded_at"),
					Alias::new("execution_generation"),
					Alias::new("ecosystem"),
					Alias::new("source_url"),
					Alias::new("query_dropped"),
					Alias::new("sha256"),
					Alias::new("size_bytes"),
					Alias::new("cache_hit"),
					Alias::new("verified"),
					Alias::new("decision"),
					Alias::new("findings"),
					Alias::new("operation_id"),
				])
				.values_panic([
					Expr::value(id),
					Expr::value(ws.get()),
					Expr::value(auth.task_id.get()),
					Expr::value(auth.run_id.get()),
					Expr::value(change),
					Expr::value(ecosystem.clone()),
					Expr::value(package_name),
					Expr::value(Option::<String>::None),
					Expr::value(version),
					Expr::value(Option::<String>::None),
					Expr::value(now),
					Expr::value(Some(auth.generation.get())),
					Expr::value(Some(ecosystem)),
					Expr::value(Some(source_url)),
					Expr::value(query_dropped),
					Expr::value(sha256),
					Expr::value(size_bytes),
					Expr::value(cache_hit),
					Expr::value(verified),
					Expr::value(decision),
					Expr::value(findings_json),
					Expr::value(Option::<String>::None),
				])
				.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
				.build(PostgresQueryBuilder);
			TransactionExecutor::execute(tx, &sql, convert_values(args)).await?;
			Ok(())
		})
		.await?;
	Ok(())
}

/// Server-side [`PackageAuthority`] backed by PostgreSQL (`package_cache_entries` /
/// `run_package_events`), [`PackageObjects`], effective dependency policies, and
/// [`PackageInspector`].
#[derive(Clone)]
pub(crate) struct LocalPackages {
	pub(crate) store: Store,
	pub(crate) limits: CachePolicy,
}

impl LocalPackages {
	async fn load_policy(
		&self,
		outside: &mut OutsideTx,
		tenant_id: TenantId,
	) -> (DependencyPolicy, DateTime<Utc>) {
		let (mut dep_policy, now) = self
			.store
			.read_tenant(outside, tenant_id, |state, now| {
				Ok((state.registry.dependencies.clone(), now))
			})
			.await
			.unwrap_or_else(|_| (DependencyPolicy::default(), Utc::now()));
		if let Some(provider) = &self.store.package_policy {
			dep_policy.tenant = dep_policy.tenant.tighten(provider(tenant_id));
		}
		(dep_policy, now)
	}

	pub(crate) async fn open_with_outside(
		&self,
		outside: &mut OutsideTx,
		credential: &str,
		ask: OpenDownload,
	) -> app::Result<Opened> {
		let (auth, scope) = crate::egress::resolve(&self.store, outside, credential).await?;
		let Some((host, origin)) = source_origin(&ask.url) else {
			return Err(super::denied());
		};
		if let Err(code) = scope.permits_host(&host) {
			if code == SOURCE_FORBIDDEN {
				let _ = insert_package_event(
					&self.store,
					outside,
					auth,
					ask.id,
					"refused",
					&ask.artifact,
					&ask.url,
					ask.query_dropped,
					None,
					None,
					false,
					false,
					Some(code),
					&[],
				)
				.await;
			}
			return Ok(Opened::Refused { code: code.into() });
		}
		let (policy, policy_now) = self.load_policy(outside, scope.tenant_id).await;
		let eval_ctx = EvalContext {
			workspace: Some(auth.workspace_id),
			now: policy_now,
		};
		let prescreen = policy.prescreen_at(
			Subject::RuntimePackage,
			ask.artifact.ecosystem.as_str(),
			&ask.artifact.name,
			ask.artifact.version.as_deref(),
			&origin,
			None,
			eval_ctx,
		);
		if prescreen.iter().any(|f| f.decision != Decision::Allow) {
			let _ = insert_package_event(
				&self.store,
				outside,
				auth,
				ask.id,
				"refused",
				&ask.artifact,
				&ask.url,
				ask.query_dropped,
				None,
				None,
				false,
				false,
				Some("block"),
				&prescreen,
			)
			.await;
			return Ok(Opened::Refused {
				code: PACKAGE_REFUSED.into(),
			});
		}
		if !ask.cacheable
			|| !ask.artifact.ecosystem.cacheable()
			|| self.limits.max_bytes == 0
			|| self.store.package_objects.is_none()
		{
			return Ok(Opened::Miss);
		}

		let tenant_scope = DatabaseScope::Tenant(scope.tenant_id.get());
		let lookup_url = ask.url.clone();
		let tenant_id = scope.tenant_id.get();
		let looked = self
			.store
			.pool
			.atomic_read_only_with(outside, &tenant_scope, async move |tx| {
				let now = clock(tx).await?;
				let row = PackageCacheEntries::objects()
					.filter(PackageCacheEntries::field_tenant_id().eq(tenant_id))
					.filter(PackageCacheEntries::field_source_url().eq(lookup_url))
					.all_with_executor(tx)
					.await?
					.pop();
				Ok((row, now))
			})
			.await;
		let (Some(entry), now) = (match looked {
			Ok(found) => found,
			Err(error) => {
				tracing::warn!(%error, tenant = %scope.tenant_id, "Package cache lookup failed; falling back to upstream");
				return Ok(Opened::Miss);
			}
		}) else {
			return Ok(Opened::Miss);
		};

		let idle_cutoff = now - Duration::days(i64::from(self.limits.idle_days));
		if entry.last_used_at <= idle_cutoff {
			return Ok(Opened::Miss);
		}

		let entry_hosts: Vec<String> =
			serde_json::from_value(entry.hosts.clone()).unwrap_or_default();
		for cached_host in &entry_hosts {
			if let Err(code) = scope.permits_host(cached_host) {
				if code == SOURCE_FORBIDDEN {
					let _ = insert_package_event(
						&self.store,
						outside,
						auth,
						ask.id,
						"refused",
						&ask.artifact,
						&ask.url,
						ask.query_dropped,
						Some(&entry.sha256),
						u64::try_from(entry.size_bytes).ok(),
						false,
						true,
						Some(code),
						&[],
					)
					.await;
				}
				return Ok(Opened::Refused { code: code.into() });
			}
		}

		let hit_ctx = EvalContext {
			workspace: Some(auth.workspace_id),
			now,
		};
		let entry_prescreen = policy.prescreen_at(
			Subject::RuntimePackage,
			&entry.ecosystem,
			&entry.name,
			Some(&entry.version),
			&origin,
			Some(&entry.sha256),
			hit_ctx,
		);
		if entry_prescreen
			.iter()
			.any(|f| f.decision != Decision::Allow)
		{
			let _ = insert_package_event(
				&self.store,
				outside,
				auth,
				ask.id,
				"refused",
				&ask.artifact,
				&ask.url,
				ask.query_dropped,
				Some(&entry.sha256),
				u64::try_from(entry.size_bytes).ok(),
				false,
				true,
				Some("block"),
				&entry_prescreen,
			)
			.await;
			return Ok(Opened::Refused {
				code: PACKAGE_REFUSED.into(),
			});
		}

		if scope.inspect_downloads {
			let Some(inspector) = &self.store.package_inspector else {
				return Ok(Opened::Refused {
					code: INSPECTION_UNAVAILABLE.into(),
				});
			};
			let Some(objects) = &self.store.package_objects else {
				return Ok(Opened::Refused {
					code: INSPECTION_UNAVAILABLE.into(),
				});
			};
			let reader = match objects.get(scope.tenant_id, entry.id).await {
				Ok(Some(reader)) => reader,
				Ok(None) => {
					let _ = self.delete_entry(outside, scope.tenant_id, entry.id).await;
					return Ok(Opened::Miss);
				}
				Err(error) => {
					tracing::warn!(%error, tenant = %scope.tenant_id, "Package object store unavailable during cache-hit inspection; falling back to upstream");
					return Ok(Opened::Miss);
				}
			};
			let Ok(digest) = entry.sha256.parse::<Digest>() else {
				let _ = self.delete_entry(outside, scope.tenant_id, entry.id).await;
				return Ok(Opened::Miss);
			};
			let artifact = Artifact {
				ecosystem: entry
					.ecosystem
					.parse::<Ecosystem>()
					.unwrap_or(ask.artifact.ecosystem),
				name: entry.name.clone(),
				version: Some(entry.version.clone()),
			};
			let mut evidence = match inspector
				.inspect(scope.tenant_id, &artifact, &digest, reader)
				.await
			{
				Ok(evidence) => evidence,
				Err(error) => {
					tracing::warn!(%error, tenant = %scope.tenant_id, "Package inspector failed on cache hit; failing closed");
					return Ok(Opened::Refused {
						code: INSPECTION_UNAVAILABLE.into(),
					});
				}
			};
			if evidence.evaluated_at > now {
				evidence.evaluated_at = now;
			}
			let eval = policy.evaluate(&evidence, hit_ctx);
			if eval.decision != Decision::Allow {
				let _ = insert_package_event(
					&self.store,
					outside,
					auth,
					ask.id,
					"refused",
					&artifact,
					&ask.url,
					ask.query_dropped,
					Some(&entry.sha256),
					u64::try_from(entry.size_bytes).ok(),
					false,
					true,
					Some(decision_label(eval.decision)),
					&eval.findings,
				)
				.await;
				return Ok(Opened::Refused {
					code: PACKAGE_REFUSED.into(),
				});
			}
		}

		if now - entry.last_used_at >= Duration::seconds(TOUCH_INTERVAL_SECONDS) {
			let entry_id = entry.id;
			let touched = self
				.store
				.pool
				.atomic_with(outside, &tenant_scope, async move |tx| {
					let locked = lock_rows::<lock_order::PackageCacheEntries, lock_order::Update>(
						tx,
						SortedIds::new([entry_id]),
					)
					.await?;
					if locked.is_empty() {
						return Ok(());
					}
					let now = clock(tx).await?;
					if let Some(mut row) = PackageCacheEntries::objects()
						.filter(PackageCacheEntries::field_id().eq(entry_id))
						.all_with_executor(tx)
						.await?
						.pop()
					{
						row.last_used_at = now;
						row.put(tx).await?;
					}
					Ok(())
				})
				.await;
			if let Err(error) = touched {
				tracing::warn!(%error, entry = %entry.id, "Could not update package cache last_used_at");
			}
		}

		let Ok(size) = u64::try_from(entry.size_bytes) else {
			return Ok(Opened::Miss);
		};
		Ok(Opened::Hit {
			entry: entry.id,
			sha256: entry.sha256,
			size,
			hosts: entry_hosts,
			verified_by: entry.verified_by,
		})
	}

	pub(crate) async fn settle_with_outside(
		&self,
		outside: &mut OutsideTx,
		credential: &str,
		done: SettledDownload,
	) -> app::Result<Verdict> {
		let (auth, scope) = crate::egress::resolve(&self.store, outside, credential).await?;
		if done.outcome == "cache_hit" {
			insert_package_event(
				&self.store,
				outside,
				auth,
				done.id,
				"downloaded",
				&done.artifact,
				&done.url,
				done.query_dropped,
				Some(&done.sha256),
				Some(done.size),
				true,
				done.verification.is_verified(),
				Some("allow"),
				&[],
			)
			.await?;
			return Ok(Verdict::Deliver { publish: false });
		}

		let Some((url_host, origin)) = source_origin(&done.url) else {
			return Err(super::denied());
		};
		if let Err(code) = scope.permits_host(&url_host) {
			let _ = insert_package_event(
				&self.store,
				outside,
				auth,
				done.id,
				"refused",
				&done.artifact,
				&done.url,
				done.query_dropped,
				Some(&done.sha256),
				Some(done.size),
				false,
				done.verification.is_verified(),
				Some(code),
				&[],
			)
			.await;
			return Ok(Verdict::Refused {
				code: code.into(),
				findings: Vec::new(),
			});
		}
		for host in &done.hosts {
			if let Err(code) = scope.permits_host(host) {
				let _ = insert_package_event(
					&self.store,
					outside,
					auth,
					done.id,
					"refused",
					&done.artifact,
					&done.url,
					done.query_dropped,
					Some(&done.sha256),
					Some(done.size),
					false,
					done.verification.is_verified(),
					Some(code),
					&[],
				)
				.await;
				return Ok(Verdict::Refused {
					code: code.into(),
					findings: Vec::new(),
				});
			}
		}

		let (policy, policy_now) = self.load_policy(outside, scope.tenant_id).await;
		let eval_ctx = EvalContext {
			workspace: Some(auth.workspace_id),
			now: policy_now,
		};
		let prescreen = policy.prescreen_at(
			Subject::RuntimePackage,
			done.artifact.ecosystem.as_str(),
			done.artifact.name.as_str(),
			done.artifact.version.as_deref(),
			&origin,
			Some(&done.sha256),
			eval_ctx,
		);
		if prescreen.iter().any(|f| f.decision != Decision::Allow) {
			let _ = insert_package_event(
				&self.store,
				outside,
				auth,
				done.id,
				"refused",
				&done.artifact,
				&done.url,
				done.query_dropped,
				Some(&done.sha256),
				Some(done.size),
				false,
				done.verification.is_verified(),
				Some("block"),
				&prescreen,
			)
			.await;
			return Ok(Verdict::Refused {
				code: PACKAGE_REFUSED.into(),
				findings: prescreen,
			});
		}

		let mut recorded_findings = Vec::new();
		if scope.inspect_downloads {
			let (Some(inspector), Some(objects), Some(staged_id)) = (
				&self.store.package_inspector,
				&self.store.package_objects,
				done.staged,
			) else {
				return Ok(Verdict::Refused {
					code: INSPECTION_UNAVAILABLE.into(),
					findings: Vec::new(),
				});
			};
			let Ok(digest) = done.sha256.parse::<Digest>() else {
				return Ok(Verdict::Refused {
					code: INSPECTION_UNAVAILABLE.into(),
					findings: Vec::new(),
				});
			};
			let reader = match objects.get(scope.tenant_id, staged_id).await {
				Ok(Some(reader)) => reader,
				Ok(None) | Err(_) => {
					return Ok(Verdict::Refused {
						code: INSPECTION_UNAVAILABLE.into(),
						findings: Vec::new(),
					});
				}
			};
			let mut evidence = match inspector
				.inspect(scope.tenant_id, &done.artifact, &digest, reader)
				.await
			{
				Ok(evidence) => evidence,
				Err(error) => {
					tracing::warn!(%error, tenant = %scope.tenant_id, "Package inspector failed during settle; failing closed");
					return Ok(Verdict::Refused {
						code: INSPECTION_UNAVAILABLE.into(),
						findings: Vec::new(),
					});
				}
			};
			let settle_now = self
				.store
				.pool
				.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| clock(tx).await)
				.await
				.unwrap_or(policy_now);
			if evidence.evaluated_at > settle_now {
				evidence.evaluated_at = settle_now;
			}
			let eval = policy.evaluate(
				&evidence,
				EvalContext {
					workspace: Some(auth.workspace_id),
					now: settle_now,
				},
			);
			if eval.decision != Decision::Allow {
				let _ = insert_package_event(
					&self.store,
					outside,
					auth,
					done.id,
					"refused",
					&done.artifact,
					&done.url,
					done.query_dropped,
					Some(&done.sha256),
					Some(done.size),
					false,
					done.verification.is_verified(),
					Some(decision_label(eval.decision)),
					&eval.findings,
				)
				.await;
				return Ok(Verdict::Refused {
					code: PACKAGE_REFUSED.into(),
					findings: eval.findings,
				});
			}
			recorded_findings = eval.findings;
		}

		insert_package_event(
			&self.store,
			outside,
			auth,
			done.id,
			"downloaded",
			&done.artifact,
			&done.url,
			done.query_dropped,
			Some(&done.sha256),
			Some(done.size),
			false,
			done.verification.is_verified(),
			Some("allow"),
			&recorded_findings,
		)
		.await?;

		let publish = self
			.try_publish_cache_entry(outside, scope.tenant_id, &done)
			.await;
		Ok(Verdict::Deliver { publish })
	}

	async fn try_publish_cache_entry(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		done: &SettledDownload,
	) -> bool {
		let Some(staged_id) = done.staged else {
			return false;
		};
		if self.limits.max_bytes == 0
			|| self.store.package_objects.is_none()
			|| !done.artifact.ecosystem.cacheable()
			|| done.size == 0
			|| done.size > self.limits.max_bytes
			|| done.url.is_empty()
			|| done.url.len() > MAX_SOURCE_URL_CHARS
		{
			return false;
		}
		let Some(version) = done
			.artifact
			.version
			.as_deref()
			.filter(|v| !v.is_empty())
			.map(str::to_owned)
		else {
			return false;
		};
		let Verification::Verified { by, integrity } = &done.verification else {
			return false;
		};
		let Some(sha256) = valid_sha256(&done.sha256) else {
			return false;
		};
		let Ok(size_bytes) = i64::try_from(done.size) else {
			return false;
		};
		let hosts_json: Value = json!(done.hosts);
		let source_url = done.url.clone();
		let ecosystem = done.artifact.ecosystem.as_str().to_owned();
		let name = done.artifact.name.clone();
		let verified_by = by.clone();
		let upstream_integrity = integrity.clone();
		let max_bytes = self.limits.max_bytes;
		let need_bytes = done.size;
		let tenant_scope = DatabaseScope::Tenant(tenant.get());

		let outcome = self
			.store
			.pool
			.atomic_with(outside, &tenant_scope, async move |tx| {
				if lock_rows::<lock_order::Tenants, lock_order::KeyShare>(
					tx,
					SortedIds::new([tenant.get()]),
				)
				.await?
				.is_empty()
				{
					return Ok((false, Vec::new()));
				}
				let initial = PackageCacheEntries::rows(tx, tenant.get()).await?;
				let existing = if initial.is_empty() {
					initial
				} else {
					let ids = initial.iter().map(|row| row.id);
					lock_rows::<lock_order::PackageCacheEntries, lock_order::Update>(
						tx,
						SortedIds::new(ids),
					)
					.await?;
					PackageCacheEntries::rows(tx, tenant.get()).await?
				};
				if existing.iter().any(|row| row.source_url == source_url) {
					return Ok((false, Vec::new()));
				}
				let summary: Vec<(Uuid, u64, DateTime<Utc>)> = existing
					.iter()
					.map(|row| {
						(
							row.id,
							u64::try_from(row.size_bytes).unwrap_or(0),
							row.last_used_at,
						)
					})
					.collect();
				let evict_ids = victims(&summary, need_bytes, max_bytes);
				let evict_set: HashSet<Uuid> = evict_ids.iter().copied().collect();
				let now = clock(tx).await?;
				// Insert first? No: if another racer inserted the exact same source_url on an
				// empty table, evict_ids is empty anyway; if non-empty, locking existing rows
				// serialized us, and if ON CONFLICT hits we abort so evictions roll back cleanly.
				for row in existing {
					if evict_set.contains(&row.id) {
						row.remove(tx).await?;
					}
				}
				// orm-query-exception: idempotent ON CONFLICT (tenant_id, source_url) DO NOTHING publish race.
				let (sql, args) = Query::insert()
					.into_table(Alias::new("package_cache_entries"))
					.columns([
						Alias::new("id"),
						Alias::new("tenant_id"),
						Alias::new("source_url"),
						Alias::new("hosts"),
						Alias::new("ecosystem"),
						Alias::new("name"),
						Alias::new("version"),
						Alias::new("sha256"),
						Alias::new("upstream_integrity"),
						Alias::new("verified_by"),
						Alias::new("size_bytes"),
						Alias::new("created_at"),
						Alias::new("last_used_at"),
					])
					.values_panic([
						Expr::value(staged_id),
						Expr::value(tenant.get()),
						Expr::value(source_url),
						Expr::value(hosts_json),
						Expr::value(ecosystem),
						Expr::value(name),
						Expr::value(version),
						Expr::value(sha256),
						Expr::value(upstream_integrity),
						Expr::value(verified_by),
						Expr::value(size_bytes),
						Expr::value(now),
						Expr::value(now),
					])
					.on_conflict(
						OnConflict::columns([Alias::new("tenant_id"), Alias::new("source_url")])
							.do_nothing()
							.to_owned(),
					)
					.build(PostgresQueryBuilder);
				let inserted = TransactionExecutor::execute(tx, &sql, convert_values(args)).await?;
				if inserted.rows_affected == 0 {
					return Err(Error::Conflict("package_cache_publish_race".into()));
				}
				Ok((true, evict_ids))
			})
			.await;

		match outcome {
			Ok((published, evict_ids)) => {
				if published && let Some(objects) = &self.store.package_objects {
					for id in evict_ids {
						if let Err(error) = objects.delete(tenant, id).await {
							tracing::warn!(%error, %tenant, %id, "Could not delete evicted package cache object");
						}
					}
				}
				published
			}
			Err(Error::Conflict(code)) if code == "package_cache_publish_race" => false,
			Err(error) => {
				tracing::warn!(%error, %tenant, "Package cache publish failed; download delivered without caching");
				false
			}
		}
	}

	async fn delete_entry(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		entry: Uuid,
	) -> app::Result<()> {
		let tenant_scope = DatabaseScope::Tenant(tenant.get());
		self.store
			.pool
			.atomic_with(outside, &tenant_scope, async move |tx| {
				if lock_rows::<lock_order::Tenants, lock_order::KeyShare>(
					tx,
					SortedIds::new([tenant.get()]),
				)
				.await?
				.is_empty()
				{
					return Ok(());
				}
				let locked = lock_rows::<lock_order::PackageCacheEntries, lock_order::Update>(
					tx,
					SortedIds::new([entry]),
				)
				.await?;
				if locked.is_empty() {
					return Ok(());
				}
				if let Some(row) = PackageCacheEntries::objects()
					.filter(PackageCacheEntries::field_tenant_id().eq(tenant.get()))
					.filter(PackageCacheEntries::field_id().eq(entry))
					.all_with_executor(tx)
					.await?
					.pop()
				{
					row.remove(tx).await?;
				}
				Ok(())
			})
			.await?;
		if let Some(objects) = &self.store.package_objects
			&& let Err(error) = objects.delete(tenant, entry).await
		{
			tracing::warn!(%error, %tenant, %entry, "Could not delete broken package cache object");
		}
		Ok(())
	}

	pub(crate) async fn broken_with_outside(
		&self,
		outside: &mut OutsideTx,
		credential: &str,
		entry: Uuid,
	) -> app::Result<()> {
		let (_, scope) = crate::egress::resolve(&self.store, outside, credential).await?;
		self.delete_entry(outside, scope.tenant_id, entry).await
	}
}

#[async_trait]
impl PackageAuthority for LocalPackages {
	async fn open(&self, credential: &str, ask: OpenDownload) -> app::Result<Opened> {
		let this = self.clone();
		let credential = credential.to_owned();
		try_isolated_root(move |outside| {
			Box::pin(async move { this.open_with_outside(outside, &credential, ask).await })
		})
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))?
	}

	async fn settle(&self, credential: &str, done: SettledDownload) -> app::Result<Verdict> {
		let this = self.clone();
		let credential = credential.to_owned();
		try_isolated_root(move |outside| {
			Box::pin(async move { this.settle_with_outside(outside, &credential, done).await })
		})
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))?
	}

	async fn broken(&self, credential: &str, entry: Uuid) -> app::Result<()> {
		let this = self.clone();
		let credential = credential.to_owned();
		try_isolated_root(move |outside| {
			Box::pin(async move { this.broken_with_outside(outside, &credential, entry).await })
		})
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))?
	}
}

/// Delete idle package cache entries and orphaned staged objects for one Tenant.
pub(crate) async fn sweep_tenant_cache(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	limits: CachePolicy,
	now: DateTime<Utc>,
) -> app::Result<usize> {
	let idle_cutoff = now - Duration::days(i64::from(limits.idle_days));
	let orphan_cutoff = now - Duration::hours(ORPHAN_STAGED_HOURS);
	let tenant_scope = DatabaseScope::Tenant(tenant.get());

	let (removed_ids, live_ids) = store
		.pool
		.atomic_with(outside, &tenant_scope, async move |tx| {
			if lock_rows::<lock_order::Tenants, lock_order::KeyShare>(
				tx,
				SortedIds::new([tenant.get()]),
			)
			.await?
			.is_empty()
			{
				return Ok((Vec::new(), HashSet::new()));
			}
			let expired = PackageCacheEntries::objects()
				.filter(PackageCacheEntries::field_tenant_id().eq(tenant.get()))
				.filter(PackageCacheEntries::field_last_used_at().lte(idle_cutoff))
				.all_with_executor(tx)
				.await?;
			let mut removed = Vec::new();
			if !expired.is_empty() {
				let ids: Vec<Uuid> = expired.iter().map(|row| row.id).collect();
				lock_rows::<lock_order::PackageCacheEntries, lock_order::Update>(
					tx,
					SortedIds::new(ids),
				)
				.await?;
				let confirmed = PackageCacheEntries::objects()
					.filter(PackageCacheEntries::field_tenant_id().eq(tenant.get()))
					.filter(PackageCacheEntries::field_last_used_at().lte(idle_cutoff))
					.all_with_executor(tx)
					.await?;
				for row in confirmed {
					removed.push(row.id);
					row.remove(tx).await?;
				}
			}
			let live: HashSet<Uuid> = PackageCacheEntries::rows(tx, tenant.get())
				.await?
				.into_iter()
				.map(|row| row.id)
				.collect();
			Ok((removed, live))
		})
		.await?;

	let mut deleted = removed_ids.len();
	if let Some(objects) = &store.package_objects {
		for id in &removed_ids {
			if let Err(error) = objects.delete(tenant, *id).await {
				tracing::warn!(%error, %tenant, %id, "Could not delete expired package cache object");
			}
		}
		match objects.list_older_than(tenant, orphan_cutoff).await {
			Ok(old_objects) => {
				for id in old_objects {
					if !live_ids.contains(&id) {
						if let Err(error) = objects.delete(tenant, id).await {
							tracing::warn!(%error, %tenant, %id, "Could not delete orphaned staged package object");
						} else {
							deleted += 1;
						}
					}
				}
			}
			Err(error) => {
				tracing::warn!(%error, %tenant, "Could not list old package objects for orphan sweep");
			}
		}
	}
	Ok(deleted)
}

/// Hourly Worker sweep across Tenants holding package cache entries idle beyond `limits.idle_days`.
pub(crate) async fn sweep_idle_cache(
	store: &Store,
	outside: &mut OutsideTx,
	limits: CachePolicy,
) -> app::Result<usize> {
	let (tenants, now) = store
		.pool
		.atomic_read_only_with(outside, &DatabaseScope::Global, async move |tx| {
			let now = clock(tx).await?;
			let cutoff = now - Duration::days(i64::from(limits.idle_days));
			let tenants = scope::idle_package_tenants(tx, cutoff, SWEEP_TENANT_BATCH).await?;
			Ok((tenants, now))
		})
		.await?;
	let mut total = 0usize;
	for tenant_id in tenants {
		match sweep_tenant_cache(store, outside, tenant_id.into(), limits, now).await {
			Ok(count) => total += count,
			Err(error) => {
				tracing::warn!(%error, tenant = %tenant_id, "Idle package cache sweep failed for Tenant");
			}
		}
	}
	Ok(total)
}
