-- The preview gateway checks a Run's visibility, which reads its admitted
-- Bindings through the shared cache (ADR 0116) and needs the placement key.
GRANT EXECUTE ON FUNCTION public.aidash_cache_placement(text, text) TO aidash_preview;
