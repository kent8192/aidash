-- Rollback-only preconditions, checked by constraints (which see every row
-- regardless of row policies) before the columns and the marker table drop:
-- an older binary reads no generation keys and knows no deleting markers, so
-- staging reservations, stored blobs and pending deletions must drain first. Reinhardt has no typed reverse precondition or row policy.
ALTER TABLE public.core_blob_uploads ADD CONSTRAINT blob_staging_requires_drain
	CHECK (purpose IN ('object', 'tus') AND owner_id IS NULL AND storage_generation IS NULL);
ALTER TABLE public.core_blobs ADD CONSTRAINT blob_generations_require_drain
	CHECK (false);
-- It names no column, so no column drop takes it along: once it has proven the
-- table empty it goes, or the older binary could store no blob. The table stays
-- locked until the rollback commits.
ALTER TABLE public.core_blobs DROP CONSTRAINT blob_generations_require_drain;
ALTER TABLE public.core_blob_deletions ADD CONSTRAINT blob_deletions_require_drain
	CHECK (false);
DROP POLICY tenant_isolation ON public.core_blob_deletions;
ALTER TABLE public.core_blob_deletions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.core_blob_deletions DISABLE ROW LEVEL SECURITY;
