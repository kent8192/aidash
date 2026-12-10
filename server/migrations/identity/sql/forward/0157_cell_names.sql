INSERT INTO public.cell_directory_cells (name) VALUES ('default');

CREATE FUNCTION public.aidash_keep_cell_name() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Cell names are permanent' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER keep_cell_name BEFORE UPDATE OR DELETE OR TRUNCATE ON public.cell_directory_cells
    FOR EACH STATEMENT EXECUTE FUNCTION public.aidash_keep_cell_name();
