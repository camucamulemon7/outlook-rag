//! Core pipeline integration tests: settings, paths, text/Sudachi, embeddings,
//! database publication, doctor, rebuild-vectors, backup-index, and restore-index.

use std::path::Path;

use outlook_rag::database;
use outlook_rag::embeddings;
use outlook_rag::indexing::{self, MailRecord};
use outlook_rag::mail_metadata::MailMeta;
use outlook_rag::paths;
use outlook_rag::pyjson;
use outlook_rag::settings::{self, Config};
use outlook_rag::storage;
use outlook_rag::text;
use serde_json::{Map, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn test_cfg(dir: &Path, url: &str) -> Config {
    Config {
        model: "fixture".into(),
        dimensions: Some(4),
        embedding_url: url.into(),
        data_dir: dir.to_string_lossy().into_owned(),
        automatic_data_dir: false,
        text_cleaning_version: 2,
        embedding_batch_size: 8,
        embedding_concurrent_requests: 2,
        sync_batch_emails: 16,
        ..Default::default()
    }
}

fn make_mail(key: &str, subject: &str, body: &str) -> MailRecord {
    MailRecord {
        id: pyjson::sha256_hex(key),
        entry_id: key.into(),
        store_id: "store".into(),
        folder: "inbox".into(),
        subject: subject.into(),
        sender: "Sender@example.invalid".into(),
        recipients: "team@example.invalid".into(),
        received: "2026-10-13T12:00:00+09:00".into(),
        modified: "2026-10-13T12:00:00+09:00".into(),
        body: body.into(),
        conversation_id: "thread-1".into(),
        meta: MailMeta {
            sender_name: "Sender Name".into(),
            cc: "cc@example.invalid".into(),
            internet_message_id: format!("<{key}@example.invalid>"),
            has_attachments: false,
            categories: String::new(),
            importance: 1,
        },
        attachments: Vec::new(),
        attachment_errors: Vec::new(),
    }
}

#[test]
fn settings_validation_and_index_identity_parity() {
    let mut cfg = Config {
        model: "Qwen/Qwen3-Embedding-8B".into(),
        dimensions: Some(4096),
        ..Default::default()
    };
    cfg.apply_qwen_defaults();
    assert_eq!(cfg.storage_dimensions, Some(1024));
    assert_eq!(cfg.embedding_request_dimensions, 1024);

    let id = cfg.index_identity().unwrap();
    // Must match Python json.dumps(..., sort_keys=True) exact separators
    assert!(id.contains(r#""chunk_version": 2"#));
    assert!(id.contains(r#""dimensions": 4096"#));
    assert!(id.contains(r#""storage_dimensions": 1024"#));
    assert!(id.contains(r#""model": "Qwen/Qwen3-Embedding-8B""#));

    let (name, digest) = paths::index_name(&cfg).unwrap();
    assert_eq!(digest.len(), 12);
    assert!(name.starts_with("Qwen_Qwen3-Embedding-8B-1024d-"));
    assert!(name.ends_with(&digest));

    // Windows reserved device name escaping
    let reserved = Config {
        model: "CON".into(),
        dimensions: Some(4),
        ..Default::default()
    };
    let (rname, _) = paths::index_name(&reserved).unwrap();
    assert!(rname.starts_with("model_CON-4d-"));

    // Reject invalid settings
    let mut bad = Map::new();
    bad.insert("model".into(), json!("m"));
    bad.insert("chunk_size".into(), json!(50));
    assert!(settings::config_from_map(&bad, Path::new("config.json"), false).is_err());
}

#[cfg(windows)]
#[test]
fn windows_dpapi_protect_unprotect_roundtrip() {
    let secret = "sk-test-dpapi-roundtrip-1234567890";
    let blob = settings::dpapi_protect(secret).unwrap();
    assert_ne!(blob, secret.as_bytes());
    let plain = settings::dpapi_unprotect(&blob).unwrap();
    assert_eq!(plain, secret);
}

#[test]
fn text_cleaning_chunking_and_sudachi_tokens() {
    // v2 strips reply headers, signatures, invisible chars, unsubscribe, image URLs, compacts long URLs
    let long_url = format!("https://track.example.invalid/click?token={}", "a".repeat(200));
    let raw = format!(
        "本文テスト\u{200b}です。\r\n{long_url}\r\nhttps://cdn.example.invalid/pixel.png\r\n配信停止はこちら\r\n-- \r\n短い署名"
    );
    let cleaned = text::clean_body(&raw, 2).unwrap();
    assert!(cleaned.contains("本文テストです。"));
    assert!(cleaned.contains("https://track.example.invalid/"));
    assert!(!cleaned.contains("pixel.png"));
    assert!(!cleaned.contains("配信停止"));
    assert!(!cleaned.contains("短い署名"));

    // v3 preserves forwarded mail and quote-only bodies
    let fwd_chunks = text::chunks("Fwd: 仕様変更", "> 引用された仕様本文", 1600, 200, 3).unwrap();
    assert_eq!(fwd_chunks.len(), 1);
    assert!(fwd_chunks[0].contains("引用された仕様本文"));

    // Japanese char-based chunking must not panic on multibyte UTF-8
    let jp_body = "日本語のテスト文章です。".repeat(300);
    let parts_v2 = text::chunks("件名", &jp_body, 500, 100, 2).unwrap();
    assert!(parts_v2.len() >= 5);
    let parts_v3 = text::chunks("件名", &jp_body, 500, 100, 3).unwrap();
    assert!(parts_v3.len() >= 5);

    // Sudachi.rs v0.7.0 Japanese morphological analysis
    if text::find_sudachi_dict().is_some() {
        let toks = text::tokens("東京都へ出張の予約を確認しました。HT-5639").unwrap();
        assert!(toks.contains("東京"));
        assert!(toks.contains("出張"));
        assert!(toks.contains("予約"));
        assert!(toks.contains("確認"));
        // Particles ("へ", "の", "を") must be filtered out
        let word_set: std::collections::HashSet<&str> = toks.split_whitespace().collect();
        assert!(!word_set.contains("へ"));
        assert!(!word_set.contains("の"));
        assert!(!word_set.contains("を"));
    }
}

#[tokio::test]
async fn embeddings_retry_base64_and_mrl_fallback() {
    unsafe {
        std::env::set_var("OUTLOOK_RAG_API_KEY", "test-key-secret");
    }
    embeddings::reset_embedding_caches();

    let server = MockServer::start().await;
    // Respond with 4D vectors; reject base64 with 400 to exercise fallback
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            if body.get("encoding_format").and_then(|v| v.as_str()) == Some("base64") {
                return ResponseTemplate::new(400).set_body_string("base64 unsupported");
            }
            let inputs = body["input"].as_array().unwrap();
            let data: Vec<serde_json::Value> = (0..inputs.len())
                .map(|i| json!({"index": i, "embedding": [3.0, 4.0, 0.0, 0.0]}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data": data}))
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path(), &format!("{}/embeddings", server.uri()));
    cfg.embedding_encoding_format = "base64".into();

    let dims = embeddings::detect_dimensions(&cfg, None).await.unwrap();
    assert_eq!(dims, 4);

    let vecs = embeddings::embed(&["hello".into()], &cfg, false, None, None)
        .await
        .unwrap();
    assert_eq!(vecs.len(), 1);
    assert!((vecs[0][0] - 0.6).abs() < 1e-5);
    assert!((vecs[0][1] - 0.8).abs() < 1e-5);
}

#[tokio::test]
async fn index_upsert_doctor_rebuild_backup_restore_and_remove() {
    unsafe {
        std::env::set_var("OUTLOOK_RAG_API_KEY", "test-key-secret");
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
    let cfg = test_cfg(&idx_dir, &format!("{}/embeddings", server.uri()));
    let (sql, table) = database::open_store(&cfg).await.unwrap();

    let m1 = make_mail("mail-1", "PCIe Gen7 承認 HT-5639", "PCIe Gen7 の承認を行いました。");
    let m2 = make_mail("mail-2", "出張計画", "来週の東京出張の予定です。");
    let stats1 = indexing::upsert_mails(&[m1.clone(), m2.clone()], &sql, &table, &cfg, None, None)
        .await
        .unwrap();
    assert_eq!(stats1.embedded_chunks, 2);
    assert_eq!(stats1.cache_hits, 0);

    // Metadata-only update must NOT re-embed
    let mut m1_moved = m1.clone();
    m1_moved.folder = "archive".into();
    m1_moved.sender = "Other@example.invalid".into();
    m1_moved.received = "2026-09-01T10:00:00+09:00".into();
    let stats2 = indexing::upsert_mails(&[m1_moved], &sql, &table, &cfg, None, None)
        .await
        .unwrap();
    assert_eq!(stats2.embedded_chunks, 0);
    assert_eq!(stats2.unchanged_content, 1);

    // Doctor must report healthy
    let doc_report = storage::doctor(&cfg).await.unwrap();
    assert_eq!(doc_report["healthy"], json!(true));
    assert_eq!(doc_report["emails"], json!(2));
    assert_eq!(doc_report["chunks"], json!(2));

    // Backup and restore to a new directory
    let backup_dir = tmp.path().join("backup");
    let bk = storage::backup_index(&cfg, backup_dir.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(bk["backed_up"], json!(true));

    let restored_dir = tmp.path().join("restored");
    let rst = storage::restore_index(
        &cfg,
        backup_dir.to_str().unwrap(),
        restored_dir.to_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(rst["restored"], json!(true));
    assert_eq!(rst["chunks"], json!(2));

    // Rebuild vectors offline (0 embedding requests)
    let rb = storage::rebuild_vectors(&cfg).await.unwrap();
    assert_eq!(rb["rebuilt"], json!(true));
    assert_eq!(rb["rows"], json!(2));
    assert_eq!(rb["embedding_requests"], json!(0));

    // Reopen and remove one mail
    let (sql2, table2) = storage::open_index(&cfg, true).await.unwrap();
    indexing::remove_mail(&m2.id, &sql2, &table2).await.unwrap();
    let doc_after = storage::doctor(&cfg).await.unwrap();
    assert_eq!(doc_after["healthy"], json!(true));
    assert_eq!(doc_after["emails"], json!(1));
}
