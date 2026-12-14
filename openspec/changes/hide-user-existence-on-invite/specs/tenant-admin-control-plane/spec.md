## ADDED Requirements

### Requirement: Invite And Register Do Not Reveal Accounts Of Other Tenants
The system SHALL answer an invitation or registration of an email that belongs to a user who is not a member of the caller's tenant with the same status code and response fields as for an email that has no account. The system SHALL NOT change that user, SHALL NOT create a membership or a role for them, and SHALL record a pending invitation for the tenant instead.

#### Scenario: Same answer for a known and an unknown email
- **WHEN** a tenant admin invites an email that belongs to a user of another tenant
- **AND** invites an email that has no account
- **THEN** both responses SHALL have the same status code and the same set of fields
- **AND** the user of the other tenant SHALL have no membership and no role in the inviting tenant

#### Scenario: Follow-up calls do not tell the two apart
- **WHEN** the tenant admin reads, lists, or lists the roles of the user id returned for each of the two invitations
- **THEN** each call SHALL succeed for both ids with the same set of fields

### Requirement: A User Of Another Tenant Joins Only By Accepting
The system SHALL let a user list the pending invitations for their own email and accept or decline each. Accepting SHALL create the membership and the invited roles and remove the invitation in one transaction. An invitation SHALL be accepted at most once across all replicas.

#### Scenario: Accept
- **WHEN** the invited user accepts a pending invitation
- **THEN** the user SHALL be a member of the inviting tenant with the invited roles
- **AND** the invitation SHALL no longer exist

#### Scenario: Concurrent accepts
- **WHEN** two replicas receive an accept of the same invitation at once
- **THEN** exactly one SHALL succeed and the membership and roles SHALL exist once

#### Scenario: Decline
- **WHEN** the invited user declines
- **THEN** the invitation SHALL be removed and no membership SHALL exist

### Requirement: Pending Invitations Expire
The system SHALL remove a pending invitation after a configured period (default 30 days), and on tenant purge and on erasure of the invited email.

#### Scenario: Expired invitation
- **WHEN** an invitation is older than the configured period
- **THEN** it SHALL no longer be listed for the tenant or for the invited user
- **AND** accepting it SHALL fail
