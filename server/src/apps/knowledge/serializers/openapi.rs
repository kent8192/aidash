//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::knowledge::serializers::contracts::CleanupStatus as SemanticCleanupStatus;
use crate::apps::knowledge::serializers::contracts::ConfigureThreadIndex as SemanticConfigureIndex;
use crate::apps::knowledge::serializers::contracts::Entry as SemanticEntry;
use crate::apps::knowledge::serializers::contracts::History as SemanticHistory;
use crate::apps::knowledge::serializers::contracts::Index as SemanticIndex;
use crate::apps::knowledge::serializers::contracts::PutEntry as SemanticPutEntry;
use crate::apps::knowledge::serializers::contracts::Revision as SemanticRevision;
use crate::apps::knowledge::serializers::contracts::Search as SemanticSearch;
use crate::apps::knowledge::serializers::contracts::SearchResult as SemanticSearchResult;
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	use super::super::services::memory_learning::{EnrollmentUpdate, EnrollmentView};
	use super::super::services::memory_promotion::{
		GrantListResponse, ListGrantsQuery, PromoteRequest, PromotionPreview,
		PromotionPreviewRequest, PromotionResult, UnshareResult,
	};
	use super::super::services::memory_reconciliation::{
		AcknowledgeCounterEvidenceResponse, ClearPinResponse, CounterEvidenceListResponse,
		ListCounterEvidenceQuery, ListSupersessionsQuery, SupersessionListResponse,
		UndoSupersessionResponse,
	};
	use super::super::services::native_memory::{CreateParticipant, Participant, ReadBank};
	use super::super::services::native_memory::{Operation, Outcome, UpgradeParticipant};
	use aidash_domain::memory::Mutation;
	contracts.query::<_, ListSupersessionsQuery>(
		document,
		views::memory::reconciliation_supersessions_list,
	)?;
	contracts.response::<_, SupersessionListResponse>(
		document,
		views::memory::reconciliation_supersessions_list,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::memory::reconciliation_supersession_undo,
		&["Uuid"],
	)?;
	contracts.response::<_, UndoSupersessionResponse>(
		document,
		views::memory::reconciliation_supersession_undo,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::reconciliation_pin_clear, &["Uuid"])?;
	contracts.response::<_, ClearPinResponse>(
		document,
		views::memory::reconciliation_pin_clear,
		200,
		"application/json",
	)?;
	contracts.query::<_, ListCounterEvidenceQuery>(
		document,
		views::memory::reconciliation_counter_evidence_list,
	)?;
	contracts.response::<_, CounterEvidenceListResponse>(
		document,
		views::memory::reconciliation_counter_evidence_list,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::memory::reconciliation_counter_evidence_acknowledge,
		&["Uuid"],
	)?;
	contracts.response::<_, AcknowledgeCounterEvidenceResponse>(
		document,
		views::memory::reconciliation_counter_evidence_acknowledge,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::promotion_preview, &["Uuid"])?;
	contracts.request::<_, PromotionPreviewRequest>(document, views::memory::promotion_preview)?;
	contracts.response::<_, PromotionPreview>(
		document,
		views::memory::promotion_preview,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::promotion_create, &["Uuid"])?;
	contracts.request::<_, PromoteRequest>(document, views::memory::promotion_create)?;
	contracts.response::<_, PromotionResult>(
		document,
		views::memory::promotion_create,
		200,
		"application/json",
	)?;
	contracts.query::<_, ListGrantsQuery>(document, views::memory::grants_list)?;
	contracts.response::<_, GrantListResponse>(
		document,
		views::memory::grants_list,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::grant_unshare, &["Uuid"])?;
	contracts.response::<_, UnshareResult>(
		document,
		views::memory::grant_unshare,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::learning, &["Uuid"])?;
	contracts.response::<_, EnrollmentView>(
		document,
		views::memory::learning,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::update_learning, &["Uuid"])?;
	contracts.request::<_, EnrollmentUpdate>(document, views::memory::update_learning)?;
	contracts.response::<_, EnrollmentView>(
		document,
		views::memory::update_learning,
		200,
		"application/json",
	)?;

	contracts.response::<_, super::super::services::native_memory::ParticipantPage>(
		document,
		views::memory::participants,
		200,
		"application/json",
	)?;
	contracts
		.query::<_, views::memory::ParticipantCursor>(document, views::memory::participants)?;
	contracts.path(document, views::memory::participants, &["Uuid"])?;
	contracts.response::<_, Option<super::super::services::native_memory::AssignedParticipant>>(
		document,
		views::memory::assign,
		200,
		"application/json",
	)?;
	contracts.request::<_, super::super::services::native_memory::AssignmentChange>(
		document,
		views::memory::assign,
	)?;
	contracts.path(document, views::memory::assign, &["Uuid", "Uuid"])?;
	contracts.response::<_, super::super::services::native_memory::TaskAssignment>(
		document,
		views::memory::assignment,
		200,
		"application/json",
	)?;
	contracts.path(document, views::memory::assignment, &["Uuid", "Uuid"])?;

	contracts.response::<_, Outcome>(document, views::memory::operate, 200, "application/json")?;
	contracts.request::<_, Operation>(document, views::memory::operate)?;
	contracts.path(document, views::memory::operate, &["Uuid"])?;
	contracts.response::<_, Participant>(
		document,
		views::memory::upgrade,
		200,
		"application/json",
	)?;
	contracts.request::<_, UpgradeParticipant>(document, views::memory::upgrade)?;
	contracts.path(document, views::memory::upgrade, &["Uuid", "Uuid"])?;
	contracts.response::<_, super::super::services::native_memory::UnitList>(
		document,
		views::memory::units,
		200,
		"application/json",
	)?;
	contracts.request::<_, ReadBank>(document, views::memory::units)?;
	contracts.path(document, views::memory::units, &["Uuid"])?;
	contracts.response::<_, Vec<aidash_domain::memory::Mutated>>(
		document,
		views::memory::mutate,
		200,
		"application/json",
	)?;
	contracts.request::<_, Mutation>(document, views::memory::mutate)?;
	contracts.path(document, views::memory::mutate, &["Uuid"])?;
	contracts.response::<_, aidash_domain::memory::impact::Impact>(
		document,
		views::memory::impact,
		200,
		"application/json",
	)?;
	contracts.request::<_, aidash_domain::memory::impact::ImpactQuery>(
		document,
		views::memory::impact,
	)?;
	contracts.path(document, views::memory::impact, &["Uuid"])?;
	contracts.response::<_, Participant>(
		document,
		views::memory::participant,
		200,
		"application/json",
	)?;
	contracts.request::<_, CreateParticipant>(document, views::memory::participant)?;
	contracts.path(document, views::memory::participant, &["Uuid"])?;
	contracts.response::<_, SemanticIndex>(
		document,
		views::entries::configure,
		200,
		"application/json",
	)?;
	contracts.request::<_, SemanticConfigureIndex>(document, views::entries::configure)?;
	contracts.path(document, views::entries::configure, &["Uuid"])?;
	contracts.response::<_, SemanticIndex>(
		document,
		views::entries::index,
		200,
		"application/json",
	)?;
	contracts.path(document, views::entries::index, &["Uuid"])?;
	contracts.response::<_, SemanticEntry>(
		document,
		views::entries::put,
		200,
		"application/json",
	)?;
	contracts.request::<_, SemanticPutEntry>(document, views::entries::put)?;
	contracts.path(document, views::entries::put, &["Uuid"])?;
	contracts.response::<_, crate::apps::knowledge::serializers::contracts::EntryList>(
		document,
		views::entries::entries,
		200,
		"application/json",
	)?;
	contracts.path(document, views::entries::entries, &["Uuid"])?;
	contracts.response::<_, SemanticEntry>(
		document,
		views::entries::delete,
		200,
		"application/json",
	)?;
	contracts.request::<_, SemanticRevision>(document, views::entries::delete)?;
	contracts.path(document, views::entries::delete, &["Uuid", "Uuid"])?;
	contracts.response::<_, SemanticEntry>(
		document,
		views::entries::reindex,
		200,
		"application/json",
	)?;
	contracts.request::<_, SemanticRevision>(document, views::entries::reindex)?;
	contracts.path(document, views::entries::reindex, &["Uuid", "Uuid"])?;
	contracts.response::<_, SemanticSearchResult>(
		document,
		views::entries::search,
		200,
		"application/json",
	)?;
	contracts.request::<_, SemanticSearch>(document, views::entries::search)?;
	contracts.path(document, views::entries::search, &["Uuid"])?;
	contracts.response::<_, Vec<SemanticHistory>>(
		document,
		views::entries::history,
		200,
		"application/json",
	)?;
	contracts.path(document, views::entries::history, &["Uuid"])?;
	contracts.response::<_, SemanticCleanupStatus>(
		document,
		views::entries::cleanup,
		200,
		"application/json",
	)?;
	contracts.path(document, views::entries::cleanup, &["Uuid"])?;
	contracts.response::<_, Option<crate::semantic::remote::status::Provenance>>(
		document,
		views::provenance::run_receipt,
		200,
		"application/json",
	)?;
	contracts.path(document, views::provenance::run_receipt, &["Uuid"])?;
	Ok(())
}
