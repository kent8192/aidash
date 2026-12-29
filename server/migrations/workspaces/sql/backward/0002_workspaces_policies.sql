DROP POLICY workspace_isolation ON public.workspace_invitations;
ALTER TABLE public.workspace_invitations NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_invitations DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.workspace_members;
ALTER TABLE public.workspace_members NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_members DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.workspaces;
ALTER TABLE public.workspaces NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspaces DISABLE ROW LEVEL SECURITY;
