SET LOCAL aidash.scope = 'deployment';
CREATE TEMPORARY TABLE thread_ranks ON COMMIT DROP AS SELECT "id", ROW_NUMBER() OVER ( PARTITION BY "tenant", "node" ORDER BY "created_at" ASC, "id" ASC ) AS "number" FROM "threads";
ALTER TABLE thread_ranks ADD PRIMARY KEY (id);
UPDATE "threads" SET "card_number" = (SELECT "number" FROM "thread_ranks" WHERE "thread_ranks"."id" = "threads"."id");
UPDATE "nodes" SET "last_card_number" = (SELECT COALESCE(MAX(card_number), 0) FROM "threads" WHERE "threads"."tenant" = "nodes"."tenant" AND "threads"."node" = "nodes"."name");
