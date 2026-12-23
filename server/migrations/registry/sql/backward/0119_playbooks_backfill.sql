UPDATE "registry" SET "kind" = 'topology', "metadata" = pg_temp.aidash_convert_team("metadata") WHERE "kind" = 'playbook';
