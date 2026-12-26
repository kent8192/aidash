DROP TRIGGER cell_notice_tenant_settings ON public.tenants;
DROP FUNCTION public.aidash_tenant_settings_cell_notice();
DROP TRIGGER guard_worker_tenant_execution_settings_write ON public.tenant_execution_settings;
DROP TRIGGER guard_worker_tenant_instructions_write ON public.tenant_instructions;
DROP TRIGGER guard_worker_tenants_write ON public.tenants;
DROP FUNCTION public.aidash_guard_worker_tenant_shared_write();
DROP FUNCTION public.aidash_guard_worker_tenants_write();
DROP FUNCTION public.aidash_tenant_home_local(text);
