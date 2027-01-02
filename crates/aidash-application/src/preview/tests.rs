use super::*;
use crate::test_support::{open_workspace, shared_tenant};
use aidash_domain::TenantAccess;

struct Fixture {
	domain: Option<String>,
	port: Option<u16>,
	origin: String,
	access: Access,
	file: Option<WorkspaceFile>,
	artifact: Option<Artifact>,
	credential: Uuid,
	preview: Option<Preview>,
	handover: Option<Uuid>,
	tickets: Vec<TicketIssue>,
}

#[async_trait]
impl Files for Fixture {
	fn access(&self) -> Access {
		self.access
	}
	async fn file(&mut self, _: FileId, _: i32) -> Result<WorkspaceFile> {
		self.file
			.clone()
			.ok_or_else(|| Error::NotFound("missing file".into()))
	}
	async fn artifact(&mut self, _: ArtifactVersionRef) -> Result<Artifact> {
		self.artifact
			.clone()
			.ok_or_else(|| Error::NotFound("missing Artifact".into()))
	}
}

#[async_trait]
impl Scope for Fixture {
	fn preview_domain(&self) -> Option<&str> {
		self.domain.as_deref()
	}
	fn public_port(&self) -> Option<u16> {
		self.port
	}
	fn origin(&self) -> &str {
		&self.origin
	}
	fn credential_id(&self) -> Uuid {
		self.credential
	}
	async fn ticket(&mut self, ticket: TicketIssue) -> Result<()> {
		self.tickets.push(ticket);
		Ok(())
	}
	async fn preview(&mut self, kind: &Target) -> Result<Preview> {
		Ok(self
			.preview
			.get_or_insert(Preview {
				id: Uuid::new_v4(),
				label: PreviewLabel::generate()?,
				kind: kind.clone(),
			})
			.clone())
	}
	async fn handover_screen(
		&mut self,
		request: Uuid,
		port: u16,
		pod_host: &str,
	) -> Result<HandoverScreen> {
		if self.handover != Some(request) || port != 6080 || pod_host != "10.0.0.1" {
			return Err(Error::NotFound("handover unavailable".into()));
		}
		let target = Target::Preview(PreviewKind::Handover {
			workspace_id: self.access.workspace_id(),
			request_id: request,
		});
		Ok(HandoverScreen {
			preview: self.preview(&target).await?,
			landing: aidash_domain::preview::handover_landing("screen"),
		})
	}
}

fn fixture() -> Fixture {
	let tenant = shared_tenant(Uuid::new_v4().into(), Uuid::new_v4().into());
	let workspace = open_workspace(&tenant, "example", Utc::now());
	let owner = TenantAccess::read(&tenant, Some(&tenant.owner_membership())).unwrap();
	Fixture {
		domain: Some("aidashusercontent.app".into()),
		port: None,
		origin: "https://dashboard.example".into(),
		access: Access::read(&workspace, owner, None).unwrap(),
		file: None,
		artifact: None,
		credential: Uuid::new_v4(),
		preview: None,
		handover: None,
		tickets: Vec::new(),
	}
}

#[tokio::test]
async fn a_deployment_without_a_preview_domain_reports_unavailable() {
	let mut fixture = fixture();
	fixture.domain = None;
	let error = issue_live(&mut fixture, Uuid::new_v4()).await.unwrap_err();
	assert_eq!(error.to_string(), "PREVIEW_UNAVAILABLE");
	assert!(fixture.tickets.is_empty());
}

#[tokio::test]
async fn a_ticket_url_names_the_preview_domain_and_hides_only_the_digest() {
	let mut fixture = fixture();
	let issued = issue_live(&mut fixture, Uuid::new_v4()).await.unwrap();
	let ticket = fixture.tickets.pop().unwrap();
	assert!(issued.url.starts_with("https://"));
	assert!(
		issued
			.url
			.contains(".aidashusercontent.app/__aidash/ticket?t=")
	);
	assert!(!issued.url.contains(&ticket.digest));
	assert_eq!(
		ticket.ticket.viewer.identity_id,
		fixture.access.identity_id()
	);
	assert_eq!(ticket.credential_id, fixture.credential);
	assert_eq!(ticket.ticket.origin, "https://dashboard.example");
	assert_eq!(ticket.digest.len(), 64);
	assert!(ticket.ticket.expires_at > Utc::now());
}

#[tokio::test]
async fn a_public_port_is_carried_into_the_ticket_url() {
	let mut fixture = fixture();
	fixture.port = Some(8443);
	let issued = issue_live(&mut fixture, Uuid::new_v4()).await.unwrap();
	assert!(
		issued
			.url
			.contains(".aidashusercontent.app:8443/__aidash/ticket?t=")
	);
}

#[test]
fn availability_reflects_the_configured_domain() {
	assert_eq!(
		Availability::of(Some("localhost")),
		Availability {
			available: true,
			preview_domain: Some("localhost".into()),
		}
	);
	assert!(!Availability::of(None).available);
}

#[test]
fn a_ticket_url_can_name_where_the_exchange_lands() {
	let secret = PreviewSecret::parse("A".repeat(43)).unwrap();
	let plain = ticket_url("x.example", Some(8443), &secret, None);
	assert_eq!(
		plain,
		format!("https://x.example:8443{TICKET_PATH}?t={}", "A".repeat(43))
	);
	let landing = aidash_domain::preview::handover_landing("tok");
	let url = ticket_url("x.example", None, &secret, Some(&landing));
	assert!(url.ends_with(
		"&next=%2Fvnc.html%3Fautoconnect%3D1%26reconnect%3D1%26reconnect_delay%3D1000%26resize%3Dscale%26path%3Dwebsockify%253Ftoken%253Dtok"
	));
}

