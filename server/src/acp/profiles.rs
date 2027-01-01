//! The account that the person of a Personal Tenant has with one harness.
//!
//! A sign-in is a job of its own. The vendor's page sends the browser to an address on the Pod's
//! loopback, which the person's browser cannot reach, so the person pastes that address and Aidash
//! hands it to the Pod. The files that the harness then has are its login. They are kept
//! encrypted, and each turn that uses them gives them back, because a harness renews its tokens.
use super::*;
use crate::{
	http::{Reply, Request},
	identity::crypto,
	models::{CredentialStoreVersions, ExternalAgentProfiles},
	store::registry::files_of,
};
use aidash_application::ports::blob_store::{FencedBlobs, StorageGeneration};
use aidash_domain::{
	Tenant,
	capabilities::Digest,
	external_agent::{
		AcpProfileKey, SIGN_IN_SECONDS,
		sign_in::{Challenge, validate_callback_url, validate_challenge},
	},
	ids::IdentityId,
};
use aidash_runner_protocol::job::{AcpControl, Call, Job, JobRequest};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt::db::orm::AtomicTransaction as Tx;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

/// The files of a login, as the Pod sends them.
const MOST_BYTES: u64 = 128 << 20;
/// How much of them one encrypted part has.
const PART: usize = 4 << 20;
/// How long the vendor's page may take to come up, a cold Pod included.
const CHALLENGE_TIME: Duration = Duration::from_secs(90);
/// How long the vendor may take to confirm what the person brought back.
const CONFIRM_TIME: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(500);
/// Where a Run's context says which login its turn has.
const LENT: &str = "acp_profile";

/// The encrypted files of a login in the blob store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Bundle {
	id: Uuid,
	#[serde(with = "super::digest_text")]
	digest: Digest,
	generation: i64,
	size: u64,
}

impl Bundle {
	fn key(&self) -> String {
		format!("{}/g{}", self.digest, self.generation)
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SignIn {
	operation_id: OperationId,
	/// The login that it replaces.
	credential_generation: i64,
	expires_at: DateTime<Utc>,
	challenge: Option<Challenge>,
	/// The address that the person brought back, encrypted until the Pod has it.
	callback: Option<CredentialStoreVersions>,
	/// Whether the person has brought one.
	is_answered: bool,
	bundle: Option<Bundle>,
}

/// What `hold_state` keeps beside the columns.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Hold {
	bundle: Option<Bundle>,
	sign_in: Option<SignIn>,
}

/// Which login a turn was given.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Lent {
	operation: OperationId,
	generation: i64,
}

fn absent() -> crate::Error {
	crate::Error::NotFound("External Agent account".into())
}

fn stale() -> crate::Error {
	crate::Error::Conflict("PROFILE_GENERATION_STALE".into())
}

fn hold(row: &ExternalAgentProfiles) -> crate::Result<Hold> {
	Ok(serde_json::from_value(row.hold_state.clone())?)
}

