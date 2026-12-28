//! The App Pods of this Deployment (#1658 d7): which package a Pod gets, how one
//! is started ahead, and which ones are no longer needed. The Runner, or this
//! host with `AIDASH_APP_POD_RUNTIME=local`, runs them.
use super::{
	builtins::{self, BuiltinAppPackage},
	repository::{self, StoredAppVersion},
};
use crate::{Error, Result, apps::registry::repositories::script_tools, store::Store};
use aidash_application::{
	OutsideTx,
	ports::{
		app_pods::{
			AppPodKey, AppPodState, AppPodSummary, AppPods, AppToolReply, CallAppTool,
			EnsureAppPod, StopAppPods, TOOL_SECONDS,
		},
		capabilities::execution_pod::EgressCredential,
	},
	script_tools::protocol::ScriptArtifact,
	tenancy::TenancyScope,
};
use aidash_runtime::app_pods::LocalAppPods;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
	time::Duration,
};
use tokio::{
	sync::{Notify, watch},
	time::Instant,
};
use uuid::Uuid;

/// How often this process looks for Pods that are no longer needed.
const SWEEP: Duration = Duration::from_secs(15);
/// How often it looks at a Pod it starts ahead, and for how long.
const WARM_STEP: Duration = Duration::from_secs(1);
const WARM_LIMIT: Duration = Duration::from_secs(120);
/// Nobody uses a version that no longer serves after this. `used_at` is exact to
/// a minute only.
const REPLACED_IDLE: i64 = 120;
/// Nobody waits any more for a Pod that did not start by then.
const STUCK_IDLE: i64 = 600;
/// The process that made a screen's call ended before the call did.
const LOST_CALL: chrono::TimeDelta = chrono::TimeDelta::minutes(5);
/// How long a screen's tool waits for the Pod.
const TOOL_WAIT: Duration = Duration::from_secs(30);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What this process knows about the Pods between two sweeps.
#[derive(Default)]
struct Known {
	/// A version never changes, so neither does the digest of its package.
	digests: Mutex<HashMap<Uuid, String>>,
	/// By Tenant, app and version, for the badges of the dashboard.
	status: Mutex<HashMap<(String, String, String), &'static str>>,
	warming: Mutex<HashMap<(String, String), (WarmApp, Instant)>>,
	wake: Notify,
}
static KNOWN: LazyLock<Known> = LazyLock::new(Known::default);

/// An app version whose Pod starts before anybody opens it (#1658 d17).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmApp {
	pub app: String,
	pub version: String,
}

/// The files of one app version, ready for its Pod.
pub struct AppPackage {
	tenant: String,
	app: String,
	version: String,
	digest: String,
	files: Files,
}
enum Files {
	Builtin(&'static BuiltinAppPackage),
	Stored(BTreeMap<String, String>),
}

impl Files {
	/// The same files always give the same archive, because its digest names the Pod.
	fn archive(&self) -> Result<Vec<u8>> {
		match self {
			Self::Builtin(package) => archive(&package.read_all_files()?),
			Self::Stored(files) => archive(files),
		}
	}
}

/// A tar archive of `files`: text, or `base64:` and the bytes.
fn archive(files: &BTreeMap<String, String>) -> Result<Vec<u8>> {
	let invalid = |error: &dyn std::fmt::Display| Error::Internal(format!("app package: {error}"));
	let mut package = tar::Builder::new(Vec::new());
	for (path, text) in files {
		let decoded = text
			.strip_prefix("base64:")
			.map(|encoded| STANDARD.decode(encoded))
			.transpose()
			.map_err(|error| invalid(&error))?;
		let bytes = decoded.as_deref().unwrap_or(text.as_bytes());
		let mut header = tar::Header::new_gnu();
		header.set_size(bytes.len() as u64);
		header.set_mode(0o644);
		header.set_mtime(0);
		package
			.append_data(&mut header, path, bytes)
			.map_err(|error| invalid(&error))?;
	}
	package.into_inner().map_err(|error| invalid(&error))
}

impl AppPackage {
	fn new(tenant: &str, app: &str, version: &str, version_id: Uuid, files: Files) -> Result<Self> {
		let known = locked(&KNOWN.digests).get(&version_id).cloned();
		let digest = match known {
			Some(digest) => digest,
			None => {
				let digest = format!("{:x}", Sha256::digest(files.archive()?));
				locked(&KNOWN.digests).insert(version_id, digest.clone());
				digest
			}
		};
		Ok(Self {
			tenant: tenant.to_owned(),
			app: app.to_owned(),
			version: version.to_owned(),
			digest,
			files,
		})
	}

