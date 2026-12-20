-- Migration 0022 (#1010): drop self-built MCP OAuth 2.1 authorization server tables.
DROP TABLE IF EXISTS oauth_tokens;
DROP TABLE IF EXISTS oauth_authorization_codes;
DROP TABLE IF EXISTS oauth_clients;
