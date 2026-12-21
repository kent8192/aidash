//! Pure planning helpers for Tenant tacit-knowledge Dreaming and automatic
//! Skill/Playbook candidate drafting (ADR 0205 and ADR 0242).
use aidash_domain::{
	Result,
	memory::{
		documents::KnowledgeMaturity,
		tacit::{
			CandidateKind, TacitAssessment, candidate_closure_digest, candidate_content_digest,
			draft_candidate_entry,
		},
	},
	registry::Entry,
};
use serde::{Deserialize, Serialize};

/// Summary returned by a single-Cell Tenant Dreaming pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantDreamingOutcome {
	pub skipped_disabled: bool,
	pub distilled_topics: usize,
	pub drafted_candidates: usize,
	pub reused_candidates: usize,
}

/// Decision made for candidate drafting on one synthesized Tenant topic.
#[derive(Debug, Clone, PartialEq)]
pub enum CandidateDraftDecision {
	Skip,
	Reuse {
		kind: CandidateKind,
		version: String,
	},
	Draft {
		kind: CandidateKind,
		version: String,
		entry: Box<Entry>,
		closure_digest: String,
		content_digest: String,
	},
}

/// Allocate the next unused `0.1.<patch>` version across all immutable
/// Registry versions already minted for a candidate key.
pub fn next_candidate_version(existing_versions: &[String]) -> String {
	let next_patch = existing_versions
		.iter()
		.filter_map(|v| semver::Version::parse(v).ok())
		.filter(|v| v.major == 0 && v.minor == 1)
		.map(|v| v.patch)
		.max()
		.map_or(0, |patch| patch.saturating_add(1));
	format!("0.1.{next_patch}")
}

/// Decide whether to skip, reuse an active identical candidate, or mint a new
/// unapproved Registry candidate version + Catalog Approval Request digest.
pub fn plan_candidate_draft(
	topic_path: &str,
	title: &str,
	body: &str,
	assessment: &TacitAssessment,
	existing_versions: &[String],
	active_candidate: Option<(&str, &str)>,
) -> Result<CandidateDraftDecision> {
	let Some(kind) = assessment.candidate_kind else {
		return Ok(CandidateDraftDecision::Skip);
	};
	if assessment.maturity != KnowledgeMaturity::Candidate
		|| assessment.contradicted
		|| assessment.verification.is_host_only()
	{
		return Ok(CandidateDraftDecision::Skip);
	}
	let version = next_candidate_version(existing_versions);
	let candidate = draft_candidate_entry(
		kind,
		topic_path,
		&version,
		title,
		body,
		&assessment.contributing_nodes,
	)?;
	let content_digest = candidate_content_digest(&candidate);
	if let Some((active_version, active_digest)) = active_candidate
		&& active_digest == content_digest
	{
		return Ok(CandidateDraftDecision::Reuse {
			kind,
			version: active_version.to_owned(),
		});
	}
	let closure_digest = candidate_closure_digest(&candidate)?;
	Ok(CandidateDraftDecision::Draft {
		kind,
		version,
		entry: Box::new(candidate),
		closure_digest,
		content_digest,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::memory::{Verification, tacit::evaluate_tenant_maturity};
	use std::collections::BTreeSet;

	#[test]
	fn plans_idempotent_reuse_and_bumps_version_after_change_or_revocation() {
		let nodes = BTreeSet::from(["node-a".to_owned(), "node-b".to_owned()]);
		let assessment = evaluate_tenant_maturity(2, &nodes, false, true, false);
		let first = plan_candidate_draft(
			"topics/release.md",
			"Release flow",
			"Procedure: 1. Run tests. 2. Tag.",
			&assessment,
			&[],
			None,
		)
		.unwrap();
		let (version, digest) = match first {
			CandidateDraftDecision::Draft {
				kind,
				version,
				content_digest,
				entry,
				..
			} => {
				assert_eq!(kind, CandidateKind::Skill);
				assert_eq!(version, "0.1.0");
				assert_eq!(entry.kind, "skill");
				(version, content_digest)
			}
			other => panic!("expected draft, got {other:?}"),
		};

		let reused = plan_candidate_draft(
			"topics/release.md",
			"Release flow",
			"Procedure: 1. Run tests. 2. Tag.",
			&assessment,
			std::slice::from_ref(&version),
			Some((&version, &digest)),
		)
		.unwrap();
		assert_eq!(
			reused,
			CandidateDraftDecision::Reuse {
				kind: CandidateKind::Skill,
				version: "0.1.0".into(),
			}
		);

		let bumped = plan_candidate_draft(
			"topics/release.md",
			"Release flow",
			"Procedure: 1. Run tests. 2. Verify. 3. Tag.",
			&assessment,
			std::slice::from_ref(&version),
			Some((&version, &digest)),
		)
		.unwrap();
		assert!(matches!(
			bumped,
			CandidateDraftDecision::Draft { ref version, .. } if version == "0.1.1"
		));

		let mut host_verified = assessment;
		host_verified.verification = Verification::Verified;
		assert_eq!(
			plan_candidate_draft(
				"topics/release.md",
				"Release flow",
				"Procedure: 1. Run tests.",
				&host_verified,
				&[],
				None,
			)
			.unwrap(),
			CandidateDraftDecision::Skip
		);
	}
}