	pub fn builtin(tenant: &str, package: &'static BuiltinAppPackage) -> Result<Self> {
		Self::new(
			tenant,
			&package.manifest.id,
			&package.manifest.version,
			package.version_id,
			Files::Builtin(package),
		)
	}

	pub fn stored(tenant: &str, version: StoredAppVersion) -> Result<Self> {
		Self::new(
			tenant,
			&version.manifest.id,
			&version.manifest.version,
			version.version_id,
			Files::Stored(version.package_files),
		)
	}

	fn key(&self) -> AppPodKey {
		AppPodKey {
			tenant: self.tenant.clone(),
			app: self.app.clone(),
			version: self.version.clone(),
			package: self.digest.clone(),
		}
	}
}

/// Where the App Pods run, if this Deployment can run any.
fn backend(store: &Store) -> Result<Arc<dyn AppPods>> {
	static LOCAL: LazyLock<Option<Arc<LocalAppPods>>> = LazyLock::new(|| {
		(std::env::var("AIDASH_APP_POD_RUNTIME").ok()? == "local").then(|| {
			let programs = std::env::var("AIDASH_APP_POD_PROGRAMS")
				.unwrap_or_else(|_| "runner/app_pod".to_owned());
			let api = std::env::var("AIDASH_APP_POD_API_URL")
				.unwrap_or_else(|_| "http://127.0.0.1:8000/".to_owned());
			Arc::new(LocalAppPods::new(programs, api))
		})
	});
	if let Some(local) = &*LOCAL {
		return Ok(local.clone());
	}
	Ok(Arc::new(crate::bootstrap::operation_runner(store)?))
}

pub fn available(store: &Store) -> bool {
	backend(store).is_ok()
}

fn note(tenant: &str, app: &str, version: &str, status: &'static str) {
	locked(&KNOWN.status).insert((tenant.into(), app.into(), version.into()), status);
}

/// What the dashboard says about the Pod of an app version.
pub fn status(tenant: &str, app: &str, version: &str) -> &'static str {
	locked(&KNOWN.status)
		.get(&(tenant.into(), app.into(), version.into()))
		.copied()
		.unwrap_or("stopped")
}

fn status_of(pod: &AppPodSummary) -> &'static str {
	if pod.ready {
		"running"
	} else if pod.ending {
		"draining"
	} else if pod.failure.is_some() {
		"failed"
	} else {
		"starting"
	}
}

/// Starts the Pod of `package` unless it runs, hands it the package when it asks,
/// and says how far it is.
pub async fn ensure(
	outside: &mut OutsideTx,
	store: &Store,
	package: &AppPackage,
	always_on: bool,
) -> Result<AppPodState> {
	let pods = backend(store)?;
	let wanted = EnsureAppPod {
		key: package.key(),
		always_on,
	};
	let mut state = pods.ensure(outside, &wanted).await?;
	if let AppPodState::NeedsPackage { pod } = &state {
		let archive = package.files.archive()?;
		pods.send_package(outside, pod, archive.into()).await?;
		state = match pods.ensure(outside, &wanted).await? {
			AppPodState::NeedsPackage { .. } => AppPodState::Starting,
			state => state,
		};
	}
	let status = match &state {
		AppPodState::Ready { .. } => "running",
		AppPodState::Failed { reason } => {
			tracing::warn!(app = package.app, version = package.version, %reason, "an app does not start");
			"failed"
		}
		_ => "starting",
	};
	note(&package.tenant, &package.app, &package.version, status);
	Ok(state)
}