async fn find(
	tx: &mut Tx,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Option<ExternalAgentProfiles>> {
	let harness = harness.to_string();
	Ok(ExternalAgentProfiles::rows(tx, tenant.get())
		.await?
		.into_iter()
		.find(|row| row.harness == harness))
}

/// Store `row` with `hold`, whose bundle the columns repeat.
async fn put(tx: &mut Tx, mut row: ExternalAgentProfiles, hold: &Hold) -> crate::Result<()> {
	row.bundle_blob_key = hold.bundle.as_ref().map(Bundle::key);
	row.bundle_sha256 = hold.bundle.as_ref().map(|bundle| bundle.digest.to_string());
	row.hold_state = serde_json::to_value(hold)?;
	row.updated_at = crate::store::clock(tx).await?;
	row.put(tx).await
}

fn view(row: &ExternalAgentProfiles) -> Value {
	json!({
		"harness": row.harness,
		"state": row.state,
		"account_label": row.account_label,
		"credential_generation": row.credential_generation,
		"updated_at": row.updated_at,
	})
}

/// The Tenant, if `person` may keep accounts in it.
async fn own(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> crate::Result<Tenant> {
	tenants::tenant_access(tx, tenant, person).await?;
	let tenant = tenants::read_tenant(tx, tenant).await?;
	tenant.require_personal_account()?;
	Ok(tenant)
}

/// `/api/tenants/{tenant}/external-agent-profiles/…`
pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	tail: &[&str],
	req: &Request,
) -> crate::Result<Reply> {
	let harness = |name: &str| name.parse::<Harness>().map_err(|_| absent());
	match (req.method.as_str(), tail) {
		("GET", []) => {
			let rows = store
				.tenant_tx(outside, tenant, async |tx| {
					own(tx, tenant, person).await?;
					ExternalAgentProfiles::rows(tx, tenant.get()).await
				})
				.await?;
			Reply::json(rows.iter().map(view).collect::<Vec<_>>())
		}
		("POST", [name, "sign-in"]) => {
			sign_in(store, outside, person, tenant, harness(name)?).await
		}
		("POST", [name, "callback"]) => {
			#[derive(Deserialize)]
			#[serde(deny_unknown_fields)]
			struct Callback {
				callback_url: SecretString,
			}
			let Callback { callback_url } = serde_json::from_slice(&req.body)?;
			callback(store, outside, person, tenant, harness(name)?, callback_url).await
		}
		("DELETE", [name]) => {
			remove(store, outside, person, tenant, harness(name)?).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		_ => Err(absent()),
	}
}

/// The Runner that has the sign-in. A Deployment without one says so to the person: a 503 would
/// tell them to wait for what only its operator can change.
async fn runner(store: &Store) -> crate::Result<Runner> {
	let reason = match Runner::for_agents(store).await? {
		Some(runner) => match runner.external_agents() {
			Ok(_) => return Ok(runner),
			Err(error) => error.to_string(),
		},
		None => "External Agents are not enabled here: the capability profile \
			(AIDASH_CAPABILITY_PROFILE) is missing, has no runner, or does not set admission"
			.into(),
	};
	Err(crate::Error::Unprocessable(reason))
}

/// Begin a sign-in, or go on with the one that waits for the person.
async fn sign_in(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Reply> {
	let open = store
		.tenant_tx(outside, tenant, async |tx| {
			let owner = own(tx, tenant, person).await?;
			ExternalAgentAuthMode::select(harness, None, &owner, crate::store::offering())?;
			let row = find(tx, tenant, harness).await?;
			row.as_ref().map(hold).transpose()
		})
		.await?
		.and_then(|hold| hold.sign_in);
	let runner = runner(store).await?;
	// Refuse before anybody signs in for nothing.
	crypto::seal(store, tenant, "probe", 1, &SecretString::from("probe"))?;
	let mut dead = None;
	if let Some(open) = open {
		let job = jobs::Remote::new(runner.clone(), open.operation_id);
		let runs = open.expires_at > Utc::now()
			&& job
				.look(outside)
				.await?
				.is_some_and(|job| !jobs::has_ended(&job));
		if !runs {
			dead = Some(open.operation_id);
		}
	}
	let attempt = store
		.in_tenant(outside, tenant, async |tx| {
			let owner = own(tx, tenant, person).await?;
			let now = crate::store::clock(tx).await?;
			let row = find(tx, tenant, harness).await?;
			let mut kept = row.as_ref().map(hold).transpose()?.unwrap_or_default();
			if let Some(open) = &kept.sign_in
				&& Some(open.operation_id) != dead
			{
				return Ok(open.clone());
			}
			let attempt = SignIn {
				operation_id: Uuid::new_v4().into(),
				credential_generation: row.as_ref().map_or(1, |row| row.credential_generation),
				expires_at: now + chrono::Duration::seconds(SIGN_IN_SECONDS),
				challenge: None,
				callback: None,
				is_answered: false,
				bundle: None,
			};
			kept.sign_in = Some(attempt.clone());
			match row {
				Some(row) => put(tx, row, &kept).await?,
				None => {
					ExternalAgentProfiles {
						id: Uuid::new_v4(),
						tenant_id: tenant.get(),
						owner_identity_id: owner.owner_identity_id.get(),
						harness: harness.to_string(),
						state: "pending".into(),
						credential_generation: attempt.credential_generation,
						bundle_blob_key: None,
						bundle_sha256: None,
						account_label: None,
						hold_state: serde_json::to_value(&kept)?,
						created_at: now,
						updated_at: now,
					}
					.add(tx)
					.await?;
				}
			}
			Ok(attempt)
		})
		.await?;
	let job = jobs::Remote::new(runner.clone(), attempt.operation_id);
	if attempt.challenge.is_none() {
		let request = job_of(store, outside, &runner, tenant, harness, &attempt).await?;
		if let Err(error) = job.submit(outside, &request).await {
			end_attempt(store, outside, tenant, harness, attempt.operation_id).await?;
			return Err(error.into());
		}
	}

	let until = tokio::time::Instant::now() + CHALLENGE_TIME;
	loop {
		let open = attempt_of(store, outside, tenant, harness).await?;
		let Some(open) = open.filter(|open| open.operation_id == attempt.operation_id) else {
			return Err(failed());
		};
		if let Some(challenge) = open.challenge {
			return Reply::json(json!({
				"authorization_url": challenge.authorization_url,
				"expires_at": open.expires_at,
			}));
		}
		if job
			.look(outside)
			.await?
			.is_none_or(|job| jobs::has_ended(&job))
		{
			end_attempt(store, outside, tenant, harness, attempt.operation_id).await?;
			return Err(failed());
		}
		if tokio::time::Instant::now() >= until {
			// The same request goes on with this attempt.
			return Err(crate::Error::Unavailable(
				"The sign-in is still starting".into(),
			));
		}
		tokio::time::sleep(LOOK).await;
	}
}

fn failed() -> crate::Error {
	crate::Error::Unprocessable("The sign-in did not succeed. Start it again.".into())
}

async fn job_of(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &Runner,
	tenant: TenantId,
	harness: Harness,
	attempt: &SignIn,
) -> crate::Result<JobRequest> {
	let (key, profile_id) = store
		.tenant_tx(outside, tenant, async |tx| {
			let key = AcpProfileKey::of(&tenants::read_tenant(tx, tenant).await?, harness)?;
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok((key, row.id))
		})
		.await?;
	let operation = attempt.operation_id;
	let claims = tokens::SignInClaims {
		tenant_id: tenant,
		profile_id,
		harness,
		credential_generation: attempt.credential_generation,
		operation_id: operation,
		// The Pod saves the login after the person's time is over.
		exp: attempt.expires_at.timestamp() + 540,
	};
	Ok(JobRequest {
		operation_id: operation.get(),
		profile_id: jobs::profile_id(&key.scope_key()),
		tenant: Some(tenant.to_string()),
		job: Job {
			harness: harness.to_string(),
			timeout_seconds: SIGN_IN_SECONDS as u32,
			request: Call::Authenticate {},
			permission_wait_seconds: None,
			gateway: None,
		},
		files: None,
		profile_mode: None,
		credential_generation: None,
		instance: None,
		control: Some(AcpControl {
			url: format!(
				"{}{ROUTES}auth-jobs/{operation}",
				runner.external_agents()?.control_url
			),
			token: tokens::of_sign_in(store, &claims)?.expose_secret().into(),
			egress_ip: None,
			egress_port: None,
		}),
	})
}

async fn attempt_of(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<Option<SignIn>> {
	Ok(store
		.tenant_tx(outside, tenant, async |tx| {
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok(hold(&row)?.sign_in)
		})
		.await?)
}

/// Change the attempt of `operation`. `None` once another one has taken its place, or it is over.
async fn change<T>(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
	change: impl FnOnce(&mut ExternalAgentProfiles, &mut Hold, DateTime<Utc>) -> crate::Result<T>,
) -> app::Result<Option<T>> {
	store
		.in_tenant(outside, tenant, async |tx| {
			let Some(mut row) = find(tx, tenant, harness).await? else {
				return Ok(None);
			};
			let mut kept = hold(&row)?;
			if kept
				.sign_in
				.as_ref()
				.is_none_or(|open| open.operation_id != operation)
			{
				return Ok(None);
			}
			let now = crate::store::clock(tx).await?;
			let result = change(&mut row, &mut kept, now)?;
			put(tx, row, &kept).await?;
			Ok(Some(result))
		})
		.await
}

/// Forget an attempt that brought no login. The account stays as it was.
async fn end_attempt(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
) -> app::Result<()> {
	let unused = change(store, outside, tenant, harness, operation, |_, kept, _| {
		Ok(kept.sign_in.take().and_then(|open| open.bundle))
	})
	.await?;
	discard(store, outside, tenant, unused.flatten()).await;
	Ok(())
}

async fn callback(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
	url: SecretString,
) -> crate::Result<Reply> {
	let open = store
		.in_tenant(outside, tenant, async |tx| {
			own(tx, tenant, person).await?;
			let row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			Ok(hold(&row)?.sign_in)
		})
		.await?
		.filter(|open| open.expires_at > Utc::now())
		.ok_or_else(|| crate::Error::Conflict("The sign-in is over. Start it again.".into()))?;
	let challenge = open.challenge.as_ref().ok_or_else(|| {
		crate::Error::Conflict("The sign-in has not reached the vendor's page yet".into())
	})?;
	validate_callback_url(challenge, url.expose_secret())?;
	let resource = format!("external-agent-sign-in/{}", open.operation_id);
	let sealed = crypto::seal(store, tenant, &resource, 1, &url)?;
	change(
		store,
		outside,
		tenant,
		harness,
		open.operation_id,
		|_, kept, _| {
			if let Some(open) = &mut kept.sign_in
				&& !open.is_answered
			{
				open.callback = Some(sealed);
				open.is_answered = true;
			}
			Ok(())
		},
	)
	.await?;

	let until = tokio::time::Instant::now() + CONFIRM_TIME;
	loop {
		let row = store
			.tenant_tx(outside, tenant, async |tx| {
				find(tx, tenant, harness).await?.ok_or_else(absent)
			})
			.await?;
		if hold(&row)?
			.sign_in
			.is_none_or(|now| now.operation_id != open.operation_id)
		{
			return if row.state == "active"
				&& row.credential_generation > open.credential_generation
			{
				Reply::json(view(&row))
			} else {
				Err(failed())
			};
		}
		if tokio::time::Instant::now() >= until {
			return Err(crate::Error::Unavailable(
				"The vendor has not confirmed the sign-in yet".into(),
			));
		}
		tokio::time::sleep(LOOK).await;
	}
}

/// Forget the login and end what still uses it.
async fn remove(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	harness: Harness,
) -> crate::Result<()> {
	let old = store
		.in_tenant(outside, tenant, async |tx| {
			own(tx, tenant, person).await?;
			let mut row = find(tx, tenant, harness).await?.ok_or_else(absent)?;
			let old = hold(&row)?;
			row.state = "revoked".into();
			row.account_label = None;
			row.credential_generation += 1;
			put(tx, row, &Hold::default()).await?;
			Ok(old)
		})
		.await?;
	if let Some(open) = old.sign_in {
		if let Some(runner) = Runner::for_agents(store).await? {
			let job = jobs::Remote::new(runner, open.operation_id);
			if let Err(error) = job.cancel(outside).await {
				tracing::warn!(%error, "Could not cancel a sign-in");
			}
		}
		discard(store, outside, tenant, open.bundle).await;
	}
	discard(store, outside, tenant, old.bundle).await;
	store.settle_tenant(outside, tenant).await?;
	Ok(())
}

/// The vendor refused the login that the turn of `auth` had. The person has to sign in again,
/// unless they have done so meanwhile.
pub(super) async fn signed_out(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	harness: Harness,
) -> app::Result<()> {
	let lent = lent(store, outside, auth).await?;
	let is_out = store
		.in_tenant(outside, tenant, async |tx| {
			let Some(mut row) = find(tx, tenant, harness).await? else {
				return Ok(false);
			};
			let is_same = lent.is_none_or(|lent| lent.generation == row.credential_generation);
			if row.state != "active" || !is_same {
				return Ok(false);
			}
			row.state = "needs_reconnection".into();
			let kept = hold(&row)?;
			put(tx, row, &kept).await?;
			Ok(true)
		})
		.await?;
	if is_out {
		store.settle_tenant(outside, tenant).await?;
	}
	Ok(())
}

/// Read the archive that a Pod sends.
pub(super) async fn receive(
	store: &Store,
	tenant: TenantId,
	body: impl Upload,
) -> app::Result<(Zeroizing<Vec<u8>>, HttpMemoryPermit)> {
	// Plaintext, its base64 ciphertext and a working part coexist during sealing.
	let expected = body
		.size_hint()
		.upper()
		.unwrap_or(MOST_BYTES)
		.min(MOST_BYTES);
	let permit = reserve_memory(
		store,
		tenant,
		3 * expected + expected.min(PART as u64) * 2,
		"acp_large_body",
	)
	.await?;
	let mut bytes = Zeroizing::new(Vec::new());
	tokio::time::timeout(
		UPLOAD_TIME,
		BodyReader::new(body, MOST_BYTES).read_to_end(&mut bytes),
	)
	.await
	.map_err(|_| app::Error::Unavailable("The archive took too long".into()))?
	.map_err(unreadable)?;
	Ok((bytes, permit))
}

fn resource(id: Uuid) -> String {
	format!("external-agent-profiles/{id}")
}

/// Encrypt part after part. Its number is bound to each of them, and the digest of the whole is in
/// the row, so none can be moved or left out.
fn seal(store: &Store, tenant: TenantId, id: Uuid, bytes: &[u8]) -> crate::Result<Vec<u8>> {
	let mut sealed = Vec::with_capacity(bytes.len() / 3 * 4 + 1024);
	for (index, part) in bytes.chunks(PART).enumerate() {
		let text = SecretString::from(STANDARD.encode(part));
		let part = crypto::seal(store, tenant, &resource(id), index as i64 + 1, &text)?;
		for field in [part.key_id.as_bytes(), &part.nonce, &part.ciphertext] {
			let length = u32::try_from(field.len())
				.map_err(|_| crate::Error::Internal("oversized part of a login".into()))?;
			sealed.extend(length.to_be_bytes());
			sealed.extend(field);
		}
	}
	Ok(sealed)
}

fn open(
	store: &Store,
	tenant: TenantId,
	id: Uuid,
	mut sealed: &[u8],
) -> crate::Result<Zeroizing<Vec<u8>>> {
	fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
		let (length, tail) = rest.split_first_chunk::<4>()?;
		let (field, tail) = tail.split_at_checked(u32::from_be_bytes(*length) as usize)?;
		*rest = tail;
		Some(field)
	}
	let broken = || crate::Error::Internal("invalid stored login".into());
	let mut bytes = Zeroizing::new(Vec::with_capacity(sealed.len() / 4 * 3));
	let mut version = 0;
	while !sealed.is_empty() {
		version += 1;
		let part = (|| {
			Some((
				field(&mut sealed)?,
				field(&mut sealed)?,
				field(&mut sealed)?,
			))
		})();
		let (key_id, nonce, ciphertext) = part.ok_or_else(broken)?;
		let text = crypto::open(
			store,
			&CredentialStoreVersions {
				tenant_id: tenant.get(),
				resource: resource(id),
				version,
				key_id: String::from_utf8(key_id.into()).map_err(|_| broken())?,
				nonce: nonce.into(),
				ciphertext: ciphertext.into(),
				created_at: Utc::now(),
			},
		)?;
		STANDARD
			.decode_vec(text.expose_secret(), &mut bytes)
			.map_err(|_| broken())?;
	}
	Ok(bytes)
}

async fn store_bundle(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	bytes: &[u8],
) -> app::Result<Bundle> {
	let id = Uuid::new_v4();
	let sealed = seal(store, tenant, id, bytes)?;
	let digest = Digest::from_bytes(Sha256::digest(&sealed).into());
	let (size, generation) = (sealed.len() as u64, archives::new_generation()?);
	let input = Box::pin(io::Cursor::new(sealed));
	store
		.blobs
		.put_generation(outside, files_of(tenant), digest, size, generation, input)
		.await?;
	Ok(Bundle {
		id,
		digest,
		generation: generation.get(),
		size,
	})
}

/// Hyper can retain a chunk after handing it to the socket. Keep the charge until
/// the last reference to the profile bytes is dropped.
struct Download {
	bytes: Zeroizing<Vec<u8>>,
	_permit: HttpMemoryPermit,
}
impl AsRef<[u8]> for Download {
	fn as_ref(&self) -> &[u8] {
		&self.bytes
	}
}

async fn read_bundle(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	bundle: &Bundle,
) -> app::Result<Bytes> {
	let generation = StorageGeneration::from_column(bundle.generation)?;
	let permit = reserve_memory(
		store,
		tenant,
		bundle.size.saturating_mul(3),
		"acp_bundle_get",
	)
	.await?;
	let mut sealed = Vec::new();
	let files = files_of(tenant);
	store
		.blobs
		.read_generation(outside, files, bundle.digest, generation, None, &mut sealed)
		.await?
		.ok_or_else(|| app::Error::Unavailable("The stored login is missing".into()))?;
	if sealed.len() as u64 != bundle.size
		|| Sha256::digest(&sealed).as_slice() != bundle.digest.as_bytes()
	{
		return Err(app::Error::Internal("invalid stored login".into()));
	}
	Ok(Bytes::from_owner(Download {
		bytes: open(store, tenant, bundle.id, &sealed)?,
		_permit: permit,
	}))
}

async fn discard(store: &Store, outside: &mut OutsideTx, tenant: TenantId, old: Option<Bundle>) {
	let Some(old) = old else { return };
	let deleted = match StorageGeneration::from_column(old.generation) {
		Ok(generation) => {
			store
				.blobs
				.delete_generation(outside, files_of(tenant), old.digest, generation)
				.await
		}
		Err(error) => Err(error),
	};
	if let Err(error) = deleted {
		tracing::warn!(%error, "Could not delete the files of an old login");
	}
}

async fn lent(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> app::Result<Option<Lent>> {
	store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			state.task(auth.task_id)?.kept(auth.run_id, LENT)
		})
		.await
}

/// Give a turn the login of the account it runs with.
pub(super) async fn lend(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
) -> app::Result<Option<Bytes>> {
	let turn = store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			aidash_harness::acp::turn(state, auth, operation, now)
		})
		.await?;
	if turn.auth_mode != ExternalAgentAuthMode::SubscriptionOAuth {
		return Ok(None);
	}
	let harness = turn.agent.harness;
	let row = store
		.tenant_tx(outside, tenant, async |tx| find(tx, tenant, harness).await)
		.await?;
	let Some(row) = row.filter(|row| row.state == "active") else {
		return Ok(None);
	};
	let Some(bundle) = hold(&row)?.bundle else {
		return Ok(None);
	};
	let bytes = read_bundle(store, outside, tenant, &bundle).await?;
	let generation = row.credential_generation;
	store
		.transact(outside, auth.workspace_id, move |state, _| {
			state.task_mut(auth.task_id)?.keep(
				auth.run_id,
				LENT,
				&Lent {
					operation,
					generation,
				},
			)
		})
		.await?;
	Ok(Some(bytes))
}

