-- Migration 063: revoked access tokens.
--
-- Access tokens are stateless JWTs. Logging out revokes the presented token
-- here, and every replica refuses a revoked `jti` until the token expires
-- (the row is purged after `expires_at`).
CREATE TABLE IF NOT EXISTS revoked_access_tokens (
    jti TEXT PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_revoked_access_tokens_expiry
    ON revoked_access_tokens (expires_at);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, DELETE ON revoked_access_tokens TO aeterna_app;
    END IF;
END
$mig$;
