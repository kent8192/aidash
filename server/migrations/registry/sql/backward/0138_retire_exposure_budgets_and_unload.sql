-- Restores the pre-0138 Agent validator once no post-0138 deferred@1
-- admissions remain (ADR 0272). Pre-0138 binaries expect `aidash.capability_unload`
-- and `1.0.0` exposure pins in `BindingSnapshot::validate()`.
SET LOCAL aidash.scope = 'deployment';

DO $$
DECLARE original text; restored text;
BEGIN
 LOCK TABLE public.registry IN SHARE ROW EXCLUSIVE MODE;
 IF EXISTS (
  SELECT 1 FROM public.registry
  WHERE kind = 'agent'
   AND (
    jsonb_path_exists(
     metadata,
     'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR jsonb_path_exists(
     metadata,
     'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     metadata ? 'binding_normalization'
     AND metadata #>> '{config,exposure,version}' = 'deferred@1'
     AND NOT jsonb_path_exists(
      metadata,
      'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
     )
    )
   )
 ) THEN
  RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: Agent definitions pin post-0138 exposure tools without capability_unload'
   USING ERRCODE = '55000',
         HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
 END IF;
 IF EXISTS (
  SELECT 1 FROM public.registry_requests
  WHERE request->>'kind' = 'agent'
   AND (
    jsonb_path_exists(
     request,
     'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR jsonb_path_exists(
     request,
     'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     request ? 'binding_normalization'
     AND request #>> '{config,exposure,version}' = 'deferred@1'
     AND NOT jsonb_path_exists(
      request,
      'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
     )
    )
   )
 ) THEN
  RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: registry_requests pin post-0138 exposure tools without capability_unload'
   USING ERRCODE = '55000',
         HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
 END IF;
 IF EXISTS (
  SELECT 1 FROM public.agent_drafts
  WHERE jsonb_path_exists(
    entry,
    'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
   )
   OR jsonb_path_exists(
    entry,
    'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
   )
   OR (
    entry ? 'binding_normalization'
    AND entry #>> '{config,exposure,version}' = 'deferred@1'
    AND NOT jsonb_path_exists(
     entry,
     'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
    )
   )
 ) THEN
  RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: agent_drafts pin post-0138 exposure tools without capability_unload'
   USING ERRCODE = '55000',
         HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
 END IF;
 IF to_regclass('public.generation_requests') IS NOT NULL THEN
  IF EXISTS (
   SELECT 1 FROM public.generation_requests
   WHERE definition->>'kind' = 'agent'
    AND (
     jsonb_path_exists(
      definition,
      'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
     )
     OR jsonb_path_exists(
      definition,
      'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
     )
     OR (
      definition ? 'binding_normalization'
      AND definition #>> '{config,exposure,version}' = 'deferred@1'
      AND NOT jsonb_path_exists(
       definition,
       'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
      )
     )
    )
  ) THEN
   RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: generation_requests pin post-0138 exposure tools without capability_unload'
    USING ERRCODE = '55000',
          HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
 END IF;
 IF to_regclass('public.generation_policies') IS NOT NULL THEN
  IF EXISTS (
   SELECT 1 FROM public.generation_policies
   WHERE jsonb_path_exists(
     spec->'template',
     'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR jsonb_path_exists(
     spec->'template',
     'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     (spec->'template') ? 'binding_normalization'
     AND (spec->'template') #>> '{config,exposure,version}' = 'deferred@1'
     AND NOT jsonb_path_exists(
      spec->'template',
      'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
     )
    )
  ) THEN
   RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: generation_policies pin post-0138 exposure tools without capability_unload'
    USING ERRCODE = '55000',
          HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
 END IF;
 IF to_regclass('public.generation_policy_history') IS NOT NULL THEN
  IF EXISTS (
   SELECT 1 FROM public.generation_policy_history
   WHERE jsonb_path_exists(
     spec->'template',
     'lax $.binding_normalization.bindings[*].binding.target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR jsonb_path_exists(
     spec->'template',
     'lax $.config.bindings[*].target ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     (spec->'template') ? 'binding_normalization'
     AND (spec->'template') #>> '{config,exposure,version}' = 'deferred@1'
     AND NOT jsonb_path_exists(
      spec->'template',
      'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
     )
    )
  ) THEN
   RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: generation_policy_history pins post-0138 exposure tools without capability_unload'
    USING ERRCODE = '55000',
          HINT = 'Pre-0138 binaries expect capability_unload and 1.0.0 exposure pins; restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
 END IF;
 -- PL/pgSQL plans a condition whole, so a query naming an absent table fails
 -- even behind a false to_regclass test. Execution migration 0150 renamed
 -- `public.runs` to `public.task_executions`; check whichever exists.
 IF to_regclass('public.task_executions') IS NOT NULL THEN
  IF EXISTS (
   SELECT 1 FROM public.task_executions
   WHERE jsonb_path_exists(
     context,
     'lax $.binding_snapshot.bindings[*].identity ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     jsonb_path_exists(
      context,
      'lax $.binding_snapshot.definitions[*].definition ? (@.kind == "agent" && @.config.exposure.version == "deferred@1")'
     )
     AND NOT jsonb_path_exists(
      context,
      'lax $.binding_snapshot.bindings[*].identity ? (@.id == "aidash.capability_unload")'
     )
    )
  ) THEN
   RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: Runs pin post-0138 deferred@1 snapshots without capability_unload'
    USING ERRCODE = '55000',
          HINT = 'Pre-0138 binaries cannot validate post-0138 deferred@1 BindingSnapshots; drain or restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
 END IF;
 IF to_regclass('public.runs') IS NOT NULL THEN
  IF EXISTS (
   SELECT 1 FROM public.runs
   WHERE jsonb_path_exists(
     context,
     'lax $.binding_snapshot.bindings[*].identity ? ((@.id == "aidash.capability_describe" || @.id == "aidash.capability_load") && @.version == "1.1.0")'
    )
    OR (
     jsonb_path_exists(
      context,
      'lax $.binding_snapshot.definitions[*].definition ? (@.kind == "agent" && @.config.exposure.version == "deferred@1")'
     )
     AND NOT jsonb_path_exists(
      context,
      'lax $.binding_snapshot.bindings[*].identity ? (@.id == "aidash.capability_unload")'
     )
    )
  ) THEN
   RAISE EXCEPTION 'registry 0138_retire_exposure_budgets_and_unload cannot be reversed: Runs pin post-0138 deferred@1 snapshots without capability_unload'
    USING ERRCODE = '55000',
          HINT = 'Pre-0138 binaries cannot validate post-0138 deferred@1 BindingSnapshots; drain or restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
 END IF;

 IF EXISTS (
  SELECT 1 FROM public.registry
  WHERE pre_0138_metadata IS NOT NULL
   AND metadata IS DISTINCT FROM public.aidash_retire_exposure_budgets_0138(pre_0138_metadata, false)
 ) THEN
  RAISE EXCEPTION 'registry 0138 cannot be reversed: native Agent changed since migration'
   USING ERRCODE = '55000',
         HINT = 'Reconcile the changed native definition before reversing.';
 END IF;

 original := pg_get_functiondef('public.aidash_agent_before_exposure_retire_0138(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_agent_before_exposure_retire_0138(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'Agent contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_agent_before_exposure_retire_0138(jsonb);
 -- Restore the original native definitions after restoring their validator,
 -- before the typed AddColumn is reversed. A later upgrade retains the same digests.
 UPDATE public.registry SET metadata = pre_0138_metadata
 WHERE pre_0138_metadata IS NOT NULL;
END $$;
DROP FUNCTION public.aidash_retire_exposure_budgets_0138(jsonb, boolean);
DROP FUNCTION public.aidash_retire_exposure_config_0138(jsonb, boolean);
