-- Callers pin a version, so what a version says never changes (ADR 0286).
CREATE TRIGGER workspace_skills_versions_are_immutable BEFORE UPDATE ON public.workspace_skills
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['enabled', 'updated_at']) IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['enabled', 'updated_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a Skill version never changes; a change is a new version');

CREATE TRIGGER script_tools_versions_are_immutable BEFORE UPDATE ON public.script_tools
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['tests', 'enabled', 'saved_by', 'updated_at'])
        IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['tests', 'enabled', 'saved_by', 'updated_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a script version never changes; a change is a new version');
