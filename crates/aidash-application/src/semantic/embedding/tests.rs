use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::semantic::Embedding;
use rstest::rstest;
use std::sync::{Arc, Mutex};

type Calls = Arc<Mutex<Vec<&'static str>>>;
fn configuration() -> EmbeddingConfig {
	EmbeddingConfig {
		provider: "openai_compatible".into(),
		endpoint: "https://embedding.invalid".into(),
		provider_credential: None,
		model: "fixture".into(),
		model_version: "1".into(),
		dimensions: 2,
		inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
			.into_iter()
			.collect(),
	}
}
#[derive(Debug, thiserror::Error)]
#[error("retained adapter failure")]
struct AdapterFailure;
struct Allowance {
	calls: Calls,
	reported: Arc<Mutex<Vec<Option<u64>>>>,
	settlement_fails: bool,
}
#[async_trait]
impl EmbeddingAllowance for Allowance {
	async fn settle(
		self: Box<Self>,
		_outside: &mut crate::OutsideTx,
		tokens: Option<u64>,
	) -> Result<()> {
		self.calls.lock().unwrap().push("settle");
		self.reported.lock().unwrap().push(tokens);
		if self.settlement_fails {
			Err(Error::Port(Box::new(AdapterFailure)))
		} else {
			Ok(())
		}
	}
}
struct Scope {
	calls: Calls,
	reservation: bool,
	reservation_fails: bool,
	settlement_fails: bool,
	reported: Arc<Mutex<Vec<Option<u64>>>>,
}
#[async_trait]
impl SemanticEmbeddingScope for Scope {
	async fn reserve(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
		origin: Origin,
	) -> Result<Option<Box<dyn EmbeddingAllowance>>> {
		self.calls.lock().unwrap().push("reserve");
		assert_eq!(thread, Uuid::from_u128(1));
		assert_eq!(*config, configuration());
		assert_eq!(
			input,
			aidash_domain::semantic::EmbeddingInput::Text("query")
		);
		assert!(matches!(origin, Origin::Query(Some(run)) if run==Uuid::from_u128(2)));
		if self.reservation_fails {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(self.reservation.then(|| {
			Box::new(Allowance {
				calls: self.calls.clone(),
				reported: self.reported.clone(),
				settlement_fails: self.settlement_fails,
			}) as Box<dyn EmbeddingAllowance>
		}))
	}
}
struct Provider {
	calls: Calls,
	reported: Option<u64>,
	failure: Option<fn() -> Error>,
}
#[async_trait]
impl EmbeddingProvider for Provider {
	async fn embed(
		&self,
		_outside: &mut crate::OutsideTx,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<Embedding> {
		self.calls.lock().unwrap().push("provider");
		assert_eq!(*config, configuration());
		assert_eq!(
			input,
			aidash_domain::semantic::EmbeddingInput::Text("query")
		);
		if let Some(failure) = self.failure {
			Err(failure())
		} else {
			Ok(Embedding {
				vector: vec![0.25, 0.75],
				tokens: self.reported,
			})
		}
	}
}
fn fixture() -> (Calls, Scope, Provider) {
	let calls = Calls::default();
	(
		calls.clone(),
		Scope {
			calls: calls.clone(),
			reservation: true,
			reservation_fails: false,
			settlement_fails: false,
			reported: Arc::new(Mutex::new(vec![])),
		},
		Provider {
			calls,
			reported: Some(1),
			failure: None,
		},
	)
}
async fn run_invoke(
	scope: &mut dyn SemanticEmbeddingScope,
	provider: &dyn EmbeddingProvider,
	thread: Uuid,
	config: &EmbeddingConfig,
	text: &str,
	origin: Origin,
) -> Result<Vec<f32>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| invoke(outside, scope, provider, thread, config, text, origin).await,
	))
	.await
}

async fn run_invoke_input(
	scope: &mut dyn SemanticEmbeddingScope,
	provider: &dyn EmbeddingProvider,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	origin: Origin,
) -> Result<Vec<f32>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| invoke_input(outside, scope, provider, thread, config, input, origin).await,
	))
	.await
}

