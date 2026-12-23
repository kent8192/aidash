ALTER TABLE public.core_blob_uploads ADD CONSTRAINT upload_transfers_require_drain CHECK (lease_until IS NULL AND tus_id IS NULL AND assembling IS NULL);
