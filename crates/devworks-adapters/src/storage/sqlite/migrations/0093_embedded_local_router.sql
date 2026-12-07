-- Allow a host-owned embedded connection and its exact snapshot catalog rows.
-- Rebuild without renaming either outgoing table first, preserving foreign-key targets.
-- This migration uses the normal foreign-key-off rebuild path and its post-copy checks.
CREATE TABLE router_connections_new (
    id TEXT PRIMARY KEY CHECK (
        length(id) BETWEEN 1 AND 128 AND id NOT GLOB '*[^A-Za-z0-9_-]*'
    ),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 256),
    profile TEXT NOT NULL CHECK (
        profile IN (
            'OpenAiResponses', 'CodexSubscriptionResponses', 'AnthropicMessages',
            'ClaudeSubscriptionMessages', 'OpenRouterChat', 'CompatibleChat', 'Embedding',
            'SystemOne', 'EmbeddedLocal'
        )
    ),
    endpoint TEXT NOT NULL CHECK (
        (profile = 'EmbeddedLocal' AND endpoint = 'embedded-local')
        OR (profile != 'EmbeddedLocal' AND length(endpoint) BETWEEN 8 AND 4096
            AND (endpoint GLOB 'https://?*' OR endpoint GLOB 'http://?*'))
    ),
    -- A disabled connection keeps its credential and is never routed through.
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    -- OpenRouter constraints: allowed/excluded model patterns, the auto-router cost tier and
    -- the provider-routing object sent with its requests (OpenRouterChat only).
    open_router_json TEXT CHECK (
        open_router_json IS NULL
        OR (json_valid(open_router_json) AND json_type(open_router_json) = 'object')
    ),
    -- One handle belongs to one connection at most.
    credential_ref TEXT UNIQUE CHECK (
        credential_ref IS NULL OR (
            length(credential_ref) BETWEEN 1 AND 128
            AND credential_ref NOT GLOB '*[^A-Za-z0-9_-]*'
        )
    ),
    credential_revision INTEGER NOT NULL CHECK (credential_revision >= 0),
    credential_epoch INTEGER CHECK (credential_epoch IS NULL OR credential_epoch >= 0),
    lifecycle TEXT NOT NULL CHECK (
        lifecycle IN ('Disconnected', 'Connected', 'ReauthenticationRequired', 'Unavailable')
    ),
    state_reason TEXT CHECK (state_reason IS NULL OR length(state_reason) BETWEEN 1 AND 4096),
    account_digest TEXT CHECK (account_digest IS NULL OR length(account_digest) = 64),
    access_expires_at INTEGER CHECK (access_expires_at IS NULL OR access_expires_at >= 0),
    -- The subscription risk acceptance and what it is bound to (all set or all NULL).
    risk_notice_sha256 TEXT CHECK (risk_notice_sha256 IS NULL OR length(risk_notice_sha256) = 64),
    risk_binding TEXT CHECK (risk_binding IS NULL OR length(risk_binding) = 64),
    risk_restore_epoch INTEGER CHECK (risk_restore_epoch IS NULL OR risk_restore_epoch >= 0),
    risk_accepted_by TEXT CHECK (risk_accepted_by IS NULL OR length(risk_accepted_by) BETWEEN 1 AND 128),
    risk_accepted_at INTEGER CHECK (risk_accepted_at IS NULL OR risk_accepted_at >= 0),
    discovered_json TEXT CHECK (
        discovered_json IS NULL OR (json_valid(discovered_json) AND json_type(discovered_json) = 'array')
    ),
    discovered_at INTEGER CHECK (discovered_at IS NULL OR discovered_at >= 0),
    healthy INTEGER CHECK (healthy IS NULL OR healthy IN (0, 1)),
    checked_at INTEGER CHECK (checked_at IS NULL OR checked_at >= 0),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    created_at INTEGER NOT NULL CHECK (created_at >= 0),
    updated_at INTEGER NOT NULL CHECK (updated_at >= 0),
    local_free INTEGER NOT NULL DEFAULT 0 CHECK (local_free IN (0,1)),
    account_revision INTEGER NOT NULL DEFAULT 1 CHECK (account_revision > 0),
    refresh_operation_id TEXT REFERENCES operations(id) DEFAULT NULL,
    CHECK (
        (risk_notice_sha256 IS NULL) = (risk_binding IS NULL)
        AND (risk_notice_sha256 IS NULL) = (risk_restore_epoch IS NULL)
        AND (risk_notice_sha256 IS NULL) = (risk_accepted_by IS NULL)
        AND (risk_notice_sha256 IS NULL) = (risk_accepted_at IS NULL)
    ),
    -- Only the Claude subscription profile carries a risk acceptance.
    CHECK (risk_notice_sha256 IS NULL OR profile = 'ClaudeSubscriptionMessages'),
    CHECK (profile != 'EmbeddedLocal' OR (
        local_free = 1 AND credential_ref IS NULL AND credential_revision = 0
        AND refresh_operation_id IS NULL AND account_digest IS NULL AND access_expires_at IS NULL
    )),
    CHECK ((credential_ref IS NULL) = (credential_epoch IS NULL)),
    CHECK (open_router_json IS NULL OR profile = 'OpenRouterChat')
) STRICT;
INSERT INTO router_connections_new (
    id, name, profile, endpoint, enabled, open_router_json, credential_ref, credential_revision,
    credential_epoch, lifecycle, state_reason, account_digest, access_expires_at, risk_notice_sha256,
    risk_binding, risk_restore_epoch, risk_accepted_by, risk_accepted_at, discovered_json, discovered_at,
    healthy, checked_at, revision, created_at, updated_at, local_free, account_revision, refresh_operation_id
)
SELECT id, name, profile, endpoint, enabled, open_router_json, credential_ref, credential_revision,
    credential_epoch, lifecycle, state_reason, account_digest, access_expires_at, risk_notice_sha256,
    risk_binding, risk_restore_epoch, risk_accepted_by, risk_accepted_at, discovered_json, discovered_at,
    healthy, checked_at, revision, created_at, updated_at, local_free, account_revision, refresh_operation_id