#[tokio::test]
async fn a_handover_ticket_needs_a_scope_that_offers_it() {
	let mut scope = fixture();
	let request = Uuid::new_v4();
	assert!(matches!(
		issue_handover(&mut scope, request, 6080, "10.0.0.1").await,
		Err(Error::NotFound(_))
	));
	scope.handover = Some(request);
	let ticket = issue_handover(&mut scope, request, 6080, "10.0.0.1")
		.await
		.unwrap();
	assert!(ticket.url.contains("&next=%2Fvnc.html"));
	assert_eq!(scope.tickets.len(), 1);
}

const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[tokio::test]
async fn a_file_session_checks_the_pinned_bytes_membership_and_withdrawal() {
	let mut scope = fixture();
	let now = Utc::now();
	let id = Uuid::new_v4().into();
	scope.file = Some(
		WorkspaceFile::upload(
			id,
			scope.access.workspace_id(),
			"reports/a.txt",
			FileContent {
				sha256: ABC.into(),
				size_bytes: 3,
				media_type: "text/plain".into(),
			},
			scope.access,
			now,
		)
		.unwrap(),
	);
	let issued = issue_file(&mut scope, id, 1).await.unwrap();
	let mut ticket = scope.tickets.pop().unwrap();
	let preview = scope.preview.take().unwrap();
	let secret = PreviewSecret::parse(issued.url.split_once("?t=").unwrap().1).unwrap();
	let exchange = |ticket: &mut TicketIssue| {
		ticket.exchange(
			preview.clone(),
			&secret,
			scope.access,
			scope.credential,
			&scope.origin,
			now,
		)
	};
	let session = exchange(&mut ticket).unwrap();
	assert!(exchange(&mut ticket).is_err());
	let page = file_page(&mut scope, &session, b"abc".to_vec(), now)
		.await
		.unwrap();
	assert_eq!(page.bytes, b"abc");
	assert_eq!(page.workspace_id, scope.access.workspace_id());
	assert!(matches!(
		file_page(&mut scope, &session, b"xyz".to_vec(), now).await,
		Err(Error::Conflict(_))
	));
	assert!(matches!(
		file_page(&mut fixture(), &session, b"abc".to_vec(), now).await,
		Err(Error::ForbiddenBecause(_))
	));
	scope
		.file
		.as_mut()
		.unwrap()
		.delete(scope.access, now)
		.unwrap();
	assert!(matches!(
		file_page(&mut scope, &session, b"abc".to_vec(), now).await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[tokio::test]
async fn a_published_artifact_preview_rejects_wrong_versions_and_foreign_rows() {
	let mut scope = fixture();
	let reference = ArtifactVersionRef {
		artifact_id: Uuid::new_v4().into(),
		version: 2,
	};
	scope.artifact = Some(Artifact {
		id: reference.artifact_id,
		workspace_id: scope.access.workspace_id(),
		version: reference.version,
		task_id: Uuid::new_v4().into(),
		name: "result".into(),
		sha256: ABC.into(),
		size_bytes: 3,
		storage_key: "abc".into(),
		media_type: "text/plain".into(),
		author_run_id: Uuid::new_v4().into(),
		author_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
		created_at: Utc::now(),
	});
	issue_artifact(&mut scope, reference).await.unwrap();
	assert!(
		issue_artifact(
			&mut scope,
			ArtifactVersionRef {
				version: 1,
				..reference
			}
		)
		.await
		.is_err()
	);
	scope.artifact.as_mut().unwrap().workspace_id = Uuid::new_v4().into();
	assert!(issue_artifact(&mut scope, reference).await.is_err());
	assert_eq!(scope.tickets.len(), 1);
}

#[tokio::test]
async fn withdrawing_a_version_blocks_an_existing_session_before_cached_bytes_can_leave() {
	use aidash_domain::artifact::NewArtifact;
	let now = Utc::now();
	let (mut state, runs) = crate::test_support::participants(1, now);
	let author = runs[0];
	let artifact = state
		.publish(
			author,
			NewArtifact {
				id: Uuid::new_v4().into(),
				name: "results".into(),
				sha256: ABC.into(),
				size_bytes: 3,
				storage_key: "result".into(),
				media_type: "text/plain".into(),
				input_version: None,
				completed_range: None,
				files_manifest: None,
			},
			None,
			now,
		)
		.unwrap();
	let owner = state.tenant.owner_identity_id;
	let mut scope = fixture();
	scope.access = state.access(owner).unwrap();
	scope.artifact = Some(artifact.clone());
	let issued = issue_artifact(&mut scope, artifact.reference())
		.await
		.unwrap();
	let mut ticket = scope.tickets.pop().unwrap();
	let preview = scope.preview.take().unwrap();
	let secret = PreviewSecret::parse(issued.url.split_once("?t=").unwrap().1).unwrap();
	let view = ticket
		.exchange(
			preview,
			&secret,
			scope.access,
			scope.credential,
			&scope.origin,
			now,
		)
		.unwrap();
	let page = file_page(
		&mut state.preview_files(owner).unwrap(),
		&view,
		b"abc".to_vec(),
		now,
	)
	.await
	.unwrap();
	assert_eq!(page.bytes, b"abc");
	state
		.task_mut(author.task_id)
		.unwrap()
		.withdrawn
		.insert(artifact.reference());
	assert!(matches!(
		file_page(
			&mut state.preview_files(owner).unwrap(),
			&view,
			b"abc".to_vec(),
			now
		)
		.await,
		Err(Error::NotFound(_))
	));
}
