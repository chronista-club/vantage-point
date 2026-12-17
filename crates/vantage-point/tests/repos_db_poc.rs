use vantage_point::db::VpDb;
use vantage_point::repos_file::{RepoEntry, ReposFile};

fn temp_db_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vp-repos-poc-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn connect(dir: &std::path::Path) -> VpDb {
    let db = VpDb::connect_embedded(dir).await.expect("embedded connect");
    db.define_schema().await.expect("schema define");
    db
}

fn sample() -> Vec<RepoEntry> {
    vec![
        RepoEntry {
            name: "vantage-point".into(),
            path: "/repos/vantage-point".into(),
            enabled: None,
            atlas: None,
        },
        RepoEntry {
            name: "creo-memories".into(),
            path: "/repos/creo-memories".into(),
            enabled: Some(false),
            atlas: None,
        },
    ]
}

#[tokio::test]
async fn t1_insert_and_list() {
    let dir = temp_db_dir("t1");
    let db = connect(&dir).await;

    db.import_repos(&sample()).await.unwrap();
    let rows = db.list_repos().await.unwrap();

    assert_eq!(rows.len(), 2, "2 件 insert → 2 件 list");
    assert_eq!(rows[0]["path"].as_str(), Some("/repos/vantage-point"));
    assert_eq!(rows[1]["path"].as_str(), Some("/repos/creo-memories"));

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn t2_export_roundtrip() {
    let dir = temp_db_dir("t2");
    let db = connect(&dir).await;

    db.import_repos(&sample()).await.unwrap();
    let entries = db.export_repos().await.unwrap();
    let kdl = ReposFile { repos: entries }.to_kdl().unwrap();

    assert!(kdl.contains("vantage-point"), "export に repo 名が出る");
    assert!(kdl.contains("creo-memories"));

    let back = ReposFile::from_kdl(&kdl).unwrap();
    assert_eq!(back.repos.len(), 2);
    assert_eq!(back.repos[0].path, "/repos/vantage-point", "順序保持");
    assert_eq!(back.repos[1].enabled, Some(false), "enabled=#false 保持");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn t3_db_loss_recovery_via_export() {
    let dir_a = temp_db_dir("t3a");

    let exported_kdl = {
        let db = connect(&dir_a).await;
        db.import_repos(&sample()).await.unwrap();
        let entries = db.export_repos().await.unwrap();
        let kdl = ReposFile { repos: entries }.to_kdl().unwrap();
        drop(db);
        kdl
    };

    std::fs::remove_dir_all(&dir_a).unwrap();

    let dir_b = temp_db_dir("t3b");
    let db2 = connect(&dir_b).await;
    assert_eq!(
        db2.list_repos().await.unwrap().len(),
        0,
        "DB 消失で repos は失われる（VP-182 が逃げた問題の再現）"
    );

    let recovered = ReposFile::from_kdl(&exported_kdl).unwrap();
    db2.import_repos(&recovered.repos).await.unwrap();
    let rows = db2.list_repos().await.unwrap();

    assert_eq!(
        rows.len(),
        2,
        "export/import backstop で repos 復旧（VP-188 の壁を正面突破）"
    );
    assert_eq!(rows[0]["name"].as_str(), Some("vantage-point"));
    assert_eq!(rows[1]["name"].as_str(), Some("creo-memories"));

    drop(db2);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn b1a_replace_all_removes_stale_and_reorders() {
    let dir = temp_db_dir("b1a");
    let db = connect(&dir).await;

    let three = vec![
        RepoEntry {
            name: "a".into(),
            path: "/r/a".into(),
            enabled: None,
            atlas: None,
        },
        RepoEntry {
            name: "b".into(),
            path: "/r/b".into(),
            enabled: None,
            atlas: None,
        },
        RepoEntry {
            name: "c".into(),
            path: "/r/c".into(),
            enabled: None,
            atlas: None,
        },
    ];
    db.import_repos(&three).await.unwrap();
    assert_eq!(db.list_repos().await.unwrap().len(), 3);

    let two = vec![
        RepoEntry {
            name: "b".into(),
            path: "/r/b".into(),
            enabled: None,
            atlas: None,
        },
        RepoEntry {
            name: "a".into(),
            path: "/r/a".into(),
            enabled: None,
            atlas: None,
        },
    ];
    db.replace_all_repos(&two).await.unwrap();
    let rows = db.list_repos().await.unwrap();

    assert_eq!(rows.len(), 2, "全置換で 3 → 2 件");
    assert!(
        !rows.iter().any(|r| r["name"].as_str() == Some("c")),
        "stale entry (c) が消える"
    );
    assert_eq!(rows[0]["name"].as_str(), Some("b"), "新出現順で ord=0");
    assert_eq!(rows[1]["name"].as_str(), Some("a"), "新出現順で ord=1");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn b1b_replace_all_empty_clears() {
    let dir = temp_db_dir("b1b");
    let db = connect(&dir).await;

    db.import_repos(&sample()).await.unwrap();
    assert_eq!(db.list_repos().await.unwrap().len(), 2);

    db.replace_all_repos(&[]).await.unwrap();
    assert_eq!(db.list_repos().await.unwrap().len(), 0, "空 Vec で全消し");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn b1c_replace_all_dup_path_last_wins() {
    let dir = temp_db_dir("b1c");
    let db = connect(&dir).await;

    let dups = vec![
        RepoEntry {
            name: "first".into(),
            path: "/r/same".into(),
            enabled: None,
            atlas: None,
        },
        RepoEntry {
            name: "second".into(),
            path: "/r/same".into(),
            enabled: None,
            atlas: None,
        },
    ];
    db.replace_all_repos(&dups).await.unwrap();
    let rows = db.list_repos().await.unwrap();

    assert_eq!(rows.len(), 1, "path UNIQUE で 1 件に集約");
    assert_eq!(
        rows[0]["name"].as_str(),
        Some("second"),
        "後勝ち (upsert ON DUPLICATE KEY UPDATE)"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn b2_replace_all_roundtrip_via_kdl() {
    let dir = temp_db_dir("b2");
    let db = connect(&dir).await;

    db.import_repos(&sample()).await.unwrap();
    let kdl = ReposFile {
        repos: db.export_repos().await.unwrap(),
    }
    .to_kdl()
    .unwrap();

    let back = ReposFile::from_kdl(&kdl).unwrap();
    db.replace_all_repos(&back.repos).await.unwrap();

    let again = db.export_repos().await.unwrap();
    assert_eq!(again.len(), 2, "round-trip で件数保持");
    assert_eq!(again[0].path, "/repos/vantage-point", "順序保持");
    assert_eq!(again[1].enabled, Some(false), "enabled=#false 保持");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
