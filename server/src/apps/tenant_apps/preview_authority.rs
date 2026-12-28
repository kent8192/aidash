//! Preview gateway authority helpers for Tenant App Placement origins (#1658 d8, d9, d10, d16, d21, d37).
//!
//! Stage 3 wires `Gateway::app` and `Gateway::app_events` in
//! `server/src/apps/execution/repositories/previews.rs` to call [`handle_app`]
//! and [`handle_app_events`]. Both return `Ok(None)` for non-app or unknown
//! hosts so Live preview and Handover routing remain untouched.
use super::{
	builtins::BuiltinAppPackage,
	pod_runtime::{self, AppPackage},
	reach::{AppApprovals, Viewer, limited},
	repository::{self, StoredAppVersion},
	service::{VIEWER_TOKEN_SECONDS, mint_viewer_token, narrow_effects_for_method},
	trials,
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::OutsideTx;
use aidash_application::ports::app_pods::AppPodState;
use aidash_application::preview::{AppEventStream, AppProxyTarget, AppStaticAsset, AppUpstream};
use aidash_domain::{
	app_api::{AidashDataKind, AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects},
	apps::is_safe_relative_path,
	nodes::NodeName,
	preview::{PreviewLabel, PreviewSecret, Session, label_of},
	registry::EntityRef,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

/// The cookie, the session or the Placement does not let this person look.
const NOT_THE_VIEWER: Error = Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied);

struct ResolvedAppVersion {
	version_id: Uuid,
	version: String,
	static_dir: String,
	effective_effects: DeclaredEffects,
	builtin_index: Option<usize>,
	stored_marketplace: Option<StoredAppVersion>,
	/// An App Trial reads only, whatever the method (#1658 d44).
	trial: bool,
	/// The Nodes where people may use this version.
	approvals: AppApprovals,
}

impl ResolvedAppVersion {
	/// What the Viewer Token of one request may do.
	fn effects_for(&self, method: &str) -> DeclaredEffects {
		narrow_effects_for_method(
			&self.effective_effects,
			self.trial || is_read_only_method(method),
		)
	}

	fn resolve_static(
		&self,
		builtins: &[BuiltinAppPackage],
		request_path: &str,
	) -> Option<(String, Vec<u8>)> {
		if let Some(idx) = self.builtin_index {
			return builtins.get(idx)?.static_asset(request_path);
		}
		let stored = self.stored_marketplace.as_ref()?;
		let trimmed = request_path.split(['?', '#']).next().unwrap_or("");
		let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
		let prefix = format!("{}/", self.static_dir);
		let rel = trimmed.strip_prefix(&prefix).unwrap_or(trimmed);
		if !is_safe_relative_path(rel)
			|| rel == "_aidash"
			|| rel.starts_with("_aidash/")
			|| rel == "__aidash"
			|| rel.starts_with("__aidash/")
		{
			return None;
		}
		let encoded = stored.static_assets_b64.get(rel)?;
		let bytes = STANDARD.decode(encoded).ok()?;
		let media_type = mime_guess::from_path(rel)
			.first_or_octet_stream()
			.essence_str()
			.to_owned();
		Some((media_type, bytes))
	}
}

fn declared_kinds_of(effects: &DeclaredEffects) -> Vec<AidashDataKind> {
	effects
		.iter()
		.filter_map(|effect| match effect {
			DeclaredEffect::Aidash(kind) => Some(*kind),
			_ => None,
		})
		.collect()
}

fn is_read_only_method(method: &str) -> bool {
	method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

async fn resolve_serving_version(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
) -> Result<ResolvedAppVersion> {
	if let Some((idx, pkg)) = builtins
		.iter()
		.enumerate()
		.find(|(_, pkg)| pkg.manifest.id == app_id)
	{
		return Ok(ResolvedAppVersion {
			version_id: pkg.version_id,
			version: pkg.manifest.version.clone(),
			static_dir: pkg.manifest.static_dir.clone(),
			effective_effects: pkg.effective_effects.clone(),
			builtin_index: Some(idx),
			stored_marketplace: None,
			trial: false,
			approvals: AppApprovals::BUILT_IN,
		});
	}
	let serving = repository::get_serving_version(&mut *tx, tenant, app_id)
		.await?
		.ok_or_else(|| Error::Conflict("APP_WITHDRAWN".into()))?;
	let Some(version) = serving.version else {
		return Err(Error::Conflict("APP_WITHDRAWN".into()));
	};
	let stored = repository::get_app_version(tx, tenant, app_id, &version).await?;
	usable(tx, tenant, stored)
		.await?
		.ok_or_else(|| Error::Conflict("APP_WITHDRAWN".into()))
}

/// A stored version that people may open: approved and not withdrawn.
async fn usable(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	stored: Option<StoredAppVersion>,
) -> Result<Option<ResolvedAppVersion>> {
	let Some(stored) = stored.filter(|stored| stored.approved && !stored.withdrawn) else {
		return Ok(None);
	};
	let approvals = AppApprovals::of(tx, tenant, &stored).await?;
	resolve_stored_version(stored, approvals, false).map(Some)
}

fn resolve_stored_version(
	stored: StoredAppVersion,
	approvals: AppApprovals,
	trial: bool,
) -> Result<ResolvedAppVersion> {
	Ok(ResolvedAppVersion {
		version_id: stored.version_id,
		version: stored.manifest.version.clone(),
		static_dir: stored.manifest.static_dir.clone(),
		effective_effects: stored.manifest.approved_effects(&stored.chosen_agents)?,
		builtin_index: None,
		stored_marketplace: Some(stored),
		trial,
		approvals,
	})
}

async fn resolve_app_host(
	outside: &mut OutsideTx,
	store: &Store,
	domain: &str,
	host: &str,
) -> Result<Option<repository::AppPreviewRecord>> {
	let Some(raw_label) = label_of(host, domain) else {
		return Ok(None);
	};
	let Ok(label) = PreviewLabel::parse(raw_label) else {
		return Ok(None);
	};
	repository::resolve_app_preview_by_label(outside, &store.pool, &label).await
}

/// A version, and the Nodes where this person uses it through the Placement.
struct OpenedVersion {
	version: ResolvedAppVersion,
	nodes: Vec<NodeName>,
}

struct VerifiedViewerContext {
	preview_id: Uuid,
	placement_id: Uuid,
	tenant: String,
	session_id: Uuid,
	frame_ancestor: String,
	subject: String,
	placement_spec: aidash_domain::apps::PlacementSpec,
	opened: OpenedVersion,
	/// The version it replaces, which answers until this one has run once.
	predecessor: Option<OpenedVersion>,
	always_on: bool,
}

async fn authorize_session_and_placement(
	outside: &mut OutsideTx,
	store: &Store,
	builtins: &[BuiltinAppPackage],
	preview: repository::AppPreviewRecord,
	cookie: &str,
) -> Result<VerifiedViewerContext> {
	let secret = PreviewSecret::parse(cookie).map_err(|_| NOT_THE_VIEWER)?;
	let session = repository::get_active_app_preview_session(
		outside,
		&store.pool,
		&preview.tenant,
		preview.preview_id,
		&secret.digest(),
	)
	.await?
	.ok_or(NOT_THE_VIEWER)?;
	if (Session {
		expires_at: session.expires_at,
	})
	.accept(Utc::now())
	.is_err()
	{
		return Err(NOT_THE_VIEWER);
	}
	crate::database::authority_change::enter(&store.pool, &preview.tenant).await;
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: session.credential_id,
		tenant: preview.tenant.clone(),
		subject: session.subject.clone(),
	};
	Access::scoped(outside, store, &identity, async |access| {
		let placed =
			repository::get_placement(&mut **access.tx, &preview.tenant, preview.placement_id)
				.await?;
		let (placement, trial) = match placed {
			Some(placement) => (placement, None),
			None => {
				let trial = trials::load(access, preview.placement_id)
					.await?
					.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
				(trial.placement, Some(trial.version))
			}
		};
		let viewer = Viewer::of(access).await?;
		if !viewer.admitted_by(&placement, None) {
			return Err(NOT_THE_VIEWER);
		}
		let scope = placement.spec.to_placement_scope()?;
		// The approvals of the version that answers decide where it may.
		let open = |version: ResolvedAppVersion| {
			let nodes = viewer.reach(&version.approvals).within(&scope);
			(!nodes.is_empty()).then_some(OpenedVersion { version, nodes })
		};
		let resolved_version = match trial {
			Some(version) => resolve_stored_version(version, AppApprovals::TRIAL, true)?,
			None => {
				resolve_serving_version(
					access.tx.native_mut(),
					&preview.tenant,
					builtins,
					&placement.spec.app_id,
				)
				.await?
			}
		};
		let serving = repository::get_serving_version(
			&mut **access.tx,
			&preview.tenant,
			&placement.spec.app_id,
		)
		.await?;
		let builtin = resolved_version.builtin_index.is_some();
		let is_trial = resolved_version.trial;
		let opened = open(resolved_version).ok_or(NOT_THE_VIEWER)?;
		let always_on = serving.as_ref().is_some_and(|row| row.always_on);
		// A trial shows its own version, never the one in service before it.
		let chosen = serving.filter(|_| !builtin && !is_trial);
		let predecessor = match chosen.as_ref().and_then(|row| row.answering_meanwhile()) {
			Some(version) => {
				let tx = access.tx.native_mut();
				let stored = repository::get_app_version(
					tx,
					&preview.tenant,
					&placement.spec.app_id,
					version,
				)
				.await?;
				usable(tx, &preview.tenant, stored).await?.and_then(open)
			}
			None => None,
		};
		Ok(VerifiedViewerContext {
			preview_id: preview.preview_id,
			placement_id: preview.placement_id,
			tenant: preview.tenant,
			session_id: session.id,
			frame_ancestor: session.origin,
			subject: session.subject,
			placement_spec: placement.spec,
			opened,
			predecessor,
			always_on,
		})
	})
	.await
}

/// Implements `aidash_application::preview::Authority::app` for Tenant App origins.
///
/// Returns `Ok(None)` when `host` is unknown or does not belong to a `kind = 'app'`
/// `core_previews` row. Rechecks live viewer authority on every request, short-circuits
/// `static/` assets without waking the App Pod, and mints a 60 s Placement-scoped
/// Viewer Token (with `read_only = true` and `records:write` / `notify` stripped for
/// `GET` and `HEAD`, and for every method of an App Trial).
#[allow(clippy::too_many_arguments)]
pub async fn handle_app(
	outside: &mut OutsideTx,
	store: &Store,
	domain: &str,
	signing_key: Option<&[u8; 32]>,
	builtins: &'static [BuiltinAppPackage],
	cdn_allowlist: &[String],
	host: &str,
	cookie: &str,
	method: &str,
	path: &str,
) -> aidash_application::Result<Option<AppProxyTarget>> {
	let Some(preview) = resolve_app_host(outside, store, domain, host).await? else {
		return Ok(None);
	};
	let ctx = authorize_session_and_placement(outside, store, builtins, preview, cookie).await?;
	let read_only = is_read_only_method(method);
	let OpenedVersion {
		mut version,
		mut nodes,
	} = ctx.opened;
	if let Some(predecessor) = ctx.predecessor
		&& let Some(stored) = version.stored_marketplace.clone()
	{
		// The new Pod starts first; until it runs, the version before it answers
		// with its own files (#1658 d12).
		let package = AppPackage::stored(&ctx.tenant, stored)?;
		match pod_runtime::ensure(outside, store, &package, ctx.always_on).await {
			Ok(AppPodState::Ready { .. }) => {
				pod_runtime::settle(outside, store, &package).await?;
			}
			Ok(_) => OpenedVersion { version, nodes } = predecessor,
			Err(error) => {
				tracing::warn!(app = ctx.placement_spec.app_id, %error, "a new app version cannot start yet");
				OpenedVersion { version, nodes } = predecessor;
			}
		}
	}
	let version_id = version.version_id;
	let app_id = ctx.placement_spec.app_id.clone();
	let version_str = version.version.clone();
	let target = |upstream| AppProxyTarget {
		preview_id: ctx.preview_id,
		placement_id: ctx.placement_id,
		app_version_id: version_id,
		app_id: app_id.clone(),
		version: version_str.clone(),
		tenant: ctx.tenant.clone(),
		session: ctx.session_id,
		frame_ancestor: ctx.frame_ancestor.clone(),
		cdn_allowlist: cdn_allowlist.to_vec(),
		upstream,
		read_only,
	};

	// Serve `static/` assets directly from the gateway without waking the App Pod (#1658 d16).
	if read_only && let Some((media_type, bytes)) = version.resolve_static(builtins, path) {
		return Ok(Some(target(AppUpstream::Static(AppStaticAsset {
			placement_id: ctx.placement_id,
			tenant: ctx.tenant.clone(),
			session: ctx.session_id,
			frame_ancestor: ctx.frame_ancestor.clone(),
			cdn_allowlist: cdn_allowlist.to_vec(),
			media_type,
			bytes,
		}))));
	}

	let Some(signing_key) = signing_key else {
		return Err(Error::Unavailable(
			"App API signing key is not configured for this preview gateway".into(),
		)
		.into());
	};
	let package = match (version.builtin_index, version.stored_marketplace.take()) {
		(Some(index), _) => AppPackage::builtin(&ctx.tenant, &builtins[index])?,
		(None, Some(stored)) => AppPackage::stored(&ctx.tenant, stored)?,
		(None, None) => return Err(Error::Conflict("APP_WITHDRAWN".into()).into()),
	};
	let address = match pod_runtime::ensure(outside, store, &package, ctx.always_on).await? {
		AppPodState::Ready { address } => address,
		AppPodState::Starting | AppPodState::NeedsPackage { .. } => {
			return Ok(Some(target(AppUpstream::Starting)));
		}
		AppPodState::NoRoom => return Ok(Some(target(AppUpstream::NoRoom))),
		AppPodState::Failed { .. } => return Ok(Some(target(AppUpstream::Failed))),
	};
	let mut placement_scope = ctx.placement_spec.to_placement_scope()?;
	if version.builtin_index.is_none() {
		placement_scope = limited(placement_scope, &nodes);
	}
	let declared_effects = version.effects_for(method);
	let claims = AppTokenClaims {
		tenant: ctx.tenant.clone(),
		subject: ctx.subject.clone(),
		caller_kind: AppCallerKind::ViewerToken,
		app_version_id: Some(version_id),
		app: Some(EntityRef {
			id: ctx.placement_spec.app_id.clone(),
			version: version.version.clone(),
		}),
		placement: Some(placement_scope),
		// Settings are read live from the App API, never embedded in the token (#1658 d37).
		placement_settings: Value::Object(serde_json::Map::new()),
		node: None,
		declared_effects,
		run_id: None,
		run_task_id: None,
		duty_id: None,
		script_tool_version: None,
		invocation_id: None,
		exp: Utc::now().timestamp() + VIEWER_TOKEN_SECONDS,
	};
	let viewer_token = mint_viewer_token(signing_key, &claims)?;
	Ok(Some(target(AppUpstream::Pod {
		address,
		viewer_token,
	})))
}

/// Implements `aidash_application::preview::Authority::app_touch` by renewing
/// `aidash.run/used-at` for a running, non-withdrawn App Pod (#1658).
pub async fn touch_app(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	app_id: &str,
	version: &str,
) -> aidash_application::Result<()> {
	let Some((package, always_on)) =
		pod_runtime::load(outside, store, tenant, app_id, version).await?
	else {
		return Ok(());
	};
	pod_runtime::ensure(outside, store, &package, always_on).await?;
	Ok(())
}

/// Implements `aidash_application::preview::Authority::app_events` for `/_aidash/events`,
/// `/_aidash/theme.css`, and `/_aidash/bridge.js` without waking any App Pod (#1658 d21, d31).
pub async fn handle_app_events(
	outside: &mut OutsideTx,
	store: &Store,
	domain: &str,
	builtins: &[BuiltinAppPackage],
	cdn_allowlist: &[String],
	host: &str,
	cookie: &str,
) -> aidash_application::Result<Option<AppEventStream>> {
	let Some(preview) = resolve_app_host(outside, store, domain, host).await? else {
		return Ok(None);
	};
	let ctx = authorize_session_and_placement(outside, store, builtins, preview, cookie).await?;
	// The page on screen comes from the version that answers, as in `handle_app`.
	let OpenedVersion { version, nodes } = ctx.predecessor.unwrap_or(ctx.opened);
	let effects = &version.effective_effects;
	let records = effects
		.iter()
		.any(|effect| matches!(effect, DeclaredEffect::RecordsRead));
	let declared_kinds = declared_kinds_of(effects);
	Ok(Some(AppEventStream {
		preview_id: ctx.preview_id,
		placement_id: ctx.placement_id,
		app_version_id: version.version_id,
		tenant: ctx.tenant,
		session: ctx.session_id,
		frame_ancestor: ctx.frame_ancestor,
		cdn_allowlist: cdn_allowlist.to_vec(),
		subject: ctx.subject,
		records,
		declared_kinds,
		allowed_nodes: nodes,
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::serving_get(false, "GET", false)]
	#[case::serving_post(false, "POST", true)]
	#[case::trial_get(true, "GET", false)]
	#[case::trial_post(true, "POST", false)]
	fn a_trial_only_reads_whatever_the_method(
		#[case] trial: bool,
		#[case] method: &str,
		#[case] writes: bool,
	) {
		let declared: Vec<DeclaredEffect> = serde_json::from_value(serde_json::json!([
			"records:read",
			"records:write",
			"notify",
			"events:emit"
		]))
		.unwrap();
		let version = ResolvedAppVersion {
			version_id: Uuid::nil(),
			version: "1.0.0".into(),
			static_dir: "static".into(),
			effective_effects: DeclaredEffects::new(declared.clone()),
			builtin_index: None,
			stored_marketplace: None,
			trial,
			approvals: AppApprovals::TRIAL,
		};
		let expected = DeclaredEffects::new(if writes {
			declared
		} else {
			vec![DeclaredEffect::RecordsRead]
		});
		assert_eq!(version.effects_for(method), expected);
	}
}
