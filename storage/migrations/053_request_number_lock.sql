-- 053_request_number_lock.sql
--
-- `generate_request_number()` (migration 010) numbers a governance request
-- as MAX(existing number of the year) + 1. Two concurrent inserts — two
-- replicas, or two requests on one replica — read the same maximum and the
-- second insert fails on `approval_requests_request_number_key`. The
-- function now takes a transaction-scoped advisory lock first, so inserts
-- that need a number are numbered one after another; the lock is released
-- when the inserting transaction ends, after the new number is visible.

CREATE OR REPLACE FUNCTION generate_request_number()
RETURNS TEXT AS $$
DECLARE
    year_part TEXT;
    seq_num INT;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('aeterna.approval_request_number'));

    year_part := to_char(NOW(), 'YYYY');

    SELECT COALESCE(MAX(
        CAST(SUBSTRING(request_number FROM 'REQ-' || year_part || '-(\d+)') AS INT)
    ), 0) + 1
    INTO seq_num
    FROM approval_requests
    WHERE request_number LIKE 'REQ-' || year_part || '-%';

    RETURN 'REQ-' || year_part || '-' || LPAD(seq_num::TEXT, 4, '0');
END;
$$ LANGUAGE plpgsql;
