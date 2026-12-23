//! Authenticate a Pod at certificate enrolment using the live TokenReview API.
use super::Kubernetes;
use crate::{Error, Result};
use serde::Deserialize;
use std::collections::BTreeMap;

impl Kubernetes {
	pub async fn authenticate_workload(&self, token: &str) -> Result<String> {
		if token.is_empty()
			|| token.len() > 32768
			|| !self.settings.endpoint.starts_with("https://")
		{
			return Err(Error::Unauthorized);
		}
		let reviewer = tokio::fs::read_to_string(&self.settings.token_file)
			.await
			.map_err(|_| Error::OrchestrationUnavailable)?;
		let audience = format!(
			"aidash-workload-issuer:{}:{}",
			self.settings.namespace, self.settings.release
		);
		let response = self
			.client()
			.await?
			.post(format!(
				"{}/apis/authentication.k8s.io/v1/tokenreviews",
				self.settings.endpoint.trim_end_matches('/')
			))
			.bearer_auth(reviewer.trim())
			.json(&serde_json::json!({
				"apiVersion":"authentication.k8s.io/v1","kind":"TokenReview",
				"spec":{"token":token,"audiences":[&audience]}
			}))
			.send()
			.await
			.map_err(|_| Error::OrchestrationUnavailable)?
			.error_for_status()
			.map_err(|_| Error::OrchestrationUnavailable)?;
		let review: Review = crate::response::json(response, 32768).await?;
		review.status.bound_account(&audience)
	}
}

#[derive(Deserialize)]
struct Review {
	status: Status,
}

#[derive(Deserialize)]
struct Status {
	#[serde(default)]
	authenticated: bool,
	#[serde(default)]
	audiences: Vec<String>,
	error: Option<String>,
	user: Option<User>,
}

#[derive(Deserialize)]
struct User {
	username: String,
	#[serde(default)]
	extra: BTreeMap<String, Vec<String>>,
}

impl Status {
	fn bound_account(self, audience: &str) -> Result<String> {
		let user = self.user.ok_or(Error::Unauthorized)?;
		if !self.authenticated
			|| self.error.is_some_and(|e| !e.is_empty())
			|| !self.audiences.iter().any(|value| value == audience)
			|| !user.username.starts_with("system:serviceaccount:")
		{
			return Err(Error::Unauthorized);
		}
		for claim in [
			"authentication.kubernetes.io/pod-name",
			"authentication.kubernetes.io/pod-uid",
		] {
			if !matches!(user.extra.get(claim).map(Vec::as_slice), Some([value]) if !value.is_empty())
			{
				return Err(Error::Unauthorized);
			}
		}
		Ok(user.username)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn enrolment_requires_a_live_review_of_the_bound_pod_for_this_service_account_and_recipient() {
		let accepted = serde_json::json!({"authenticated":true,"audiences":["issuer"],"user":{
			"username":"system:serviceaccount:ns:server","extra":{"authentication.kubernetes.io/pod-name":["pod"],"authentication.kubernetes.io/pod-uid":["uid"]}}});
		let require = |value| {
			serde_json::from_value::<Status>(value)
				.unwrap()
				.bound_account("issuer")
		};
		assert!(require(accepted.clone()).is_ok());
		for (path, value) in [
			("/authenticated", serde_json::json!(false)),
			("/audiences", serde_json::json!(["kube-api"])),
			("/user/username", serde_json::json!("worker")),
			(
				"/user/extra/authentication.kubernetes.io~1pod-uid",
				serde_json::json!([]),
			),
		] {
			let mut rejected = accepted.clone();
			*rejected.pointer_mut(path).unwrap() = value;
			assert!(require(rejected).is_err());
		}
	}
}
