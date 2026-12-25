//! Search scope and archive coverage reporting without live Outlook calls on search.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::error::{AppError, Result};
use crate::settings::{Config, FolderSelection};

pub fn parse_folder_selection_value(value: &Value) -> Result<FolderSelection> {
    if let Some(s) = value.as_str() {
        if s == "auto" {
            return Ok(FolderSelection::Auto("auto".to_string()));
        }
        return Err(AppError::value(
            "folders must be 'auto', ['auto'], or a list of folder paths",
        ));
    }
    if let Some(arr) = value.as_array() {
        let mut items = Vec::with_capacity(arr.len());
        for v in arr {
            let s = v.as_str().ok_or_else(|| {
                AppError::value("folders must be 'auto', ['auto'], or a list of folder paths")
            })?;
            items.push(s.to_string());
        }
        return folder_selection_from_slice(&items);
    }
    Err(AppError::value(
        "folders must be 'auto', ['auto'], or a list of folder paths",
    ))
}

pub fn folder_selection_from_slice(values: &[String]) -> Result<FolderSelection> {
    if values.len() == 1 && values[0] == "auto" {
        return Ok(FolderSelection::Auto("auto".to_string()));
    }
    if values.iter().any(|s| s == "auto") {
        return Err(AppError::value(
            "Use ['auto'] alone to include all connected stores and PST archives",
        ));
    }
    Ok(FolderSelection::List(values.to_vec()))
}

pub fn state_key(store_id: &str, entry_id: &str, since_days: u32) -> String {
    format!("sync:{store_id}:{entry_id}:{since_days}")
}

#[derive(Debug, Clone)]
pub struct TargetFolderRef {
    pub path: String,
    pub store_id: String,
    pub entry_id: String,
}

