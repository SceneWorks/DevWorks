-- The host projects registered manifests into the same catalog every picker and tier reads.
-- The connection has no transport credentials. Each upstream name is the exact local identity.
-- Users on a previous schema could have chosen the default connection ID themselves.
WITH RECURSIVE candidate(id,n) AS (
    VALUES('embedded-local',0)
    UNION ALL SELECT 'embedded-local-' || (n+1), n+1 FROM candidate
    WHERE EXISTS(SELECT 1 FROM router_connections WHERE id=candidate.id)
       OR EXISTS(SELECT 1 FROM provider_connection_identities WHERE id=candidate.id)
)
INSERT INTO router_connections(id,name,profile,endpoint,enabled,credential_revision,lifecycle,
    revision,created_at,updated_at,local_free,account_revision,state_reason)
SELECT id,'Embedded local models','EmbeddedLocal','embedded-local',1,0,'Connected',1,0,0,1,1,'RegisteredLocalSnapshots'
FROM candidate ORDER BY n DESC LIMIT 1;
INSERT INTO provider_connection_identities(id,account_revision) SELECT id,1 FROM router_connections WHERE profile='EmbeddedLocal' AND state_reason='RegisteredLocalSnapshots';

CREATE TRIGGER project_local_snapshot AFTER UPDATE ON local_snapshots BEGIN
    INSERT INTO router_models(id,display_name,endpoint_profile,upstream_model_id,enabled,
        efforts_json,image_input,tools,context_tokens,position,revision,updated_at,connection_id)
    SELECT NEW.identity,
        coalesce(json_extract(NEW.pin_json,'$.publisherRepository'),'Local snapshot') || ' ' ||
            upper(coalesce(json_extract(NEW.pin_json,'$.build'),'')) || ' (' ||
            coalesce(json_extract(NEW.pin_json,'$.backend'),'local') || ')',
        'EmbeddedLocal', NEW.identity,
        NEW.enabled=1 AND NEW.state='ready' AND coalesce(json_extract(NEW.capabilities_json,'$.contextTokens'),0)>0,
        coalesce(json_extract(NEW.capabilities_json,'$.efforts'),'[]'),
        coalesce(json_extract(NEW.capabilities_json,'$.imageInput'),0),
        coalesce(json_extract(NEW.capabilities_json,'$.tools'),0),
        json_extract(NEW.capabilities_json,'$.contextTokens'),100000,1,0,c.id
    FROM router_connections c WHERE c.profile='EmbeddedLocal' AND c.state_reason='RegisteredLocalSnapshots'
    ON CONFLICT(id) DO UPDATE SET enabled=excluded.enabled,efforts_json=excluded.efforts_json,
        image_input=excluded.image_input,tools=excluded.tools,context_tokens=excluded.context_tokens,
        revision=router_models.revision+1
    WHERE router_models.endpoint_profile=excluded.endpoint_profile AND router_models.connection_id=excluded.connection_id
        AND (router_models.enabled,router_models.efforts_json,router_models.image_input,
           router_models.tools,router_models.context_tokens)
       IS NOT (excluded.enabled,excluded.efforts_json,excluded.image_input,excluded.tools,excluded.context_tokens);
    UPDATE router_connections SET discovered_json=(
        SELECT json_group_array(json_object('id',id,'contextTokens',context_tokens)) FROM
            (SELECT id,context_tokens FROM router_models WHERE connection_id=router_connections.id AND enabled=1 ORDER BY id)
    ) WHERE profile='EmbeddedLocal' AND state_reason='RegisteredLocalSnapshots';
END;
CREATE TRIGGER register_local_snapshot AFTER INSERT ON local_snapshots BEGIN
    UPDATE local_snapshots SET state=NEW.state WHERE identity=NEW.identity;
END;
UPDATE local_snapshots SET state=state;

