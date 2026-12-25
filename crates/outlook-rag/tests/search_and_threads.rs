//! Search modes (semantic, hybrid, lexical, identifier, auto, metadata, thread),
//! native prefiltering, similarity gating, deduplication, pagination, and thread contexts.

use std::path::Path;

use outlook_rag::database;
use outlook_rag::features;
use outlook_rag::indexing::{self, MailRecord};
use outlook_rag::mail_metadata::MailMeta;
use outlook_rag::pyjson;
use outlook_rag::search::{self, SearchParams};
use outlook_rag::settings::Config;
use outlook_rag::threads;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn make_cfg(dir: &Path, url: &str) -> Config {
    Config {
        model: "fixture".into(),
        dimensions: Some(4),
        embedding_url: url.into(),
        data_dir: dir.to_string_lossy().into_owned(),
        automatic_data_dir: false,
        text_cleaning_version: 2,
        ..Default::default()
    }
}

fn mail(
    key: &str,
    folder: &str,
    sender: &str,
    received: &str,
    subject: &str,
    body: &str,
    conv: &str,
) -> MailRecord {
    MailRecord {
        id: pyjson::sha256_hex(key),
        entry_id: key.into(),
        store_id: "pst-store".into(),
        folder: folder.into(),
        subject: subject.into(),
        sender: sender.into(),
        recipients: "team@example.invalid".into(),
        received: received.into(),
        modified: received.into(),
        body: body.into(),
        conversation_id: conv.into(),
        meta: MailMeta {
            sender_name: format!("Name {key}"),
            cc: "manager@example.invalid".into(),
            internet_message_id: format!("<{key}@example.invalid>"),
            has_attachments: key == "with-att",
            categories: String::new(),
            importance: 1,
        },
        attachments: Vec::new(),
        attachment_errors: Vec::new(),
    }
}

