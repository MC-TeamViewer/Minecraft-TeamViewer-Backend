//! 针对真实生产库副本的回归验证。
//!
//! 需要环境变量 `TEAMVIEWER_REPLICA_DB` 指向一份 `teamviewer-admin.db` 副本;
//! 未设置时整组测试跳过(不失败)。
//!
//! 目的:证明「标签未变时重复上报」不再产生任何 delta 增长,
//! 且 `prune()` 在真实数据上不会误删当前标签与 head revision。

use std::path::PathBuf;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use teamviewrelay_rust::proto::teamviewer::v1::TabPlayerEntry;
use teamviewrelay_rust::tab_history::TabHistoryStore;

fn replica_path() -> Option<PathBuf> {
    let raw = std::env::var("TEAMVIEWER_REPLICA_DB").ok()?;
    let path = PathBuf::from(raw);
    path.is_file().then_some(path)
}

async fn open_replica() -> Option<(PathBuf, sqlx::SqlitePool)> {
    // 复制到独立临时文件,避免并发测试互相踩踏,也保留原始副本可重复运行。
    let source = replica_path()?;
    let scratch = std::env::temp_dir().join(format!(
        "tv-replica-{}-{:?}.db",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::copy(&source, &scratch).expect("复制副本");
    let options = SqliteConnectOptions::new()
        .filename(&scratch)
        .create_if_missing(false);
    let db = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("open replica");
    Some((scratch, db))
}

async fn scalar(db: &sqlx::SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(db)
        .await
        .unwrap_or(-1)
}

#[tokio::test]
async fn repeated_identical_reports_do_not_grow_deltas() {
    let Some((path, db)) = open_replica().await else {
        eprintln!("跳过:未设置 TEAMVIEWER_REPLICA_DB");
        return;
    };
    let store = TabHistoryStore::new(db.clone());
    store.initialize().await.expect("initialize");
    store.set_observation_interval_sec(300);

    let deltas_before = scalar(&db, "SELECT COUNT(*) FROM tab_history_deltas").await;
    let revisions_before = scalar(&db, "SELECT COUNT(*) FROM tab_history_revisions").await;

    // 取真实库里的一个房间与其全部玩家,原样重复上报多轮(跨过 300 s 间隔)。
    let room: String = sqlx::query_scalar(
        "SELECT room_code FROM tab_history_heads ORDER BY record_count DESC LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .expect("房间存在");
    let names: Vec<(String, String)> = sqlx::query_as(
        "SELECT player_uuid, normalized_name FROM tab_history_entries WHERE room_code = ?",
    )
    .bind(&room)
    .fetch_all(&db)
    .await
    .expect("读取玩家");
    assert!(!names.is_empty(), "样本房间应包含玩家");

    let players: Vec<TabPlayerEntry> = names
        .iter()
        .map(|(uuid, name)| TabPlayerEntry {
            uuid: Some(uuid.clone()),
            name: Some(name.clone()),
            ..Default::default()
        })
        .collect();

    let base = 1_800_000_000_000_i64; // 稳定基准时间
    for round in 1..=6 {
        // 每轮间隔 400 s,必然越过 300 s 观测节流阈值
        store
            .upsert_players(&room, &players, base + round * 400_000)
            .await
            .expect("重复上报");
    }

    let deltas_after = scalar(&db, "SELECT COUNT(*) FROM tab_history_deltas").await;
    let revisions_after = scalar(&db, "SELECT COUNT(*) FROM tab_history_revisions").await;

    println!(
        "房间={room} 玩家数={} deltas {deltas_before}->{deltas_after} revisions {revisions_before}->{revisions_after}",
        players.len()
    );
    assert_eq!(
        deltas_after, deltas_before,
        "标签未变的重复上报不得新增任何 delta"
    );
    assert_eq!(
        revisions_after, revisions_before,
        "标签未变的重复上报不得新增 revision 行"
    );

    // 清理临时库文件
    drop(store);
    db.close().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn prune_keeps_head_and_current_entries() {
    let Some((path, db)) = open_replica().await else {
        eprintln!("跳过:未设置 TEAMVIEWER_REPLICA_DB");
        return;
    };
    let store = TabHistoryStore::new(db.clone());
    store.initialize().await.expect("initialize");

    let entries_before = scalar(&db, "SELECT COUNT(*) FROM tab_history_entries").await;
    let heads_before = scalar(&db, "SELECT COUNT(*) FROM tab_history_heads").await;

    // 按生产配置清理:标签 400 天、增量 30 天。
    // 真实库里所有 delta 都已超过 30 天,因此应被清空。
    let report = store.prune(400, 30).await.expect("prune");
    println!("prune 报告: {report:?}");

    let entries_after = scalar(&db, "SELECT COUNT(*) FROM tab_history_entries").await;
    let heads_after = scalar(&db, "SELECT COUNT(*) FROM tab_history_heads").await;
    let deltas_after = scalar(&db, "SELECT COUNT(*) FROM tab_history_deltas").await;

    assert_eq!(entries_after, entries_before, "400 天保留期内不得删除标签");
    assert_eq!(heads_after, heads_before, "head 行必须保留");
    assert_eq!(deltas_after, 0, "超过 30 天的增量应被清空");

    // 每个房间的 head revision 行仍需存在,否则 sync 基线校验失效
    let missing: i64 = scalar(
        &db,
        "SELECT COUNT(*) FROM tab_history_heads h WHERE NOT EXISTS (\
         SELECT 1 FROM tab_history_revisions r \
         WHERE r.room_code = h.room_code AND r.revision = h.revision)",
    )
    .await;
    assert_eq!(missing, 0, "每个 head revision 都必须保留对应 revisions 行");

    drop(store);
    db.close().await;
    let _ = std::fs::remove_file(&path);
}