#[rstest]
#[case::legacy(false, Some(1))]
#[case::reported(true, Some(1))]
#[case::zero_usage(true, Some(0))]
#[case::missing_usage(true, None)]
#[tokio::test]
async fn embedding_settles_complete_output_only_after_current_authority_reservation(
	#[case] reservation: bool,
	#[case] tokens: Option<u64>,
) {
	// Arrange
	let (calls, mut scope, mut provider) = fixture();
	scope.reservation = reservation;
	provider.reported = tokens;
	// Act
	let vector = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(vector, [0.25, 0.75]);
	assert_eq!(
		*calls.lock().unwrap(),
		if reservation {
			vec!["reserve", "provider", "settle"]
		} else {
			vec!["reserve", "provider"]
		}
	);
	assert_eq!(
		*scope.reported.lock().unwrap(),
		if reservation { vec![tokens] } else { vec![] }
	);
}
#[rstest]
#[tokio::test]
async fn refused_allowance_stops_before_provider_effects() {
	let (calls, mut scope, provider) = fixture();
	scope.reservation_fails = true;
	assert!(matches!(
		run_invoke(
			&mut scope,
			&provider,
			Uuid::from_u128(1),
			&configuration(),
			"query",
			Origin::Query(Some(Uuid::from_u128(2)))
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(*calls.lock().unwrap(), ["reserve"]);
	assert!(scope.reported.lock().unwrap().is_empty());
}
#[rstest]
#[case::transport(|| Error::upstream(crate::upstream::Service::Semantic, "embed", "sensitive provider diagnostic"))]
#[case::provider_status(|| Error::RemoteSemantic(aidash_domain::semantic::Failure::Unavailable))]
#[tokio::test]
async fn provider_outage_keeps_conservative_charge_and_hides_provider_details(
	#[case] failure: fn() -> Error,
) {
	let (calls, mut scope, mut provider) = fixture();
	provider.failure = Some(failure);
	let error = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap_err();
	assert!(
		matches!(
			error,
			Error::RemoteSemantic(aidash_domain::semantic::Failure::Unavailable)
		),
		"{error:?}"
	);
	assert_eq!(
		error.to_string(),
		"The semantic backend is temporarily unavailable"
	);
	assert_eq!(*calls.lock().unwrap(), ["reserve", "provider"]);
	assert!(scope.reported.lock().unwrap().is_empty());
}
/// A rejected key or a broken response contract is not an outage, so it must
/// not become the transient `Unavailable` failure that a Run retries.
#[rstest]
#[case::key_rejected(
	|| Error::RemoteSemantic(aidash_domain::semantic::Failure::Configuration),
	aidash_domain::semantic::Failure::Configuration
)]
#[case::provider_contract(
	|| Error::RemoteSemantic(aidash_domain::semantic::Failure::ProviderContract),
	aidash_domain::semantic::Failure::ProviderContract
)]
#[case::model_not_found(
	|| Error::RemoteSemantic(aidash_domain::semantic::Failure::EmbeddingModelNotFound),
	aidash_domain::semantic::Failure::EmbeddingModelNotFound
)]
#[tokio::test]
async fn provider_rejection_and_contract_violation_keep_their_typed_reason(
	#[case] failure: fn() -> Error,
	#[case] reason: aidash_domain::semantic::Failure,
) {
	let (calls, mut scope, mut provider) = fixture();
	provider.failure = Some(failure);
	let error = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap_err();
	assert!(
		matches!(error, Error::RemoteSemantic(actual) if actual == reason),
		"{error:?}"
	);
	assert_eq!(*calls.lock().unwrap(), ["reserve", "provider"]);
	assert!(scope.reported.lock().unwrap().is_empty());
}
#[rstest]
#[case::network(|| Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))]
#[case::data_protection(|| {
	use aidash_domain::data_protection::{DataProtection, Destination};
	DataProtection { forbid_keyless_endpoints: true, ..Default::default() }
		.permits(Destination::TenantKeyless).unwrap_err().into()
})]
#[tokio::test]
async fn a_refused_keyless_destination_is_not_an_outage(#[case] failure: fn() -> Error) {
	let (calls, mut scope, mut provider) = fixture();
	provider.failure = Some(failure);
	let reason = failure().to_string();
	assert!(configuration().provider_credential.is_none());
	let error = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap_err();
	assert_eq!(error.to_string(), reason);
	assert!(matches!(
		error,
		Error::ForbiddenBecause(_) | Error::Domain(_)
	));
	assert_eq!(*calls.lock().unwrap(), ["reserve", "provider"]);
}
/// A Run without a pin for the provider keeps the typed outcome, so Drive
/// search can fall back to name and path matches (#1476).
#[tokio::test]
async fn an_unbound_provider_keeps_its_typed_outcome() {
	let (_, mut scope, mut provider) = fixture();
	provider.failure = Some(|| Error::ProviderUnbound {
		provider: "openrouter".into(),
	});
	let error = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap_err();
	assert!(matches!(error, Error::ProviderUnbound { .. }));
}
#[rstest]
#[tokio::test]
async fn settlement_error_keeps_adapter_identity_and_withholds_embedding() {
	let (calls, mut scope, provider) = fixture();
	scope.settlement_fails = true;
	let error = run_invoke(
		&mut scope,
		&provider,
		Uuid::from_u128(1),
		&configuration(),
		"query",
		Origin::Query(Some(Uuid::from_u128(2))),
	)
	.await
	.unwrap_err();
	assert!(matches!(error, Error::Port(error) if error.is::<AdapterFailure>()));
	assert_eq!(*calls.lock().unwrap(), ["reserve", "provider", "settle"]);
	assert_eq!(*scope.reported.lock().unwrap(), [Some(1)]);
}

