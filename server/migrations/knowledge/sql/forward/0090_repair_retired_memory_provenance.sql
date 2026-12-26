-- Idempotent follow-up to knowledge/0088_retire_legacy_hindsight (#1981, ADR 0242).
-- 1. Retroactively reclassify or withdraw legacy `memory_edit` sources (and
--    their transitive descendants and published shared documents) whose Runs
--    had direct or transitive Drive prefix read dependencies or missing Run
--    evidence.
-- 2. Backfill fail-closed `restricted_threads` on pre-retirement Personal
--    sources: explicit `null` only when provably unrestricted, sorted UUID
--    arrays only when every required Thread member decodes cleanly, and `'[]'`
--    (unrecoverable, fail-closed at read time) whenever provenance is partial,
--    malformed, or missing.
SET LOCAL aidash.scope = 'deployment';

-- Identify Runs with direct or transitive Drive prefix read dependencies, and
-- legacy `memory_edit` sources tainted by those Runs or missing Run evidence.
CREATE TEMP TABLE pg_temp.aidash_tainted_edits (
  tenant text NOT NULL,
  source_id uuid NOT NULL,
  missing_run boolean NOT NULL,
  PRIMARY KEY (tenant, source_id)
) ON COMMIT DROP;

WITH RECURSIVE
  run_edges(tenant, consumer_run_id, producer_run_id) AS (
    SELECT arr.tenant, arr.run_id, arr.resource_id
    FROM public.authorization_run_reads AS arr
    WHERE arr.resource_kind = 'run'
    UNION
    SELECT arr.tenant, arr.run_id, te.id
    FROM public.authorization_run_reads AS arr
    JOIN public.task_executions AS te
      ON te.tenant = arr.tenant AND te.task_id = arr.resource_id
    WHERE arr.resource_kind = 'task'
    UNION
    SELECT arr.tenant, arr.run_id, dv.run_id
    FROM public.authorization_run_reads AS arr
    JOIN public.drive_entries AS de
      ON de.tenant = arr.tenant AND de.id = arr.resource_id
    JOIN public.drive_versions AS dv
      ON dv.tenant = de.tenant
     AND dv.drive_id = de.drive_id
     AND dv.version = de.added_in_version
    WHERE arr.resource_kind = 'drive_file'
      AND dv.run_id IS NOT NULL
    UNION
    SELECT drr.tenant, drr.run_id, dv.run_id
    FROM public.drive_run_reads AS drr
    JOIN public.drive_entries AS de
      ON de.tenant = drr.tenant AND de.id = drr.entry_id
    JOIN public.drive_versions AS dv
      ON dv.tenant = de.tenant
     AND dv.drive_id = de.drive_id
     AND dv.version = de.added_in_version
    WHERE dv.run_id IS NOT NULL
    UNION
    SELECT arr.tenant, arr.run_id, aro.run_id
    FROM public.authorization_run_reads AS arr
    JOIN public.authorization_run_outputs AS aro
      ON aro.tenant = arr.tenant
     AND aro.thread_id = arr.thread_id
     AND aro.resource_kind = arr.resource_kind
     AND aro.resource_id = arr.resource_id
    UNION
    SELECT drr.tenant, drr.run_id, aro.run_id
    FROM public.drive_run_reads AS drr
    JOIN public.authorization_run_outputs AS aro
      ON aro.tenant = drr.tenant
     AND aro.thread_id = drr.thread_id
     AND aro.resource_kind = 'drive_file'
     AND aro.resource_id = drr.entry_id
    UNION
    SELECT
      mdr.tenant,
      mdr.run_id,
      CASE
        WHEN COALESCE(ms.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
          THEN (ms.metadata->>'run_id')::uuid
        WHEN COALESCE(ms.metadata #>> '{origin,origin_run_id}', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
          THEN (ms.metadata #>> '{origin,origin_run_id}')::uuid
      END AS producer_run_id
    FROM public.memory_document_reads AS mdr
    CROSS JOIN LATERAL jsonb_array_elements(
      CASE WHEN jsonb_typeof(mdr.provenance) = 'array' THEN mdr.provenance ELSE '[]'::jsonb END
    ) AS pref
    JOIN public.memory_sources AS ms
      ON ms.tenant = mdr.tenant
     AND ms.id = CASE
       WHEN COALESCE(pref->>'source_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
         THEN (pref->>'source_id')::uuid
     END
    WHERE (
      CASE
        WHEN COALESCE(ms.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
          THEN (ms.metadata->>'run_id')::uuid
        WHEN COALESCE(ms.metadata #>> '{origin,origin_run_id}', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
          THEN (ms.metadata #>> '{origin,origin_run_id}')::uuid
      END
    ) IS NOT NULL
  ),
  tainted_runs(tenant, run_id) AS (
    SELECT DISTINCT drd.tenant, drd.run_id
    FROM public.drive_read_dependencies AS drd
    UNION
    SELECT e.tenant, e.consumer_run_id
    FROM run_edges AS e
    JOIN tainted_runs AS tr
      ON tr.tenant = e.tenant AND tr.run_id = e.producer_run_id
  ),
  -- Each `memory_edit` source originates at exactly one `(document_id, document_revision)`.
  -- Production `memory_edit::persist` writes `source_key = '{run}:{doc}:{rev}`;
  -- non-standard keys fall back to the earliest matching document revision.
  edit_origins(tenant, source_id, document_id, document_revision) AS (
    SELECT
      s.tenant,
      s.id,
      CASE
        WHEN s.source_key ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9]{1,18}$'
          THEN split_part(s.source_key, ':', 2)::uuid
        ELSE fallback.document_id
      END AS document_id,
      CASE
        WHEN s.source_key ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9]{1,18}$'
          THEN split_part(s.source_key, ':', 3)::bigint
        ELSE fallback.document_revision
      END AS document_revision
    FROM public.memory_sources AS s
    LEFT JOIN LATERAL (
      SELECT mds.document_id, mds.document_revision
      FROM public.memory_document_sources AS mds
      WHERE mds.tenant = s.tenant
        AND mds.source_id = s.id
      ORDER BY
        (mds.document_revision = s.source_revision) DESC,
        mds.document_revision ASC,
        (
          SELECT count(*)
          FROM public.memory_document_sources AS sibling
          WHERE sibling.tenant = mds.tenant
            AND sibling.document_id = mds.document_id
            AND sibling.document_revision = mds.document_revision
        ) ASC,
        mds.document_id ASC
      LIMIT 1
    ) AS fallback
      ON (
        s.source_key ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[0-9]{1,18}$'
      ) IS NOT TRUE
    WHERE s.source_kind = 'memory_edit'
  ),
  -- Direct edit ancestry: `child` inherited `parent` at `child`'s originating
  -- revision (and strictly later revision when on the same document), or read
  -- a document carrying `parent` during `child`'s Run. Never propagate backward
  -- from a later revision into an earlier clean edit.
  edit_edges(tenant, child_source_id, parent_source_id) AS (
    SELECT DISTINCT child_origin.tenant, child_origin.source_id, mds_parent.source_id
    FROM edit_origins AS child_origin
    JOIN public.memory_document_sources AS mds_parent
      ON mds_parent.tenant = child_origin.tenant
     AND mds_parent.document_id = child_origin.document_id
     AND mds_parent.document_revision = child_origin.document_revision
     AND mds_parent.source_id <> child_origin.source_id
    JOIN edit_origins AS parent_origin
      ON parent_origin.tenant = mds_parent.tenant
     AND parent_origin.source_id = mds_parent.source_id
    WHERE child_origin.document_id IS NOT NULL
      AND child_origin.document_revision IS NOT NULL
      AND (
        parent_origin.document_id IS NULL
        OR parent_origin.document_id <> child_origin.document_id
        OR parent_origin.document_revision < child_origin.document_revision
      )
    UNION
    SELECT DISTINCT
      child_src.tenant,
      child_src.id,
      CASE
        WHEN COALESCE(pref->>'source_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
          THEN (pref->>'source_id')::uuid
      END AS parent_source_id
    FROM public.memory_sources AS child_src
    JOIN public.memory_document_reads AS mdr
      ON mdr.tenant = child_src.tenant
     AND mdr.run_id = CASE
       WHEN COALESCE(child_src.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
         THEN (child_src.metadata->>'run_id')::uuid
     END
    CROSS JOIN LATERAL jsonb_array_elements(
      CASE WHEN jsonb_typeof(mdr.provenance) = 'array' THEN mdr.provenance ELSE '[]'::jsonb END
    ) AS pref
    WHERE child_src.source_kind = 'memory_edit'
      AND (
        CASE
          WHEN COALESCE(pref->>'source_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
            THEN (pref->>'source_id')::uuid
        END
      ) IS NOT NULL
  ),
  tainted_edits(tenant, source_id, missing_run) AS (
    SELECT
      s.tenant,
      s.id,
      NOT EXISTS (
        SELECT 1 FROM public.task_executions AS te
        WHERE te.tenant = s.tenant
          AND te.id = CASE
            WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
              THEN (s.metadata->>'run_id')::uuid
          END
      ) AS missing_run
    FROM public.memory_sources AS s
    WHERE s.source_kind = 'memory_edit'
      AND jsonb_typeof(s.metadata) = 'object'
      AND (
        EXISTS (
          SELECT 1 FROM tainted_runs AS tr
          WHERE tr.tenant = s.tenant
            AND tr.run_id = CASE
              WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                THEN (s.metadata->>'run_id')::uuid
            END
        )
        OR (
          (s.scope_kind IN ('node', 'tenant') OR s.metadata->>'publishable' = 'true')
          AND NOT EXISTS (
            SELECT 1 FROM public.task_executions AS te
            WHERE te.tenant = s.tenant
              AND te.id = CASE
                WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (s.metadata->>'run_id')::uuid
              END
          )
        )
      )
    UNION
    SELECT ee.tenant, ee.child_source_id, te.missing_run
    FROM edit_edges AS ee
    JOIN tainted_edits AS te
      ON te.tenant = ee.tenant AND te.source_id = ee.parent_source_id
  )
INSERT INTO pg_temp.aidash_tainted_edits (tenant, source_id, missing_run)
SELECT tenant, source_id, bool_or(missing_run)
FROM tainted_edits
GROUP BY tenant, source_id;

-- Reclassify tainted Personal `memory_edit` rows: clear `publishable` and
-- compute strict fail-closed `restricted_threads` (overwriting any prior null).
UPDATE public.memory_sources AS src
SET metadata = src.metadata
  || jsonb_build_object(
       'publishable', false,
       'restricted_threads', derived.threads
     )
FROM (
  SELECT
    s.tenant,
    s.id,
    CASE
      WHEN te_row.missing_run THEN '[]'::jsonb
      WHEN (s.metadata ? 'thread_id')
        AND jsonb_typeof(s.metadata->'thread_id') <> 'null'
        AND (
          jsonb_typeof(s.metadata->'thread_id') = 'string'
          AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
        ) IS NOT TRUE THEN '[]'::jsonb
      WHEN (s.metadata ? 'read_threads')
        AND jsonb_typeof(s.metadata->'read_threads') <> 'null'
        AND (
          jsonb_typeof(s.metadata->'read_threads') <> 'array'
          OR EXISTS (
            SELECT 1 FROM jsonb_array_elements(s.metadata->'read_threads') AS elem
            WHERE (
              jsonb_typeof(elem) = 'string'
              AND (elem #>> '{}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
            ) IS NOT TRUE
          )
        ) THEN '[]'::jsonb
      ELSE COALESCE(
        (
          SELECT jsonb_agg(to_jsonb(t) ORDER BY t)
          FROM (
            SELECT DISTINCT tid::text AS t
            FROM (
              SELECT CASE
                WHEN jsonb_typeof(s.metadata->'thread_id') = 'string'
                  AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (s.metadata->>'thread_id')::uuid
              END AS tid
              UNION
              SELECT CASE
                WHEN jsonb_typeof(elem) = 'string'
                  AND (elem #>> '{}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (elem #>> '{}')::uuid
              END AS tid
              FROM jsonb_array_elements(
                CASE WHEN jsonb_typeof(s.metadata->'read_threads') = 'array' THEN s.metadata->'read_threads' ELSE '[]'::jsonb END
              ) AS elem
              UNION
              SELECT te.thread_id AS tid
              FROM public.task_executions AS te
              WHERE te.tenant = s.tenant
                AND te.id = CASE
                  WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata->>'run_id')::uuid
                END
              UNION
              SELECT arr.thread_id AS tid
              FROM public.authorization_run_reads AS arr
              WHERE arr.tenant = s.tenant
                AND arr.run_id = CASE
                  WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata->>'run_id')::uuid
                END
              UNION
              SELECT drr.thread_id AS tid
              FROM public.drive_run_reads AS drr
              WHERE drr.tenant = s.tenant
                AND drr.run_id = CASE
                  WHEN COALESCE(s.metadata->>'run_id', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata->>'run_id')::uuid
                END
            ) AS raw_threads
            WHERE tid IS NOT NULL
          ) AS distinct_threads
        ),
        '[]'::jsonb
      )
    END AS threads
  FROM public.memory_sources AS s
  JOIN pg_temp.aidash_tainted_edits AS te_row
    ON te_row.tenant = s.tenant AND te_row.source_id = s.id
  WHERE s.scope_kind = 'personal'
    AND s.source_kind = 'memory_edit'
) AS derived
WHERE src.tenant = derived.tenant
  AND src.id = derived.id
  AND (
    src.metadata->>'publishable' IS DISTINCT FROM 'false'
    OR src.metadata->'restricted_threads' IS DISTINCT FROM derived.threads
  );

-- Withdraw tainted `memory_edit` rows published to shared (`node`/`tenant`)
-- scopes, record revocation fences, and mark affected shared documents revoked
-- and eligible for rebuild.
UPDATE public.memory_sources AS src
SET status = 'revoked',
    do_not_relearn = true,
    revocation_kind = 'deletion',
    fence_epoch = src.fence_epoch + 1,
    metadata = src.metadata || '{"publishable": false}'::jsonb
FROM pg_temp.aidash_tainted_edits AS te_row
WHERE src.tenant = te_row.tenant
  AND src.id = te_row.source_id
  AND src.scope_kind IN ('node', 'tenant')
  AND (src.status <> 'revoked' OR NOT src.do_not_relearn);

INSERT INTO public.memory_revocation_fences (
  id, tenant, source_id, source_revision, revocation_kind, grant_id, subject, fence_epoch, created_at
)
SELECT
  gen_random_uuid(),
  src.tenant,
  src.id,
  src.source_revision,
  'deletion',
  NULL,
  NULL,
  src.fence_epoch,
  now()
FROM public.memory_sources AS src
JOIN pg_temp.aidash_tainted_edits AS te_row
  ON te_row.tenant = src.tenant AND te_row.source_id = src.id
WHERE src.scope_kind IN ('node', 'tenant')
  AND NOT EXISTS (
    SELECT 1 FROM public.memory_revocation_fences AS f
    WHERE f.tenant = src.tenant
      AND f.source_id = src.id
      AND f.fence_epoch = src.fence_epoch
      AND f.revocation_kind = 'deletion'
  );

UPDATE public.memory_documents AS doc
SET revoked = true,
    metadata = CASE
      WHEN doc.doc_kind = 'topic' THEN doc.metadata || '{"rebuild": true}'::jsonb
      ELSE doc.metadata
    END
WHERE doc.scope_kind IN ('node', 'tenant')
  AND NOT doc.revoked
  AND EXISTS (
    SELECT 1
    FROM public.memory_document_sources AS mds
    JOIN pg_temp.aidash_tainted_edits AS te_row
      ON te_row.tenant = mds.tenant AND te_row.source_id = mds.source_id
    WHERE mds.tenant = doc.tenant
      AND mds.document_id = doc.id
      AND mds.document_revision = doc.revision
  );

DROP TABLE pg_temp.aidash_tainted_edits;

-- Backfill `restricted_threads: null` ONLY on Personal rows provably
-- unrestricted by typed metadata (explicit `false`, clean `publishable: true`,
-- non-subject Personal `memory_edit`, known non-Subject typed MemoryScope, or
-- non-Run Drive source).
UPDATE public.memory_sources AS src
SET metadata = src.metadata || '{"restricted_threads": null}'::jsonb
WHERE src.scope_kind = 'personal'
  AND jsonb_typeof(src.metadata) = 'object'
  AND NOT (src.metadata ? 'restricted_threads')
  AND (
    (src.source_kind = 'memory_edit' AND src.metadata->>'publishable' = 'true')
    OR (
      src.source_kind = 'memory_edit'
      AND src.metadata->>'publishable' IS DISTINCT FROM 'true'
      AND EXISTS (
        SELECT 1
        FROM public.memory_document_sources AS mds
        JOIN public.memory_documents AS md
          ON md.tenant = mds.tenant AND md.id = mds.document_id
        WHERE mds.tenant = src.tenant
          AND mds.source_id = src.id
          AND md.owner_kind IN ('remote_participant', 'duty')
      )
      AND NOT EXISTS (
        SELECT 1
        FROM public.memory_document_sources AS mds
        JOIN public.memory_documents AS md
          ON md.tenant = mds.tenant AND md.id = mds.document_id
        WHERE mds.tenant = src.tenant
          AND mds.source_id = src.id
          AND (md.owner_kind IS NULL OR md.owner_kind NOT IN ('remote_participant', 'duty'))
      )
    )
    OR (
      src.metadata ? 'origin'
      AND jsonb_typeof(src.metadata->'origin') = 'object'
      AND (
        COALESCE(src.metadata #>> '{origin,third_party_restricted}', src.metadata->>'third_party_restricted') = 'false'
        OR (
          src.metadata #> '{origin,scope}' = '"tenant"'::jsonb
          OR (
            jsonb_typeof(src.metadata #> '{origin,scope}') = 'object'
            AND jsonb_typeof(src.metadata #> '{origin,scope,node}') = 'string'
            AND length(src.metadata #>> '{origin,scope,node}') > 0
          )
          OR (
            jsonb_typeof(src.metadata #> '{origin,scope}') = 'object'
            AND jsonb_typeof(src.metadata #> '{origin,scope,personal}') = 'object'
            AND (
              (
                jsonb_typeof(src.metadata #> '{origin,scope,personal,duty}') = 'object'
                AND COALESCE(src.metadata #>> '{origin,scope,personal,duty,duty_id}', '') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                AND jsonb_typeof(src.metadata #> '{origin,scope,personal,duty,thread_generation}') = 'number'
              )
              OR (
                jsonb_typeof(src.metadata #> '{origin,scope,personal,remote_participant}') = 'object'
                AND jsonb_typeof(src.metadata #> '{origin,scope,personal,remote_participant,home_node}') = 'string'
                AND jsonb_typeof(src.metadata #> '{origin,scope,personal,remote_participant,participant}') = 'string'
              )
            )
          )
        )
        OR (
          src.source_kind = 'drive'
          AND (
            NOT (src.metadata->'origin' ? 'origin_run_id')
            OR jsonb_typeof(src.metadata #> '{origin,origin_run_id}') = 'null'
          )
        )
      )
    )
  );

-- Backfill restricted pre-retirement Personal `memory_edit` rows. Any
-- malformed `thread_id` or malformed `read_threads` element fails closed as
-- `'[]'::jsonb` rather than persisting a readable subset.
UPDATE public.memory_sources AS src
SET metadata = src.metadata || jsonb_build_object('restricted_threads', derived.threads)
FROM (
  SELECT
    s.tenant,
    s.id,
    CASE
      WHEN (s.metadata ? 'thread_id')
        AND jsonb_typeof(s.metadata->'thread_id') <> 'null'
        AND (
          jsonb_typeof(s.metadata->'thread_id') = 'string'
          AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
        ) IS NOT TRUE THEN '[]'::jsonb
      WHEN (s.metadata ? 'read_threads')
        AND jsonb_typeof(s.metadata->'read_threads') <> 'null'
        AND (
          jsonb_typeof(s.metadata->'read_threads') <> 'array'
          OR EXISTS (
            SELECT 1 FROM jsonb_array_elements(s.metadata->'read_threads') AS elem
            WHERE (
              jsonb_typeof(elem) = 'string'
              AND (elem #>> '{}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
            ) IS NOT TRUE
          )
        ) THEN '[]'::jsonb
      ELSE COALESCE(
        (
          SELECT jsonb_agg(to_jsonb(t) ORDER BY t)
          FROM (
            SELECT DISTINCT tid::text AS t
            FROM (
              SELECT CASE
                WHEN jsonb_typeof(s.metadata->'thread_id') = 'string'
                  AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (s.metadata->>'thread_id')::uuid
              END AS tid
              UNION
              SELECT CASE
                WHEN jsonb_typeof(elem) = 'string'
                  AND (elem #>> '{}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (elem #>> '{}')::uuid
              END AS tid
              FROM jsonb_array_elements(
                CASE WHEN jsonb_typeof(s.metadata->'read_threads') = 'array' THEN s.metadata->'read_threads' ELSE '[]'::jsonb END
              ) AS elem
            ) AS raw_threads
            WHERE tid IS NOT NULL
          ) AS distinct_threads
        ),
        '[]'::jsonb
      )
    END AS threads
  FROM public.memory_sources AS s
  WHERE s.scope_kind = 'personal'
    AND s.source_kind = 'memory_edit'
    AND jsonb_typeof(s.metadata) = 'object'
    AND NOT (s.metadata ? 'restricted_threads')
    AND s.metadata->>'publishable' IS DISTINCT FROM 'true'
) AS derived
WHERE src.tenant = derived.tenant
  AND src.id = derived.id;

-- Backfill restricted pre-retirement Personal rows with `origin`. Missing or
-- malformed `origin.scope`, malformed `thread_id`, or malformed/missing
-- `origin_run_id` fail closed as `'[]'::jsonb`.
UPDATE public.memory_sources AS src
SET metadata = src.metadata || jsonb_build_object('restricted_threads', derived.threads)
FROM (
  SELECT
    s.tenant,
    s.id,
    CASE
      WHEN (
        jsonb_typeof(s.metadata->'origin') = 'object'
        AND jsonb_typeof(s.metadata #> '{origin,scope}') = 'object'
        AND jsonb_typeof(s.metadata #> '{origin,scope,personal}') = 'object'
        AND jsonb_typeof(s.metadata #> '{origin,scope,personal,subject}') = 'string'
        AND length(s.metadata #>> '{origin,scope,personal,subject}') > 0
      ) IS NOT TRUE THEN '[]'::jsonb
      WHEN (s.metadata ? 'thread_id')
        AND jsonb_typeof(s.metadata->'thread_id') <> 'null'
        AND (
          jsonb_typeof(s.metadata->'thread_id') = 'string'
          AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
        ) IS NOT TRUE THEN '[]'::jsonb
      WHEN (s.metadata->'origin' ? 'origin_run_id')
        AND jsonb_typeof(s.metadata #> '{origin,origin_run_id}') <> 'null'
        AND NOT EXISTS (
          SELECT 1 FROM public.task_executions AS te
          WHERE te.tenant = s.tenant
            AND te.id = CASE
              WHEN jsonb_typeof(s.metadata #> '{origin,origin_run_id}') = 'string'
                AND (s.metadata #>> '{origin,origin_run_id}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                THEN (s.metadata #>> '{origin,origin_run_id}')::uuid
            END
        ) THEN '[]'::jsonb
      ELSE COALESCE(
        (
          SELECT jsonb_agg(to_jsonb(t) ORDER BY t)
          FROM (
            SELECT DISTINCT tid::text AS t
            FROM (
              SELECT CASE
                WHEN jsonb_typeof(s.metadata->'thread_id') = 'string'
                  AND (s.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  THEN (s.metadata->>'thread_id')::uuid
              END AS tid
              UNION
              SELECT te.thread_id AS tid
              FROM public.task_executions AS te
              WHERE te.tenant = s.tenant
                AND te.id = CASE
                  WHEN jsonb_typeof(s.metadata #> '{origin,origin_run_id}') = 'string'
                    AND (s.metadata #>> '{origin,origin_run_id}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata #>> '{origin,origin_run_id}')::uuid
                END
              UNION
              SELECT arr.thread_id AS tid
              FROM public.authorization_run_reads AS arr
              WHERE arr.tenant = s.tenant
                AND arr.run_id = CASE
                  WHEN jsonb_typeof(s.metadata #> '{origin,origin_run_id}') = 'string'
                    AND (s.metadata #>> '{origin,origin_run_id}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata #>> '{origin,origin_run_id}')::uuid
                END
              UNION
              SELECT drr.thread_id AS tid
              FROM public.drive_run_reads AS drr
              WHERE drr.tenant = s.tenant
                AND drr.run_id = CASE
                  WHEN jsonb_typeof(s.metadata #> '{origin,origin_run_id}') = 'string'
                    AND (s.metadata #>> '{origin,origin_run_id}') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                    THEN (s.metadata #>> '{origin,origin_run_id}')::uuid
                END
            ) AS raw_threads
            WHERE tid IS NOT NULL
          ) AS distinct_threads
        ),
        '[]'::jsonb
      )
    END AS threads
  FROM public.memory_sources AS s
  WHERE s.scope_kind = 'personal'
    AND jsonb_typeof(s.metadata) = 'object'
    AND NOT (s.metadata ? 'restricted_threads')
    AND s.metadata ? 'origin'
) AS derived
WHERE src.tenant = derived.tenant
  AND src.id = derived.id;

-- Backfill restricted pre-retirement Personal rows without `origin`.
UPDATE public.memory_sources AS src
SET metadata = src.metadata || jsonb_build_object(
  'restricted_threads',
  CASE
    WHEN jsonb_typeof(src.metadata->'thread_id') = 'string'
      AND (src.metadata->>'thread_id') ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
      THEN jsonb_build_array((src.metadata->>'thread_id')::uuid::text)
    ELSE '[]'::jsonb
  END
)
WHERE src.scope_kind = 'personal'
  AND jsonb_typeof(src.metadata) = 'object'
  AND NOT (src.metadata ? 'restricted_threads')
  AND NOT (src.metadata ? 'origin')
  AND src.source_kind <> 'memory_edit'
  AND src.metadata->>'third_party_restricted' = 'true';
