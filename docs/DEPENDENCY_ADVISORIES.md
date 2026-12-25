# 相依套件弱點

`.github/workflows/advisories.yml` 每週一，以及任何鎖定檔變更時，檢查 Rust 與前端套件。
本機檢查：在 `hivemind-rs/` 執行 `cargo audit`；在各前端目錄執行 `npm audit`。

能在相容範圍內更新的一律更新。下表是暫時忽略的項目（`hivemind-rs/.cargo/audit.toml`），
理由依 2026-12-25 的程式碼確認。

| 編號 | 套件 | 為何不受影響 | 何時重新檢查 |
|---|---|---|---|
| RUSTSEC-2023-0071 | rsa 0.9.10 | 由 `jsonwebtoken` 帶入。Hivemind 只用 HS256 與 EdDSA，沒有 RSA 金鑰 | 使用 `RS*`／`PS*` token，或 `jsonwebtoken` 改用 rsa 0.10 |
| RUSTSEC-2026-0387 | crypto-bigint 0.5.5 | 由 `jsonwebtoken` 的 ES256／ES384 帶入，Hivemind 不使用 | 使用 `ES*` token，或 `jsonwebtoken` 更新 |
| RUSTSEC-2026-0620 | curve25519-dalek 4.1.3 | 問題在 AVX-512 程式碼，只有 nightly 編譯器會編入；CI 與發行都用 stable | 改用 nightly，或 `ed25519-dalek` 可升級 |
| RUSTSEC-2026-0459 | libsqlite3-sys 0.30.1 | 只出現在鎖定檔；`sqlx` 未開啟 sqlite，不會被編譯 | 開啟 `sqlx` 的 sqlite 功能 |

`cargo audit` 另外列出不再維護的套件（例如 `chrono` 與 `unic-*`），它們沒有已知弱點，只提醒、不擋。
