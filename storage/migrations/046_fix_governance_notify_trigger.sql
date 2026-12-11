-- 046_fix_governance_notify_trigger.sql
--
-- Fixes `notify_governance_change()` (010). It referenced `NEW.request_id`
-- inside a CASE branch. PL/pgSQL resolves every record field of the
-- statement when it runs, whatever branch is taken, and `approval_requests`
-- has no `request_id` column, so every INSERT or UPDATE on
-- `approval_requests` failed with "record "new" has no field
-- "request_id"". The function now reads the row as JSONB, which tolerates
-- missing keys. The NOTIFY payload is unchanged.
--
-- Function body only; the triggers of 010 keep pointing at it.

CREATE OR REPLACE FUNCTION notify_governance_change()
RETURNS TRIGGER AS $$
DECLARE
    rec JSONB;
BEGIN
    IF TG_OP = 'DELETE' THEN
        rec := to_jsonb(OLD);
    ELSE
        rec := to_jsonb(NEW);
    END IF;
    PERFORM pg_notify(
        'governance_changes',
        json_build_object(
            'table', TG_TABLE_NAME,
            'operation', TG_OP,
            'id', rec->>'id',
            'request_id', CASE
                WHEN TG_TABLE_NAME = 'approval_requests' THEN rec->>'id'
                WHEN TG_TABLE_NAME = 'approval_decisions' THEN rec->>'request_id'
                ELSE NULL
            END,
            'timestamp', extract(epoch from now())
        )::TEXT
    );
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
