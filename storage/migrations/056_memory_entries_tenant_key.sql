-- 056_memory_entries_tenant_key.sql
--
-- `memory_entries` ids come from the sync clients (`/api/v1/sync/push`),
-- and the id alone was the primary key: an id taken in one tenant made a
-- push of the same id in another tenant fail, which told that tenant the id
-- existed and let it claim predictable ids first. Entries are keyed by
-- `(tenant_id, id)`, so each tenant has its own id space. The summary cache
-- refers to an entry of its own tenant.

DO $$
DECLARE
    fk RECORD;
BEGIN
    FOR fk IN
        SELECT conrelid::regclass AS tbl, conname
        FROM pg_constraint
        WHERE contype = 'f' AND confrelid = 'memory_entries'::regclass
    LOOP
        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', fk.tbl, fk.conname);
    END LOOP;
END $$;

ALTER TABLE memory_entries DROP CONSTRAINT IF EXISTS memory_entries_pkey;
ALTER TABLE memory_entries ADD CONSTRAINT memory_entries_pkey PRIMARY KEY (tenant_id, id);
ALTER TABLE layer_summary_cache
    ADD CONSTRAINT layer_summary_cache_entry_id_fkey
    FOREIGN KEY (tenant_id, entry_id) REFERENCES memory_entries (tenant_id, id) ON DELETE CASCADE;
