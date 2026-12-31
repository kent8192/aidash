//! Who gets into a Tenant and its Workspaces, and what they can change there.
use super::*;
use crate::{database::test_root, http::tests::Browser, identity::People, testing::workspace};

#[tokio::test]
async fn an_invitation_opens_the_tenant_and_a_restricted_workspace_only_by_name() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let names = ["owner", "reader", "stranger"];
		let [owner, reader, stranger] = Browser::some(&mut store, &people, outside, names).await;
		let (tenant, open) = owner.tenant(outside).await;
		let id = |value: &Value| value["id"].as_str().unwrap().to_owned();
		let new = json!({"label": "Contracts", "access_mode": "restricted"});
		let made = owner.post(outside, &format!("{tenant}/workspaces"), new).await;
		assert_eq!(made["is_member"], true, "whoever makes it is in it");
		let closed = format!("/api/workspaces/{}", id(&made));

		let invitations = format!("{tenant}/invitations");
		let invite = |accepted: bool| {
			json!({"role": "member", "workspace_ids": [], "history_disclosure_accepted": accepted})
		};
		let refused = owner.refused(outside, "POST", &invitations, invite(false)).await;
		assert_eq!(refused, 422);
		let invitation = owner.post(outside, &invitations, invite(true)).await;
		let path = format!("/api/invitations/{}", invitation["token"].as_str().unwrap());
		let preview = reader.get(outside, &path).await;
		assert_eq!(preview["tenant_label"], "Books");
		assert_eq!(preview["inviter_name"], "owner");
		assert_eq!(reader.refused(outside, "GET", &tenant, Value::Null).await, 404);
		let accept = format!("{path}/accept");
		let (yes, no) = (
			json!({"history_disclosure_accepted": true}),
			json!({"history_disclosure_accepted": false}),
		);
		assert_eq!(reader.refused(outside, "POST", &accept, no.clone()).await, 422);
		let joined = reader.post(outside, &accept, yes.clone()).await;
		assert_eq!(format!("/api/tenants/{}", joined["tenant_id"].as_str().unwrap()), tenant);
		// It is good for one person.
		let again = stranger.refused(outside, "POST", &accept, yes.clone()).await;
		assert!(matches!(again, 404 | 409), "{again}");

		// The whole Tenant is in an Open Workspace without joining it.
		let members = reader.get(outside, &format!("{open}/members")).await;
		assert_eq!(members.as_array().unwrap().len(), 2);
		let known = members.as_array().unwrap().iter().find(|m| m["role"] == "member").unwrap();
		assert_eq!(known["email"], "reader@example.test");
		for path in [format!("{closed}/members"), format!("{closed}/tasks")] {
			let refused = reader.refused(outside, "GET", &path, Value::Null).await;
			assert!(matches!(refused, 403 | 404), "{path}: {refused}");
		}
		assert_eq!(stranger.refused(outside, "GET", &open, Value::Null).await, 404);

		// Somebody inside lets them in, and they can be put out again.
		let add = json!({"identity_id": reader.person, "history_disclosure_accepted": true});
		let member = owner.post(outside, &format!("{closed}/members"), add).await;
		assert_eq!(member["display_name"], "reader");
		assert_eq!(reader.get(outside, &closed).await["is_member"], true);
		owner.delete(outside, &format!("{closed}/members/{}", reader.person)).await;
		let gone = reader.refused(outside, "GET", &format!("{closed}/tasks"), Value::Null).await;
		assert!(matches!(gone, 403 | 404), "{gone}");

		// Its history is shown to everybody only by somebody who accepts just that.
		let mut change = json!({"access_mode": "open"});
		let refused = owner.refused(outside, "PATCH", &closed, change.clone()).await;
		assert_eq!(refused, 422);
		change["history_disclosure_accepted"] = json!(true);
		let opened = owner.json(outside, "PATCH", &closed, change).await;
		assert_eq!(opened["access_mode"], "open");
		reader.get(outside, &format!("{closed}/tasks")).await;

		let path = format!("{tenant}/members/{}", reader.person);
		let admin = owner.json(outside, "PATCH", &path, json!({"role": "admin"})).await;
		assert_eq!(admin["role"], "admin");
		owner.delete(outside, &path).await;
		assert_eq!(reader.refused(outside, "GET", &open, Value::Null).await, 404);
	})
	.await;
}

