//! Read-only sync scope previews and explicitly qualified duration estimates.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset, Local};
use serde_json::{Value, json};

use crate::coverage;
use crate::error::{AppError, Result};
use crate::features;
use crate::outlook::OutlookBackend;
use crate::settings::{Config, FolderSelection};

pub fn validate(folders: Option<&[String]>, since_days: Option<i64>) -> Result<()> {
    if let Some(f) = folders {
        coverage::folder_selection_from_slice(f)?;
    }
    if let Some(days) = since_days
        && !(0..=36500).contains(&days)
    {
        return Err(AppError::value("since_days must be 0 (all time) or 1..36500"));
    }
    Ok(())
}

/// Estimate scan duration using measured throughput from the same index or a qualified 1..10 items/s range.
pub fn estimate(rows: &[Value], total_override: Option<u64>, unknown_override: Option<usize>) -> Value {
    let mut processed = 0.0f64;
    let mut seconds = 0.0f64;
    for row in rows {
        let n = row.get("processed_items").and_then(|v| v.as_f64());
        let s = row.get("processing_seconds").and_then(|v| v.as_f64());
        if let (Some(n), Some(s)) = (n, s)
            && n > 0.0
            && s > 0.0
            && n.is_finite()
            && s.is_finite()
        {
            processed += n;
            seconds += s;
        }
    }
    let rate = if processed >= 20.0 && seconds >= 1.0 {
        Some(processed / seconds)
    } else {
        None
    };

    let (remaining, unknown) = if let Some(t) = total_override {
        (t as f64, unknown_override.unwrap_or(0))
    } else {
        let unk = unknown_override.unwrap_or_else(|| {
            if rows.is_empty() {
                1
            } else {
                rows.iter()
                    .filter(|r| {
                        r.get("remaining_items_estimate")
                            .is_none_or(|v| v.is_null())
                    })
                    .count()
            }
        });
        let rem: f64 = rows
            .iter()
            .filter_map(|r| r.get("remaining_items_estimate").and_then(|v| v.as_f64()))
            .sum();
        (rem, unk)
    };

    let (point, low, high) = if unknown == 0 && remaining == 0.0 {
        (Some(0.0), Some(0.0), Some(0.0))
    } else if unknown == 0 {
        let pt = rate.map(|r| remaining / r);
        let lo = Some(remaining / rate.map_or(10.0, |r| r * 2.0));
        let hi = Some(remaining / rate.map_or(1.0, |r| r / 2.0));
        (pt, lo, hi)
    } else {
        (None, None, None)
    };

    let round1 = |v: f64| (v * 10.0).round() / 10.0;
    let round3 = |v: f64| (v * 1000.0).round() / 1000.0;

    json!({
        "remaining_items_estimate": if unknown == 0 { json!(remaining as u64) } else { Value::Null },
        "known_remaining_items": remaining as u64,
        "unknown_folder_count": unknown,
        "items_per_second": rate.map(round3),
        "estimated_seconds": point.map(round1),
        "range_seconds": match (low, high) {
            (Some(l), Some(h)) => json!([round1(l), round1(h)]),
            _ => Value::Null,
        },
        "basis": if rate.is_some() { "same_index_measured_scan_rate" } else { "assumed_1_to_10_items_per_second" },
        "confidence": if rate.is_some() && unknown == 0 { "approximate" } else { "low" },
        "note": "Scan time estimate, not a deadline or guaranteed completion. Initial range assumes 1..10 items/s; API speed, mail size, attachments and cached mail change throughput. Unknown counts leave ETA unavailable. Scan completion does not recover retained failures.",
    })
}

