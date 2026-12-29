-- Workers can read a Node name but cannot update Directory rows. PostgreSQL
-- requires UPDATE privilege for locking SELECTs. Lock only the Node name owned
-- by this transaction's Tenant (or the requested Tenant in Deployment scope).
CREATE FUNCTION public.aidash_lock_node_name(p_tenant text, p_node text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
BEGIN
    IF (public.aidash_deployment_scope() OR p_tenant = public.aidash_scope_tenant()) IS NOT TRUE THEN
        RAISE EXCEPTION 'node name lock outside transaction scope' USING ERRCODE = '42501';
    END IF;
    PERFORM 1 FROM public.node_names AS r
     WHERE r.tenant = p_tenant AND r.name = p_node
     FOR KEY SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_node_name(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_node_name(text, text) TO aidash_dml;
