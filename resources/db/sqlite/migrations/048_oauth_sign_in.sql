-- Sign-in to MCP services with a Hot account (OAuth 2.1).

-- Clients that registered themselves (RFC 7591). A client that publishes its
-- own metadata document has no row: its ID is the document's URL.
CREATE TABLE oauth_client (
    client_id     blob primary key,
    name          text not null,
    redirect_uris text not null,
    refreshable   integer not null,
    created_at    text not null,
    last_used_at  text
);

-- What a user allowed one client to do: call the tools of one MCP service as
-- them. It holds the hashes of the grant's current code and tokens.
CREATE TABLE oauth_grant (
    grant_id          blob primary key,
    user_id           blob not null references user(user_id) on delete cascade,
    org_id            blob not null references org(org_id) on delete cascade,
    env_id            blob not null references env(env_id) on delete cascade,
    service           text not null,
    resource          text not null,
    client_id         text not null,
    client_name       text not null,
    redirect_uri      text not null,
    refreshable       integer not null,
    code_hash         blob not null,
    code_challenge    text not null,
    code_expires_at   text not null,
    exchanged_at      text,
    access_hash       blob,
    access_expires_at text,
    -- The access token before the last refresh stays good until it expires.
    previous_access_hash       blob,
    previous_access_expires_at text,
    refresh_hash      blob,
    -- A refresh token works once. Repeating the last one shortly after gives
    -- the same new tokens again, which rotation_salt makes possible; later it
    -- ends the grant.
    previous_refresh_hash blob,
    rotation_salt     blob,
    refreshed_at      text,
    expires_at        text not null,
    revoked_at        text,
    created_at        text not null,
    last_used_at      text
);
CREATE INDEX oauth_grant_user_idx ON oauth_grant(user_id);
CREATE INDEX oauth_grant_org_idx ON oauth_grant(org_id);
CREATE INDEX oauth_grant_env_idx ON oauth_grant(env_id);
CREATE INDEX oauth_grant_expires_idx ON oauth_grant(expires_at);
