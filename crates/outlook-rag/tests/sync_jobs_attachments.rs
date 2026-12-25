//! Sync state machine, folder rotation, rename recovery, reconcile deletion,
//! sync_planning previews/ETA, attachment extraction (TXT/Office/PDF), and maintenance tests.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, FixedOffset};
use outlook_rag::attachments;
use outlook_rag::error::{AppError, Result};
use outlook_rag::features;
use outlook_rag::indexing::{ExtractedAttachment, MailRecord};
use outlook_rag::mail_metadata::MailMeta;
use outlook_rag::maintenance;
use outlook_rag::outlook::{DiscoveryReport, FolderDescriptor, MetadataRow, OutlookBackend};
use outlook_rag::pyjson;
use outlook_rag::search::{self, SearchParams};
use outlook_rag::settings::Config;
use outlook_rag::sync::{self, SyncOptions};
use outlook_rag::sync_planning;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::write::SimpleFileOptions;

struct MockOutlook {
    folders: Mutex<Vec<FolderDescriptor>>,
    rows_by_folder: Mutex<HashMap<String, Vec<MetadataRow>>>,
    mails_by_id: Mutex<HashMap<String, MailRecord>>,
    fail_read_ids: Mutex<Vec<String>>,
}

impl MockOutlook {
    fn new() -> Self {
        Self {
            folders: Mutex::new(Vec::new()),
            rows_by_folder: Mutex::new(HashMap::new()),
            mails_by_id: Mutex::new(HashMap::new()),
            fail_read_ids: Mutex::new(Vec::new()),
        }
    }

    fn add_folder(&self, f: FolderDescriptor) {
        self.folders.lock().unwrap().push(f);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_mail(&self, folder_entry_id: &str, store_id: &str, folder_path: &str, key: &str, subject: &str, body: &str, received: &str) {
        let row = MetadataRow {
            entry_id: format!("short-{key}"),
            cursor_id: format!("short-{key}"),
            is_mail: true,
            received: received.into(),
            modified: received.into(),
            source: "GetTable".into(),
            is_canonical: false,
        };
        self.rows_by_folder
            .lock()
            .unwrap()
            .entry(folder_entry_id.into())
            .or_default()
            .push(row);

        let canonical = format!("canon-{key}");
        let rec = MailRecord {
            id: pyjson::sha256_hex(&format!("{store_id}:{canonical}")),
            entry_id: canonical.clone(),
            store_id: store_id.into(),
            folder: folder_path.into(),
            subject: subject.into(),
            sender: "alice@example.invalid".into(),
            recipients: "bob@example.invalid".into(),
            received: received.into(),
            modified: received.into(),
            body: body.into(),
            conversation_id: format!("conv-{key}"),
            meta: MailMeta::default(),
            attachments: Vec::new(),
            attachment_errors: Vec::new(),
        };
        self.mails_by_id.lock().unwrap().insert(canonical, rec);
    }
}

impl OutlookBackend for MockOutlook {
    fn connected_pst_paths(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    fn session_key(&self) -> String {
        "mock-session-1".into()
    }

    fn discover_sources(&self, _cfg: &Config) -> Result<DiscoveryReport> {
        let targets = self.folders.lock().unwrap().clone();
        let folder_infos: Vec<_> = targets
            .iter()
            .map(|f| {
                json!({
                    "path": f.path,
                    "item_count": f.item_count,
                    "mail_folder": f.mail_folder,
                    "included": f.included,
                })
            })
            .collect();
        Ok(DiscoveryReport {
            report_json: json!({
                "stores": [{
                    "name": "Archive PST",
                    "store_id": "pst-store",
                    "file_path": "C:\\Mail\\archive.pst",
                    "is_pst": true,
                    "folders": folder_infos,
                }],
                "errors": [],
                "target_folders": targets.len(),
            }),
            targets,
        })
    }

    fn resolve_folder(&self, name: &str) -> Result<FolderDescriptor> {
        let folders = self.folders.lock().unwrap();
        folders
            .iter()
            .find(|f| f.path.eq_ignore_ascii_case(name))
            .cloned()
            .ok_or_else(|| AppError::value(format!("Folder not found: {name}")))
    }

    fn folder_item_count(&self, folder: &FolderDescriptor) -> Option<u64> {
        folder.item_count
    }

    fn count_window(
        &self,
        folder: &FolderDescriptor,
        _days: u32,
        _now: DateTime<FixedOffset>,
    ) -> Result<u64> {
        Ok(folder.item_count.unwrap_or(0))
    }

    fn scan_metadata(
        &self,
        folder: &FolderDescriptor,
        _filters: &[String],
    ) -> Result<Box<dyn Iterator<Item = Result<MetadataRow>>>> {
        let rows = self
            .rows_by_folder
            .lock()
            .unwrap()
            .get(&folder.entry_id)
            .cloned()
            .unwrap_or_default();
        Ok(Box::new(rows.into_iter().map(Ok)))
    }

    fn resolve_canonical_id(&self, short_id: &str, _store_id: &str) -> Result<String> {
        Ok(short_id.replace("short-", "canon-"))
    }

    fn read_mail(
        &self,
        entry_id: &str,
        _store_id: &str,
        folder_name: &str,
        received: &str,
        modified: &str,
        _index_attachments: bool,
        _deadline: Instant,
        _cancel_check: &dyn Fn() -> bool,
    ) -> Result<MailRecord> {
        if self
            .fail_read_ids
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == entry_id)
        {
            return Err(AppError::Com {
                hresult: -2147467259,
                context: "Mock COM read failure".into(),
            });
        }
        let mut rec = self
            .mails_by_id
            .lock()
            .unwrap()
            .get(entry_id)
            .cloned()
            .ok_or_else(|| AppError::value("Mail not found"))?;
        rec.folder = folder_name.into();
        rec.received = received.into();
        rec.modified = modified.into();
        Ok(rec)
    }

