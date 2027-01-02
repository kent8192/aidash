use super::*;
use rstest::rstest;

const SECRET: &str = "fixture-cache-salt-settings-secret";

fn key(version: u32, secret: &str) -> CacheSaltKey {
	CacheSaltKey {
		version,
		secret: secret.into(),
	}
}

#[rstest]
fn a_deployment_without_keys_derives_one_from_its_secret_key() {
	let settings = CacheSaltSettings::default();
	let scope = CacheScope {
		workspace_id: uuid::Uuid::from_u128(1).into(),
		key_version: 1,
	};
	let line = |secret: &str| {
		settings
			.keys(secret)
			.unwrap()
			.unwrap()
			.line(&scope)
			.unwrap()
	};
	assert_eq!(line(SECRET), line(SECRET), "replicas agree");
	assert_ne!(line(SECRET), line("another-secret"));
	assert!(!line(SECRET).contains(SECRET));
	assert!(settings.keys(" ").unwrap().is_none());
}

#[rstest]
fn configured_keys_win_over_the_derived_one() {
	let settings: CacheSaltSettings = serde_json::from_value(serde_json::json!({
		"keys": [{"version": 6, "secret": SECRET}, {"version": 7, "secret": "fixture-rotated"}],
		"current": 7,
	}))
	.unwrap();
	let keys = settings.keys("deployment-secret").unwrap().unwrap();
	assert_eq!(keys.current(), 7);
	assert_eq!(keys.versions(), BTreeSet::from([6, 7]));
	let shown = format!("{settings:?} {keys:?}");
	assert!(!shown.contains(SECRET) && !shown.contains("fixture-rotated"));
}

#[rstest]
#[case::keys_without_current(vec![key(1, SECRET)], None)]
#[case::current_without_its_key(vec![key(1, SECRET)], Some(2))]
#[case::current_without_any_key(vec![], Some(1))]
#[case::empty_secret(vec![key(1, "")], Some(1))]
#[case::a_version_twice(vec![key(1, SECRET), key(1, "other")], Some(1))]
fn wrong_settings_are_refused(#[case] keys: Vec<CacheSaltKey>, #[case] current: Option<u32>) {
	let settings = CacheSaltSettings { keys, current };
	let error = settings.keys("deployment-secret").unwrap_err();
	assert!(!error.to_string().contains(SECRET));
}
