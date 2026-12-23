UPDATE "threads" SET "playbooks" = jsonb_extract_path(jsonb_extract_path("playbooks", 'items'), '0') WHERE jsonb_typeof("playbooks") = 'object';
