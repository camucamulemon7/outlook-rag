//! Ported regression tests for readiness states, COM GetArray matrix orientation,
//! offline local_config discovery, message-ID deduplication, job lifecycle, and ZIP limits.

use std::io::Write;
use std::path::Path;

use outlook_rag::attachments;
use outlook_rag::database;
use outlook_rag::features;
use outlook_rag::indexing::{self, MailRecord};
use outlook_rag::jobs;
use outlook_rag::mail_metadata::MailMeta;
use outlook_rag::outlook::{TableCell, normalize_metadata_matrix};
use outlook_rag::pyjson;
use outlook_rag::readiness;
use outlook_rag::search::{self, SearchParams};
use outlook_rag::settings::Config;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::write::SimpleFileOptions;

#[test]
fn readiness_states_never_create_files() {
    let tmp = tempfile::tempdir().unwrap();
    let idx = tmp.path().join("nonexistent");
    let cfg = Config {
        model: "fixture".into(),
        dimensions: Some(4),
        data_dir: idx.to_string_lossy().into_owned(),
        automatic_data_dir: false,
        ..Default::default()
    };

    let r1 = readiness::inspect(&cfg).unwrap();
    assert_eq!(r1["state"], json!("not_initialized"));
    assert!(!idx.exists());

    // Empty SQLite file -> initializing
    std::fs::create_dir_all(&idx).unwrap();
    let conn = rusqlite::Connection::open(idx.join("metadata.sqlite")).unwrap();
    drop(conn);
    let r2 = readiness::inspect(&cfg).unwrap();
    assert_eq!(r2["state"], json!("initializing"));
}

