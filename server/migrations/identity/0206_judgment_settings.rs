// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0206_judgment_settings", "identity")
        .add_dependency("identity", "0205_declared_model_state")
        .atomic(true)
        .add_operation(Operation::AddColumn {
            table: "tenants".into(),
            column: ColumnDefinition::new("judgment_settings", FieldType::Jsonb),
            mysql_options: None,
        })
        // Reinhardt cannot express a PostgreSQL conditional trigger.
        .add_operation(Operation::RunSQL {
            sql: "CREATE TRIGGER cell_notice_judgment_settings AFTER UPDATE OF judgment_settings ON public.tenants FOR EACH ROW WHEN (OLD.judgment_settings IS DISTINCT FROM NEW.judgment_settings) EXECUTE FUNCTION public.aidash_tenant_settings_cell_notice()".into(),
            reverse_sql: Some("DROP TRIGGER cell_notice_judgment_settings ON public.tenants".into()),
        })
}
