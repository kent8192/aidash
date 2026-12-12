UPDATE "registry" SET "kind" = 'playbook', "metadata" = pg_temp.aidash_convert_team("metadata") WHERE "kind" = 'topology';