/// Take the login back that a turn has renewed. It is refused if another one took its place.
pub(super) async fn take_back(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
	bytes: Zeroizing<Vec<u8>>,
) -> app::Result<()> {
	let (lent, harness) = store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			let task = state.task(auth.task_id)?;
			let lent: Option<Lent> = task.kept(auth.run_id, LENT)?;
			let engine = state.engine(task.run(auth.run_id)?)?;
			let harness = match engine {
				aidash_domain::AgentEngine::ExternalAcp { harness, .. } => Some(harness),
				aidash_domain::AgentEngine::InternalModel { .. } => None,
			};
			Ok((lent, harness))
		})
		.await?;
	let (Some(lent), Some(harness)) = (lent.filter(|lent| lent.operation == operation), harness)
	else {
		return Err(stale().into());
	};
	let new = store_bundle(store, outside, tenant, &bytes).await?;
	let kept = new.clone();
	let swapped = store
		.in_tenant(outside, tenant, async |tx| {
			let mut row = find(tx, tenant, harness).await?.ok_or_else(stale)?;
			if row.state != "active" || row.credential_generation != lent.generation {
				return Err(stale());
			}
			row.credential_generation += 1;
			let mut held = hold(&row)?;
			let old = held.bundle.replace(kept);
			put(tx, row, &held).await?;
			Ok(old)
		})
		.await;
	match swapped {
		Ok(old) => {
			discard(store, outside, tenant, old).await;
			// A Pod that did not hear the answer sends the same login again.
			let generation = lent.generation + 1;
			store
				.transact(outside, auth.workspace_id, move |state, _| {
					state.task_mut(auth.task_id)?.keep(
						auth.run_id,
						LENT,
						&Lent {
							operation,
							generation,
						},
					)
				})
				.await
		}
		Err(error) => {
			discard(store, outside, tenant, Some(new)).await;
			Err(error)
		}
	}
}

