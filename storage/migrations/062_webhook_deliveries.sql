-- 062_webhook_deliveries.sql
--
-- Delivery ids of the signed webhooks received (GitHub `X-GitHub-Delivery`).
-- A delivery is processed once: a replay of a captured, correctly signed
-- request is refused. Shared by every replica; rows older than a week are
-- deleted by the webhook handler. Control plane, no RLS.

CREATE TABLE IF NOT EXISTS webhook_deliveries (
    provider TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (provider, delivery_id)
);

CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_received
    ON webhook_deliveries (received_at);

DO $mig$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aeterna_app') THEN
        GRANT SELECT, INSERT, DELETE ON webhook_deliveries TO aeterna_app;
    END IF;
END
$mig$;
