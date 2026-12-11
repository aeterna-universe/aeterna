-- 060_gdpr_erasures.sql
--
-- Data-subject erasure (storage::gdpr) keeps the audit trail under a
-- pseudonym. The pseudonym is now a keyed HMAC of (tenant, user id), so a
-- repeated or resumed erasure of the same subject yields the same pseudonym
-- and the records still link, while nobody without the key can link it to
-- the user.
--
-- - `gdpr_pseudonym_key`: the instance's HMAC key (one row, created on first
--   use by whichever replica gets there first). Control plane, no RLS.
-- - `gdpr_erasures`: one tombstone per erased subject and tenant, holding
--   only the pseudonym. Archive import computes the pseudonym of each
--   record's user and drops records of erased subjects, so restoring an
--   older backup does not bring them back.
-- - `aeterna_jsonb_replace_value(doc, old, new)`: replaces JSON string
--   values equal to `old` (whole values only, never substrings or keys).

CREATE TABLE IF NOT EXISTS gdpr_pseudonym_key (
    id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    key BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS gdpr_erasures (
    tenant_id TEXT NOT NULL,
    pseudonym TEXT NOT NULL,
    erased_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, pseudonym)
);

CREATE OR REPLACE FUNCTION aeterna_jsonb_replace_value(doc JSONB, old_value TEXT, new_value TEXT)
RETURNS JSONB
LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
    CASE jsonb_typeof(doc)
        WHEN 'string' THEN
            IF doc #>> '{}' = old_value THEN
                RETURN to_jsonb(new_value);
            END IF;
            RETURN doc;
        WHEN 'object' THEN
            RETURN COALESCE(
                (SELECT jsonb_object_agg(key, aeterna_jsonb_replace_value(value, old_value, new_value))
                   FROM jsonb_each(doc)),
                '{}'::jsonb);
        WHEN 'array' THEN
            RETURN COALESCE(
                (SELECT jsonb_agg(aeterna_jsonb_replace_value(value, old_value, new_value) ORDER BY ord)
                   FROM jsonb_array_elements(doc) WITH ORDINALITY AS e(value, ord)),
                '[]'::jsonb);
        ELSE
            RETURN doc;
    END CASE;
END
$$;

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT ON gdpr_pseudonym_key, gdpr_erasures TO aeterna_app;
    END IF;
END
$mig$;