pub fn inventory(
    discovery: Option<&Value>,
    targets: &[TargetFolderRef],
    selection: &FolderSelection,
    since_days: u32,
) -> Value {
    let stores_arr = discovery
        .and_then(|d| d.get("stores"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut counts: HashMap<String, Value> = HashMap::new();
    for store in &stores_arr {
        if let Some(folders) = store.get("folders").and_then(|f| f.as_array()) {
            for info in folders {
                if let Some(path) = info.get("path").and_then(|p| p.as_str()) {
                    counts.insert(
                        path.to_string(),
                        info.get("item_count").cloned().unwrap_or(Value::Null),
                    );
                }
            }
        }
    }

    let summary_stores: Vec<Value> = stores_arr
        .iter()
        .map(|s| {
            json!({
                "store_id": s.get("store_id").and_then(|v| v.as_str()).unwrap_or(""),
                "name": s.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                "is_pst": s.get("is_pst").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect();

    let discovery_errors = discovery
        .and_then(|d| d.get("errors"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    let folder_entries: Vec<Value> = targets
        .iter()
        .map(|t| {
            let estimate = if since_days == 0 {
                counts.get(&t.path).cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            json!({
                "folder": t.path,
                "store_id": t.store_id,
                "state_key": state_key(&t.store_id, &t.entry_id, since_days),
                "source_items_estimate": estimate,
            })
        })
        .collect();

    json!({
        "selection": selection.to_json(),
        "since_days": since_days,
        "stores": summary_stores,
        "discovery_errors": discovery_errors,
        "folders": folder_entries,
    })
}

pub fn completed(sql: Option<&Connection>, folders: &[Value]) -> HashSet<String> {
    let mut done = HashSet::new();
    let Some(sql) = sql else {
        return done;
    };
    let keys: Vec<String> = folders
        .iter()
        .filter_map(|f| f.get("state_key").and_then(|v| v.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
        .collect();
    for chunk in keys.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let query = format!("SELECT key, value FROM state WHERE key IN ({placeholders})");
        if let Ok(mut stmt) = sql.prepare(&query)
            && let Ok(mut rows) = stmt.query(params_from_iter(chunk.iter()))
        {
            while let Ok(Some(row)) = rows.next() {
                let Ok(key) = row.get::<_, String>(0) else {
                    continue;
                };
                let Ok(raw) = row.get::<_, String>(1) else {
                    continue;
                };
                if let Ok(Value::Object(cp)) = serde_json::from_str::<Value>(&raw) {
                    let is_complete = cp.get("complete").and_then(|v| v.as_bool()) == Some(true);
                    let uncertain = cp
                        .get("reconcile_uncertain")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if is_complete && !uncertain {
                        done.insert(key);
                    }
                }
            }
        }
    }
    done
}

pub fn index_coverage(sql: Option<&Connection>, cfg: &Config) -> Value {
    let saved: Map<String, Value> = sql
        .and_then(|conn| {
            conn.query_row(
                "SELECT value FROM state WHERE key='folder_inventory'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let folders: Vec<Value> = saved
        .get("folders")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|f| {
                    f.is_object()
                        && f.get("folder")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let done = completed(sql, &folders);
    let pending: Vec<String> = folders
        .iter()
        .filter(|f| {
            let sk = f.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
            !done.contains(sk)
        })
        .filter_map(|f| f.get("folder").and_then(|v| v.as_str()).map(String::from))
        .collect();

    let failed = sql
        .and_then(|conn| {
            conn.query_row("SELECT 1 FROM sync_failures LIMIT 1", [], |_| Ok(true))
                .ok()
        })
        .unwrap_or(false);

    let selection_is_auto = saved.get("selection").and_then(|v| v.as_str()) == Some("auto");
    let all_have_keys = folders.iter().all(|f| {
        f.get("state_key")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
    });
    let known = selection_is_auto && all_have_keys;

    let has_discovery_errors = saved
        .get("discovery_errors")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    let since_is_zero = saved.get("since_days").and_then(|v| v.as_i64()) == Some(0);
    let complete = known && pending.is_empty() && !failed && !has_discovery_errors && since_is_zero;

    let pst: Vec<String> = saved
        .get("stores")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|s| s.get("is_pst").and_then(|v| v.as_bool()) == Some(true))
                .map(|s| {
                    s.get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();

    let pst_slice: Vec<String> = pst.iter().take(20).cloned().collect();
    let pending_slice: Vec<String> = pending.iter().take(20).cloned().collect();

    json!({
        "basis": if known { "last_sync_inventory" } else { "unknown" },
        "live_sources_checked": false,
        "known_inventory_complete": if known { Value::Bool(complete) } else { Value::Null },
        "known_pst_stores": pst_slice,
        "known_pst_store_count": pst.len(),
        "configured_sync_folders": cfg.folders.to_json(),
        "last_sync_folders": saved.get("selection").cloned().unwrap_or(Value::Null),
        "last_sync_since_days": saved.get("since_days").cloned().unwrap_or(Value::Null),
        "pending_folder_count": pending.len(),
        "pending_folders": pending_slice,
        "retained_failures": failed,
        "next_action": "Verify connected stores with list_outlook_sources. For DB creation/update use sync_index(action='plan') and show scope/count/time choices before asking which period to index. Only a user-approved scope may start with confirmed=true; explicit all/everything approves folders=['auto'], since_days=0.",
    })
}

pub fn attach_search_result(
    result: &mut Map<String, Value>,
    sql: Option<&Connection>,
    cfg: &Config,
    folder: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) {
    result.insert(
        "search_scope".into(),
        json!({
            "stores": if folder.is_none() { "all_indexed_stores" } else { "selected_folder" },
            "folder": folder,
            "since": since,
            "until": until,
            "archives": "All indexed PST/archive stores are included unless explicitly restricted by filters.",
        }),
    );
    result.insert("coverage".into(), index_coverage(sql, cfg));
    let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
    if count == 0 {
        result.insert("absence_confirmed".into(), Value::Bool(false));
        result.entry("note".to_string()).or_insert_with(|| {
            Value::String(
                "No match in the indexed scope. This does not prove that mail is absent from Outlook or unindexed PST archives; check source coverage before answering.".to_string(),
            )
        });
    }
}

pub fn live_coverage(
    report: &mut Map<String, Value>,
    targets: &[TargetFolderRef],
    sql: Option<&Connection>,
    cfg: &Config,
) {
    let folders: Vec<Value> = targets
        .iter()
        .map(|t| {
            json!({
                "folder": t.path,
                "state_key": state_key(&t.store_id, &t.entry_id, 0),
            })
        })
        .collect();
    let done = completed(sql, &folders);
    let pending: Vec<String> = folders
        .iter()
        .filter(|f| {
            let sk = f.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
            !done.contains(sk)
        })
        .filter_map(|f| f.get("folder").and_then(|v| v.as_str()).map(String::from))
        .collect();
    let failed = sql
        .and_then(|conn| {
            conn.query_row("SELECT 1 FROM sync_failures LIMIT 1", [], |_| Ok(true))
                .ok()
        })
        .unwrap_or(false);

    let mut counts: HashMap<String, i64> = HashMap::new();
    if let Some(conn) = sql
        && let Ok(mut stmt) = conn.prepare("SELECT store_id, count(*) FROM emails GROUP BY store_id")
        && let Ok(mut rows) = stmt.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            if let (Ok(sid), Ok(n)) = (row.get::<_, String>(0), row.get::<_, i64>(1)) {
                counts.insert(sid, n);
            }
        }
    }

    if let Some(stores) = report.get_mut("stores").and_then(|v| v.as_array_mut()) {
        for store in stores {
            if let Some(obj) = store.as_object_mut() {
                let sid = obj.get("store_id").and_then(|v| v.as_str()).unwrap_or("");
                let n = counts.get(sid).copied().unwrap_or(0);
                obj.insert("indexed_emails".into(), json!(n));
            }
        }
    }

    let has_errors = report
        .get("errors")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());

    let pending_slice: Vec<String> = pending.iter().take(20).cloned().collect();
    report.insert(
        "coverage".into(),
        json!({
            "basis": "connected_outlook_stores",
            "live_sources_checked": true,
            "all_date_scan_complete": pending.is_empty() && !failed && !has_errors,
            "pending_folder_count": pending.len(),
            "pending_folders": pending_slice,
            "configured_sync_folders": cfg.folders.to_json(),
            "retained_failures": failed,
        }),
    );
    report.insert(
        "search_guidance".into(),
        Value::String(
            "For ordinary mail lookups, use search_emails without folder/since/until unless the user explicitly restricts them. Include PST archives. An empty result is not proof of absence. Use sync_index(action='plan') before creating/updating an index; ask the user to choose a period unless they explicitly requested all time or a specific period.".to_string(),
        ),
    );
}
