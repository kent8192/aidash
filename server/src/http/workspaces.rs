//! Session-bound Workspace membership and settings.
use super::*;
use crate::{database::scope::DatabaseScope, models::Identities};
use aidash_application::workspaces::{self as service, Settings, WorkspaceDirectory};
use aidash_domain::workspace::WorkspaceSlug;
use chrono::Utc;
use reinhardt::db::orm::Model;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
	label: String,
	slug: Option<WorkspaceSlug>,
}

// PATCH distinguishes an absent property from a present null. Only the
// spending limit can be cleared.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
	d: D,
) -> std::result::Result<Option<T>, D::Error> {
	T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	#[serde(default, deserialize_with = "present")]
	label: Option<String>,
	#[serde(default, deserialize_with = "present")]
	dreaming_enabled: Option<bool>,
	#[serde(default, deserialize_with = "present")]
	monthly_budget_nanocredits: Option<Option<i64>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invite {
	#[serde(alias = "email")]
	invitee_email_or_subject: String,
	history_disclosure_accepted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accept {
	history_disclosure_accepted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
	new_owner_identity_id: IdentityId,
}

async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
) -> Result<Reply> {
	let (workspace, _) = store
		.identity_workspaces(outside, person)
		.await?
		.into_iter()
		.find(|(w, _)| w.id == ws)
		.ok_or_else(absent)?;
	Reply::json(workspace)
}

pub(super) async fn directory(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if by.run.is_some() || by.script.is_some() {
		return Err(denied());
	}
	match (req.method.as_str(), path) {
		("GET", ["api", "workspaces"]) => {
			let entries = store.identity_workspaces(outside, by.person).await?;
			Reply::json(entries.into_iter().map(|(w, _)| w).collect::<Vec<_>>())
		}
		("POST", ["api", "workspaces"]) => {
			let input: Create = serde_json::from_slice(&req.body)?;
			let slug = match input.slug {
				Some(slug) => slug,
				None => WorkspaceSlug::parse(Uuid::new_v4().to_string())?,
			};
			Reply::json(
				service::create_shared(outside, store, by.person, slug, input.label, Utc::now())
					.await?,
			)
		}
		("POST", ["api", "invitations", token, "accept"]) => {
			let input: Accept = serde_json::from_slice(&req.body)?;
			let token = SecretString::from((*token).to_owned());
			// An account can have both a verified email and a subject.
			// Neither can come from the acceptance request.
			for principal in by.email.as_deref().into_iter().chain([by.subject.as_str()]) {
				match service::join_workspace(
					outside,
					store,
					store,
					by.person,
					principal,
					&token,
					input.history_disclosure_accepted,
				)
				.await
				{
					Ok(ws) => return read(store, outside, by.person, ws).await,
					Err(aidash_application::Error::NotFound(_)) => continue,
					Err(error) => return Err(error.into()),
				}
			}
			Err(Error::NotFound("invitation".into()))
		}
		_ => Err(absent()),
	}
}

// Read the profile of each current member under the same Workspace lock as
// the caller's access check. Never send an issuer, subject or OIDC metadata.
async fn members(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
) -> Result<Reply> {
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
			state.access(by.person)?;
			if let Some(run) = by.run {
				state.participant(run, now)?;
			}
			let ids = state.members.keys().map(|id| id.get());
			let profiles = Identities::objects()
				.filter(Identities::field_id().is_in(ids))
				.order_by(&["id"])
				.all_with_executor(tx)
				.await?;
			let mut rows = Vec::with_capacity(profiles.len());
			for profile in profiles {
				let member = state
					.members
					.get(&IdentityId::from(profile.id))
					.ok_or_else(denied)?;
				rows.push(json!({
					"identity_id":member.identity_id, "role":member.role, "joined_at":member.joined_at,
					"display_name":profile.display_name, "email":profile.verified_email,
				}));
			}
			Reply::json(rows)
		})
		.await
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if matches!((req.method.as_str(), path), ("GET", ["members"])) {
		return members(store, outside, by, ws).await;
	}
	if by.run.is_some() || by.script.is_some() {
		return Err(denied());
	}
	match (req.method.as_str(), path) {
		("GET", []) => read(store, outside, by.person, ws).await,
		("PATCH", []) => {
			let patch: Patch = serde_json::from_slice(&req.body)?;
			let settings = Settings {
				label: patch.label,
				dreaming_enabled: patch.dreaming_enabled,
				monthly_budget_nanocredits: patch.monthly_budget_nanocredits,
			};
			Reply::json(
				store
					.transact(outside, ws, |state, now| {
						state.change_settings(by.person, settings, now)?;
						Ok(state.workspace.clone())
					})
					.await?,
			)
		}
		("DELETE", []) => {
			service::delete_workspace(outside, store, by.person, ws).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		("POST", ["invitations"]) => {
			let input: Invite = serde_json::from_slice(&req.body)?;
			let (token, expires_at) = store
				.transact(outside, ws, |state, now| {
					let (id, token) = state.invite(
						by.person,
						input.invitee_email_or_subject,
						input.history_disclosure_accepted,
						now,
					)?;
					Ok((token, state.invitations[&id].invitation.expires_at))
				})
				.await?;
			let mut response =
				Reply::json(json!({"token":token.expose_secret(),"expires_at":expires_at}))?;
			response
				.headers
				.insert("cache-control", http::HeaderValue::from_static("no-store"));
			Ok(response)
		}
		("POST", ["transfer-ownership"]) => {
			let input: Transfer = serde_json::from_slice(&req.body)?;
			Reply::json(
				store
					.transact(outside, ws, |state, now| {
						state.transfer_ownership(by.person, input.new_owner_identity_id, now)?;
						Ok(state.workspace.clone())
					})
					.await?,
			)
		}
		("DELETE", ["members", id]) => {
			let member = id.parse()?;
			store
				.transact(outside, ws, |state, now| {
					state.remove_member(by.person, member, now)
				})
				.await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		_ => Err(absent()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::sign_in::Repository;
	use aidash_domain::identity::dashboard::SignIn;

	struct Api<'a> {
		store: &'a Store,
		outside: &'a mut OutsideTx,
	}

	impl Api<'_> {
		async fn send(
			&mut self,
			by: &Actor,
			method: &str,
			path: &str,
			body: Value,
		) -> Result<Value> {
			let req = Request {
				method: method.into(),
				path: path.into(),
				headers: HeaderMap::new(),
				query: Default::default(),
				body: serde_json::to_vec(&body)?.into(),
			};
			let decoded = parts(&req.path)?;
			let path = decoded.iter().map(String::as_str).collect::<Vec<_>>();
			let reply = match path.as_slice() {
				["api", "workspaces", ws, rest @ ..] => {
					Box::pin(handle(
						self.store,
						self.outside,
						by,
						ws.parse()?,
						rest,
						&req,
					))
					.await?
				}
				_ => Box::pin(directory(self.store, self.outside, by, &path, &req)).await?,
			};
			if method == "DELETE" {
				assert_eq!(reply.status, StatusCode::NO_CONTENT);
				assert!(reply.body.is_empty());
				Ok(Value::Null)
			} else {
				assert_eq!(reply.status, StatusCode::OK);
				Ok(serde_json::from_slice(&reply.body)?)
			}
		}
	}

	#[tokio::test]
	async fn sharing_requires_both_disclosures_and_only_the_new_owner_retains_control() {
		let (_fixture, store, _, person) = crate::testing::workspace().await;
		database::test_root(async |outside| sharing(&store, outside, person).await).await;
	}

	async fn sharing(store: &Store, outside: &mut OutsideTx, person: IdentityId) {
		let owner = Actor {
			person,
			subject: "shared".into(),
			email: None,
			script: None,
			run: None,
		};
		let now = database::postgres_timestamp(Utc::now());
		let verified = SignIn {
			issuer: "https://identity.test".into(),
			subject: "reader".into(),
			auth_time: now,
			verified_email: Some("reader@example.org".into()),
			display_name: Some("Reader".into()),
		};
		let account = store.identify(outside, &verified, now).await.unwrap();
		let reader = Actor {
			person: account.id.into(),
			subject: account.subject,
			email: verified.verified_email,
			script: None,
			run: None,
		};
		let mut api = Api { store, outside };
		let root = "/api/workspaces";
		let created = api
			.send(&owner, "POST", root, json!({"label":"Book"}))
			.await
			.unwrap();
		assert_eq!(created["kind"], "shared");
		assert_eq!(created["dreaming_enabled"], false);
		assert!(created["slug"].as_str().unwrap().parse::<Uuid>().is_ok());
		let path = format!("{root}/{}", created["id"].as_str().unwrap());
		let members = format!("{path}/members");
		let invitations = format!("{path}/invitations");
		let transfer = format!("{path}/transfer-ownership");
		let accept = |invitation: &Value| {
			format!(
				"/api/invitations/{}/accept",
				invitation["token"].as_str().unwrap()
			)
		};
		let confirmed = json!({"history_disclosure_accepted":true});
		let refused = json!({"history_disclosure_accepted":false});
		let settings =
			json!({"label":"Book club","dreaming_enabled":true,"monthly_budget_nanocredits":120});
		let changed = api
			.send(&owner, "PATCH", &path, settings.clone())
			.await
			.unwrap();
		assert_eq!(changed["label"], "Book club");
		assert_eq!(changed["monthly_budget_nanocredits"], 120);
		let renamed = api
			.send(&owner, "PATCH", &path, json!({"label":"Reading group"}))
			.await
			.unwrap();
		assert_eq!(renamed["monthly_budget_nanocredits"], 120);
		let changed = api
			.send(
				&owner,
				"PATCH",
				&path,
				json!({"monthly_budget_nanocredits":null}),
			)
			.await
			.unwrap();
		assert!(changed["monthly_budget_nanocredits"].is_null());
		assert_eq!(changed["dreaming_enabled"], true);
		assert_eq!(
			api.send(&owner, "GET", &path, json!({})).await.unwrap(),
			changed
		);
		assert!(api.send(&reader, "GET", &members, json!({})).await.is_err());
		let invite =
			|accepted| json!({"email":reader.email,"history_disclosure_accepted":accepted});
		assert!(matches!(
			api.send(&owner, "POST", &invitations, invite(false)).await,
			Err(Error::Invalid(_))
		));
		let offer = api
			.send(&owner, "POST", &invitations, invite(true))
			.await
			.unwrap();
		assert!(offer["expires_at"].is_string());
		let join = accept(&offer);
		assert!(matches!(
			api.send(&owner, "POST", &join, confirmed.clone()).await,
			Err(Error::NotFound(_))
		));
		assert!(matches!(
			api.send(&reader, "POST", &join, refused).await,
			Err(Error::Invalid(_))
		));
		assert_eq!(
			api.send(&reader, "GET", root, json!({})).await.unwrap(),
			json!([])
		);
		assert_eq!(
			api.send(&reader, "POST", &join, confirmed.clone())
				.await
				.unwrap(),
			changed
		);
		assert!(
			api.send(&reader, "POST", &join, confirmed.clone())
				.await
				.is_err()
		);
		let people = api.send(&reader, "GET", &members, json!({})).await.unwrap();
		let people = people.as_array().unwrap();
		assert_eq!(people.len(), 2);
		let member = people
			.iter()
			.find(|p| p["identity_id"] == json!(reader.person))
			.unwrap();
		assert_eq!(member["display_name"], "Reader");
		assert_eq!(member["email"], "reader@example.org");
		assert_eq!(member["role"], "member");
		assert!(member["joined_at"].is_string());
		assert!(member.get("subject").is_none());
		assert!(matches!(
			api.send(&reader, "PATCH", &path, settings).await,
			Err(Error::ForbiddenBecause(_))
		));
		let change = json!({"new_owner_identity_id":reader.person});
		let transferred = api.send(&owner, "POST", &transfer, change).await.unwrap();
		assert_eq!(transferred["owner_identity_id"], json!(reader.person));
		let people = api.send(&owner, "GET", &members, json!({})).await.unwrap();
		let owners: Vec<_> = people
			.as_array()
			.unwrap()
			.iter()
			.filter(|p| p["role"] == "owner")
			.map(|p| p["identity_id"].clone())
			.collect();
		assert_eq!(owners, [json!(reader.person)]);
		assert!(matches!(
			api.send(&owner, "DELETE", &path, json!({})).await,
			Err(Error::ForbiddenBecause(_))
		));
		let former = format!("{members}/{}", owner.person);
		api.send(&reader, "DELETE", &former, json!({}))
			.await
			.unwrap();
		assert!(api.send(&owner, "GET", &path, json!({})).await.is_err());
		let again =
			json!({"invitee_email_or_subject":owner.subject,"history_disclosure_accepted":true});
		let offer = api
			.send(&reader, "POST", &invitations, again)
			.await
			.unwrap();
		assert_eq!(
			api.send(&owner, "POST", &accept(&offer), confirmed)
				.await
				.unwrap(),
			transferred
		);
		api.send(&reader, "DELETE", &path, json!({})).await.unwrap();
		assert_eq!(
			api.send(&reader, "GET", root, json!({})).await.unwrap(),
			json!([])
		);
		assert!(api.send(&owner, "GET", &path, json!({})).await.is_err());
		let named = api
			.send(
				&owner,
				"POST",
				root,
				json!({"slug":"reports","label":"Reports"}),
			)
			.await
			.unwrap();
		assert_eq!(named["slug"], "reports");
	}
}
