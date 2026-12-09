SET LOCAL aidash.scope = 'deployment';

UPDATE threads
SET topology = NULL
WHERE topology @? '$.document.load_balancing[*] ? (!exists(@.completion_criteria))'::jsonpath;
