# pg-pool

Singleton PostgreSQL client with deadpool integration.

## TLS / mTLS configuration

TLS is controlled by `[db.tls]` (or `[dbr.tls]`, and `[mtls]` fallback in `server-conf`):

- **Plaintext (`NoTls`)**: omit `[db.tls]` (and `[mtls]`).
- **One-way TLS with system roots (`SslMode::Require`)**: declare an empty `[db.tls]` section. Connections require TLS and verify the server against the OS root store.
  ```toml
  [db.tls]
  ```
- **One-way TLS with a custom CA (`SslMode::Require`)**: set `ca` under `[db.tls]`. Only the certificates in `ca` are trusted (OS roots are not appended).
  ```toml
  [db.tls]
  ca = "/path/to/ca.crt"
  ```
- **Mutual TLS (`SslMode::Require`)**: set `ca`, `cert`, and `key` (or inherit them from `[mtls]`). `cert` may contain a full PEM chain (leaf followed by intermediates), and PEM files are reloaded on each new physical connection.
- **Hostname verification**: `db.tls_verify_host` defaults to `true`. Setting `tls_verify_host = false` skips hostname verification while still verifying the certificate chain against the configured trust roots.