#[tokio::test]
async fn all_seven_search_modes_filters_pagination_and_threads() {
    unsafe {
        std::env::set_var("OUTLOOK_RAG_API_KEY", "test-key");
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let inputs = body["input"].as_array().unwrap();
            let data: Vec<serde_json::Value> = inputs
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let s = v.as_str().unwrap_or("");
                    let vec = if s.contains("PCIe") || s.contains("承認") {
                        [1.0, 0.0, 0.0, 0.0]
                    } else {
                        [0.0, 1.0, 0.0, 0.0]
                    };
                    json!({"index": i, "embedding": vec})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data": data}))
        })
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = make_cfg(&tmp.path().join("index"), &format!("{}/embeddings", server.uri()));
    let (sql, table) = database::open_store(&cfg).await.unwrap();

    let mails = vec![
        mail(
            "approval",
            "Archive/2026",
            "Tanaka@example.invalid",
            "2026-10-01T10:00:00+09:00",
            "PCIe Gen7 承認 HT-5639",
            "PCIe Gen7 仕様を承認しました。",
            "conv-pcie",
        ),
        mail(
            "withdrawal",
            "Archive/2026",
            "Tanaka@example.invalid",
            "2026-10-05T10:00:00+09:00",
            "Re: PCIe Gen7 承認 HT-5639",
            "前の承認は撤回します。性能試験が必要です。",
            "conv-pcie",
        ),
        mail(
            "latest",
            "Archive/2026",
            "Tanaka@example.invalid",
            "2026-10-08T03:00:00+00:00",
            "Re: PCIe Gen7 最終決定",
            "性能試験を通過したため正式採用します。",
            "conv-pcie",
        ),
        mail(
            "with-att",
            "in'box",
            "Suzuki@example.invalid",
            "2026-10-10T09:00:00+09:00",
            "出張報告 INV-1047",
            "東京への出張報告書を添付します。",
            "conv-trip",
        ),
    ];
    indexing::upsert_mails(&mails, &sql, &table, &cfg, None, None)
        .await
        .unwrap();

    // 1. Identifier mode (exact ID only, newest first)
    let id_res = search::search(
        &cfg,
        SearchParams {
            query: "HT-5639".into(),
            mode: Some("identifier".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(id_res["count"], json!(2));
    assert_eq!(id_res["items"][0]["entry_id"], json!("withdrawal"));
    assert_eq!(id_res["items"][1]["entry_id"], json!("approval"));

    // 2. Auto mode selects identifier for single positive ID, semantic for negation
    let auto_id = search::search(
        &cfg,
        SearchParams {
            query: "INV-1047".into(),
            mode: Some("auto".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(auto_id["search_mode"], json!("identifier"));
    assert_eq!(auto_id["count"], json!(1));

    let auto_neg = search::search(
        &cfg,
        SearchParams {
            query: "INV-1047 以外".into(),
            mode: Some("auto".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(auto_neg["search_mode"], json!("semantic"));

    // 3. Semantic search with native prefilter including single quote in folder name
    let sem_res = search::search(
        &cfg,
        SearchParams {
            query: "出張".into(),
            folder: Some("in'box".into()),
            sender: Some("SUZUKI@".into()),
            since: Some("2026-10-10".into()),
            until: Some("2026-10-10".into()),
            mode: Some("semantic".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(sem_res["count"], json!(1));
    assert_eq!(sem_res["metadata_prefilter"], json!(true));
    assert_eq!(sem_res["items"][0]["entry_id"], json!("with-att"));

    // 4. Lexical search with has_attachments & recipient (CC) filter
    let lex_res = search::search(
        &cfg,
        SearchParams {
            query: "出張".into(),
            mode: Some("lexical".into()),
            recipient: Some("manager@".into()),
            has_attachments: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(lex_res["count"], json!(1));
    assert_eq!(lex_res["items"][0]["entry_id"], json!("with-att"));

    // 5. Hybrid + min_similarity excludes orthogonal vector (0.0 < 0.8)
    let gated = search::search(
        &cfg,
        SearchParams {
            query: "PCIe 出張".into(),
            mode: Some("hybrid".into()),
            min_similarity: Some(0.8),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(gated["count"].as_u64().unwrap() >= 1);
    for item in gated["items"].as_array().unwrap() {
        assert!(item["semantic_similarity"].as_f64().unwrap() >= 0.8);
    }

    // 6. Metadata mode with UTC ordering & keyset pagination (no API, no LanceDB)
    let page1 = search::search(
        &cfg,
        SearchParams {
            query: String::new(),
            mode: Some("metadata".into()),
            sender: Some("tanaka@".into()),
            subject: Some("pcie".into()),
            limit: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(page1["count"], json!(2));
    assert_eq!(page1["items"][0]["entry_id"], json!("latest"));
    assert_eq!(page1["items"][1]["entry_id"], json!("withdrawal"));
    let cursor = page1["next_cursor"].as_str().unwrap().to_string();

    let page2 = search::search(
        &cfg,
        SearchParams {
            query: String::new(),
            mode: Some("metadata".into()),
            sender: Some("tanaka@".into()),
            subject: Some("pcie".into()),
            cursor: Some(cursor.clone()),
            limit: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(page2["count"], json!(1));
    assert_eq!(page2["items"][0]["entry_id"], json!("approval"));
    assert!(page2["next_cursor"].is_null());

    // Tampered filter with old cursor must fail
    let bad_cursor = search::search(
        &cfg,
        SearchParams {
            query: String::new(),
            mode: Some("metadata".into()),
            sender: Some("other@".into()),
            subject: Some("pcie".into()),
            cursor: Some(cursor),
            limit: 2,
            ..Default::default()
        },
    )
    .await;
    assert!(bad_cursor.is_err());

    // 7. Thread mode with chronological original evidence including reversal & latest
    let th_res = search::search(
        &cfg,
        SearchParams {
            query: "PCIe の承認と撤回".into(),
            mode: Some("thread".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(th_res["count"].as_u64().unwrap() >= 1);
    assert_eq!(th_res["items"][0]["conversation_id"], json!("conv-pcie"));
    let ctx_items = th_res["items"][0]["thread_context"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(ctx_items.len(), 3);
    assert_eq!(ctx_items[0]["entry_id"], json!("approval"));
    assert_eq!(ctx_items[1]["entry_id"], json!("withdrawal"));
    assert_eq!(ctx_items[2]["entry_id"], json!("latest"));
    assert_eq!(ctx_items[2]["is_latest_scoped"], json!(true));

    // get_mail_thread & get_indexed_mail & rebuild-threads
    let th_read = features::thread(&cfg, &mails[1].id, 3, 3, 2000).unwrap();
    assert_eq!(th_read["count"], json!(3));
    assert_eq!(th_read["items"][1]["position"], json!("focus"));

    let raw_mail = features::get_mail(&cfg, &mails[0].id, 10000).unwrap();
    assert_eq!(raw_mail["subject"], json!("PCIe Gen7 承認 HT-5639"));

    let rb_th = threads::rebuild(&cfg).unwrap();
    assert_eq!(rb_th["threads"], json!(2));
}
