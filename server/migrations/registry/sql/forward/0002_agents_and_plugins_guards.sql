-- Saving a Task-local Agent for reuse clears `task_id` and names the person.
CREATE TRIGGER workspace_agents_versions_are_immutable BEFORE UPDATE ON public.workspace_agents
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['task_id', 'saved_by']) IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['task_id', 'saved_by'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an Agent version never changes; a change is a new version');

CREATE TRIGGER plugins_packages_are_immutable BEFORE UPDATE ON public.plugins
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['validation_report', 'validated_at', 'enabled', 'keeps_data', 'saved_by', 'updated_at'])
        IS DISTINCT FROM
        (to_jsonb(OLD) - ARRAY['validation_report', 'validated_at', 'enabled', 'keeps_data', 'saved_by', 'updated_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a pinned Plugin package never changes; a change is a new package');
