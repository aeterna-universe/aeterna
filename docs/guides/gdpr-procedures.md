# GDPR Compliance Procedures

## Overview

Aeterna provides built-in functionality to comply with the General Data Protection Regulation (GDPR). This guide describes the operational procedures for managing user data requests.

## Request Intake

All GDPR requests must be recorded with:
- **Requester Name and User ID**
- **Tenant ID**
- **Type of Request** (Right to be Forgotten, Data Export, Consent Revocation)
- **Request Date**

### SLA Targets

Aeterna aims to complete all GDPR requests within **30 days**, as required by the regulation.

## Procedures

Both requests are served by the API and act in the tenant the caller works in
(`X-Tenant-ID`); they need TenantAdmin of that tenant or PlatformAdmin. `userId`
is the id the user's memories are stamped with (`user_id`).

### 1. Right-to-be-Forgotten (Deletion)

`POST /api/v1/admin/gdpr/erase` with `{"userId": "<id>"}` deletes, in one call:

- every vector-store (Qdrant) memory the user wrote, in every layer, together
  with its graph node and compaction state;
- the sync-store rows (`memory_entries`) stamped with the user;
- knowledge items authored by the user (anonymised: the author is removed);
- the user's trajectory history;
- the user's cached Redis keys (when Redis is configured).

The response lists `erasedVectorMemoryIds` and the Postgres result
(`deleted_memory_ids`, counts). A failed call can be repeated: it finds what is
left. Other users' data is never touched.

Erasure stays inside the erasing tenant: it removes the user's roles and
membership of that tenant only, writing a `role_revoked` row to the governance
audit log for each removed role (target: the user's pseudonym, reason
`gdpr_erasure`). Records of other tenants are untouched. The user's identity
row is erased only when the user has no role or membership in any other tenant
and is not homed in another tenant; then audit records that name the user with
no tenant are pseudonymised too. One tenant's erasure never blocks or changes
another tenant's view of the user.

**Step-by-Step**:
1. Verify the requester's identity.
2. Call the erase route for the user.
3. Keep the response with the request record.
4. Backup archives taken before the erasure still hold the user's data; they are
   deleted by the archive retention (`AETERNA_BACKUP_ARCHIVE_RETENTION_DAYS`,
   default 30 days). Delete them earlier from the backup bucket if required.
5. Send a confirmation notice to the requester.

### 2. Data Export (Portability)

`POST /api/v1/admin/gdpr/export` with `{"userId": "<id>"}` returns JSON with
`vector_memories` (without embeddings), `memories` (sync store),
`knowledge_items`, `trajectory_events`, `role_assignments`, consent records and
the audit log.

**Step-by-Step**:
1. Identify the user's `userId` and the tenant.
2. Call the export route.
3. Review the JSON for accuracy.
4. Securely deliver the JSON file to the requester.

### 3. Anonymization

As an alternative to deletion, data can be anonymized to preserve system context without identifying individuals.

**Step-by-Step**:
1. Select the appropriate `AnonymizationStrategy`:
   - `Replace`: Replace identifiers with a fixed value.
   - `Hash`: Use a one-way cryptographic hash.
   - `Redact`: Replace with `[REDACTED]`.
2. Call `anonymize_user_data(tenant_id, user_id, strategy)`.
3. Verify that the user's content is no longer identifiable in search results.

### 4. Consent Management

Aeterna tracks user consent for different data processing purposes (e.g., "training", "sharing", "analytics").

**Procedures**:
- **Record Consent**: Call `record_consent` when a user opt-ins to a new feature or policy.
- **Review Consents**: Periodically audit `gdpr_consents` table to ensure compliance with tenant policies.
- **Revoke Consent**: Call `revoke_consent` immediately upon user request; stop processing the user's data for that purpose.

## Audit Trail

Every GDPR-related action is logged in the `gdpr_audit_logs` table.

**Audit Fields**:
- `tenant_id`
- `user_id`
- `action` (e.g., "export", "delete", "anonymize")
- `resource_type`
- `ip_address`
- `timestamp`

To retrieve a user's audit trail:
```rust
let logs = gdpr_storage.get_audit_logs(tenant_id, user_id, start_date, end_date).await?;
```

## Security & Privacy

- **Encryption**: All GDPR-related tables are protected by the same encryption-at-rest and field-level encryption policies as the core data.
- **Access Control**: Only users with the **Admin** or **DPO (Data Protection Officer)** role can execute GDPR operations.
- **Isolation**: Row Level Security (RLS) ensures that GDPR operations are strictly isolated to the specific `tenant_id`.
