DROP POLICY IF EXISTS tenant_isolation ON public.subnode_journal_events;
ALTER TABLE public.subnode_journal_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_events DISABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS tenant_isolation ON public.subnode_journal_items;
ALTER TABLE public.subnode_journal_items NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_items DISABLE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS tenant_isolation ON public.subnode_journal_participants;
ALTER TABLE public.subnode_journal_participants NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_participants DISABLE ROW LEVEL SECURITY;