/// Lets the running `package` answer in place of the version it replaced.
pub async fn settle(outside: &mut OutsideTx, store: &Store, package: &AppPackage) -> Result<()> {
	let scope = TenancyScope::tenant(&package.tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			repository::settle_serving_version(
				&mut *tx,
				&package.tenant,
				&package.app,
				&package.version,
			)
			.await
		})
		.await
}

/// Waits until the Pod of `package` can run a tool.
pub async fn ready(
	outside: &mut OutsideTx,
	store: &Store,
	package: &AppPackage,
	always_on: bool,
) -> Result<()> {
	let deadline = Instant::now() + TOOL_WAIT;
	loop {
		match ensure(outside, store, package, always_on).await? {
			AppPodState::Ready { .. } => return Ok(()),
			AppPodState::Failed { .. } => {
				return Err(Error::Unavailable("the app does not start".into()));
			}
			_ if Instant::now() >= deadline => {
				return Err(Error::Unavailable("the app is still starting".into()));
			}
			_ => tokio::time::sleep(WARM_STEP).await,
		}
	}
}

/// Runs a tool of `package` in its ready Pod as the viewer `token` names (#1658 d22).
pub async fn call_tool(
	outside: &mut OutsideTx,
	store: &Store,
	package: &AppPackage,
	(tool, input): (&str, &Value),
	(token, node): (String, &str),
	dependencies: Vec<ScriptArtifact>,
) -> Result<AppToolReply> {
	let call = CallAppTool {
		key: package.key(),
		tool: tool.to_owned(),
		input: input.clone(),
		token: EgressCredential(token),
		node: Some(node.to_owned()),
		dependencies,
		seconds: TOOL_SECONDS,
	};
	Ok(backend(store)?.call_tool(outside, &call).await?)
}

/// Starts the Pods of `apps` soon, without waiting for them.
pub fn warm(tenant: &str, apps: impl IntoIterator<Item = WarmApp>) {
	let until = Instant::now() + WARM_LIMIT;
	{
		let mut warming = locked(&KNOWN.warming);
		for app in apps {
			warming.insert((tenant.to_owned(), app.app.clone()), (app, until));
		}
	}
	KNOWN.wake.notify_one();
}

/// Ends every Pod of a withdrawn version (#1658 d13). When this fails, the next
/// sweep does it.
pub async fn withdraw(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	app: &str,
	version: &str,
) {
	locked(&KNOWN.warming).remove(&(tenant.to_owned(), app.to_owned()));
	let named = StopAppPods {
		tenant: tenant.into(),
		app: app.into(),
		version: version.into(),
		package: None,
	};
	let stopped = match backend(store) {
		Ok(pods) => pods.stop(outside, &named).await,
		// A Deployment without App Pods has none to end.
		Err(_) => return,
	};
	if let Err(error) = stopped {
		tracing::warn!(app, version, %error, "the Pod of a withdrawn app did not end yet");
	}
}

/// The package of an app version that was not withdrawn, and whether an admin
/// keeps the app on.
pub async fn load(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	app: &str,
	version: &str,
) -> Result<Option<(AppPackage, bool)>> {
	let builtin = builtins::find_builtin(builtins::shipped()?, app);
	let scope = TenancyScope::tenant(tenant)?;
	let (stored, always_on) = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let stored = match builtin {
				Some(_) => None,
				None => repository::get_app_version(&mut *tx, tenant, app, version)
					.await?
					.filter(|stored| !stored.withdrawn),
			};
			let always_on = repository::get_serving_version(&mut *tx, tenant, app)
				.await?
				.is_some_and(|row| row.always_on);
			Ok((stored, always_on))
		})
		.await?;
	let package = match (builtin, stored) {
		(Some(package), _) => AppPackage::builtin(tenant, package)?,
		(None, Some(stored)) => AppPackage::stored(tenant, stored)?,
		(None, None) => return Ok(None),
	};
	Ok(Some((package, always_on)))
}