CREATE TABLE router_pins_new (
    session_id TEXT PRIMARY KEY CHECK (length(session_id) BETWEEN 1 AND 128),
    pin_id TEXT NOT NULL UNIQUE CHECK (length(pin_id) BETWEEN 1 AND 128),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 128),
    connection_id TEXT NOT NULL CHECK (length(connection_id) BETWEEN 1 AND 128),
    intent_json TEXT NOT NULL CHECK (json_valid(intent_json) AND json_type(intent_json) = 'object'),
    requested_effort TEXT NOT NULL CHECK (
        requested_effort IN ('Default', 'Minimal', 'Low', 'Medium', 'High', 'XHigh', 'Max')
    ),
    effective_effort TEXT NOT NULL CHECK (
        effective_effort IN ('Default', 'Minimal', 'Low', 'Medium', 'High', 'XHigh', 'Max')
    ),
    capabilities_json TEXT NOT NULL CHECK (
        json_valid(capabilities_json) AND json_type(capabilities_json) = 'array'
    ),
    replaced_pin_id TEXT CHECK (replaced_pin_id IS NULL OR length(replaced_pin_id) BETWEEN 1 AND 128),
    reason TEXT NOT NULL CHECK (
        reason IN ('Initial', 'Failover', 'SelectionChanged', 'EffortChanged', 'ConnectionChanged')
    ),
    updated_at INTEGER NOT NULL CHECK (updated_at >= 0),
    upstream_model_id TEXT CHECK(upstream_model_id IS NULL OR length(upstream_model_id) BETWEEN 1 AND 4096),
    endpoint_profile TEXT CHECK(endpoint_profile IS NULL OR endpoint_profile IN (
        'OpenAiResponses','CodexSubscriptionResponses','AnthropicMessages','ClaudeSubscriptionMessages',
        'OpenRouterChat','CompatibleChat','Embedding','EmbeddedLocal'
    )),
    identity_origin TEXT NOT NULL DEFAULT 'Unknown' CHECK(identity_origin IN ('Unknown','Resolved','Migration25CurrentCatalog')),
    -- An explicit effort can never silently change (ROUTE-20).
    CHECK (requested_effort = 'Default' OR requested_effort = effective_effort)
) STRICT;
INSERT INTO router_pins_new SELECT session_id,pin_id,revision,model_id,connection_id,intent_json,
    requested_effort,effective_effort,capabilities_json,replaced_pin_id,reason,updated_at,
    upstream_model_id,endpoint_profile,identity_origin FROM router_pins;
DROP TABLE router_pins;
ALTER TABLE router_pins_new RENAME TO router_pins;

-- Keep the disclosure boundary independently of normal route selection and attempt settlement.
CREATE TABLE protected_model_routes (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    revision INTEGER NOT NULL CHECK(revision>0),
    local_pin_json TEXT CHECK(local_pin_json IS NULL OR json_valid(local_pin_json)),
    destination_json TEXT CHECK(destination_json IS NULL OR json_valid(destination_json))
) STRICT;
CREATE INDEX IF NOT EXISTS assignment_session_parent ON assignments(session_id,parent_id);
INSERT INTO protected_model_routes(session_id,revision,local_pin_json)
    SELECT session_id,1,json_object('pin',pin_id,'model',model_id,'connection',connection_id,'intent',json(intent_json)) FROM router_pins WHERE endpoint_profile='EmbeddedLocal';
CREATE TRIGGER protect_initial_local_pin AFTER INSERT ON router_pins
WHEN NEW.endpoint_profile='EmbeddedLocal' BEGIN
    INSERT INTO protected_model_routes(session_id,revision,local_pin_json)
    VALUES(NEW.session_id,1,json_object('pin',NEW.pin_id,'model',NEW.model_id,'connection',NEW.connection_id,'intent',json(NEW.intent_json)))
    ON CONFLICT(session_id) DO UPDATE SET local_pin_json=excluded.local_pin_json,destination_json=NULL,revision=revision+1;
END;
CREATE TRIGGER protect_replaced_local_pin AFTER UPDATE ON router_pins
WHEN NEW.endpoint_profile='EmbeddedLocal' AND (OLD.endpoint_profile IS NOT NEW.endpoint_profile
    OR OLD.pin_id!=NEW.pin_id) BEGIN
    INSERT INTO protected_model_routes(session_id,revision,local_pin_json)
    VALUES(NEW.session_id,1,json_object('pin',NEW.pin_id,'model',NEW.model_id,'connection',NEW.connection_id,'intent',json(NEW.intent_json)))
    ON CONFLICT(session_id) DO UPDATE SET local_pin_json=excluded.local_pin_json,destination_json=NULL,revision=revision+1;
END;
CREATE TABLE protected_route_dispatches (
    approval_id TEXT PRIMARY KEY REFERENCES decision_approvals(id)
) STRICT;

CREATE TABLE protected_attempt_routes (
    attempt_id TEXT PRIMARY KEY REFERENCES usage_attempts(attempt_id),
    lineage_sha256 TEXT NOT NULL CHECK(length(lineage_sha256)=64)
) STRICT;
