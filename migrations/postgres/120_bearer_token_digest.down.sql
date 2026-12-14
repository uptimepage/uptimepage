SET LOCAL lock_timeout = '5s';

ALTER TABLE agents DROP COLUMN IF EXISTS token_sha256;
ALTER TABLE api_tokens DROP COLUMN IF EXISTS token_sha256;
