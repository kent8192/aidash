//! Pin a new key together with the reviewed Duty. The application rechecks
//! that pin, enable time and Requester immediately before recording an event.
use super::signing::Keys;
use super::*;
use aidash_application::duties::{DutyWebhook, Webhooks};
use aidash_domain::{
	Duty,
	duties::{Definition, DutyStatus, Intake, Trigger},
	ids::DutyId,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;

struct Activation<'a> {
	person: IdentityId,
	ws: WorkspaceId,
	id: DutyId,
	review: &'a Definition,
	max_concurrency: u16,
}

struct Snapshot {
	webhook: DutyWebhook,
	duty: Duty,
	previous: Option<String>,
}

enum Decision {
	Done(Reply),
	Stage(Box<Snapshot>),
}

impl Activation<'_> {
	async fn apply(
		&self,
		tx: &mut Tx,
		store: &Store,
		staged: Option<(&Snapshot, &str, &SecretString)>,
	) -> Result<Decision> {
		let now = crate::lock_workspace(tx, self.ws).await?;
		let (mut state, meta) = Box::pin(crate::store::load(tx, self.ws)).await?;
		state.access(self.person)?;
		let id = self.id;
		let before = state.clone();
		let duty = before
			.duties
			.duties
			.get(&id)
			.ok_or_else(|| Error::NotFound("Duty".into()))?;
		let previous = before.duties.webhook_versions.get(&id);
		if let Some((expected, _, _)) = staged
			&& (duty != &expected.duty || previous != expected.previous.as_ref())
		{
			return Err(Error::Conflict(
				"Duty changed during webhook activation".into(),
			));
		}
		if duties::concurrency(duty, &meta.resources) != self.max_concurrency {
			let changed = aidash_domain::duties::DutyRefusal::ReviewChanged;
			return Err(aidash_domain::Error::from(changed).into());
		}
		state
			.enable_duty(self.person, id, self.review, now)
			.map_err(reference)?;
		scheduler::check_scripts(tx, &state, self.review).await?;
		if matches!(self.review.trigger, Trigger::Poll(_)) {
			scheduler::poll_read(&state, &state.duties.duties[&id])?;
		}
		let local;
		let secret = if matches!(self.review.trigger, Trigger::Webhook {})
			&& (duty.status != DutyStatus::Enabled || previous.is_none())
		{
			if let Some((_, version, secret)) = staged {
				state.duties.webhook_versions.insert(id, version.to_owned());
				Some(secret)
			} else if store.webhook_secrets.is_some() {
				// No changes are saved until the external version is ready.
				return Ok(Decision::Stage(Box::new(Snapshot {
					webhook: DutyWebhook {
						tenant_id: before.tenant.id,
						workspace_id: self.ws,
						duty_id: id,
					},
					duty: duty.clone(),
					previous: previous.cloned(),
				})));
			} else {
				local = Keys(store.clone()).issue(tx, &mut state, id).await?;
				Some(&local)
			}
		} else {
			None
		};
		let mut value = duties::view(&state, &meta.resources, id)?;
		Box::pin(crate::store::save(tx, &before, &state, meta, now)).await?;
		if let Some(secret) = secret {
			value["webhook_secret"] = json!(secret.expose_secret());
		}
		let mut reply = Reply::json(value)?;
		reply
			.headers
			.insert("cache-control", http::HeaderValue::from_static("no-store"));
		Ok(Decision::Done(reply))
	}
}

pub(super) async fn enable(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	id: DutyId,
	review: duties::Reviewed,
) -> Result<Reply> {
	let action = Activation {
		person,
		ws,
		id,
		review: &review.definition,
		max_concurrency: review.max_concurrency,
	};
	let snapshot = match store
		.workspace_tx(outside, ws, async |tx| action.apply(tx, store, None).await)
		.await?
	{
		Decision::Done(reply) => return Ok(reply),
		Decision::Stage(snapshot) => snapshot,
	};
	let managed = store
		.webhook_secrets
		.as_deref()
		.ok_or_else(|| Error::Unavailable("Webhook signing service unavailable".into()))?;
	let secret = signing::generate()?;
	let version = managed
		.add_version(outside, snapshot.webhook, &secret)
		.await?;
	if !aidash_capability::connection::version_valid(&version)
		|| snapshot.previous.as_ref() == Some(&version)
	{
		return Err(Error::Unavailable(
			"Invalid webhook signing key version".into(),
		));
	}
	let published = store
		.workspace_tx(outside, ws, async |tx| {
			action
				.apply(tx, store, Some((&snapshot, &version, &secret)))
				.await
		})
		.await;
	match published {
		Ok(Decision::Done(reply)) => {
			managed
				.retire_older(
					outside,
					snapshot.webhook,
					&version,
					snapshot.previous.as_deref(),
				)
				.await?;
			Ok(reply)
		}
		Ok(Decision::Stage(_)) => Err(Error::Internal("Webhook key was not installed".into())),
		Err(error) => {
			// A lost COMMIT response can leave a published key. Only remove
			// staged material after a definitive refusal of this version.
			if matches!(
				&error,
				Error::Conflict(_)
					| Error::NotFound(_)
					| Error::ForbiddenBecause(_)
					| Error::Invalid(_)
					| Error::Unprocessable(_)
			) {
				managed.destroy(outside, snapshot.webhook, &version).await?;
			}
			Err(error)
		}
	}
}

pub(crate) async fn webhook(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: DutyId,
	req: &Request,
) -> Result<Reply> {
	let signature = req
		.header("x-hub-signature-256")
		.or_else(|| req.header(aidash_capability::webhook::SIGNATURE_HEADER))
		.ok_or(Error::Unauthorized)?;
	let local = Keys(store.clone());
	let result = Webhooks {
		repository: store,
		secrets: store.webhook_secrets.as_deref().unwrap_or(&local),
	}
	.accept(outside, ws, id, &req.body, signature)
	.await?;
	let (event, duplicate) = match result {
		Intake::Recorded(id) => (id, false),
		Intake::Duplicate(id) => (id, true),
	};
	Reply::json(json!({"event_id":event,"duplicate":duplicate}))
}
