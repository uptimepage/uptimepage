SET LOCAL lock_timeout = '5s';

-- SHA-256 hex of the raw bearer token, the key a request is resolved by.
-- NULL on a row minted without it, until its token next authenticates.
ALTER TABLE api_tokens ADD COLUMN token_sha256 TEXT UNIQUE;
ALTER TABLE agents ADD COLUMN token_sha256 TEXT UNIQUE;
