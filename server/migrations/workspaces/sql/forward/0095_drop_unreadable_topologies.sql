-- Topology documents saved before #1403 lack a Work Queue's required
-- completion_criteria; drop them in every Tenant (#1428).
SET LOCAL aidash.scope = 'deployment';
UPDATE threads
SET topology = NULL
WHERE topology @? '$.document.load_balancing[*] ? (!exists(@.completion_criteria))'::jsonpath;