/// `/internal/acp/v1/auth-jobs/{operation}/…`, which only the Pod of that sign-in calls.
pub(super) async fn serve(
	store: Store,
	claims: tokens::SignInClaims,
	method: &str,
	tail: &[&str],
	body: impl Upload,
) -> crate::Result<ResponseBody> {
	let (tenant, harness, operation) = (claims.tenant_id, claims.harness, claims.operation_id);
	let over = || crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	match (method, tail) {
		("GET", ["manifest"]) => {
			detached(move |outside| {
				Box::pin(async move {
					let open = attempt_of(&store, outside, tenant, harness).await?;
					open.filter(|open| open.operation_id == operation)
						.map(drop)
						.ok_or_else(|| over().into())
				})
			})
			.await?;
			Ok(reply(
				StatusCode::OK,
				&json!({
					"harness": harness,
					"timeout_seconds": SIGN_IN_SECONDS,
					"request": {"operation": "authenticate"},
					"gateway": null,
					"session_archive_url": null,
					"work_archive_url": null,
					"profile_archive_url": "archives/profile",
					"profile_writable": true,
				}),
			))
		}
		// A new login starts from nothing.
		("GET", ["archives", _]) => Ok(nothing()),
		("PUT", ["archives", "profile"]) => {
			let (bytes, permit) = receive(&store, tenant, body).await?;
			detached(move |outside| {
				Box::pin(async move {
					let _permit = permit;
					let new = store_bundle(&store, outside, tenant, &bytes).await?;
					let kept = new.clone();
					let saved =
						change(&store, outside, tenant, harness, operation, |_, hold, _| {
							Ok(hold.sign_in.as_mut().and_then(|s| s.bundle.replace(kept)))
						})
						.await;
					let (unused, result) = match saved {
						Ok(Some(old)) => (old, Ok(())),
						Ok(None) => (Some(new), Err(over().into())),
						Err(error) => (Some(new), Err(error)),
					};
					discard(&store, outside, tenant, unused).await;
					result
				})
			})
			.await?;
			Ok(nothing())
		}
		("POST", ["auth", "challenge"]) => {
			let challenge: Challenge = read_json(body, SMALL_BYTES).await?;
			validate_challenge(harness, &challenge)?;
			detached(move |outside| {
				Box::pin(async move {
					change(&store, outside, tenant, harness, operation, |_, hold, _| {
						if let Some(open) = &mut hold.sign_in {
							open.challenge = Some(challenge);
						}
						Ok(())
					})
					.await?
					.ok_or_else(|| over().into())
				})
			})
			.await?;
			Ok(nothing())
		}
		("GET", ["auth", "callback"]) => {
			let url = detached(move |outside| {
				Box::pin(async move {
					let open = attempt_of(&store, outside, tenant, harness)
						.await?
						.filter(|open| open.operation_id == operation)
						.ok_or_else(over)?;
					let url = open.callback.map(|row| crypto::open(&store, &row));
					Ok(url.transpose()?)
				})
			})
			.await?;
			let url = url.as_ref().map(ExposeSecret::expose_secret);
			Ok(reply(StatusCode::OK, &json!({ "callback_url": url })))
		}
		("POST", ["auth", "callback", "ack"]) => {
			detached(move |outside| {
				Box::pin(async move {
					change(&store, outside, tenant, harness, operation, |_, hold, _| {
						if let Some(open) = &mut hold.sign_in {
							open.callback = None;
						}
						Ok(())
					})
					.await
				})
			})
			.await?;
			Ok(nothing())
		}
		// What a sign-in tells is of no use to anybody.
		("POST", ["events"]) => Ok(reply(StatusCode::OK, &json!({}))),
		("POST", ["complete"]) => {
			let completion: Value = read_json(body, SMALL_BYTES).await?;
			let is_signed_in = completion["reply"]["status"] == "authenticated"
				&& completion["write_back_failed"]
					.as_array()
					.is_none_or(Vec::is_empty);
			detached(move |outside| {
				Box::pin(async move {
					finish(&store, outside, tenant, harness, operation, is_signed_in).await
				})
			})
			.await?;
			Ok(nothing())
		}
		_ => Err(no_route()),
	}
}

/// Put the new login in the place of the old one.
async fn finish(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	harness: Harness,
	operation: OperationId,
	is_signed_in: bool,
) -> app::Result<()> {
	if !is_signed_in {
		return end_attempt(store, outside, tenant, harness, operation).await;
	}
	let swapped = change(
		store,
		outside,
		tenant,
		harness,
		operation,
		|row, kept, _| {
			let Some(new) = kept.sign_in.take().and_then(|open| open.bundle) else {
				return Ok(None);
			};
			row.state = "active".into();
			row.credential_generation += 1;
			Ok(kept.bundle.replace(new))
		},
	)
	.await?;
	discard(store, outside, tenant, swapped.flatten()).await;
	// Runs that wait for this account go on.
	store.settle_tenant(outside, tenant).await
}