/// One look at every Pod that is started ahead.
async fn warm_step(outside: &mut OutsideTx, store: &Store) {
	let targets: Vec<_> = locked(&KNOWN.warming)
		.iter()
		.map(|((tenant, _), (app, until))| (tenant.clone(), app.clone(), *until))
		.collect();
	for (tenant, app, until) in targets {
		let state = async {
			match load(outside, store, &tenant, &app.app, &app.version).await? {
				Some((package, always_on)) => {
					let state = ensure(outside, store, &package, always_on).await?;
					if matches!(state, AppPodState::Ready { .. }) {
						settle(outside, store, &package).await?;
					}
					Ok(state)
				}
				None => Err(Error::NotFound("the app version is gone".into())),
			}
		}
		.await;
		let done = match state {
			Ok(state) => matches!(
				state,
				AppPodState::Ready { .. } | AppPodState::Failed { .. } | AppPodState::NoRoom
			),
			Err(error) => {
				tracing::warn!(app = app.app, %error, "an app was not started ahead");
				true
			}
		};
		if done || Instant::now() >= until {
			let mut warming = locked(&KNOWN.warming);
			let key = (tenant, app.app.clone());
			// Another version may have become the serving one meanwhile.
			if warming.get(&key).is_some_and(|(now, _)| *now == app) {
				warming.remove(&key);
			}
		}
	}
}

/// Whether a Pod is no longer needed. `serving` is the Pod new requests go to.
fn unneeded(pod: &AppPodSummary, serving: Option<&AppPodKey>, withdrawn: bool, now: i64) -> bool {
	let idle = now - pod.used_at;
	!pod.ending
		&& if withdrawn {
			true
		} else if serving == Some(&pod.key) {
			!pod.ready && idle >= STUCK_IDLE
		} else {
			// Also another release of a built-in app during a rolling update.
			idle >= REPLACED_IDLE
		}
}

/// The Pod new requests of the pod's app go to, and whether the pod's own
/// version was withdrawn.
async fn standing(
	outside: &mut OutsideTx,
	store: &Store,
	pod: &AppPodKey,
) -> Result<(Option<AppPodKey>, bool)> {
	if let Some(package) = builtins::find_builtin(builtins::shipped()?, &pod.app) {
		return Ok((
			Some(AppPackage::builtin(&pod.tenant, package)?.key()),
			false,
		));
	}
	let scope = TenancyScope::tenant(&pod.tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let own = repository::get_app_version(&mut *tx, &pod.tenant, &pod.app, &pod.version)
				.await?
				.filter(|stored| !stored.withdrawn);
			let Some(own) = own else {
				return Ok((None, true));
			};
			let serving = repository::get_serving_version(&mut *tx, &pod.tenant, &pod.app).await?;
			let serves = serving.is_some_and(|row| {
				row.version_id == Some(own.version_id)
					|| row.answering_meanwhile() == Some(own.manifest.version.as_str())
			});
			let key = AppPackage::stored(&pod.tenant, own)?.key();
			Ok((serves.then_some(key), false))
		})
		.await
}

async fn sweep(outside: &mut OutsideTx, store: &Store) -> Result<()> {
	script_tools::end_lost_screen_calls(outside, &store.pool, chrono::Utc::now() - LOST_CALL)
		.await?;
	let pods = backend(store)?;
	let found = pods.list(outside).await?;
	{
		let mut status = locked(&KNOWN.status);
		status.clear();
		for pod in &found {
			let key = &pod.key;
			let entry = (key.tenant.clone(), key.app.clone(), key.version.clone());
			let mine = status_of(pod);
			// Two packages of one version exist only while one replaces the other.
			if mine == "running" || !status.contains_key(&entry) {
				status.insert(entry, mine);
			}
		}
	}
	for pod in &found {
		if pod.ending {
			continue;
		}
		let (serving, withdrawn) = match standing(outside, store, &pod.key).await {
			Ok(standing) => standing,
			Err(error) => {
				tracing::warn!(app = pod.key.app, %error, "an App Pod was not judged");
				continue;
			}
		};
		if !unneeded(
			pod,
			serving.as_ref(),
			withdrawn,
			chrono::Utc::now().timestamp(),
		) {
			continue;
		}
		tracing::info!(
			app = pod.key.app,
			version = pod.key.version,
			"ending an App Pod nobody needs"
		);
		let named = StopAppPods {
			tenant: pod.key.tenant.clone(),
			app: pod.key.app.clone(),
			version: pod.key.version.clone(),
			package: Some(pod.key.package.clone()),
		};
		if let Err(error) = pods.stop(outside, &named).await {
			tracing::warn!(app = pod.key.app, %error, "an App Pod did not end yet");
		}
	}
	Ok(())
}

