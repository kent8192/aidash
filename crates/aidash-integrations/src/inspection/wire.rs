//! Conversions between the frozen `aidash-inspection/1` HTTP wire contract in
//! [`aidash_runner_protocol::inspection`] and `aidash-application` / `aidash-domain`
//! inspection models (ADR 0295).

pub use aidash_runner_protocol::inspection::{
	FeedInfo as FeedWire, FileInspectRequest, FileInspectResponse as FileInspectionResponse,
	FileScanResultWire as ScanWire, FileScanVerdictWire as VerdictWire,
	INSPECTION_PROTOCOL as PROTOCOL_VERSION, InspectPlatform as PlatformTargetWire,
	InspectPollResponse as InspectionPollResponse, InspectRequest as StartInspectionRequest,
	InspectResult as InspectionResultWire, InspectedAdvisory as MatchWire,
	InspectedComponent as ComponentWire, InspectorProviderInfo as ProviderWire,
	InspectorSlots as SlotsWire, InspectorStatus as StatusResponse,
	PlatformInspectResult as PlatformResultWire, RematchResponse, UNKNOWN_LICENSE,
};

use aidash_application::ports::inspection::{
	FeedInfo, FileInspectionResult, ImageInspectionResult, InspectorStatus,
	PlatformInspectionResult, PlatformTarget, ProviderInfo, RematchResult, SlotUsage,
};
use aidash_domain::dependency_policy::{AdvisoryMatch, Component, FileScan, FileVerdict, Severity};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

fn parse_feed_time(raw: Option<&str>) -> DateTime<Utc> {
	raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
		.map(|dt| dt.with_timezone(&Utc))
		.unwrap_or(DateTime::UNIX_EPOCH)
}

pub fn feed_to_domain(wire: FeedWire) -> FeedInfo {
	let built_at = parse_feed_time(wire.built_at.as_deref());
	let checked_at = parse_feed_time(wire.checked_at.as_deref());
	FeedInfo {
		version: wire.version,
		built_at,
		checked_at,
	}
}

pub fn status_to_domain(wire: StatusResponse) -> InspectorStatus {
	InspectorStatus {
		protocol: wire.protocol,
		provider: ProviderInfo {
			name: wire.provider.name,
			version: wire.provider.version,
		},
		advisories: feed_to_domain(wire.advisories),
		rules: feed_to_domain(wire.rules),
		slots: SlotUsage {
			total: wire.slots.total,
			busy: wire.slots.busy,
		},
	}
}

pub fn platform_to_wire(target: PlatformTarget) -> PlatformTargetWire {
	PlatformTargetWire {
		os: target.os,
		arch: target.arch,
		manifest_digest: target.manifest_digest,
		layer_digests: target.layer_digests,
	}
}

pub fn parse_severity(raw: &str) -> Severity {
	match raw.trim().to_ascii_lowercase().as_str() {
		"critical" => Severity::Critical,
		"high" => Severity::High,
		"medium" => Severity::Medium,
		"low" => Severity::Low,
		"negligible" => Severity::Negligible,
		_ => Severity::Unknown,
	}
}

pub fn component_to_domain(wire: ComponentWire) -> Component {
	let mut licenses: BTreeSet<String> = wire
		.licenses
		.into_iter()
		.map(|l| l.trim().to_owned())
		.filter(|l| !l.is_empty())
		.collect();
	if licenses.is_empty() {
		licenses.insert(UNKNOWN_LICENSE.to_owned());
	}
	Component {
		ecosystem: wire.ecosystem,
		name: wire.name,
		version: wire.version,
		purl: wire.purl,
		source: wire.source,
		licenses,
	}
}

pub fn match_to_domain(wire: MatchWire) -> AdvisoryMatch {
	AdvisoryMatch {
		id: wire.id,
		severity: parse_severity(&wire.severity),
		component_purl: wire.component_purl,
		component_name: wire.component_name,
		component_version: wire.component_version,
		fixed_in: wire.fixed_in,
	}
}

pub fn scan_to_domain(wire: ScanWire, rules: &FeedInfo) -> FileScan {
	let verdict = match wire.verdict {
		VerdictWire::Clean => FileVerdict::Clean,
		VerdictWire::Malware { signatures } => FileVerdict::Malware { signatures },
		VerdictWire::Incomplete { reason } => FileVerdict::Incomplete { reason },
		VerdictWire::NotScanned => FileVerdict::NotScanned,
	};
	let scanned = !matches!(verdict, FileVerdict::NotScanned);
	FileScan {
		verdict,
		rules_version: scanned.then(|| rules.version.clone()),
		scanned_at: scanned.then(Utc::now),
		files: wire.files,
		bytes: wire.bytes,
	}
}

pub fn rematch_to_domain(wire: RematchResponse) -> RematchResult {
	RematchResult {
		matches: wire.matches.into_iter().map(match_to_domain).collect(),
		advisories: feed_to_domain(wire.advisories),
	}
}

pub fn file_inspection_to_domain(wire: FileInspectionResponse) -> FileInspectionResult {
	let advisories = feed_to_domain(wire.advisories);
	let rules = feed_to_domain(wire.rules);
	let scan = scan_to_domain(wire.scan, &rules);
	FileInspectionResult {
		components: wire
			.components
			.into_iter()
			.map(component_to_domain)
			.collect(),
		matches: wire.matches.into_iter().map(match_to_domain).collect(),
		scan,
		advisories,
		rules,
	}
}

pub fn image_result_to_domain(
	wire: InspectionResultWire,
	mut sboms: BTreeMap<(String, String), Vec<u8>>,
) -> ImageInspectionResult {
	let advisories = feed_to_domain(wire.advisories);
	let rules = feed_to_domain(wire.rules);
	let platforms = wire
		.platforms
		.into_iter()
		.map(|p| {
			let sbom_json = sboms.remove(&(p.os.clone(), p.arch.clone()));
			let scan = scan_to_domain(p.scan, &rules);
			PlatformInspectionResult {
				os: p.os,
				arch: p.arch,
				sbom_sha256: p.sbom_sha256.unwrap_or_default(),
				sbom_bytes: p.sbom_bytes.unwrap_or(0),
				sbom_json,
				components: p.components.into_iter().map(component_to_domain).collect(),
				matches: p.matches.into_iter().map(match_to_domain).collect(),
				scan,
			}
		})
		.collect();
	ImageInspectionResult {
		platforms,
		advisories,
		rules,
	}
}
