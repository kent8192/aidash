//! HTTP endpoints backed by native dependency injection.
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::policy::Evaluation;
use crate::apps::identity::serializers::policies::{
	AuthorizationPage, AuthorizationUpdate, CatalogApprovals, CatalogImpactQuery, CatalogInput,
	CatalogMailPreference, CatalogQuery, CatalogRequestDecline, CatalogRequestInput,
	CatalogRequestPage, CatalogReviewQuery, CredentialInput, CredentialPage, DecisionPage,
};
use crate::apps::identity::services::policies::PolicyAdministration;
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, post};
use uuid::Uuid;

#[get(
	"/api/authorization/{tenant}/catalog",
	name = "authorization-catalog",
	auth = "protected"
)]
pub async fn catalog(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Query(query): Query<CatalogQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.catalog(outside, actor, tenant, query.node).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog",
	name = "authorization-set-catalog",
	auth = "protected"
)]
pub async fn set_catalog(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Json(input): Json<CatalogInput>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.set_catalog(outside, actor, tenant, input).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog/approvals",
	name = "authorization-approve-catalog",
	auth = "protected"
)]
pub async fn approve_catalog(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Json(input): Json<CatalogApprovals>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.approve(outside, actor, tenant, input.node, input.approvals)
					.await
			},
		))
		.await,
	)
}

#[get(
	"/api/authorization/{tenant}/catalog/review",
	name = "authorization-catalog-review",
	auth = "protected"
)]
pub async fn catalog_review(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Query(query): Query<CatalogReviewQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.review(outside, actor, tenant, query).await,
		))
		.await,
	)
}

/// What withdrawing one approved version would stop, read before the decision.
#[get(
	"/api/authorization/{tenant}/catalog/impact",
	name = "authorization-catalog-impact",
	auth = "protected"
)]
pub async fn catalog_impact(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Query(query): Query<CatalogImpactQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.withdrawal_impact(outside, actor, tenant, query)
					.await
			},
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog/review",
	name = "authorization-submit-catalog-review",
	auth = "protected"
)]
pub async fn submit_catalog_review(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Json(input): Json<aidash_application::authorization::catalog::review::ApprovalReviewSubmission>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.submit_review(outside, actor, tenant, input).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog/requests",
	name = "authorization-create-catalog-request",
	auth = "protected"
)]
pub async fn create_catalog_request(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Json(input): Json<CatalogRequestInput>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.create_request(outside, actor, tenant, input).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog/requests/{id}/withdraw",
	name = "authorization-withdraw-catalog-request",
	auth = "protected"
)]
pub async fn withdraw_catalog_request(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path((tenant, id)): Path<(String, Uuid)>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.withdraw_request(outside, actor, tenant, id).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/catalog/requests/{id}/decline",
	name = "authorization-decline-catalog-request",
	auth = "protected"
)]
pub async fn decline_catalog_request(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path((tenant, id)): Path<(String, Uuid)>,
	Json(input): Json<CatalogRequestDecline>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.decline_request(outside, actor, tenant, id, input)
					.await
			},
		))
		.await,
	)
}

#[get(
	"/api/authorization/{tenant}/catalog/requests/mine",
	name = "authorization-catalog-requests-mine",
	auth = "protected"
)]
pub async fn catalog_requests_mine(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Query(page): Query<CatalogRequestPage>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.mine_requests(outside, actor, tenant, page).await,
		))
		.await,
	)
}

#[get(
	"/api/authorization/{tenant}/catalog/requests/pending",
	name = "authorization-catalog-requests-pending",
	auth = "protected"
)]
pub async fn catalog_requests_pending(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: crate::authorization::identity::Actor,
	Path(tenant): Path<String>,
	Query(page): Query<CatalogRequestPage>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.pending_requests(outside, actor, tenant, page).await,
		))
		.await,
	)
}

#[get(
	"/api/authorization/{tenant}/catalog/requests/pending/count",
	name = "authorization-catalog-requests-pending-count",
	auth = "protected"
)]
pub async fn catalog_requests_pending_count(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.pending_request_count(outside, actor, tenant).await,
		))
		.await,
	)
}

#[get(
	"/api/tenants/{tenant}/approval-request-mail/mine",
	name = "catalog-mail-preference",
	auth = "protected"
)]
pub async fn catalog_mail_preference(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.catalog_mail_preference(outside, actor, tenant, None)
					.await
			},
		))
		.await,
	)
}

#[post(
	"/api/tenants/{tenant}/approval-request-mail/mine",
	name = "catalog-set-mail-preference",
	auth = "protected"
)]
pub async fn set_catalog_mail_preference(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<CatalogMailPreference>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.catalog_mail_preference(outside, actor, tenant, Some(input))
					.await
			},
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/credentials",
	name = "authorization-issue-credential",
	auth = "protected"
)]
pub async fn issue_credential(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<CredentialInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.issue_credential(outside, actor, origin, tenant, input)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/credentials",
	name = "authorization-credentials",
	auth = "protected"
)]
pub async fn credentials(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<CredentialPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.credentials(outside, actor, origin, tenant, page)
				.await,
		)
	}))
	.await
}

#[post(
	"/api/authorization/{tenant}/credentials/{id}/revoke",
	name = "authorization-revoke-credential",
	auth = "protected"
)]
pub async fn revoke_credential(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, id)): Path<(String, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		match service
			.revoke_credential(outside, actor, origin, (tenant, id))
			.await
		{
			Ok((status, value)) => crate::http::json_status(Ok(value), status),
			Err(error) => Ok(error.http_response()),
		}
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}",
	name = "authorization-snapshot",
	auth = "protected"
)]
pub async fn snapshot(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.snapshot(outside, actor, origin, tenant).await)
	}))
	.await
}

#[post(
	"/api/authorization/{tenant}",
	name = "authorization-replace",
	auth = "protected"
)]
pub async fn replace(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<AuthorizationUpdate>,
) -> ViewResult<Response> {
	match crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| service.replace(outside, actor, origin, tenant, input).await,
	))
	.await
	{
		Ok((status, value)) => crate::http::json_status(Ok(value), status),
		Err(error) => Ok(error.http_response()),
	}
}

#[post(
	"/api/authorization/{tenant}/evaluate",
	name = "authorization-evaluate",
	auth = "protected"
)]
pub async fn evaluate(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<Evaluation>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.evaluate(outside, origin, tenant, input).await,
		))
		.await,
	)
}

#[post(
	"/api/authorization/{tenant}/simulate",
	name = "authorization-simulate",
	auth = "protected"
)]
pub async fn simulate(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<Evaluation>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.simulate(outside, actor, origin, tenant, input)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/revisions",
	name = "authorization-revisions",
	auth = "protected"
)]
pub async fn revisions(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<AuthorizationPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.revisions(outside, actor, origin, tenant, page)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/decisions",
	name = "authorization-decisions",
	auth = "protected"
)]
pub async fn decisions(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<DecisionPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.decisions(outside, actor, origin, tenant, page)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/safety-stops",
	name = "authorization-safety-stops",
	auth = "protected"
)]
pub async fn safety_stops(
	#[inject] service: Depends<PolicyAdministration>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<crate::apps::execution::serializers::history::HistoryPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.safety_stops(outside, actor, origin, tenant, page)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/transaction-revocations",
	name = "!transaction_revocations",
	auth = "protected"
)]
pub async fn transaction_revocations(
	#[inject] service: Depends<PolicyAdministration>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.transaction_revocations(outside, tenant).await)
	}))
	.await
}
