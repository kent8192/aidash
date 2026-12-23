-- ADR 0116 needs a shared cache discriminator for every placement, including
-- moves back to a previous Cell. Workers cannot read Directory placement.
CREATE FUNCTION public.aidash_cache_placement(p_tenant text, p_node text) RETURNS text
LANGUAGE sql STABLE STRICT SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $placement$
    SELECT encode(sha256(convert_to(jsonb_build_array(tenant, name, cell, cell_generation)::text, 'UTF8')), 'hex')
    FROM public.node_names
    WHERE tenant = p_tenant AND name = p_node
      AND (public.aidash_deployment_scope() OR p_tenant = public.aidash_scope_tenant())
$placement$;
REVOKE ALL ON FUNCTION public.aidash_cache_placement(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_cache_placement(text, text) TO aidash_dml;
