-- Reinhardt does not expose NULLS NOT DISTINCT or GIN operator classes.
CREATE UNIQUE INDEX memory_documents_active_path ON memory_documents
    (tenant, scope_kind, node, owner_kind, home_node, owner_id, thread_generation, virtual_path)
    NULLS NOT DISTINCT WHERE NOT revoked;
CREATE UNIQUE INDEX memory_document_sources_tuple ON memory_document_sources
    (tenant, document_id, document_revision, index_entry_key, source_id, source_revision, grant_id)
    NULLS NOT DISTINCT;
CREATE INDEX memory_documents_full_text ON memory_documents USING gin (body public.gin_trgm_ops, title public.gin_trgm_ops);
CREATE INDEX memory_documents_body_nfkc_trgm ON memory_documents USING gin (normalize(body, NFKC) public.gin_trgm_ops);
