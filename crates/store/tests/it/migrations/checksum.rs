// 迁移校验和与换行无关 / Migration checksum is line-ending agnostic.
use harness_store::{sql_checksum, MIGRATIONS};

#[test]
fn crlf_checkout_has_same_checksum_as_lf() {
    for m in MIGRATIONS {
        let lf = m.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(sql_checksum(&lf), sql_checksum(&crlf), "version {}", m.version);
        // LF 输入的哈希与旧算法一致，已有数据库不受影响 / LF hash equals the legacy raw-byte hash.
        assert_eq!(sql_checksum(&lf), blake3::hash(lf.as_bytes()).to_hex().to_string());
    }
}
