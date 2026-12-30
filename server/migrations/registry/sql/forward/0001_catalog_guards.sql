-- Callers pin a version, so what a version says never changes (ADR 0289).
CREATE TRIGGER tenant_skills_versions_are_immutable BEFORE UPDATE ON public.tenant_skills
    FOR EACH ROW WHEN ((to_jsonb(NEW) - 'enabled') IS DISTINCT FROM (to_jsonb(OLD) - 'enabled'))
    EXECUTE FUNCTION public.aidash_refuse_change('a Skill version never changes; a change is a new version');

CREATE TRIGGER tenant_script_tools_versions_are_immutable BEFORE UPDATE ON public.tenant_script_tools
    FOR EACH ROW WHEN ((to_jsonb(NEW) - 'enabled') IS DISTINCT FROM (to_jsonb(OLD) - 'enabled'))
    EXECUTE FUNCTION public.aidash_refuse_change('a script version never changes; a change is a new version');
