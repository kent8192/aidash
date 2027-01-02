DROP TRIGGER workspaces_are_changed_by_the_server ON public.workspaces;
DROP TRIGGER workspaces_keep_their_tenant ON public.workspaces;
DROP TRIGGER workspaces_start_in_their_tenant ON public.workspaces;
DROP TRIGGER tenant_members_personal_is_one_person ON public.tenant_members;
DROP FUNCTION public.aidash_admit_tenant_member();
DROP TRIGGER tenants_stay_what_they_are ON public.tenants;