/// Starts Pods ahead and ends those nobody needs, until the process stops.
pub async fn run(store: Store, mut stopping: watch::Receiver<bool>) -> Result<()> {
	let mut swept: Option<Instant> = None;
	while !*stopping.borrow() {
		let due = swept.is_none_or(|at| at.elapsed() >= SWEEP);
		let result = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				warm_step(outside, &store).await;
				if due {
					sweep(outside, &store).await
				} else {
					Ok(())
				}
			}),
		)
		.await;
		if let Err(error) = result {
			tracing::warn!(%error, "App Pod sweep failed");
		}
		if due {
			swept = Some(Instant::now());
		}
		let pause = if locked(&KNOWN.warming).is_empty() {
			SWEEP
		} else {
			WARM_STEP
		};
		// allow-same-task-mux: idle wait between two rounds; no DB tx, provider, or Runner work
		tokio::select! {
			_ = stopping.changed() => {}
			() = KNOWN.wake.notified() => {}
			() = tokio::time::sleep(pause) => {}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn pod(version: &str, ready: bool, used_at: i64) -> AppPodSummary {
		AppPodSummary {
			key: AppPodKey {
				tenant: "acme".into(),
				app: "acme.board".into(),
				version: version.into(),
				package: "a".repeat(64),
			},
			ready,
			ending: false,
			failure: None,
			used_at,
		}
	}

	#[rstest]
	#[case::serving_and_idle_for_a_day("2.0.0", true, 86_400, false, false)]
	#[case::serving_and_still_starting("2.0.0", false, 60, false, false)]
	#[case::serving_and_stuck("2.0.0", false, 600, false, true)]
	#[case::replaced_with_open_requests("1.0.0", true, 60, false, false)]
	#[case::replaced_and_idle("1.0.0", true, 120, false, true)]
	#[case::withdrawn_and_in_use("1.0.0", true, 0, true, true)]
	fn only_a_pod_nobody_needs_ends(
		#[case] version: &str,
		#[case] ready: bool,
		#[case] idle: i64,
		#[case] withdrawn: bool,
		#[case] ends: bool,
	) {
		let serving = pod("2.0.0", true, 0).key;
		let mut looked = pod(version, ready, 1_000_000 - idle);
		assert_eq!(
			unneeded(&looked, Some(&serving), withdrawn, 1_000_000),
			ends
		);
		looked.ending = true;
		assert!(!unneeded(&looked, Some(&serving), withdrawn, 1_000_000));
	}

	#[test]
	fn the_same_files_give_the_same_archive() {
		let long = format!("static/{}icon.png", "nested/".repeat(20));
		let files = BTreeMap::from([
			("app.json".to_owned(), "{}".to_owned()),
			(
				long.clone(),
				format!("base64:{}", STANDARD.encode([0, 159])),
			),
		]);
		let first = archive(&files).unwrap();
		assert_eq!(first, archive(&files).unwrap());
		let mut read = tar::Archive::new(&first[..]);
		let found: BTreeMap<String, Vec<u8>> = read
			.entries()
			.unwrap()
			.map(|entry| {
				let mut entry = entry.unwrap();
				let path = entry.path().unwrap().to_str().unwrap().to_owned();
				let mut bytes = vec![];
				std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
				(path, bytes)
			})
			.collect();
		assert_eq!(found["app.json"], b"{}");
		assert_eq!(found[&long], [0, 159]);
	}
}
