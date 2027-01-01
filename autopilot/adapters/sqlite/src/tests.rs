use crate::codec::{decode_timestamp, encode_timestamp, i64_to_u64, u64_to_i64};
use crate::{DEFAULT_BUSY_TIMEOUT_MS, SCHEMA_VERSION, SqliteTicketStore};
use chrono::{TimeZone, Utc};
use remoteops_autopilot_core::StoreError;
use tempfile::tempdir;

#[test]
fn live_disk_connection_enforces_required_pragmas() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pragmas.sqlite3");
    let store = SqliteTicketStore::open(&db_path).expect("open disk store");

    store
        .with_conn(|conn| {
            let fk: i64 = conn
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))
                .expect("foreign_keys");
            assert_eq!(fk, 1, "PRAGMA foreign_keys 必须为 ON");

            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("journal_mode");
            assert!(journal_mode.eq_ignore_ascii_case("wal"));

            let sync_mode: i64 = conn
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .expect("synchronous");
            assert_eq!(sync_mode, 1, "PRAGMA synchronous=NORMAL 对应值 1");

            let busy_timeout: i64 = conn
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .expect("busy_timeout");
            assert_eq!(
                busy_timeout,
                i64::try_from(DEFAULT_BUSY_TIMEOUT_MS).expect("i64")
            );

            let user_version: u32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .expect("user_version");
            assert_eq!(user_version, SCHEMA_VERSION);
            Ok(())
        })
        .expect("pragma check");
}

#[test]
fn codec_timestamp_ordering_and_integer_range_checks() {
    let t_exact = Utc
        .with_ymd_and_hms(2027, 1, 1, 10, 0, 0)
        .single()
        .expect("t_exact");
    let t_nanos = Utc
        .with_ymd_and_hms(2027, 1, 1, 10, 0, 0)
        .single()
        .expect("t_nanos")
        + chrono::Duration::nanoseconds(123_456_789);

    let s_exact = encode_timestamp(t_exact);
    let s_nanos = encode_timestamp(t_nanos);
    assert!(
        s_exact < s_nanos,
        "固定 9 位小数秒编码必须保证文本序与时间序一致：{s_exact} vs {s_nanos}"
    );
    assert_eq!(decode_timestamp(&s_exact, "test").expect("decode"), t_exact);
    assert_eq!(decode_timestamp(&s_nanos, "test").expect("decode"), t_nanos);

    let overflow: StoreError = u64_to_i64(u64::MAX, "test_field")
        .expect_err("u64::MAX exceeds SQLite i64")
        .into();
    assert!(matches!(overflow, StoreError::InvalidState(_)));

    let negative: StoreError = i64_to_u64(-1, "test_field")
        .expect_err("negative integer rejected")
        .into();
    assert!(matches!(negative, StoreError::Backend(_)));
}