/// Read-only metadata count preview across 30/90/365 days and all time (no bodies, no API, no writes).
pub fn plan(
    cfg: &Config,
    outlook_backend: &dyn OutlookBackend,
    folders: Option<&[String]>,
    since_days: Option<i64>,
) -> Result<Value> {
    validate(folders, since_days)?;
    let selection = match folders {
        Some(list) => coverage::folder_selection_from_slice(list)?,
        None => cfg.folders.clone(),
    };
    let mut progress_cfg = cfg.clone();
    progress_cfg.folders = FolderSelection::Auto("auto".into());
    let rates: Vec<Value> = features::progress(&progress_cfg)?
        .get("folders")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let days_list: Vec<u32> = match since_days {
        Some(d) => vec![d as u32],
        None => vec![30, 90, 365, 0],
    };

    let now: DateTime<FixedOffset> = Local::now().into();
    let deadline = Instant::now() + Duration::from_secs(15);

    let disc = outlook_backend.discover_sources(cfg)?;
    let discovery_errors = disc
        .report_json
        .get("errors")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut discovered_counts: HashMap<String, Option<u64>> = HashMap::new();
    if let Some(stores) = disc.report_json.get("stores").and_then(|v| v.as_array()) {
        for s in stores {
            if let Some(f_arr) = s.get("folders").and_then(|v| v.as_array()) {
                for f in f_arr {
                    if let Some(path) = f.get("path").and_then(|v| v.as_str()) {
                        let cnt = f.get("item_count").and_then(|v| v.as_u64());
                        discovered_counts.insert(path.to_string(), cnt);
                    }
                }
            }
        }
    }

    let targets = match &selection {
        FolderSelection::Auto(_) => disc.targets,
        FolderSelection::List(names) => {
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                out.push(outlook_backend.resolve_folder(name)?);
            }
            out
        }
    };

    let mut previews: Vec<Value> = Vec::with_capacity(days_list.len());
    for &days in &days_list {
        let mut rows: Vec<Value> = Vec::with_capacity(targets.len());
        let mut unknown = discovery_errors.len();
        let mut total = 0u64;
        for folder in &targets {
            let (count, err_type): (Option<u64>, Option<String>) = if days == 0 {
                let c = if selection.is_auto() {
                    discovered_counts.get(&folder.path).copied().flatten()
                } else {
                    folder
                        .item_count
                        .or_else(|| outlook_backend.folder_item_count(folder))
                };
                (c, None)
            } else if Instant::now() >= deadline {
                (None, Some("planning_time_budget".into()))
            } else {
                match outlook_backend.count_window(folder, days, now) {
                    Ok(c) => (Some(c), None),
                    Err(e) => (None, Some(e.error_type().to_string())),
                }
            };
            if let Some(c) = count {
                total += c;
            } else {
                unknown += 1;
            }
            rows.push(json!({
                "folder": folder.path,
                "source_items_estimate": count,
                "error_type": err_type,
            }));
        }
        let period = if days == 0 {
            "all_time".to_string()
        } else {
            format!("last_{days}_days")
        };
        previews.push(json!({
            "since_days": days,
            "period": period,
            "candidate_items": if unknown == 0 { json!(total) } else { Value::Null },
            "known_candidate_items": total,
            "folder_count": rows.len(),
            "folder_counts": rows,
            "time_estimate": estimate(&rates, Some(total), Some(unknown)),
        }));
    }

    Ok(json!({
        "state": "confirmation_required",
        "started": false,
        "selection": selection.to_json(),
        "model": cfg.model,
        "previews": previews,
        "recommended_since_days": since_days.unwrap_or(30),
        "count_basis": "Outlook metadata rows; includes indexed and non-mail items. Unchanged cached mail may scan faster.",
        "discovery_errors": discovery_errors,
        "live_outlook_access": true,
        "embedding_api_called": false,
        "next_action": "Show scope, candidate counts and estimated time to the user and ask which period to index. Do not select a period yourself. Only after the user chooses/approves a scope, call sync_index(action='start', since_days=<chosen>, confirmed=true). Explicit date/folder limits take precedence over 'all': all mail from last 30 days still means since_days=30. An unrestricted 'all/everything/全部/全期間' request approves folders=['auto'], since_days=0; no second confirmation is needed.",
    }))
}
