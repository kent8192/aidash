//! Failures of calls to services outside this process (ADR 0196).
//!
//! A failure keeps the service, the operation and the original error, so logs
//! can tell an MCP timeout from a Secret Store refusal without parsing text.
//! Its `Display` is the source's own text: what a Tenant or an Agent reads does
//! not change.

/// The outside service a call went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Service {
	/// A model provider: OpenRouter, an OpenAI-compatible endpoint or a keyless route.
	ModelProvider,
	/// An MCP server, over HTTP or stdio.
	Mcp,
	/// An Agent Plugin process or its session wire.
	Plugin,
	/// An OAuth authorization server or token endpoint.
	OAuth,
	/// An OpenID Connect provider, including its key set.
	Oidc,
	/// Another Deployment or Node over Federation.
	Federation,
	/// The NATS message broker.
	Nats,
	/// The Runner, for calls that are not Task Pod refusals.
	Runner,
	/// The Egress gateway or a Host it connects to.
	Egress,
	/// A semantic (embedding or search) backend.
	Semantic,
	/// A Git host or the `git` executable.
	Git,
	/// A Marketplace or Skill source.
	Marketplace,
	/// The Kubernetes API.
	Kubernetes,
	/// The Secret Store that holds Tenant Secrets and credentials.
	SecretStore,
	/// The Tenant Secret broker.
	Broker,
	/// An external identity platform (for example Google Cloud Identity Platform).
	IdentityPlatform,
	/// A mail delivery service.
	Mail,
	/// A blob or object store.
	BlobStore,
	/// A web page or HTTP endpoint fetched on a Run's behalf.
	Web,
	/// A browser the Agent drives.
	Browser,
	/// A cloud provider API not covered above.
	Cloud,
	/// An outside executable started as a subprocess.
	Subprocess,
}

impl std::fmt::Display for Service {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let name = match self {
			Self::ModelProvider => "model_provider",
			Self::Mcp => "mcp",
			Self::Plugin => "plugin",
			Self::OAuth => "oauth",
			Self::Oidc => "oidc",
			Self::Federation => "federation",
			Self::Nats => "nats",
			Self::Runner => "runner",
			Self::Egress => "egress",
			Self::Semantic => "semantic",
			Self::Git => "git",
			Self::Marketplace => "marketplace",
			Self::Kubernetes => "kubernetes",
			Self::SecretStore => "secret_store",
			Self::Broker => "broker",
			Self::IdentityPlatform => "identity_platform",
			Self::Mail => "mail",
			Self::BlobStore => "blob_store",
			Self::Web => "web",
			Self::Browser => "browser",
			Self::Cloud => "cloud",
			Self::Subprocess => "subprocess",
		};
		f.write_str(name)
	}
}

/// A call to an outside service failed.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct UpstreamFailure {
	pub service: Service,
	/// What was being done, such as `"call tool"`; a fixed phrase, never data.
	pub operation: &'static str,
	/// The original error. It never holds a URL, a credential or a secret.
	#[source]
	pub source: Box<dyn std::error::Error + Send + Sync>,
}

impl UpstreamFailure {
	pub fn new(
		service: Service,
		operation: &'static str,
		source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
	) -> Self {
		Self {
			service,
			operation,
			source: source.into(),
		}
	}
}
