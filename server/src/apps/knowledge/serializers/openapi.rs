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
	use super::super::services::native_memory::{
		CreateParticipant, Participant, UpgradeParticipant,
	};
	contracts.path(document, views::memory::promotion_preview, &["Uuid"])?;
	contracts.request::<_, PromotionPreviewRequest>(document, views::memory::promotion_preview)?;
	contracts.json_ok::<_, PromotionPreview>(document, views::memory::promotion_preview)?;
	contracts.path(document, views::memory::promotion_create, &["Uuid"])?;
	contracts.request::<_, PromoteRequest>(document, views::memory::promotion_create)?;
	contracts.json_ok::<_, PromotionResult>(document, views::memory::promotion_create)?;
	contracts.query::<_, ListGrantsQuery>(document, views::memory::grants_list)?;
	contracts.json_ok::<_, GrantListResponse>(document, views::memory::grants_list)?;
	contracts.path(document, views::memory::grant_unshare, &["Uuid"])?;
	contracts.json_ok::<_, UnshareResult>(document, views::memory::grant_unshare)?;
	contracts.query::<_, ListSupersessionsQuery>(
		document,
		views::memory::reconciliation_supersessions_list,
	)?;
	contracts.json_ok::<_, SupersessionListResponse>(
		document,
		views::memory::reconciliation_supersessions_list,
	)?;
	contracts.path(
		document,
		views::memory::reconciliation_supersession_undo,
		&["Uuid"],
	)?;
	contracts.json_ok::<_, UndoSupersessionResponse>(
		document,
		views::memory::reconciliation_supersession_undo,
	)?;
	contracts.path(document, views::memory::reconciliation_pin_clear, &["Uuid"])?;
	contracts.json_ok::<_, ClearPinResponse>(document, views::memory::reconciliation_pin_clear)?;
	contracts.query::<_, ListCounterEvidenceQuery>(
		document,
		views::memory::reconciliation_counter_evidence_list,
	)?;
	contracts.json_ok::<_, CounterEvidenceListResponse>(
		document,
		views::memory::reconciliation_counter_evidence_list,
	)?;
	contracts.path(
		document,
		views::memory::reconciliation_counter_evidence_acknowledge,
		&["Uuid"],
	)?;
	contracts.json_ok::<_, AcknowledgeCounterEvidenceResponse>(
		document,
		views::memory::reconciliation_counter_evidence_acknowledge,
	)?;
	contracts.path(document, views::memory::learning, &["Uuid"])?;
	contracts.json_ok::<_, EnrollmentView>(document, views::memory::learning)?;
	contracts.path(document, views::memory::update_learning, &["Uuid"])?;
	contracts.request::<_, EnrollmentUpdate>(document, views::memory::update_learning)?;
	contracts.json_ok::<_, EnrollmentView>(document, views::memory::update_learning)?;

	contracts.json_ok::<_, super::super::services::native_memory::ParticipantPage>(
		document,
		views::memory::participants,
	)?;
	contracts
		.query::<_, views::memory::ParticipantCursor>(document, views::memory::participants)?;
	contracts.path(document, views::memory::participants, &["Uuid"])?;
	contracts.json_ok::<_, Option<super::super::services::native_memory::AssignedParticipant>>(
		document,
		views::memory::assign,
	)?;
	contracts.request::<_, super::super::services::native_memory::AssignmentChange>(
		document,
		views::memory::assign,
	)?;
	contracts.path(document, views::memory::assign, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, super::super::services::native_memory::TaskAssignment>(
		document,
		views::memory::assignment,
	)?;
	contracts.path(document, views::memory::assignment, &["Uuid", "Uuid"])?;

	contracts.json_ok::<_, Participant>(document, views::memory::upgrade)?;
	contracts.request::<_, UpgradeParticipant>(document, views::memory::upgrade)?;
	contracts.path(document, views::memory::upgrade, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, Participant>(document, views::memory::participant)?;
	contracts.request::<_, CreateParticipant>(document, views::memory::participant)?;
	contracts.path(document, views::memory::participant, &["Uuid"])?;
	contracts.json_ok::<_, SemanticIndex>(document, views::entries::configure)?;
	contracts.request::<_, SemanticConfigureIndex>(document, views::entries::configure)?;
	contracts.path(document, views::entries::configure, &["Uuid"])?;
	contracts.json_ok::<_, SemanticIndex>(document, views::entries::index)?;
	contracts.path(document, views::entries::index, &["Uuid"])?;
	contracts.json_ok::<_, SemanticEntry>(document, views::entries::put)?;
	contracts.request::<_, SemanticPutEntry>(document, views::entries::put)?;
	contracts.path(document, views::entries::put, &["Uuid"])?;
	contracts.json_ok::<_, crate::apps::knowledge::serializers::contracts::EntryList>(
		document,
		views::entries::entries,
	)?;
	contracts.path(document, views::entries::entries, &["Uuid"])?;
	contracts.json_ok::<_, SemanticEntry>(document, views::entries::delete)?;
	contracts.request::<_, SemanticRevision>(document, views::entries::delete)?;
	contracts.path(document, views::entries::delete, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, SemanticEntry>(document, views::entries::reindex)?;
	contracts.request::<_, SemanticRevision>(document, views::entries::reindex)?;
	contracts.path(document, views::entries::reindex, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, SemanticSearchResult>(document, views::entries::search)?;
	contracts.request::<_, SemanticSearch>(document, views::entries::search)?;
	contracts.path(document, views::entries::search, &["Uuid"])?;
	contracts.json_ok::<_, Vec<SemanticHistory>>(document, views::entries::history)?;
	contracts.path(document, views::entries::history, &["Uuid"])?;
	contracts.json_ok::<_, SemanticCleanupStatus>(document, views::entries::cleanup)?;
	contracts.path(document, views::entries::cleanup, &["Uuid"])?;
	contracts.json_ok::<_, Option<crate::semantic::remote::status::Provenance>>(
		document,
		views::provenance::run_receipt,
	)?;
	contracts.path(document, views::provenance::run_receipt, &["Uuid"])?;
	Ok(())
}