struct TenantScope;
#[async_trait]
impl SemanticEmbeddingScope for TenantScope {
	async fn reserve(
		&mut self,
		_: Uuid,
		_: &EmbeddingConfig,
		_: aidash_domain::semantic::EmbeddingInput<'_>,
		_: Origin,
	) -> Result<Option<Box<dyn EmbeddingAllowance>>> {
		Ok(None)
	}
}
struct RevokedProvider;
#[async_trait]
impl EmbeddingProvider for RevokedProvider {
	async fn embed(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &EmbeddingConfig,
		_: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<Embedding> {
		Err(Error::Invalid("Provider Credential is not active".into()))
	}
}
#[rstest]
#[tokio::test]
async fn revoked_tenant_embedding_remains_a_non_retryable_state_error() {
	let mut config = configuration();
	config.provider = "openrouter".into();
	config.endpoint = "https://openrouter.ai/api/v1".into();
	config.provider_credential = Some("openrouter".into());
	let error = run_invoke(
		&mut TenantScope,
		&RevokedProvider,
		Uuid::now_v7(),
		&config,
		"query",
		Origin::Query(None),
	)
	.await
	.unwrap_err();
	assert!(
		matches!(error, Error::Invalid(ref message) if message == "Provider Credential is not active")
	);
}

#[tokio::test]
async fn image_input_is_reserved_before_provider_and_settled() {
	use aidash_domain::semantic::{EmbeddingInput, EmbeddingInputKind};
	struct ImageScope(Calls);
	#[async_trait]
	impl SemanticEmbeddingScope for ImageScope {
		async fn reserve(
			&mut self,
			_: Uuid,
			_: &EmbeddingConfig,
			input: EmbeddingInput<'_>,
			_: Origin,
		) -> Result<Option<Box<dyn EmbeddingAllowance>>> {
			assert!(matches!(
				input,
				EmbeddingInput::Image {
					media_type: "image/png",
					..
				}
			));
			self.0.lock().unwrap().push("reserve");
			Ok(Some(Box::new(Allowance {
				calls: self.0.clone(),
				reported: Arc::default(),
				settlement_fails: false,
			})))
		}
	}
	struct ImageProvider(Calls);
	#[async_trait]
	impl EmbeddingProvider for ImageProvider {
		async fn embed(
			&self,
			_outside: &mut crate::OutsideTx,
			_: &EmbeddingConfig,
			input: EmbeddingInput<'_>,
		) -> Result<Embedding> {
			assert!(matches!(
				input,
				EmbeddingInput::Image {
					media_type: "image/png",
					..
				}
			));
			self.0.lock().unwrap().push("provider");
			Ok(Embedding {
				vector: vec![1.0, 0.0],
				tokens: Some(2),
			})
		}
	}
	let calls = Calls::default();
	let mut config = configuration();
	config.inputs.insert(EmbeddingInputKind::Image);
	let result = run_invoke_input(
		&mut ImageScope(calls.clone()),
		&ImageProvider(calls.clone()),
		Uuid::nil(),
		&config,
		EmbeddingInput::Image {
			media_type: "image/png",
			bytes: b"\x89PNG\r\n\x1a\n",
		},
		Origin::Query(None),
	)
	.await
	.unwrap();
	assert_eq!(result, vec![1.0, 0.0]);
	assert_eq!(*calls.lock().unwrap(), ["reserve", "provider", "settle"]);
}
