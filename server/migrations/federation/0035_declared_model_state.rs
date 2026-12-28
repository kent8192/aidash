// reinhardt-migration-source: 1
// Model state only: the typed phase of `atomic_history`.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0035_declared_model_state", "federation")
		.add_operation(Operation::AddConstraintDefinition {
			table: "atomic_history".to_string(),
			constraint: Constraint::EnumDomain {
				name: "atomic_history_phase_model_enum_check".to_string(),
				column: "phase".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("ABORT".to_string()),
						ModelEnumValue::String("ABORTED".to_string()),
						ModelEnumValue::String("APPLIED".to_string()),
						ModelEnumValue::String("COMMIT".to_string()),
						ModelEnumValue::String("COMMITTED".to_string()),
						ModelEnumValue::String("COMPLETE".to_string()),
						ModelEnumValue::String("PENDING".to_string()),
						ModelEnumValue::String("PREPARED".to_string()),
						ModelEnumValue::String("RESERVED".to_string()),
						ModelEnumValue::String("VISIBLE".to_string()),
					],
				},
			},
		})
		.add_dependency("federation", "0034_completion_settlement_v2")
		.atomic(true)
		.state_only(true)
}
