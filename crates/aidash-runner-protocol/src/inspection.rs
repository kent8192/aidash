//! Shared image and package inspection wire contracts (`aidash-inspection/1`, ADR 0295).
use serde::{Deserialize, Serialize};

pub const INSPECTION_PROTOCOL: &str = "aidash-inspection/1";
pub const UNKNOWN_LICENSE: &str = "NOASSERTION";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedInfo {
	pub version: String,
	#[serde(default)]
	pub built_at: Option<String>,
	#[serde(default)]
	pub checked_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectorProviderInfo {
	pub name: String,
	pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectorSlots {
	pub total: u32,
	pub busy: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectorStatus {
	pub protocol: String,
	pub provider: InspectorProviderInfo,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
	pub slots: InspectorSlots,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectPlatform {
	pub os: String,
	pub arch: String,
	pub manifest_digest: String,
	pub layer_digests: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectRequest {
	pub image_digest: String,
	pub platforms: Vec<InspectPlatform>,
	pub files: bool,
	pub inventory: bool,
	#[serde(default)]
	pub priority: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectedComponent {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	#[serde(default)]
	pub purl: Option<String>,
	#[serde(default)]
	pub source: Option<String>,
	pub licenses: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectedAdvisory {
	pub id: String,
	pub severity: String,
	#[serde(default)]
	pub component_purl: Option<String>,
	pub component_name: String,
	pub component_version: String,
	#[serde(default)]
	pub fixed_in: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FileScanVerdictWire {
	Clean,
	Malware { signatures: Vec<String> },
	Incomplete { reason: String },
	NotScanned,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileScanResultWire {
	pub verdict: FileScanVerdictWire,
	pub files: u64,
	pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformInspectResult {
	pub os: String,
	pub arch: String,
	#[serde(default)]
	pub sbom_sha256: Option<String>,
	#[serde(default)]
	pub sbom_bytes: Option<u64>,
	pub components: Vec<InspectedComponent>,
	pub matches: Vec<InspectedAdvisory>,
	pub scan: FileScanResultWire,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectResult {
	pub platforms: Vec<PlatformInspectResult>,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InspectPollResponse {
	pub state: String,
	#[serde(default)]
	pub result: Option<InspectResult>,
	#[serde(default)]
	pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RematchResponse {
	pub matches: Vec<InspectedAdvisory>,
	pub advisories: FeedInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileInspectRequest {
	pub sha256: String,
	#[serde(default)]
	pub ecosystem: Option<String>,
	#[serde(default)]
	pub name: Option<String>,
	#[serde(default)]
	pub version: Option<String>,
	#[serde(default)]
	pub source: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileInspectResponse {
	pub components: Vec<InspectedComponent>,
	pub matches: Vec<InspectedAdvisory>,
	pub scan: FileScanResultWire,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn status_and_request_wire_contracts_round_trip() {
		let status = InspectorStatus {
			protocol: INSPECTION_PROTOCOL.into(),
			provider: InspectorProviderInfo {
				name: "aidash-bundled".into(),
				version: "0.1.0".into(),
			},
			advisories: FeedInfo {
				version: "grype-v6-20270101".into(),
				built_at: Some("2027-01-01T00:00:00Z".into()),
				checked_at: Some("2027-01-01T01:00:00Z".into()),
			},
			rules: FeedInfo {
				version: "clamav-27482".into(),
				built_at: Some("2027-01-01T00:30:00Z".into()),
				checked_at: Some("2027-01-01T01:00:00Z".into()),
			},
			slots: InspectorSlots { total: 3, busy: 1 },
		};
		let wire = serde_json::to_value(&status).unwrap();
		assert_eq!(wire["protocol"], "aidash-inspection/1");
		assert_eq!(
			serde_json::from_value::<InspectorStatus>(wire).unwrap(),
			status
		);

		let default_priority = json!({
			"image_digest": format!("sha256:{}", "a".repeat(64)),
			"platforms": [{
				"os": "linux",
				"arch": "amd64",
				"manifest_digest": format!("sha256:{}", "b".repeat(64)),
				"layer_digests": [format!("sha256:{}", "c".repeat(64))],
			}],
			"files": true,
			"inventory": true,
		});
		let req: InspectRequest = serde_json::from_value(default_priority).unwrap();
		assert_eq!(req.priority, 0);
		assert_eq!(
			serde_json::from_value::<InspectRequest>(serde_json::to_value(&req).unwrap()).unwrap(),
			req
		);
	}

	#[test]
	fn verdict_tags_poll_rematch_and_file_contracts_round_trip() {
		for (verdict, expected_tag) in [
			(FileScanVerdictWire::Clean, json!({"status": "clean"})),
			(
				FileScanVerdictWire::Malware {
					signatures: vec!["Eicar-Signature".into()],
				},
				json!({"status": "malware", "signatures": ["Eicar-Signature"]}),
			),
			(
				FileScanVerdictWire::Incomplete {
					reason: "limit exceeded".into(),
				},
				json!({"status": "incomplete", "reason": "limit exceeded"}),
			),
			(
				FileScanVerdictWire::NotScanned,
				json!({"status": "not_scanned"}),
			),
		] {
			let wire = serde_json::to_value(&verdict).unwrap();
			assert_eq!(wire, expected_tag);
			assert_eq!(
				serde_json::from_value::<FileScanVerdictWire>(wire).unwrap(),
				verdict
			);
		}

		let poll = InspectPollResponse {
			state: "done".into(),
			result: Some(InspectResult {
				platforms: vec![PlatformInspectResult {
					os: "linux".into(),
					arch: "amd64".into(),
					sbom_sha256: Some("d".repeat(64)),
					sbom_bytes: Some(128),
					components: vec![InspectedComponent {
						ecosystem: "deb".into(),
						name: "openssl".into(),
						version: "3.0.1".into(),
						purl: Some("pkg:deb/debian/openssl@3.0.1".into()),
						source: Some("debian".into()),
						licenses: vec![UNKNOWN_LICENSE.into()],
					}],
					matches: vec![InspectedAdvisory {
						id: "CVE-2027-0001".into(),
						severity: "High".into(),
						component_purl: Some("pkg:deb/debian/openssl@3.0.1".into()),
						component_name: "openssl".into(),
						component_version: "3.0.1".into(),
						fixed_in: Some("3.0.2".into()),
					}],
					scan: FileScanResultWire {
						verdict: FileScanVerdictWire::Clean,
						files: 42,
						bytes: 4096,
					},
				}],
				advisories: FeedInfo {
					version: "v6".into(),
					built_at: None,
					checked_at: None,
				},
				rules: FeedInfo {
					version: "27482".into(),
					built_at: None,
					checked_at: None,
				},
			}),
			error: None,
		};
		assert_eq!(
			serde_json::from_value::<InspectPollResponse>(serde_json::to_value(&poll).unwrap())
				.unwrap(),
			poll
		);

		let rematch = RematchResponse {
			matches: poll.result.as_ref().unwrap().platforms[0].matches.clone(),
			advisories: poll.result.as_ref().unwrap().advisories.clone(),
		};
		assert_eq!(
			serde_json::from_value::<RematchResponse>(serde_json::to_value(&rematch).unwrap())
				.unwrap(),
			rematch
		);

		let file_req = FileInspectRequest {
			sha256: "e".repeat(64),
			ecosystem: Some("pypi".into()),
			name: Some("requests".into()),
			version: Some("2.32.0".into()),
			source: Some("https://pypi.org".into()),
		};
		assert_eq!(
			serde_json::from_value::<FileInspectRequest>(serde_json::to_value(&file_req).unwrap())
				.unwrap(),
			file_req
		);

		let file_res = FileInspectResponse {
			components: poll.result.as_ref().unwrap().platforms[0]
				.components
				.clone(),
			matches: poll.result.as_ref().unwrap().platforms[0].matches.clone(),
			scan: poll.result.as_ref().unwrap().platforms[0].scan.clone(),
			advisories: poll.result.as_ref().unwrap().advisories.clone(),
			rules: poll.result.as_ref().unwrap().rules.clone(),
		};
		assert_eq!(
			serde_json::from_value::<FileInspectResponse>(serde_json::to_value(&file_res).unwrap())
				.unwrap(),
			file_res
		);
	}
}
