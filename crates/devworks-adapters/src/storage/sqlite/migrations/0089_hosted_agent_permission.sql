-- A human decision remains immutable. Its single native delivery can be consumed or
-- withdrawn independently, in the same transaction that checks the live request.
ALTER TABLE decision_approvals ADD COLUMN hosted_permission_closed TEXT
    CHECK(hosted_permission_closed IS NULL OR (
        operation_kind = 'hosted.claude_tool_permission'
        AND hosted_permission_closed IN ('Consumed','Withdrawn')
    ));
