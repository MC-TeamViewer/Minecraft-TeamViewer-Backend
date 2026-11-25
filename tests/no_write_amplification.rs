//! 写放大回归:同一批标签按 400 s 间隔重复上报 6 轮,delta 增长必须恒等于玩家数。
//!
//! 修复前 delta 随轮次线性放大(实测 6 轮 64 玩家 = 384 条);
//! 修复后只为首轮付一次写入成本(64 条)。
//! 需要 `TEAMVIEWER_REPLICA_DB` 指向库副本。

use std::path::PathBuf;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use teamviewrelay_rust::proto::teamviewer::v1::TabPlayerEntry;
use teamviewrelay_rust::tab_history::TabHistoryStore;

fn replica_path() -> Option<PathBuf> {
    let raw = std::env::var("TEAMVIEWER_REPLICA_DB").ok()?;
    let path = PathBuf::from(raw);
    path.is_file().then_some(path)
}

#[tokio::test]
async fn identical_reports_delta_growth() {
    let Some(source) = replica_path() else {
        eprintln!("跳过:未设置 TEAMVIEWER_REPLICA_DB");
        return;
    };
    let scratch = std::env::temp_dir().join(format!("tv-ab-{}.db", std::process::id()));
    std::fs::copy(&source, &scratch).expect("复制副本");

    let db = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&scratch)
                .create_if_missing(false),
        )
        .await
        .expect("open");
    let store = TabHistoryStore::new(db.clone());
    store.initialize().await.expect("init");

    // 用全新房间建立干净基线:避免真实房间已存的 player_json 触发
    // display_label_quality 保护(简化条目质量更低会被跳过)。
    let room = "ab-probe-room";
    let players: Vec<TabPlayerEntry> = (0..64)
        .map(|index| TabPlayerEntry {
            uuid: Some(format!("00000000-0000-0000-0000-{:012x}", index + 1)),
            name: Some(format!("Probe{index}")),
            ..Default::default()
        })
        .collect();

    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tab_history_deltas")
        .fetch_one(&db)
        .await
        .unwrap();

    let base = 1_800_000_000_000_i64;
    for round in 1..=6 {
        store
            .upsert_players(room, &players, base + round * 400_000)
            .await
            .expect("upsert");
    }

    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tab_history_deltas")
        .fetch_one(&db)
        .await
        .unwrap();
    let revisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tab_history_revisions")
        .fetch_one(&db)
        .await
        .unwrap();

    println!(
        "回归结果: 房间={room} 玩家={} deltas 增长={} revisions 总数={}",
        players.len(),
        after - before,
        revisions
    );

    // 修复语义:同一批标签重复上报 N 轮,只为「首次观测」付一次写入成本,
    // 增长量恒等于玩家数,与轮次无关。修复前该值会随轮次线性放大
    // (实测旧代码 6 轮 = 384 条,即每轮 64 条)。
    assert_eq!(
        after - before,
        players.len() as i64,
        "重复上报 N 轮应只产生「玩家数」条 delta,而不是「玩家数 × 轮数」条"
    );

    db.close().await;
    let _ = std::fs::remove_file(&scratch);
}
