-- Unlike the Worker, the Egress login cannot read or lock atomic_gate.
-- Enforce the same gate as atomic_write_guard for event statements, without
-- giving writers direct access to the gate or any caller-selected object.
CREATE FUNCTION public.aidash_guard_event_batch() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $gate$
DECLARE pending uuid;
BEGIN
    SELECT transaction_id INTO pending FROM public.atomic_gate WHERE singleton FOR SHARE NOWAIT;
    IF pending IS NOT NULL AND current_setting('aidash.atomic_transaction', true) IS DISTINCT FROM pending::text THEN
        RAISE EXCEPTION 'atomic transaction visibility pending' USING ERRCODE = '55P03';
    END IF;
    RETURN NULL;
END;
$gate$;
REVOKE ALL ON FUNCTION public.aidash_guard_event_batch() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_guard_event_batch() TO aidash_dml, aidash_egress;
CREATE OR REPLACE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.events
    FOR EACH STATEMENT EXECUTE FUNCTION public.aidash_guard_event_batch();

-- Workers can read a Node name but cannot update Directory rows. PostgreSQL
-- requires UPDATE privilege for locking SELECTs. Lock only the event's exact
-- foreign keys. No caller-supplied relation is accessed under owner rights.
CREATE FUNCTION public.aidash_lock_event_keys(p_tenant text, p_node text, p_thread uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $keys$
BEGIN
    IF (public.aidash_deployment_scope() OR p_tenant = public.aidash_scope_tenant()) IS NOT TRUE THEN
        RAISE EXCEPTION 'event outside transaction scope' USING ERRCODE = '42501';
    END IF;

    PERFORM 1 FROM public.tenants WHERE name = p_tenant FOR KEY SHARE NOWAIT;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'event tenant missing' USING ERRCODE = '23503';
    END IF;
    IF p_node IS NOT NULL THEN
        PERFORM 1 FROM public.node_names WHERE (name, tenant) = (p_node, p_tenant)
            FOR KEY SHARE NOWAIT;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'event node missing' USING ERRCODE = '23503';
        END IF;
    END IF;
    IF p_thread IS NOT NULL THEN
        PERFORM 1 FROM public.threads WHERE (tenant, id) = (p_tenant, p_thread)
            AND node = p_node FOR KEY SHARE NOWAIT;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'event thread missing' USING ERRCODE = '23503';
        END IF;
    END IF;
END;
$keys$;
REVOKE ALL ON FUNCTION public.aidash_lock_event_keys(text, text, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_event_keys(text, text, uuid) TO aidash_dml, aidash_egress;

-- A pooled backend reuses only the empty relation. PostgreSQL owns the rows,
-- savepoints and locks for exactly the lifetime of the physical transaction.
-- Never use a security definer with a relation in the caller's temp schema.
CREATE FUNCTION public.aidash_prepare_event() RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER AS $prepare$
BEGIN
    PERFORM public.aidash_lock_event_keys(NEW.tenant, NEW.node, NEW.thread_id);
    IF NEW.thread_id IS NOT NULL THEN
        NEW.card_id := (public.aidash_thread_key(NEW.tenant, NEW.thread_id)).card_id;
    END IF;
    IF NEW.completion_task IS NOT NULL THEN
        -- A deferred Fold gets its result from the outbox after this
        -- transaction. Its order belongs to the original child completion.
        SELECT id INTO NEW.layer_id FROM public.execution_task_layers
            WHERE tenant = NEW.tenant AND task_id = NEW.completion_task
              AND (result_version_id IS NOT NULL OR fold_pending)
            FOR NO KEY UPDATE NOWAIT;
    END IF;
    RETURN NEW;
END;
$prepare$;

CREATE FUNCTION public.aidash_open_event_buffer() RETURNS boolean
LANGUAGE plpgsql SECURITY INVOKER AS $buffer$
BEGIN
    IF current_setting('aidash.event_publication', true) = 'pending' THEN
        RETURN true;
    END IF;
    IF current_setting('aidash.event_publication', true) IS DISTINCT FROM 'staged' THEN
        RETURN false;
    END IF;
    -- Take the future INSERT's relation lock before the sequence lock.
    LOCK TABLE public.events IN ROW EXCLUSIVE MODE;
    IF to_regclass('pg_temp.aidash_pending_events') IS NULL THEN
        CREATE TEMP TABLE aidash_pending_events (
            ordinal bigint GENERATED ALWAYS AS IDENTITY,
            id uuid PRIMARY KEY,
            tenant text NOT NULL,
            node text,
            thread_id uuid,
            card_id uuid,
            kind text NOT NULL,
            data jsonb NOT NULL,
            completion_task uuid,
            layer_id uuid
        ) ON COMMIT DELETE ROWS;
        CREATE TRIGGER prepare_event BEFORE INSERT ON pg_temp.aidash_pending_events
            FOR EACH ROW EXECUTE FUNCTION public.aidash_prepare_event();
        CREATE TRIGGER atomic_write_guard BEFORE INSERT ON pg_temp.aidash_pending_events
            FOR EACH STATEMENT EXECUTE FUNCTION public.aidash_guard_event_batch();
    END IF;
    PERFORM set_config('aidash.event_publication', 'pending', true);
    RETURN true;
END;
$buffer$;

-- Preserve the legacy rule for old binaries, updates and unrelated inserts.
-- The prepared path has already resolved the recursive Card lineage.
CREATE OR REPLACE FUNCTION public.aidash_place_events() RETURNS trigger
LANGUAGE plpgsql AS $place$
BEGIN
    IF TG_OP = 'INSERT' AND current_setting('aidash.event_publication', true) = 'publishing' THEN
        SELECT p.card_id INTO STRICT NEW.card_id FROM pg_temp.aidash_pending_events p
            WHERE p.id = NEW.id AND p.tenant = NEW.tenant
              AND p.thread_id IS NOT DISTINCT FROM NEW.thread_id
              AND p.node IS NOT DISTINCT FROM NEW.node;
    ELSE
        NEW.card_id := (public.aidash_thread_key(NEW.tenant, NEW.thread_id)).card_id;
    END IF;
    RETURN NEW;
END;
$place$;
