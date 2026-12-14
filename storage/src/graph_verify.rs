use duckdb::{Connection, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("DuckDB error: {0}")]
    DuckDb(#[from] duckdb::Error),
    #[error("Digest mismatch: local={local}, remote={remote}")]
    DigestMismatch { local: String, remote: String },
}

/// First bytes hashed by [`compute_digest`] (format v2, design D8).
pub const DIGEST_PREFIX: &str = "aeterna-graph-digest-v2";

const FIELD_SEP: u8 = 0x1F;
const RECORD_SEP: u8 = 0x1E;
/// Stands for SQL `NULL`; cannot occur in a JSON or timestamp field.
const NULL_MARK: &[u8] = &[0x00];

fn put(hasher: &mut Sha256, field: Option<&str>) {
    match field {
        Some(v) => hasher.update(v.as_bytes()),
        None => hasher.update(NULL_MARK),
    }
    hasher.update([FIELD_SEP]);
}

/// Render a stored timestamp as `%Y-%m-%dT%H:%M:%S%.6fZ`.
fn ts_field(raw: Option<String>) -> Option<String> {
    raw.map(|v| match crate::graph::parse_sql_ts(&v) {
        Ok(ts) => ts.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
        Err(_) => v,
    })
}

/// Properties hashed in canonical form ([`crate::graph::canonical_json`]), so
/// rows written before canonical storage (or by another writer's key order)
/// hash the same. Unparseable text is hashed as stored.
fn canonical_props(raw: Option<String>) -> Option<String> {
    raw.map(|v| match serde_json::from_str::<serde_json::Value>(&v) {
        Ok(json) => crate::graph::canonical_json(&json),
        Err(_) => v,
    })
}

/// Weight as 17 significant digits, so drift in the last bit changes the digest.
fn weight_field(w: f64) -> String {
    format!("{w:.16e}")
}

/// SHA-256 over the live (`deleted_at IS NULL`) graph of one tenant, format v2
/// (design D8): the prefix, then nodes `(id, label, properties, memory_id)` and
/// edges `(id, source_id, target_id, relation, properties, weight, created_at,
/// valid_from, invalid_at, invalidated_by)`, each ordered by id, fields
/// separated by `0x1F` and records by `0x1E`. Invalidated edges are included.
///
/// # Errors
/// DuckDB errors.
pub fn compute_digest(conn: &Connection, tenant_id: &str) -> Result<[u8; 32], VerifyError> {
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_PREFIX.as_bytes());
    hasher.update([RECORD_SEP]);

    let mut stmt = conn.prepare(
        "SELECT id, label, properties, memory_id FROM memory_nodes \
         WHERE tenant_id = ? AND deleted_at IS NULL ORDER BY id",
    )?;
    let mut rows = stmt.query(params![tenant_id])?;
    while let Some(row) = rows.next()? {
        hasher.update(b"N");
        hasher.update([FIELD_SEP]);
        for i in 0..4 {
            let v: Option<String> = row.get(i)?;
            let v = if i == 2 { canonical_props(v) } else { v };
            put(&mut hasher, v.as_deref());
        }
        hasher.update([RECORD_SEP]);
    }

    let mut stmt = conn.prepare(
        "SELECT id, source_id, target_id, relation, properties, weight, \
         CAST(created_at AS VARCHAR), CAST(valid_from AS VARCHAR), \
         CAST(invalid_at AS VARCHAR), invalidated_by \
         FROM memory_edges WHERE tenant_id = ? AND deleted_at IS NULL ORDER BY id",
    )?;
    let mut rows = stmt.query(params![tenant_id])?;
    while let Some(row) = rows.next()? {
        hasher.update(b"E");
        hasher.update([FIELD_SEP]);
        for i in 0..5 {
            let v: Option<String> = row.get(i)?;
            let v = if i == 4 { canonical_props(v) } else { v };
            put(&mut hasher, v.as_deref());
        }
        let weight: f64 = row.get(5)?;
        put(&mut hasher, Some(&weight_field(weight)));
        for i in 6..9 {
            let v = ts_field(row.get(i)?);
            put(&mut hasher, v.as_deref());
        }
        let by: Option<String> = row.get(9)?;
        put(&mut hasher, by.as_deref());
        hasher.update([RECORD_SEP]);
    }

    Ok(hasher.finalize().into())
}

pub fn compute_digest_hex(conn: &Connection, tenant_id: &str) -> Result<String, VerifyError> {
    let digest = compute_digest(conn, tenant_id)?;
    Ok(hex::encode(digest))
}