    fn read_mail_fresh_dates(
        &self,
        entry_id: &str,
        store_id: &str,
        folder_name: &str,
        index_attachments: bool,
        deadline: Instant,
        cancel_check: &dyn Fn() -> bool,
    ) -> Result<MailRecord> {
        let rec = self
            .mails_by_id
            .lock()
            .unwrap()
            .get(entry_id)
            .cloned()
            .ok_or_else(|| AppError::value("Mail not found"))?;
        self.read_mail(
            entry_id,
            store_id,
            folder_name,
            &rec.received,
            &rec.modified,
            index_attachments,
            deadline,
            cancel_check,
        )
    }

    fn read_mail_metadata_only(&self, _entry_id: &str, _store_id: &str) -> Result<MailMeta> {
        Ok(MailMeta::default())
    }
}

fn make_cfg(dir: &Path, url: &str) -> Config {
    Config {
        model: "fixture".into(),
        dimensions: Some(4),
        embedding_url: url.into(),
        data_dir: dir.to_string_lossy().into_owned(),
        automatic_data_dir: false,
        ..Default::default()
    }
}

#[tokio::test]
async fn sync_reconcile_rename_failures_retry_plan_and_maintain() {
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
    let cfg = make_cfg(&tmp.path().join("index"), &format!("{}/embeddings", server.uri()));

    let mock = MockOutlook::new();
    mock.add_folder(FolderDescriptor {
        path: "Archive PST/2026".into(),
        store_id: "pst-store".into(),
        entry_id: "fld-1".into(),
        item_count: Some(2),
        mail_folder: true,
        included: true,
    });
    mock.add_mail(
        "fld-1",
        "pst-store",
        "Archive PST/2026",
        "m1",
        "旧契約 ARC-2026",
        "保管用の契約書です。",
        "2026-06-01T12:00:00+09:00",
    );
    mock.add_mail(
        "fld-1",
        "pst-store",
        "Archive PST/2026",
        "m2",
        "障害テスト",
        "一時的に読めないメール",
        "2026-06-02T12:00:00+09:00",
    );
    mock.fail_read_ids.lock().unwrap().push("canon-m2".into());

    // 1. Read-only sync plan preview
    let plan = sync_planning::plan(&cfg, &mock, None, None).unwrap();
    assert_eq!(plan["state"], json!("confirmation_required"));
    assert_eq!(plan["previews"].as_array().unwrap().len(), 4);
    assert_eq!(plan["previews"][3]["candidate_items"], json!(2));

    // 2. Bounded sync indexes m1 and retains failure for m2
    let sync_res = sync::sync(&cfg, SyncOptions::default(), &mock, Arc::new(|| false))
        .await
        .unwrap();
    assert_eq!(sync_res["indexed_total"], json!(1));
    assert_eq!(sync_res["failed_total"], json!(1));

    let fails = features::failures(&cfg, 50, 0, None).unwrap();
    assert_eq!(fails["total"], json!(1));
    let failed_id = fails["items"][0]["mail_id"].as_str().unwrap().to_string();

    // 3. Fix transient COM failure and run targeted retry
    mock.fail_read_ids.lock().unwrap().clear();
    let retry_res = features::retry_failed(&cfg, &mock, &[failed_id], 30.0)
        .await
        .unwrap();
    assert_eq!(retry_res["recovered"], json!(1));
    assert_eq!(features::failures(&cfg, 50, 0, None).unwrap()["total"], json!(0));

    // 4. Folder rename updates existing rows without re-embedding
    mock.folders.lock().unwrap()[0].path = "Archive PST/2026-Renamed".into();
    let rename_sync = sync::sync(&cfg, SyncOptions::default(), &mock, Arc::new(|| false))
        .await
        .unwrap();
    assert_eq!(rename_sync["indexed_total"], json!(0));
    let found = search::search(
        &cfg,
        SearchParams {
            query: "ARC-2026".into(),
            mode: Some("identifier".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(found["count"], json!(1));
    assert_eq!(found["items"][0]["folder"], json!("Archive PST/2026-Renamed"));

    // 5. Reconcile removes mail deleted from Outlook
    mock.rows_by_folder.lock().unwrap().get_mut("fld-1").unwrap().pop();
    let rec_sync = sync::sync(
        &cfg,
        SyncOptions {
            reconcile: true,
            ..Default::default()
        },
        &mock,
        Arc::new(|| false),
    )
    .await
    .unwrap();
    assert_eq!(rec_sync["folders"][0]["removed_local"], json!(1));

    // 6. Optimize (<256 chunks -> exact) and Maintain
    let opt = maintenance::optimize(&cfg).await.unwrap();
    assert_eq!(opt["indexed"], json!(false));
    let maint = maintenance::maintain(&cfg).await.unwrap();
    assert_eq!(maint["retention_days"], json!(7));
}

#[test]
fn attachment_extraction_txt_cp932_utf16_docx_xlsx_pptx() {
    let tmp = tempfile::tempdir().unwrap();

    // UTF-8 BOM txt
    let utf8_p = tmp.path().join("note.txt");
    std::fs::write(&utf8_p, "\u{feff}添付テキスト仕様").unwrap();
    assert_eq!(attachments::extract_file(&utf8_p).unwrap(), "添付テキスト仕様");

    // UTF-16 LE BOM txt
    let utf16_p = tmp.path().join("utf16.md");
    let mut u16_bytes = vec![0xFF, 0xFE];
    for unit in "UTF16テスト".encode_utf16() {
        u16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&utf16_p, u16_bytes).unwrap();
    assert_eq!(attachments::extract_file(&utf16_p).unwrap(), "UTF16テスト");

    // CP932 / Shift-JIS csv
    let sjis_p = tmp.path().join("shiftjis.csv");
    let (encoded, _, _) = encoding_rs::SHIFT_JIS.encode("日本語,シフトJIS");
    std::fs::write(&sjis_p, encoded.as_ref()).unwrap();
    assert_eq!(attachments::extract_file(&sjis_p).unwrap(), "日本語,シフトJIS");

    // DOCX / XLSX / PPTX
    for (fname, entry) in [
        ("spec.docx", "word/document.xml"),
        ("sheet.xlsx", "xl/sharedStrings.xml"),
        ("deck.pptx", "ppt/slides/slide1.xml"),
    ] {
        let p = tmp.path().join(fname);
        let file = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(entry, SimpleFileOptions::default()).unwrap();
        zip.write_all(b"<root><t>PCIe attachment specification</t></root>")
            .unwrap();
        zip.finish().unwrap();
        assert!(attachments::extract_file(&p)
            .unwrap()
            .contains("PCIe attachment specification"));
    }

    // Broken PDF fails cleanly without panicking
    let bad_pdf = tmp.path().join("broken.pdf");
    std::fs::write(&bad_pdf, b"not a valid pdf").unwrap();
    assert!(attachments::extract_file(&bad_pdf).is_err());

    // Attachment provenance sanity
    let _att = ExtractedAttachment {
        name: "minutes.docx".into(),
        text: "Approved timing".into(),
    };
}
