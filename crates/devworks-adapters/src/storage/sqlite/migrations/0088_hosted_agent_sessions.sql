-- Human-selected project chats and scoped delegated assignments own their runtime binding.
ALTER TABLE sessions ADD COLUMN hosted_agent_json TEXT
    CHECK(hosted_agent_json IS NULL OR (project_id IS NOT NULL AND json_valid(hosted_agent_json)));
ALTER TABLE sessions ADD COLUMN hosted_native_session_json TEXT
    CHECK(hosted_native_session_json IS NULL OR (
        hosted_agent_json IS NOT NULL AND json_valid(hosted_native_session_json)
        AND length(CAST(hosted_native_session_json AS BLOB)) <= 16384
    ));

-- Only one DevWorks session can own a runtime-assigned conversation.
CREATE UNIQUE INDEX sessions_hosted_native_session
    ON sessions(json_extract(hosted_agent_json, '$.kind'),
                json_extract(hosted_native_session_json, '$.sessionId'))
    WHERE hosted_native_session_json IS NOT NULL;

-- The intent commits before the first external dispatch. A crash or unresolved effect
-- retains the session hold until reconciliation establishes its outcome.
CREATE TABLE hosted_agent_turns (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_id TEXT NOT NULL,
    owner_digest TEXT NOT NULL CHECK(length(owner_digest)=64),
    recorded_bytes INTEGER NOT NULL DEFAULT 0 CHECK(recorded_bytes BETWEEN 0 AND 4194304),
    state TEXT NOT NULL CHECK(state IN ('Started','Completed','Refused','Interrupted','Unresolved')),
    PRIMARY KEY (session_id, turn_id)
) STRICT;
CREATE UNIQUE INDEX hosted_agent_one_unsettled ON hosted_agent_turns(session_id)
    WHERE state IN ('Started','Unresolved');
CREATE TABLE hosted_agent_events (
    session_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 1 AND 8192),
    event_json TEXT NOT NULL CHECK(json_valid(event_json) AND length(CAST(event_json AS BLOB)) <= 65536),
    PRIMARY KEY (session_id, turn_id, ordinal),
    FOREIGN KEY (session_id, turn_id) REFERENCES hosted_agent_turns(session_id, turn_id)
) STRICT;