pub fn verify_digests_match(local: &str, remote: &str) -> Result<(), VerifyError> {
    if local != remote {
        return Err(VerifyError::DigestMismatch {
            local: local.to_string(),
            remote: remote.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::Connection;

    fn setup_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE memory_nodes (
                id VARCHAR PRIMARY KEY,
                label VARCHAR NOT NULL,
                properties VARCHAR DEFAULT '{}',
                tenant_id VARCHAR NOT NULL,
                memory_id VARCHAR,
                seq BIGINT DEFAULT 0,
                created_at TIMESTAMP DEFAULT now(),
                updated_at TIMESTAMP DEFAULT now(),
                deleted_at TIMESTAMP
            );
            CREATE TABLE memory_edges (
                id VARCHAR PRIMARY KEY,
                source_id VARCHAR NOT NULL,
                target_id VARCHAR NOT NULL,
                relation VARCHAR NOT NULL,
                properties VARCHAR DEFAULT '{}',
                tenant_id VARCHAR NOT NULL,
                weight DOUBLE NOT NULL DEFAULT 1.0,
                created_at TIMESTAMP NOT NULL DEFAULT TIMESTAMP '2025-01-01 00:00:00',
                valid_from TIMESTAMP NOT NULL DEFAULT TIMESTAMP '2025-01-01 00:00:00',
                invalid_at TIMESTAMP,
                invalidated_by VARCHAR,
                seq BIGINT DEFAULT 0,
                deleted_at TIMESTAMP
            );
            "#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_empty_graph_digest_is_deterministic() {
        let conn = setup_test_db();
        let d1 = compute_digest_hex(&conn, "t1").unwrap();
        let d2 = compute_digest_hex(&conn, "t1").unwrap();
        assert_eq!(d1, d2);
    }

    #[test]
    fn test_same_data_same_digest() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n1', 'label1', '{}', 't1')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO memory_edges (id, source_id, target_id, relation, properties, tenant_id) VALUES ('e1', 'n1', 'n1', 'self', '{}', 't1')",
            [],
        ).unwrap();

        let d1 = compute_digest_hex(&conn, "t1").unwrap();
        let d2 = compute_digest_hex(&conn, "t1").unwrap();
        assert_eq!(d1, d2);
    }

    #[test]
    fn test_different_data_different_digest() {
        let conn = setup_test_db();
        let d_empty = compute_digest_hex(&conn, "t1").unwrap();

        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n1', 'label1', '{}', 't1')",
            [],
        ).unwrap();
        let d_with_node = compute_digest_hex(&conn, "t1").unwrap();

        assert_ne!(d_empty, d_with_node);
    }

    #[test]
    fn test_deleted_nodes_excluded() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id, deleted_at) VALUES ('n1', 'label1', '{}', 't1', '2025-01-01')",
            [],
        ).unwrap();

        let d = compute_digest_hex(&conn, "t1").unwrap();
        let d_empty = {
            let conn2 = setup_test_db();
            compute_digest_hex(&conn2, "t1").unwrap()
        };
        assert_eq!(d, d_empty);
    }

    #[test]
    fn test_tenant_isolation() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) VALUES ('n1', 'label1', '{}', 't1')",
            [],
        ).unwrap();

        let d_t1 = compute_digest_hex(&conn, "t1").unwrap();
        let d_t2 = compute_digest_hex(&conn, "t2").unwrap();
        assert_ne!(d_t1, d_t2);
    }

    #[test]
    fn test_verify_match() {
        assert!(verify_digests_match("abc", "abc").is_ok());
        assert!(verify_digests_match("abc", "def").is_err());
    }

    fn edge_state(weight: f64, invalid_at: Option<&str>) -> String {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_edges (id, source_id, target_id, relation, properties, tenant_id, \
             weight, invalid_at) VALUES ('e1', 'a', 'b', 'related_to', '{}', 't1', ?, \
             CAST(? AS TIMESTAMP))",
            params![weight, invalid_at],
        )
        .unwrap();
        compute_digest_hex(&conn, "t1").unwrap()
    }

    #[test]
    fn test_v2_equal_states_hash_equally() {
        assert_eq!(
            edge_state(0.5, Some("2025-02-01 00:00:00")),
            edge_state(0.5, Some("2025-02-01 00:00:00"))
        );
    }

    #[test]
    fn test_v2_weight_drift_changes_digest() {
        let base = edge_state(0.5, None);
        assert_ne!(base, edge_state(0.5 + f64::EPSILON, None));
        assert_ne!(base, edge_state(0.25, None));
    }

    #[test]
    fn test_v2_invalid_at_drift_changes_digest() {
        let open = edge_state(1.0, None);
        let closed = edge_state(1.0, Some("2025-02-01 00:00:00"));
        let closed_later = edge_state(1.0, Some("2025-02-01 00:00:00.000001"));
        assert_ne!(open, closed);
        assert_ne!(closed, closed_later);
    }

    #[test]
    fn test_v2_memory_id_and_null_are_distinguished() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id, memory_id) \
             VALUES ('n1', 'l', '{}', 't1', '')",
            [],
        )
        .unwrap();
        let empty = compute_digest_hex(&conn, "t1").unwrap();
        conn.execute("UPDATE memory_nodes SET memory_id = NULL", [])
            .unwrap();
        assert_ne!(empty, compute_digest_hex(&conn, "t1").unwrap());
    }

    #[test]
    fn test_weight_field_has_17_significant_digits() {
        assert_eq!(weight_field(0.1), "1.0000000000000001e-1");
        assert_eq!(weight_field(1.0), "1.0000000000000000e0");
    }

    #[test]
    fn test_digest_ignores_property_key_order_and_number_form() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO memory_nodes (id, label, properties, tenant_id) \
             VALUES ('n1', 'l', '{\"zeta\":1,\"alpha\":2.0}', 't1')",
            [],
        )
        .unwrap();
        let writer_order = compute_digest_hex(&conn, "t1").unwrap();
        conn.execute(
            "UPDATE memory_nodes SET properties = '{\"alpha\":2,\"zeta\":1}'",
            [],
        )
        .unwrap();
        assert_eq!(writer_order, compute_digest_hex(&conn, "t1").unwrap());
        conn.execute(
            "UPDATE memory_nodes SET properties = '{\"alpha\":3,\"zeta\":1}'",
            [],
        )
        .unwrap();
        assert_ne!(writer_order, compute_digest_hex(&conn, "t1").unwrap());
    }
}
