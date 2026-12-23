-- Passkeys (WebAuthn) as a second factor, next to TOTP. A user has 2FA on
-- when TOTP is enabled or at least one passkey exists.
CREATE TABLE user_passkeys (
    id           BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    user_id      BIGINT       NOT NULL,
    -- SHA-256 (hex) of the credential ID, which itself can be 1023 bytes.
    cred_hash    CHAR(64)     NOT NULL,
    -- Host name the passkey belongs to; browsers only offer it there.
    rp_id        VARCHAR(255) NOT NULL,
    name         VARCHAR(64)  NOT NULL,
    -- webauthn-rs Passkey as JSON: public key, counter, flags. No secrets.
    credential   TEXT         NOT NULL,
    created_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_used_at DATETIME     NULL,
    UNIQUE KEY uq_user_passkeys_cred (cred_hash),
    KEY idx_user_passkeys_user (user_id),
    CONSTRAINT fk_user_passkeys_user FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
