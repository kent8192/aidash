-- The image's POSTGRES_DB can already have one of these names.
SELECT format('CREATE DATABASE %I TEMPLATE template0', name)
FROM (VALUES ('aidash_workspace'), ('aidash_test')) AS local_databases(name)
WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = name)
\gexec