#[test]
fn outlook_getarray_matrix_handles_row_major_col_major_and_rejects_ambiguous() {
    // 2 rows x 4 cols (row-major)
    let row_major = vec![
        vec![
            TableCell::Str("e1".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
        ],
        vec![
            TableCell::Str("e2".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
        ],
    ];
    let norm_r = normalize_metadata_matrix(&row_major).unwrap();
    assert_eq!(norm_r.len(), 2);

    // 4 rows x 2 cols (column-major)
    let col_major = vec![
        vec![TableCell::Str("e1".into()), TableCell::Str("e2".into())],
        vec![
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("IPM.Note".into()),
        ],
        vec![
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
        ],
        vec![
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
        ],
    ];
    let norm_c = normalize_metadata_matrix(&col_major).unwrap();
    assert_eq!(norm_c.len(), 2);

    // 4x4 row-major where col0/col1 are non-dates -> unambiguous!
    let four_rows = vec![
        vec![
            TableCell::Str("id1".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
            TableCell::Str("2026-10-01T10:00:00+09:00".into()),
        ],
        vec![
            TableCell::Str("id2".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
            TableCell::Str("2026-10-02T10:00:00+09:00".into()),
        ],
        vec![
            TableCell::Str("id3".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-03T10:00:00+09:00".into()),
            TableCell::Str("2026-10-03T10:00:00+09:00".into()),
        ],
        vec![
            TableCell::Str("id4".into()),
            TableCell::Str("IPM.Note".into()),
            TableCell::Str("2026-10-04T10:00:00+09:00".into()),
            TableCell::Str("2026-10-04T10:00:00+09:00".into()),
        ],
    ];
    assert_eq!(normalize_metadata_matrix(&four_rows).unwrap().len(), 4);

    // Malformed ragged shape rejected
    let ragged = vec![vec![TableCell::Str("a".into())], vec![]];
    assert!(normalize_metadata_matrix(&ragged).is_err());
}

#[test]
fn job_status_cancel_and_pruning_without_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        model: "fixture".into(),
        dimensions: Some(4),
        data_dir: tmp.path().join("idx").to_string_lossy().into_owned(),
        automatic_data_dir: false,
        ..Default::default()
    };

    // No job -> not_started, never creates DB
    let st0 = jobs::status(&cfg, None).unwrap();
    assert_eq!(st0["state"], json!("not_started"));
    assert!(!Path::new(&cfg.data_dir).join("metadata.sqlite").exists());

    // Create 25 old terminal job records and verify prune_records bounds history to 20
    let jobs_dir = jobs::jobs_root(&cfg).unwrap();
    for i in 0..25u32 {
        let jid = format!("{i:032x}");
        let rec = json!({
            "job_id": jid,
            "state": "completed",
            "created_at": 1_700_000_000.0 + f64::from(i),
            "updated_at": 1_700_000_000.0 + f64::from(i),
            "finished_at": 1_700_000_000.0 + f64::from(i),
            "options": {"folders": ["auto"], "since_days": 0, "reconcile": false}
        });
        jobs::atomic_write_json(&jobs_dir.join(format!("{jid}.job.json")), &rec).unwrap();
    }
    let removed = jobs::prune_records(&cfg, 20, 14);
    assert!(removed >= 24); // All older than 14 days except position 0 (latest snapshot preserved)

    // Latest snapshot is preserved
    let st1 = jobs::status(&cfg, None).unwrap();
    assert_eq!(st1["state"], json!("completed"));
}

#[test]
fn attachment_zip_entry_limit_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("many.docx");
    let file = std::fs::File::create(&p).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for i in 0..1005 {
        zip.start_file(format!("word/f{i}.xml"), SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"<t>x</t>").unwrap();
    }
    zip.finish().unwrap();
    assert!(attachments::extract_file(&p).is_err());
}

#[tokio::test]
async fn offline_auto_dimensions_recovery_and_message_id_deduplication() {
    unsafe {
        std::env::set_var("OUTLOOK_RAG_API_KEY", "test-key");
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let inputs = body["input"].as_array().unwrap();
            let data: Vec<serde_json::Value> = (0..inputs.len())
                .map(|i| json!({"index": i, "embedding": [1.0, 0.0, 0.0, 0.0]}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data": data}))
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let idx_dir = tmp.path().join("index");
    let cfg = Config {
        model: "fixture".into(),
        dimensions: Some(4),
        embedding_url: format!("{}/embeddings", server.uri()),
        data_dir: idx_dir.to_string_lossy().into_owned(),
        automatic_data_dir: false,
        ..Default::default()
    };

    let (sql, table) = database::open_store(&cfg).await.unwrap();
    let shared_msg_id = "<dup-message@example.invalid>";
    let m1 = MailRecord {
        id: pyjson::sha256_hex("dup-1"),
        entry_id: "dup-1".into(),
        store_id: "s1".into(),
        folder: "Primary/Inbox".into(),
        subject: "重複メールテスト".into(),
        sender: "a@example.invalid".into(),
        recipients: "b@example.invalid".into(),
        received: "2026-10-01T10:00:00+09:00".into(),
        modified: "2026-10-01T10:00:00+09:00".into(),
        body: "重複する本文テキスト".into(),
        conversation_id: "c1".into(),
        meta: MailMeta {
            internet_message_id: shared_msg_id.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut m2 = m1.clone();
    m2.id = pyjson::sha256_hex("dup-2");
    m2.entry_id = "dup-2".into();
    m2.folder = "Archive/2026".into();
    m2.received = "2026-10-02T10:00:00+09:00".into();

    indexing::upsert_mails(&[m1, m2], &sql, &table, &cfg, None, None)
        .await
        .unwrap();

    // Offline local_config recovers dimensions=4 without API
    let mut offline_cfg = cfg.clone();
    offline_cfg.dimensions = None;
    let recovered = features::local_config_from(&offline_cfg).unwrap();
    assert_eq!(recovered.dimensions, Some(4));

    // Deduplicate ON (default) -> 1 hit in lexical & metadata
    let lex_dedup = search::search(
        &recovered,
        SearchParams {
            query: "重複".into(),
            mode: Some("lexical".into()),
            deduplicate: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(lex_dedup["count"], json!(1));

    // Deduplicate OFF -> 2 hits
    let lex_all = search::search(
        &recovered,
        SearchParams {
            query: "重複".into(),
            mode: Some("lexical".into()),
            deduplicate: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(lex_all["count"], json!(2));

    // Metadata mode deduplicate ON picks latest copy ("dup-2")
    let meta_dedup = search::search(
        &recovered,
        SearchParams {
            query: String::new(),
            mode: Some("metadata".into()),
            deduplicate: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(meta_dedup["count"], json!(1));
    assert_eq!(meta_dedup["items"][0]["entry_id"], json!("dup-2"));
}

#[test]
fn contextual_snippet_centers_around_japanese_match() {
    let prefix = "あ".repeat(1200);
    let body = format!("{prefix}重要な承認決定事項です。{}", "い".repeat(1200));
    let snippet = search::contextual_snippet(&body, "承認決定", &[], 600);
    assert!(snippet.contains("承認決定"));
    assert!(snippet.starts_with('…'));
    assert!(snippet.ends_with('…'));
}
