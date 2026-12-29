-- Advance consent acts without a person present, so its bounds never move.
CREATE TRIGGER duty_advance_consents_keep_their_bounds BEFORE UPDATE ON public.duty_advance_consents
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - 'revoked_at') IS DISTINCT FROM (to_jsonb(OLD) - 'revoked_at')
        OR (OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS DISTINCT FROM OLD.revoked_at)
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'advance consent keeps its bounds and stays revoked; other bounds need another consent');
