use super::*;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::json;
use uuid::Uuid;

const KEY: &[u8; 32] = &[7; 32];
const TURN: OperationId = OperationId::new(Uuid::from_u128(14));

fn claims() -> AcpOperationClaims {
	AcpOperationClaims {
		tenant_id: Uuid::from_u128(9).into(),
		workspace_id: Uuid::from_u128(10).into(),
		task_id: Uuid::from_u128(11).into(),
		run_id: Uuid::from_u128(12).into(),
		execution_generation: 3.try_into().unwrap(),
		operation_id: TURN,
		iat: 100,
		exp: 100 + 600 + 540,
	}
}

/// What a holder of the key signs, whether [`mint`] would or not.
fn signed(payload: &serde_json::Value) -> String {
	let payload = jws::encode(payload).unwrap();
	let tag = URL_SAFE_NO_PAD.encode(mac(KEY, &payload).finalize().into_bytes());
	format!("{PREFIX}{payload}.{tag}")
}

#[test]
fn a_token_names_the_lease_and_the_one_operation_it_serves() {
	let token = mint(&claims(), KEY).unwrap();
	let token = token.expose_secret();
	let verified = verify(token, KEY, TURN, 100).unwrap();

	assert_eq!(verified, claims());
	assert_eq!(
		verified.authority(),
		RunAuthority {
			workspace_id: Uuid::from_u128(10).into(),
			task_id: Uuid::from_u128(11).into(),
			run_id: Uuid::from_u128(12).into(),
			generation: 3.try_into().unwrap(),
		}
	);
	assert_eq!(
		verify(token, KEY, Uuid::from_u128(15).into(), 100),
		Err(Failure::Operation)
	);
	let payload = token.strip_prefix("acp.v1.").unwrap().split('.').next();
	assert_eq!(
		jws::decode::<serde_json::Value>(payload.unwrap()).unwrap(),
		json!({
			"tenant_id": Uuid::from_u128(9),
			"workspace_id": Uuid::from_u128(10),
			"task_id": Uuid::from_u128(11),
			"run_id": Uuid::from_u128(12),
			"execution_generation": 3,
			"operation_id": TURN,
			"iat": 100,
			"exp": 1240,
		})
	);
}

#[test]
fn a_token_works_until_its_turn_and_the_report_about_it_are_due() {
	let token = mint(&claims(), KEY).unwrap();
	let at = |now| verify(token.expose_secret(), KEY, TURN, now);

	assert!(at(1239).is_ok());
	assert_eq!(at(1240), Err(Failure::Expired));
	assert_eq!(at(99), Err(Failure::ClaimViolation));
}

#[test]
fn only_the_key_and_the_prefix_of_this_kind_make_a_token() {
	let token = mint(&claims(), KEY).unwrap();
	let token = token.expose_secret();
	let (signed, tag) = token.rsplit_once('.').unwrap();
	let other = AcpOperationClaims {
		run_id: Uuid::from_u128(13).into(),
		..claims()
	};
	let other = mint(&other, KEY).unwrap();
	let swapped = format!(
		"{}.{tag}",
		other.expose_secret().rsplit_once('.').unwrap().0
	);
	// The same key also signs the credentials of the Egress gateway.
	let mut egress = Hmac::<Sha256>::new_from_slice(KEY).unwrap();
	egress.update(signed.replacen("acp", "run", 1).as_bytes());
	let egress = URL_SAFE_NO_PAD.encode(egress.finalize().into_bytes());

	assert_eq!(
		verify(token, &[8; 32], TURN, 100),
		Err(Failure::InvalidSignature)
	);
	for forged in [
		swapped,
		format!("{signed}.{egress}"),
		token.replacen("acp", "run", 1),
		signed.to_owned(),
		format!("{token}.{tag}"),
		format!("{token}{}", "A".repeat(jws::MAX_TOKEN_LEN)),
		String::new(),
	] {
		assert_eq!(
			verify(&forged, KEY, TURN, 100),
			Err(Failure::InvalidSignature),
			"{forged}"
		);
	}
}

#[rstest]
#[case::no_tenant("tenant_id", json!(Uuid::nil()), Failure::Tenant)]
#[case::no_workspace("workspace_id", json!(Uuid::nil()), Failure::Workspace)]
#[case::no_task("task_id", json!(Uuid::nil()), Failure::ClaimViolation)]
#[case::no_run("run_id", json!(Uuid::nil()), Failure::ClaimViolation)]
#[case::no_operation("operation_id", json!(Uuid::nil()), Failure::ClaimViolation)]
#[case::nobody_took_the_run_up("execution_generation", json!(0), Failure::ClaimViolation)]
#[case::outlives_the_longest_turn("exp", json!(100 + 4_141), Failure::ClaimViolation)]
#[case::unknown_member("role", json!("owner"), Failure::InvalidSignature)]
#[case::negative_generation("execution_generation", json!(-1), Failure::InvalidSignature)]
fn neither_side_accepts_claims_that_bind_nothing(
	#[case] member: &str,
	#[case] value: serde_json::Value,
	#[case] expected: Failure,
) {
	let mut payload = json!(claims());
	payload[member] = value;

	assert_eq!(verify(&signed(&payload), KEY, TURN, 100), Err(expected));
	if let Ok(claims) = serde_json::from_value(payload) {
		assert_eq!(mint(&claims, KEY).unwrap_err(), expected);
	}
}