#[tokio::test]
async fn a_patch_changes_what_it_names_and_only_an_administrator_sends_one() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let names = ["owner", "reader"];
		let [owner, reader] = Browser::some(&mut store, &people, outside, names).await;
		let (tenant, ws) = owner.tenant(outside).await;
		let learns = "dreaming_enabled";
		let before = owner.get(outside, &ws).await;
		let settings = json!({"label": "Book club", learns: before[learns] != true});
		let changed = owner.json(outside, "PATCH", &ws, settings).await;
		assert_eq!(changed["label"], "Book club");
		assert_ne!(changed[learns], before[learns]);
		for path in [&tenant, &ws] {
			let settings = json!({"label": "Reading group"});
			let named = owner.json(outside, "PATCH", path, settings).await;
			assert_eq!(named["label"], "Reading group");
			for wrong in [
				json!({"label": null}),
				json!({"name": "x"}),
				json!({"monthly_budget_nanocredits": 120}),
			] {
				let refused = owner.refused(outside, "PATCH", path, wrong).await;
				assert_eq!(refused, 400);
			}
		}
		let kept = owner.get(outside, &ws).await;
		assert_eq!(kept[learns], changed[learns], "an absent property stays");

		assert_eq!(kept["network"], json!({"allow_all": true, "hosts": []}));
		let typed = json!({"network": {
			"allow_all": false, "hosts": [" API.example.com ", "*.example.com", "api.example.com"],
		}});
		let listed = json!({"allow_all": false, "hosts": ["api.example.com", "*.example.com"]});
		let changed = owner.json(outside, "PATCH", &ws, typed).await;
		assert_eq!(changed["network"], listed);
		let wrong = json!({"network": {"allow_all": false, "hosts": ["https://example.com"]}});
		assert_eq!(
			owner.refused(outside, "PATCH", &ws, wrong.clone()).await,
			422
		);
		let null = json!({"network": null});
		assert_eq!(owner.refused(outside, "PATCH", &ws, null).await, 400);
		assert_eq!(owner.get(outside, &ws).await["network"], listed);
		let all = owner.get(outside, &format!("{tenant}/workspaces")).await;
		assert_eq!(all[0]["network"], listed);
		let invite = json!({
			"role": "member", "workspace_ids": [], "history_disclosure_accepted": true,
		});
		let invitation = owner
			.post(outside, &format!("{tenant}/invitations"), invite)
			.await;
		let accept = format!(
			"/api/invitations/{}/accept",
			invitation["token"].as_str().unwrap()
		);
		let yes = json!({"history_disclosure_accepted": true});
		reader.post(outside, &accept, yes).await;
		for path in [&tenant, &ws] {
			let change = json!({"label": "Mine"});
			assert_eq!(reader.refused(outside, "PATCH", path, change).await, 403);
		}
		let open = json!({"network": {"allow_all": true, "hosts": []}});
		assert_eq!(reader.refused(outside, "PATCH", &ws, open).await, 403);
		for path in [&tenant, &ws] {
			assert_eq!(
				reader.refused(outside, "DELETE", path, Value::Null).await,
				403
			);
		}
		let mut new = wrong;
		new["label"] = json!("Aside");
		let refused = owner
			.refused(
				outside,
				"POST",
				&format!("{tenant}/workspaces"),
				new.clone(),
			)
			.await;
		assert_eq!(refused, 422);
		let none = json!({"allow_all": false, "hosts": []});
		new["network"] = none.clone();
		let aside = owner
			.post(outside, &format!("{tenant}/workspaces"), new)
			.await;
		assert_eq!(aside["network"], none);
		let aside = format!("/api/workspaces/{}", aside["id"].as_str().unwrap());
		owner.delete(outside, &aside).await;
		assert_eq!(
			owner.refused(outside, "GET", &aside, Value::Null).await,
			404
		);
		owner.delete(outside, &tenant).await;
		assert_eq!(owner.refused(outside, "GET", &ws, Value::Null).await, 404);
		let left = owner.get(outside, "/api/tenants").await;
		assert!(
			left.as_array()
				.unwrap()
				.iter()
				.all(|t| t["kind"] == "personal"),
			"{left}"
		);
	})
	.await;
}