FROM router_connections;
DROP TABLE router_connections;
ALTER TABLE router_connections_new RENAME TO router_connections;

CREATE TRIGGER router_embedding_connection_insert AFTER INSERT ON router_connections
WHEN EXISTS(SELECT 1 FROM router_embedding_candidates WHERE json_extract(body_json,'$.connectionId')=NEW.id)
BEGIN UPDATE router_embedding_inventory SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER router_embedding_connection_update AFTER UPDATE ON router_connections
WHEN EXISTS(SELECT 1 FROM router_embedding_candidates WHERE json_extract(body_json,'$.connectionId')=NEW.id)
BEGIN UPDATE router_embedding_inventory SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER router_embedding_connection_delete AFTER DELETE ON router_connections
WHEN EXISTS(SELECT 1 FROM router_embedding_candidates WHERE json_extract(body_json,'$.connectionId')=OLD.id)
BEGIN UPDATE router_embedding_inventory SET revision=revision+1 WHERE singleton=1; END;

CREATE TABLE router_models_new (
    id TEXT PRIMARY KEY CHECK (
        length(id) BETWEEN 1 AND 128 AND id NOT GLOB '*[^A-Za-z0-9_-]*'
    ),
    display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 256),
    -- SystemOne decision models are never conversational catalog models (ROUTE-18).
    endpoint_profile TEXT NOT NULL CHECK (
        endpoint_profile IN (
            'OpenAiResponses', 'CodexSubscriptionResponses', 'AnthropicMessages',
            'ClaudeSubscriptionMessages', 'OpenRouterChat', 'CompatibleChat', 'Embedding', 'EmbeddedLocal'
        )
    ),
    upstream_model_id TEXT NOT NULL CHECK (length(upstream_model_id) BETWEEN 1 AND 4096),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    -- Declared explicit efforts (never 'Default', which delegates to the provider).
    efforts_json TEXT NOT NULL CHECK (
        json_valid(efforts_json) AND json_type(efforts_json) = 'array'
    ),
    image_input INTEGER NOT NULL CHECK (image_input IN (0, 1)),
    tools INTEGER NOT NULL CHECK (tools IN (0, 1)),
    context_tokens INTEGER CHECK (context_tokens IS NULL OR context_tokens > 0),
    position INTEGER NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    updated_at INTEGER NOT NULL CHECK (updated_at >= 0),
    connection_id TEXT CHECK (
        connection_id IS NULL OR (
            length(connection_id) BETWEEN 1 AND 128 AND connection_id NOT GLOB '*[^A-Za-z0-9_-]*'
        )
    ),
    CHECK (endpoint_profile != 'EmbeddedLocal' OR (
        length(id) = 64 AND id NOT GLOB '*[^a-f0-9]*' AND connection_id IS NOT NULL
    ))
) STRICT;
INSERT INTO router_models_new (
    id, display_name, endpoint_profile, upstream_model_id, enabled, efforts_json, image_input,
    tools, context_tokens, position, revision, updated_at, connection_id
)
SELECT id, display_name, endpoint_profile, upstream_model_id, enabled, efforts_json, image_input,
    tools, context_tokens, position, revision, updated_at, connection_id
FROM router_models;
DROP TABLE router_models;
ALTER TABLE router_models_new RENAME TO router_models;
CREATE INDEX router_models_order ON router_models(position, id);
CREATE INDEX router_models_connection ON router_models(connection_id) WHERE connection_id IS NOT NULL;
