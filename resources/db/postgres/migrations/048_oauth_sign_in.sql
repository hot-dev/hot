-- Sign-in to MCP services with a Hot account (OAuth 2.1).

-- Clients that registered themselves (RFC 7591). A client that publishes its
-- own metadata document has no row: its ID is the document's URL.
CREATE TABLE hot.oauth_client (
    client_id uuid PRIMARY KEY,
    name text NOT NULL,
    redirect_uris jsonb NOT NULL,
    refreshable boolean NOT NULL,
    created_at timestamp with time zone NOT NULL,
    last_used_at timestamp with time zone
);

-- What a user allowed one client to do: call the tools of one MCP service as
-- them. It holds the hashes of the grant's current code and tokens.
CREATE TABLE hot.oauth_grant (
    grant_id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES hot."user"(user_id) ON DELETE CASCADE,
    org_id uuid NOT NULL REFERENCES hot.org(org_id) ON DELETE CASCADE,
    env_id uuid NOT NULL REFERENCES hot.env(env_id) ON DELETE CASCADE,
    service text NOT NULL,
    resource text NOT NULL,
    client_id text NOT NULL,
    client_name text NOT NULL,
    redirect_uri text NOT NULL,
    refreshable boolean NOT NULL,
    code_hash bytea NOT NULL,
    code_challenge text NOT NULL,
    code_expires_at timestamp with time zone NOT NULL,
    exchanged_at timestamp with time zone,
    access_hash bytea,
    access_expires_at timestamp with time zone,
    -- The access token before the last refresh stays good until it expires.
    previous_access_hash bytea,
    previous_access_expires_at timestamp with time zone,
    refresh_hash bytea,
    -- A refresh token works once. Repeating the last one shortly after gives
    -- the same new tokens again, which rotation_salt makes possible; later it
    -- ends the grant.
    previous_refresh_hash bytea,
    rotation_salt bytea,
    refreshed_at timestamp with time zone,
    expires_at timestamp with time zone NOT NULL,
    revoked_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL,
    last_used_at timestamp with time zone
);
CREATE INDEX oauth_grant_user_idx ON hot.oauth_grant(user_id);
CREATE INDEX oauth_grant_org_idx ON hot.oauth_grant(org_id);
CREATE INDEX oauth_grant_env_idx ON hot.oauth_grant(env_id);
CREATE INDEX oauth_grant_expires_idx ON hot.oauth_grant(expires_at);

ALTER TABLE hot.oauth_client ENABLE ROW LEVEL SECURITY;
ALTER TABLE hot.oauth_client FORCE ROW LEVEL SECURITY;
CREATE POLICY hot_scope_read ON hot.oauth_client FOR SELECT
    USING (hot.scope_bootstrap('authentication') OR hot.scope_maintenance('retention'));
CREATE POLICY hot_scope_insert ON hot.oauth_client FOR INSERT
    WITH CHECK (hot.scope_bootstrap('authentication'));
CREATE POLICY hot_scope_update ON hot.oauth_client FOR UPDATE
    USING (hot.scope_bootstrap('authentication'))
    WITH CHECK (hot.scope_bootstrap('authentication'));
CREATE POLICY hot_scope_delete ON hot.oauth_client FOR DELETE
    USING (hot.scope_maintenance('retention'));

ALTER TABLE hot.oauth_grant ENABLE ROW LEVEL SECURITY;
ALTER TABLE hot.oauth_grant FORCE ROW LEVEL SECURITY;
CREATE POLICY hot_scope_read ON hot.oauth_grant FOR SELECT USING (
    hot.scope_bootstrap('authentication') OR hot.scope_maintenance('retention')
    OR (hot.scope_mode() = 'user'
        AND user_id = NULLIF(current_setting('hot.scope_user', true), '')::uuid));
CREATE POLICY hot_scope_insert ON hot.oauth_grant FOR INSERT
    WITH CHECK (hot.scope_bootstrap('authentication'));
CREATE POLICY hot_scope_update ON hot.oauth_grant FOR UPDATE USING (
    hot.scope_bootstrap('authentication')
    OR (hot.scope_mode() = 'user'
        AND user_id = NULLIF(current_setting('hot.scope_user', true), '')::uuid))
WITH CHECK (
    hot.scope_bootstrap('authentication')
    OR (hot.scope_mode() = 'user'
        AND user_id = NULLIF(current_setting('hot.scope_user', true), '')::uuid));
CREATE POLICY hot_scope_delete ON hot.oauth_grant FOR DELETE
    USING (hot.scope_maintenance('retention'));
