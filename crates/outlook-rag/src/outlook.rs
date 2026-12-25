//! Outlook Classic read-only COM adapter (Windows `IDispatch` / `SAFEARRAY` / `VARIANT`),
//! trait abstraction for deterministic offline testing, regional Jet date formatting,
//! and stable metadata identities.

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Value, json};
#[cfg(windows)]
use uuid::Uuid;

use crate::error::{AppError, Result};
use crate::indexing::MailRecord;
use crate::mail_metadata::MailMeta;
use crate::pyjson;
use crate::settings::Config;

pub const MAPI_RECEIVED_UTC: &str = "http://schemas.microsoft.com/mapi/proptag/0x0E060040";
pub const MAPI_MODIFIED_UTC: &str = "http://schemas.microsoft.com/mapi/proptag/0x30080040";
pub const MAPI_SENDER_SMTP: &str = "http://schemas.microsoft.com/mapi/proptag/0x5D02001F";
pub const MAPI_MSG_ID_W: &str = "http://schemas.microsoft.com/mapi/proptag/0x1035001F";
pub const MAPI_MSG_ID_A: &str = "http://schemas.microsoft.com/mapi/proptag/0x1035001E";

#[derive(Debug, Clone)]
pub struct FolderDescriptor {
    pub path: String,
    pub store_id: String,
    pub entry_id: String,
    pub item_count: Option<u64>,
    pub mail_folder: bool,
    pub included: bool,
}

#[derive(Debug, Clone)]
pub struct DiscoveryReport {
    pub report_json: Value,
    pub targets: Vec<FolderDescriptor>,
}

#[derive(Debug, Clone)]
pub struct MetadataRow {
    pub entry_id: String,
    pub cursor_id: String,
    pub is_mail: bool,
    pub received: String,
    pub modified: String,
    pub source: String, // "GetTable" or "Items"
    pub is_canonical: bool,
}

/// Stable folder identity matching Python `outlook.folder_identity`.
pub fn folder_identity(store_id: &str, entry_id: &str) -> String {
    let val = json!([store_id, entry_id]);
    pyjson::sha256_hex(&pyjson::dumps(&val, false, true))
}

/// Compare modification timestamps (exact string match OR equal parsed instant).
pub fn same_modified(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    match (parse_iso_timestamp(left), parse_iso_timestamp(right)) {
        (Some(a), Some(b)) => (a - b).abs() < 1e-6,
        _ => false,
    }
}

pub fn parse_iso_timestamp(raw: &str) -> Option<f64> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) * 1e-9);
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        let local_dt = Local.from_local_datetime(&ndt).earliest()?;
        return Some(
            local_dt.timestamp() as f64 + f64::from(local_dt.timestamp_subsec_nanos()) * 1e-9,
        );
    }
    if let Ok(nd) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let ndt = nd.and_hms_opt(0, 0, 0)?;
        let local_dt = Local.from_local_datetime(&ndt).earliest()?;
        return Some(local_dt.timestamp() as f64);
    }
    None
}

/// Convert an OLE Automation DATE (`f64`, days since 1899-12-30 00:00:00) to ISO-8601 string
/// normalized to the OS local timezone with explicit offset (matching Python `outlook.iso`).
pub fn ole_date_to_iso(days: f64, utc: bool) -> String {
    if !days.is_finite() {
        return String::new();
    }
    let epoch = NaiveDate::from_ymd_opt(1899, 12, 30)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let whole_days = days.trunc() as i64;
    let frac = days.fract().abs();
    let total_micros = (frac * 86_400_000_000.0).round() as i64;
    let naive = epoch + chrono::Duration::days(whole_days) + chrono::Duration::microseconds(total_micros);
    if utc {
        let utc_dt = Utc.from_utc_datetime(&naive);
        let local_dt: DateTime<Local> = utc_dt.with_timezone(&Local);
        local_dt.to_rfc3339()
    } else {
        match Local.from_local_datetime(&naive).earliest() {
            Some(dt) => dt.to_rfc3339(),
            None => Utc.from_utc_datetime(&naive).to_rfc3339(),
        }
    }
}

/// Format a Jet date filter literal using Windows user regional short-date & time (no seconds),
/// matching Python `outlook.date_literal` identically.
#[cfg(windows)]
pub fn date_literal(value: DateTime<FixedOffset>) -> Result<String> {
    use chrono::{Datelike, Timelike};
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::Globalization::{
        DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS,
    };
    use windows::core::PCWSTR;

    let local = value.with_timezone(&Local);
    let st = SYSTEMTIME {
        wYear: local.year() as u16,
        wMonth: local.month() as u16,
        wDayOfWeek: 0,
        wDay: local.day() as u16,
        wHour: local.hour() as u16,
        wMinute: local.minute() as u16,
        wSecond: 0,
        wMilliseconds: 0,
    };

    let mut date_buf = [0u16; 256];
    let mut time_buf = [0u16; 256];
    unsafe {
        let dlen = GetDateFormatEx(
            PCWSTR::null(),
            DATE_SHORTDATE,
            Some(&st),
            PCWSTR::null(),
            Some(&mut date_buf),
            PCWSTR::null(),
        );
        if dlen <= 0 {
            return Err(AppError::Other(
                "Cannot format Outlook date using Windows regional settings".into(),
            ));
        }
        let tlen = GetTimeFormatEx(
            PCWSTR::null(),
            TIME_NOSECONDS,
            Some(&st),
            PCWSTR::null(),
            Some(&mut time_buf),
        );
        if tlen <= 0 {
            return Err(AppError::Other(
                "Cannot format Outlook date using Windows regional settings".into(),
            ));
        }
        let d_str = String::from_utf16_lossy(&date_buf[..(dlen as usize).saturating_sub(1)]);
        let t_str = String::from_utf16_lossy(&time_buf[..(tlen as usize).saturating_sub(1)]);
        Ok(format!("{d_str} {t_str}").replace('\'', "''"))
    }
}

#[cfg(not(windows))]
pub fn date_literal(value: DateTime<FixedOffset>) -> Result<String> {
    let local = value.with_timezone(&Local);
    Ok(local.format("%Y-%m-%d %H:%M").to_string())
}

/// Normalize 4-column COM `GetArray` matrices without guessing the direction of an ambiguous 4x4 batch.
#[derive(Debug, Clone)]
pub enum TableCell {
    Empty,
    Str(String),
    Date(f64),
    Other,
}

impl TableCell {
    fn as_nonempty_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn is_date_value(&self) -> bool {
        match self {
            Self::Empty | Self::Date(_) => true,
            Self::Str(s) => s.is_empty() || parse_iso_timestamp(s).is_some(),
            Self::Other => false,
        }
    }

    #[cfg(windows)]
    fn to_iso_utc(&self) -> String {
        match self {
            Self::Date(d) => ole_date_to_iso(*d, true),
            Self::Str(s) => s.clone(),
            _ => String::new(),
        }
    }
}

pub fn normalize_metadata_matrix(groups: &[Vec<TableCell>]) -> Result<Vec<[TableCell; 4]>> {
    let err = || AppError::value("Unexpected Outlook metadata table shape or values");
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let width = groups[0].len();
    if groups.iter().any(|g| g.len() != width) {
        return Err(err());
    }
    if groups.len() == 4 && width == 0 {
        return Ok(Vec::new());
    }

    let mut candidates: Vec<Vec<[TableCell; 4]>> = Vec::new();
    if width == 4 {
        candidates.push(
            groups
                .iter()
                .map(|g| [g[0].clone(), g[1].clone(), g[2].clone(), g[3].clone()])
                .collect(),
        );
    }
    if groups.len() == 4 && width > 0 {
        let transposed: Vec<[TableCell; 4]> = (0..width)
            .map(|c| {
                [
                    groups[0][c].clone(),
                    groups[1][c].clone(),
                    groups[2][c].clone(),
                    groups[3][c].clone(),
                ]
            })
            .collect();
        candidates.push(transposed);
    }

    let matches: Vec<Vec<[TableCell; 4]>> = candidates
        .into_iter()
        .filter(|rows| {
            rows.iter().all(|row| {
                row[0].as_nonempty_str().is_some()
                    && row[1].as_str().is_some()
                    && row[2].is_date_value()
                    && row[3].is_date_value()
            })
        })
        .collect();

    if matches.len() != 1 {
        return Err(err());
    }
    Ok(matches.into_iter().next().unwrap())
}

/// Resolve GetTable short-term EntryID -> canonical MailItem EntryID using `entry_aliases` cache.
pub fn resolve_canonical_metadata(
    backend: &dyn OutlookBackend,
    row: &mut MetadataRow,
    store_id: &str,
    sql: &Connection,
    session: &str,
) -> Result<()> {
    if row.is_canonical {
        return Ok(());
    }
    let short_id = row.entry_id.clone();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let cached: Option<(String, f64)> = sql
        .query_row(
            "SELECT canonical_id, last_used FROM entry_aliases WHERE session=? AND store_id=? AND short_id=? AND received=?",
            rusqlite::params![session, store_id, &short_id, &row.received],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if let Some((canonical_id, last_used)) = cached {
        if last_used < now - 86400.0 {
            let _ = sql.execute(
                "UPDATE entry_aliases SET last_used=? WHERE session=? AND store_id=? AND short_id=? AND received=?",
                rusqlite::params![now, session, store_id, &short_id, &row.received],
            );
        }
        row.entry_id = canonical_id;
        row.is_canonical = true;
        return Ok(());
    }

    let canonical_id = backend.resolve_canonical_id(&short_id, store_id)?;
    sql.execute(
        "INSERT OR REPLACE INTO entry_aliases VALUES (?,?,?,?,?,?)",
        rusqlite::params![session, store_id, &short_id, &row.received, &canonical_id, now],
    )?;
    row.entry_id = canonical_id;
    row.is_canonical = true;
    Ok(())
}

/// Trait abstracting Outlook Classic MAPI operations (implemented by `WinComOutlook` on Windows
/// and by mock adapters in unit/integration tests).
pub trait OutlookBackend {
    fn connected_pst_paths(&self) -> Result<Vec<String>>;
    fn session_key(&self) -> String;
    fn discover_sources(&self, cfg: &Config) -> Result<DiscoveryReport>;
    fn resolve_folder(&self, name: &str) -> Result<FolderDescriptor>;
    fn folder_item_count(&self, folder: &FolderDescriptor) -> Option<u64>;
    fn count_window(
        &self,
        folder: &FolderDescriptor,
        days: u32,
        now: DateTime<FixedOffset>,
    ) -> Result<u64>;
    fn scan_metadata(
        &self,
        folder: &FolderDescriptor,
        filters: &[String],
    ) -> Result<Box<dyn Iterator<Item = Result<MetadataRow>>>>;
    fn resolve_canonical_id(&self, short_id: &str, store_id: &str) -> Result<String>;
    #[allow(clippy::too_many_arguments)]
    fn read_mail(
        &self,
        entry_id: &str,
        store_id: &str,
        folder_name: &str,
        received: &str,
        modified: &str,
        index_attachments: bool,
        deadline: Instant,
        cancel_check: &dyn Fn() -> bool,
    ) -> Result<MailRecord>;
    fn read_mail_fresh_dates(
        &self,
        entry_id: &str,
        store_id: &str,
        folder_name: &str,
        index_attachments: bool,
        deadline: Instant,
        cancel_check: &dyn Fn() -> bool,
    ) -> Result<MailRecord>;
    fn read_mail_metadata_only(&self, entry_id: &str, store_id: &str) -> Result<MailMeta>;
}

const SYSTEM_FOLDER_NAMES: &[&str] = &[
    "junk e-mail",
    "junk",
    "spam",
    "trash",
    "deleted items",
    "迷惑メール",
    "ゴミ箱",
    "削除済みアイテム",
];

pub fn is_system_folder_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    SYSTEM_FOLDER_NAMES.contains(&lower.as_str())
}

pub fn is_valid_internet_message_id(s: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^<[^<>\s]+@[^<>\s]+>$").unwrap());
    re.is_match(s)
}

// ===========================================================================
// Real Windows COM implementation (`windows-rs` IDispatch + SAFEARRAY + WMI)
// ===========================================================================

#[cfg(windows)]
pub mod win_com {
    use super::*;
    use std::ffi::c_void;
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::core::BSTR;
    use windows::Win32::System::Com::{
        CLSIDFromProgID, CLSCTX_LOCAL_SERVER, CLSCTX_SERVER, COINIT_APARTMENTTHREADED,
        CoCreateInstance, CoInitializeEx, CoUninitialize, DISPATCH_METHOD, DISPATCH_PROPERTYGET,
        DISPATCH_PROPERTYPUT, DISPPARAMS, IDispatch, SAFEARRAY,
    };
    use windows::Win32::System::Ole::{
        DISPID_PROPERTYPUT, GetActiveObject, SafeArrayGetDim, SafeArrayGetElement,
        SafeArrayGetLBound, SafeArrayGetUBound,
    };
    use windows::core::{GUID, Interface, IUnknown, PCWSTR};
    use windows::Win32::System::Variant::{
        VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_DATE, VT_DISPATCH, VT_EMPTY, VT_I2,
        VT_I4, VT_INT, VT_NULL, VT_R4, VT_R8, VT_UI4, VT_UINT, VT_VARIANT, VariantClear,
    };

    /// RAII COM STA initializer.
    struct ComApartment;

    impl ComApartment {
        fn init() -> Result<Self> {
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                // S_OK (0) or S_FALSE (1) are both valid; RPC_E_CHANGED_MODE (0x80010106) means already initialized.
                if hr.is_err() && hr.0 != -2147417850_i32 {
                    return Err(AppError::Com {
                        hresult: hr.0,
                        context: "CoInitializeEx".into(),
                    });
                }
            }
            Ok(Self)
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    #[derive(Clone)]
    pub struct DispObj(pub IDispatch);

    pub enum DispArg {
        Str(String),
        I32(i32),
        Bool(bool),
        Dispatch(IDispatch),
    }

    impl DispArg {
        fn to_variant(&self) -> VARIANT {
            match self {
                Self::Str(s) => VARIANT::from(BSTR::from(s.as_str())),
                Self::I32(v) => VARIANT::from(*v),
                Self::Bool(b) => VARIANT::from(*b),
                Self::Dispatch(d) => VARIANT::from(d.clone()),
            }
        }
    }

    pub enum DispVal {
        Empty,
        Str(String),
        I64(i64),
        F64(f64),
        Date(f64),
        Bool(bool),
        Dispatch(DispObj),
        Matrix(Vec<Vec<TableCell>>),
    }

    impl DispVal {
        pub fn as_string(&self) -> String {
            match self {
                Self::Str(s) => s.clone(),
                Self::I64(i) => i.to_string(),
                Self::F64(f) => f.to_string(),
                Self::Bool(b) => b.to_string(),
                _ => String::new(),
            }
        }

        pub fn as_i64(&self) -> Option<i64> {
            match self {
                Self::I64(i) => Some(*i),
                Self::F64(f) => Some(*f as i64),
                _ => None,
            }
        }

        pub fn as_bool(&self) -> Option<bool> {
            match self {
                Self::Bool(b) => Some(*b),
                Self::I64(i) => Some(*i != 0),
                _ => None,
            }
        }

        pub fn into_dispatch(self) -> Result<DispObj> {
            match self {
                Self::Dispatch(d) => Ok(d),
                _ => Err(AppError::Com {
                    hresult: -2147352571,
                    context: "Expected COM IDispatch object".into(),
                }),
            }
        }
    }

    fn variant_to_cell(var: &VARIANT) -> TableCell {
        unsafe {
            let vt = var.Anonymous.Anonymous.vt;
            if vt == VT_EMPTY || vt == VT_NULL {
                return TableCell::Empty;
            }
            if vt == VT_BSTR {
                let bstr = &*var.Anonymous.Anonymous.Anonymous.bstrVal;
                let wide: &[u16] = bstr;
                return TableCell::Str(crate::text::safe_utf16(wide));
            }
            if vt == VT_DATE {
                return TableCell::Date(var.Anonymous.Anonymous.Anonymous.date);
            }
            TableCell::Other
        }
    }

    fn safearray_to_matrix(psa: *mut SAFEARRAY) -> Result<Vec<Vec<TableCell>>> {
        if psa.is_null() {
            return Ok(Vec::new());
        }
        unsafe {
            let dims = SafeArrayGetDim(psa);
            if dims == 1 {
                let lb = SafeArrayGetLBound(psa, 1).map_err(|e| AppError::Com {
                    hresult: e.code().0,
                    context: "SafeArrayGetLBound".into(),
                })?;
                let ub = SafeArrayGetUBound(psa, 1).map_err(|e| AppError::Com {
                    hresult: e.code().0,
                    context: "SafeArrayGetUBound".into(),
                })?;
                let mut row = Vec::new();
                for i in lb..=ub {
                    let mut elem = VARIANT::default();
                    let idx = [i];
                    SafeArrayGetElement(psa, idx.as_ptr(), &mut elem as *mut _ as *mut c_void)
                        .map_err(|e| AppError::Com {
                            hresult: e.code().0,
                            context: "SafeArrayGetElement".into(),
                        })?;
                    row.push(variant_to_cell(&elem));
                    let _ = VariantClear(&mut elem);
                }
                return Ok(vec![row]);
            }
            if dims != 2 {
                return Err(AppError::value(
                    "Unexpected Outlook metadata table shape or values",
                ));
            }
            let lb1 = SafeArrayGetLBound(psa, 1).map_err(|e| AppError::Com {
                hresult: e.code().0,
                context: "SafeArrayGetLBound(1)".into(),
            })?;
            let ub1 = SafeArrayGetUBound(psa, 1).map_err(|e| AppError::Com {
                hresult: e.code().0,
                context: "SafeArrayGetUBound(1)".into(),
            })?;
            let lb2 = SafeArrayGetLBound(psa, 2).map_err(|e| AppError::Com {
                hresult: e.code().0,
                context: "SafeArrayGetLBound(2)".into(),
            })?;
            let ub2 = SafeArrayGetUBound(psa, 2).map_err(|e| AppError::Com {
                hresult: e.code().0,
                context: "SafeArrayGetUBound(2)".into(),
            })?;
            let mut matrix = Vec::with_capacity((ub1 - lb1 + 1).max(0) as usize);
            for i in lb1..=ub1 {
                let mut row = Vec::with_capacity((ub2 - lb2 + 1).max(0) as usize);
                for j in lb2..=ub2 {
                    let mut elem = VARIANT::default();
                    let indices = [i, j];
                    SafeArrayGetElement(psa, indices.as_ptr(), &mut elem as *mut _ as *mut c_void)
                        .map_err(|e| AppError::Com {
                            hresult: e.code().0,
                            context: "SafeArrayGetElement(2D)".into(),
                        })?;
                    row.push(variant_to_cell(&elem));
                    let _ = VariantClear(&mut elem);
                }
                matrix.push(row);
            }
            Ok(matrix)
        }
    }

    fn variant_to_dispval(var: &VARIANT) -> Result<DispVal> {
        unsafe {
            let vt = var.Anonymous.Anonymous.vt;
            if vt == VT_EMPTY || vt == VT_NULL {
                return Ok(DispVal::Empty);
            }
            if (vt.0 & VT_ARRAY.0) != 0 {
                let base_vt = VARENUM(vt.0 & !VT_ARRAY.0);
                if base_vt == VT_VARIANT {
                    let psa = var.Anonymous.Anonymous.Anonymous.parray;
                    return Ok(DispVal::Matrix(safearray_to_matrix(psa)?));
                }
            }
            if vt == VT_BSTR {
                let bstr = &*var.Anonymous.Anonymous.Anonymous.bstrVal;
                let wide: &[u16] = bstr;
                return Ok(DispVal::Str(crate::text::safe_utf16(wide)));
            }
            if vt == VT_I4 {
                return Ok(DispVal::I64(i64::from(var.Anonymous.Anonymous.Anonymous.lVal)));
            }
            if vt == VT_I2 {
                return Ok(DispVal::I64(i64::from(var.Anonymous.Anonymous.Anonymous.iVal)));
            }
            if vt == VT_UI4 {
                return Ok(DispVal::I64(i64::from(var.Anonymous.Anonymous.Anonymous.ulVal)));
            }
            if vt == VT_INT {
                return Ok(DispVal::I64(i64::from(var.Anonymous.Anonymous.Anonymous.intVal)));
            }
            if vt == VT_UINT {
                return Ok(DispVal::I64(i64::from(var.Anonymous.Anonymous.Anonymous.uintVal)));
            }
            if vt == VT_R8 {
                return Ok(DispVal::F64(var.Anonymous.Anonymous.Anonymous.dblVal));
            }
            if vt == VT_R4 {
                return Ok(DispVal::F64(f64::from(var.Anonymous.Anonymous.Anonymous.fltVal)));
            }
            if vt == VT_DATE {
                return Ok(DispVal::Date(var.Anonymous.Anonymous.Anonymous.date));
            }
            if vt == VT_BOOL {
                let vb: VARIANT_BOOL = var.Anonymous.Anonymous.Anonymous.boolVal;
                return Ok(DispVal::Bool(vb.as_bool()));
            }
            if vt == VT_DISPATCH {
                if let Some(ref disp) = *var.Anonymous.Anonymous.Anonymous.pdispVal {
                    return Ok(DispVal::Dispatch(DispObj(disp.clone())));
                }
                return Ok(DispVal::Empty);
            }
            Ok(DispVal::Empty)
        }
    }

    impl DispObj {
        pub fn from_progid(prog_id: &str) -> Result<Self> {
            let wide: Vec<u16> = prog_id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let clsid = CLSIDFromProgID(PCWSTR(wide.as_ptr())).map_err(|e| AppError::Com {
                    hresult: e.code().0,
                    context: format!("CLSIDFromProgID({prog_id})"),
                })?;
                // Match pywin32's _GetGoodDispatch: try GetActiveObject first, then CoCreateInstance(CLSCTX_SERVER).
                let mut active: Option<IUnknown> = None;
                if GetActiveObject(&clsid, None, &mut active).is_ok()
                    && let Some(unk) = active
                    && let Ok(disp) = unk.cast::<IDispatch>()
                {
                    return Ok(Self(disp));
                }
                match CoCreateInstance::<_, IDispatch>(&clsid, None, CLSCTX_SERVER) {
                    Ok(disp) => Ok(Self(disp)),
                    Err(_) => {
                        let unk: IUnknown =
                            CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER).map_err(|e| {
                                AppError::Com {
                                    hresult: e.code().0,
                                    context: format!("CoCreateInstance({prog_id})"),
                                }
                            })?;
                        let disp: IDispatch = unk.cast().map_err(|e| AppError::Com {
                            hresult: e.code().0,
                            context: format!("QueryInterface(IDispatch, {prog_id})"),
                        })?;
                        Ok(Self(disp))
                    }
                }
            }
        }

        fn dispid(&self, name: &str) -> Result<i32> {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let ptrs = [PCWSTR(wide.as_ptr())];
            let mut id = 0i32;
            unsafe {
                self.0
                    .GetIDsOfNames(&GUID::zeroed(), ptrs.as_ptr(), 1, 0, &mut id)
                    .map_err(|e| AppError::Com {
                        hresult: e.code().0,
                        context: format!("GetIDsOfNames({name})"),
                    })?;
            }
            Ok(id)
        }

        fn invoke_raw(
            &self,
            name: &str,
            flags: windows::Win32::System::Com::DISPATCH_FLAGS,
            args: &[DispArg],
        ) -> Result<DispVal> {
            let dispid = self.dispid(name)?;
            // IDispatch requires arguments in reverse order
            let mut variants: Vec<VARIANT> = args.iter().rev().map(|a| a.to_variant()).collect();
            let mut prop_put_dispid = DISPID_PROPERTYPUT;
            let is_put = flags == DISPATCH_PROPERTYPUT;
            let params = DISPPARAMS {
                rgvarg: if variants.is_empty() {
                    std::ptr::null_mut()
                } else {
                    variants.as_mut_ptr()
                },
                rgdispidNamedArgs: if is_put {
                    &mut prop_put_dispid
                } else {
                    std::ptr::null_mut()
                },
                cArgs: variants.len() as u32,
                cNamedArgs: if is_put { 1 } else { 0 },
            };
            let mut result = VARIANT::default();
            unsafe {
                let hr = self.0.Invoke(
                    dispid,
                    &GUID::zeroed(),
                    0,
                    flags,
                    &params,
                    if is_put { None } else { Some(&mut result) },
                    None,
                    None,
                );
                for v in &mut variants {
                    let _ = VariantClear(v);
                }
                if let Err(e) = hr {
                    let _ = VariantClear(&mut result);
                    return Err(AppError::Com {
                        hresult: e.code().0,
                        context: format!("Invoke({name})"),
                    });
                }
                let val = variant_to_dispval(&result);
                let _ = VariantClear(&mut result);
                val
            }
        }

        /// Required COM property read with 6-attempt retry (0.2s between attempts),
        /// matching Python `outlook.com_attr`.
        pub fn get_prop_retry(&self, name: &str) -> Result<DispVal> {
            for attempt in 0..6 {
                match self.invoke_raw(name, DISPATCH_PROPERTYGET, &[]) {
                    Ok(v) => return Ok(v),
                    Err(e) if attempt < 5 => {
                        let _ = e;
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Err(e) => return Err(e),
                }
            }
            unreachable!()
        }

        pub fn get_prop(&self, name: &str) -> Result<DispVal> {
            self.invoke_raw(name, DISPATCH_PROPERTYGET, &[])
        }

        pub fn put_prop(&self, name: &str, arg: DispArg) -> Result<()> {
            let _ = self.invoke_raw(name, DISPATCH_PROPERTYPUT, &[arg])?;
            Ok(())
        }

        pub fn call(&self, name: &str, args: &[DispArg]) -> Result<DispVal> {
            self.invoke_raw(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, args)
        }

        pub fn safe_str(&self, name: &str, default: &str) -> String {
            match self.get_prop(name) {
                Ok(DispVal::Empty) | Err(_) => default.to_string(),
                Ok(v) => v.as_string(),
            }
        }

        pub fn safe_i64(&self, name: &str, default: i64) -> i64 {
            self.get_prop(name)
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(default)
        }

        /// Iterate a 1-based COM collection (`Count` + `Item(i)`).
        pub fn iter_collection(&self) -> Result<Vec<DispObj>> {
            let count = self.get_prop("Count")?.as_i64().unwrap_or(0).max(0) as i32;
            let mut items = Vec::with_capacity(count as usize);
            for i in 1..=count {
                if let Ok(val) = self.call("Item", &[DispArg::I32(i)])
                    && let Ok(obj) = val.into_dispatch()
                {
                    items.push(obj);
                }
            }
            Ok(items)
        }
    }

    /// Connect to WMI `root\cimv2` via `WbemScripting.SWbemLocator`.
    pub fn connect_wmi() -> Result<DispObj> {
        let locator = DispObj::from_progid("WbemScripting.SWbemLocator")?;
        locator
            .call(
                "ConnectServer",
                &[
                    DispArg::Str(".".into()),
                    DispArg::Str("root\\cimv2".into()),
                ],
            )?
            .into_dispatch()
    }

    /// Launch a detached process via WMI `Win32_Process.Create` (no Job Object inheritance).
    pub fn wmi_launch_process(command_line: &str) -> Result<()> {
        let _com = ComApartment::init()?;
        let wmi = connect_wmi()?;
        let startup_cls = wmi
            .call("Get", &[DispArg::Str("Win32_ProcessStartup".into())])?
            .into_dispatch()?;
        let startup = startup_cls.call("SpawnInstance_", &[])?.into_dispatch()?;
        startup.put_prop("ShowWindow", DispArg::I32(0))?;

        let proc_cls = wmi
            .call("Get", &[DispArg::Str("Win32_Process".into())])?
            .into_dispatch()?;
        let methods = proc_cls.get_prop("Methods_")?.into_dispatch()?;
        let create_method = methods
            .call("Item", &[DispArg::Str("Create".into())])?
            .into_dispatch()?;
        let in_params_cls = create_method.get_prop("InParameters")?.into_dispatch()?;
        let args = in_params_cls.call("SpawnInstance_", &[])?.into_dispatch()?;
        args.put_prop("CommandLine", DispArg::Str(command_line.to_string()))?;
        args.put_prop(
            "ProcessStartupInformation",
            DispArg::Dispatch(startup.0.clone()),
        )?;

        let result = proc_cls
            .call(
                "ExecMethod_",
                &[
                    DispArg::Str("Create".into()),
                    DispArg::Dispatch(args.0.clone()),
                ],
            )?
            .into_dispatch()?;
        let ret_val = result.get_prop("ReturnValue")?.as_i64().unwrap_or(-1) as i32;
        if ret_val != 0 {
            return Err(AppError::WmiLaunch { code: ret_val });
        }
        Ok(())
    }

    pub struct WinComOutlook {
        _apartment: ComApartment,
        namespace: DispObj,
    }

    impl WinComOutlook {
        pub fn connect() -> Result<Self> {
            let apartment = ComApartment::init()?;
            let app = DispObj::from_progid("Outlook.Application")?;
            let namespace = app
                .call("GetNamespace", &[DispArg::Str("MAPI".into())])?
                .into_dispatch()?;
            Ok(Self {
                _apartment: apartment,
                namespace,
            })
        }

        fn item_date(item: &DispObj, prop_name: &str, mapi_tag: &str) -> String {
            if let Ok(pa_val) = item.get_prop("PropertyAccessor")
                && let Ok(pa) = pa_val.into_dispatch()
                && let Ok(DispVal::Date(d)) = pa.call("GetProperty", &[DispArg::Str(mapi_tag.into())])
            {
                return ole_date_to_iso(d, true);
            }
            match item.get_prop(prop_name) {
                Ok(DispVal::Date(d)) => ole_date_to_iso(d, false),
                Ok(DispVal::Str(s)) => s,
                _ => String::new(),
            }
        }

        fn read_mail_meta(item: &DispObj) -> MailMeta {
            let mut message_id = String::new();
            if let Ok(pa_val) = item.get_prop("PropertyAccessor")
                && let Ok(pa) = pa_val.into_dispatch()
            {
                for tag in [MAPI_MSG_ID_W, MAPI_MSG_ID_A] {
                    if let Ok(val) = pa.call("GetProperty", &[DispArg::Str(tag.into())]) {
                        let candidate = val.as_string().trim().to_string();
                        if is_valid_internet_message_id(&candidate) {
                            message_id = candidate;
                            break;
                        }
                    }
                }
            }
            let has_attachments = item
                .get_prop("Attachments")
                .ok()
                .and_then(|v| v.into_dispatch().ok())
                .and_then(|att| att.get_prop("Count").ok())
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                > 0;

            MailMeta {
                sender_name: item.safe_str("SenderName", ""),
                cc: item.safe_str("CC", ""),
                internet_message_id: message_id,
                has_attachments,
                categories: item.safe_str("Categories", ""),
                importance: item.safe_i64("Importance", 1),
            }
        }

        fn get_folder_obj(&self, folder: &FolderDescriptor) -> Result<DispObj> {
            self.namespace
                .call(
                    "GetFolderFromID",
                    &[
                        DispArg::Str(folder.entry_id.clone()),
                        DispArg::Str(folder.store_id.clone()),
                    ],
                )?
                .into_dispatch()
        }

        #[allow(clippy::too_many_arguments)]
        fn read_item_full(
            &self,
            item: &DispObj,
            store_id: &str,
            folder_name: &str,
            received: &str,
            modified: &str,
            index_attachments: bool,
            deadline: Instant,
            cancel_check: &dyn Fn() -> bool,
        ) -> Result<MailRecord> {
            let entry_id = item.get_prop_retry("EntryID")?.as_string();
            let subject = item.get_prop("Subject")?.as_string();
            let body = item.get_prop("Body")?.as_string();
            let mut sender = item.safe_str("SenderEmailAddress", "");
            if let Ok(pa_val) = item.get_prop("PropertyAccessor")
                && let Ok(pa) = pa_val.into_dispatch()
                && let Ok(val) = pa.call("GetProperty", &[DispArg::Str(MAPI_SENDER_SMTP.into())])
            {
                let smtp = val.as_string();
                if !smtp.is_empty() {
                    sender = smtp;
                }
            }

            let meta = Self::read_mail_meta(item);
            let mut attachments_out = Vec::new();
            let mut attachment_errors = Vec::new();
            if index_attachments
                && let Ok(att_val) = item.get_prop("Attachments")
                && let Ok(coll) = att_val.into_dispatch()
            {
                let count = coll.safe_i64("Count", 0).max(0) as usize;
                let mut entries: Vec<(String, u64)> = Vec::new();
                let mut att_objs: Vec<Option<DispObj>> = Vec::new();
                for pos in 1..=count.min(crate::attachments::MAX_ATTACHMENTS_PER_MAIL) {
                    if let Ok(a_val) = coll.call("Item", &[DispArg::I32(pos as i32)])
                        && let Ok(a_obj) = a_val.into_dispatch()
                    {
                        let fname = a_obj.safe_str("FileName", "");
                        let fsize = a_obj.safe_i64("Size", 0).max(0) as u64;
                        entries.push((fname, fsize));
                        att_objs.push(Some(a_obj));
                    } else {
                        entries.push((String::new(), 0));
                        att_objs.push(None);
                    }
                }
                let (found, errs) = crate::attachments::process_saved_attachments(
                    &entries,
                    count,
                    deadline,
                    cancel_check,
                    |pos_1based, target: &Path| {
                        let a_obj = att_objs
                            .get(pos_1based - 1)
                            .and_then(|o| o.as_ref())
                            .ok_or_else(|| AppError::value("Attachment item unavailable"))?;
                        let _ = a_obj.call(
                            "SaveAsFile",
                            &[DispArg::Str(target.to_string_lossy().into_owned())],
                        )?;
                        Ok(())
                    },
                );
                attachments_out = found;
                attachment_errors = errs;
            }

            Ok(MailRecord {
                id: pyjson::sha256_hex(&format!("{store_id}:{entry_id}")),
                entry_id,
                store_id: store_id.to_string(),
                folder: folder_name.to_string(),
                subject,
                body,
                sender,
                recipients: item.safe_str("To", ""),
                received: received.to_string(),
                modified: modified.to_string(),
                conversation_id: item.safe_str("ConversationID", ""),
                meta,
                attachments: attachments_out,
                attachment_errors,
            })
        }
    }

    struct WinComTableIter {
        tbl: DispObj,
        buf: std::collections::VecDeque<MetadataRow>,
        done: bool,
    }

    impl Iterator for WinComTableIter {
        type Item = Result<MetadataRow>;

        fn next(&mut self) -> Option<Self::Item> {
            if let Some(row) = self.buf.pop_front() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            if self
                .tbl
                .get_prop("EndOfTable")
                .ok()
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                self.done = true;
                return None;
            }
            let arr_val = match self.tbl.call("GetArray", &[DispArg::I32(64)]) {
                Ok(v) => v,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            let matrix = match arr_val {
                DispVal::Empty => {
                    self.done = true;
                    return None;
                }
                DispVal::Matrix(m) => m,
                _ => {
                    self.done = true;
                    return Some(Err(AppError::value(
                        "Unexpected Outlook metadata table shape or values",
                    )));
                }
            };
            let rows = match normalize_metadata_matrix(&matrix) {
                Ok(r) => r,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            if rows.is_empty() {
                self.done = true;
                return None;
            }
            for r in rows {
                let eid = r[0].as_nonempty_str().unwrap_or("").to_string();
                let mclass = r[1].as_str().unwrap_or("");
                self.buf.push_back(MetadataRow {
                    entry_id: eid.clone(),
                    cursor_id: eid,
                    is_mail: mclass.starts_with("IPM.Note"),
                    received: r[2].to_iso_utc(),
                    modified: r[3].to_iso_utc(),
                    source: "GetTable".to_string(),
                    is_canonical: false,
                });
            }
            self.buf.pop_front().map(Ok)
        }
    }

    struct WinComItemsIter {
        coll: DispObj,
        index: i32,
        count: i32,
    }

    impl Iterator for WinComItemsIter {
        type Item = Result<MetadataRow>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.index > self.count {
                return None;
            }
            let idx = self.index;
            self.index += 1;
            let item = match self
                .coll
                .call("Item", &[DispArg::I32(idx)])
                .and_then(|v| v.into_dispatch())
            {
                Ok(obj) => obj,
                Err(e) => return Some(Err(e)),
            };
            let eid = match item.get_prop_retry("EntryID") {
                Ok(v) => v.as_string(),
                Err(e) => return Some(Err(e)),
            };
            Some(Ok(MetadataRow {
                entry_id: eid.clone(),
                cursor_id: eid,
                is_mail: item.safe_i64("Class", 0) == 43,
                received: WinComOutlook::item_date(&item, "ReceivedTime", MAPI_RECEIVED_UTC),
                modified: WinComOutlook::item_date(
                    &item,
                    "LastModificationTime",
                    MAPI_MODIFIED_UTC,
                ),
                source: "Items".to_string(),
                is_canonical: true,
            }))
        }
    }

    impl OutlookBackend for WinComOutlook {
        fn connected_pst_paths(&self) -> Result<Vec<String>> {
            let stores = self.namespace.get_prop("Stores")?.into_dispatch()?;
            let mut out = Vec::new();
            for store in stores.iter_collection()? {
                let fp = store.safe_str("FilePath", "");
                if !fp.is_empty() {
                    out.push(fp);
                }
            }
            Ok(out)
        }

        fn session_key(&self) -> String {
            let compute = || -> Result<String> {
                let profile = self.namespace.get_prop("CurrentProfileName")?.as_string();
                let wmi = connect_wmi()?;
                let procs = wmi
                    .call(
                        "ExecQuery",
                        &[DispArg::Str(
                            "SELECT ProcessId,CreationDate FROM Win32_Process WHERE Name='OUTLOOK.EXE'"
                                .into(),
                        )],
                    )?
                    .into_dispatch()?;
                let mut identities = Vec::new();
                for proc in procs.iter_collection()? {
                    let pid = proc.safe_str("ProcessId", "");
                    let created = proc.safe_str("CreationDate", "");
                    if !pid.is_empty() {
                        identities.push(format!("{pid}:{created}"));
                    }
                }
                if identities.is_empty() {
                    return Err(AppError::Other("No OUTLOOK.EXE process found".into()));
                }
                identities.sort();
                let val = json!([profile, identities]);
                Ok(pyjson::sha256_hex(&pyjson::dumps(&val, false, true)))
            };
            compute().unwrap_or_else(|_| Uuid::new_v4().to_string())
        }

        fn discover_sources(&self, cfg: &Config) -> Result<DiscoveryReport> {
            let stores_coll = self.namespace.get_prop("Stores")?.into_dispatch()?;
            let mut stores_json: Vec<Value> = Vec::new();
            let mut targets: Vec<FolderDescriptor> = Vec::new();
            let mut errors: Vec<Value> = Vec::new();

            for store in stores_coll.iter_collection()? {
                let name = store.safe_str("DisplayName", "Outlook store");
                let mut excluded_ids: HashSet<String> = HashSet::new();
                if cfg.exclude_system_folders {
                    for kind in [3, 20, 23] {
                        if let Ok(f_val) = store.call("GetDefaultFolder", &[DispArg::I32(kind)])
                            && let Ok(f_obj) = f_val.into_dispatch()
                            && let Ok(eid) = f_obj.get_prop_retry("EntryID")
                        {
                            excluded_ids.insert(eid.as_string());
                        }
                    }
                }
                if let Ok(sf_val) = store.call("GetSearchFolders", &[])
                    && let Ok(sf_coll) = sf_val.into_dispatch()
                    && let Ok(sf_items) = sf_coll.iter_collection()
                {
                    for sf in sf_items {
                        if let Ok(eid) = sf.get_prop_retry("EntryID") {
                            excluded_ids.insert(eid.as_string());
                        }
                    }
                }

                let file_path = store.safe_str("FilePath", "");
                let mut store_id = store.safe_str("StoreID", "");
                let is_pst = file_path.to_lowercase().ends_with(".pst");
                let mut folder_infos: Vec<Value> = Vec::new();

                let walk_res: Result<()> = (|| {
                    let root = store.call("GetRootFolder", &[])?.into_dispatch()?;
                    if store_id.is_empty() {
                        store_id = root.get_prop_retry("StoreID")?.as_string();
                    }
                    let mut stack: Vec<(DispObj, String, usize)> = vec![(root, name.clone(), 0)];
                    let mut visited: HashSet<String> = HashSet::new();
                    while let Some((folder, path, depth)) = stack.pop() {
                        let entry = folder.get_prop_retry("EntryID")?.as_string();
                        if !visited.insert(entry.clone()) {
                            continue;
                        }
                        if depth > 64 || visited.len() > 5000 {
                            return Err(AppError::value(
                                "Outlook folder hierarchy exceeds traversal limit",
                            ));
                        }
                        let fname = folder.safe_str("Name", "");
                        let sys_name = is_system_folder_name(&fname);
                        let excluded_path = excluded_ids.contains(&entry)
                            || (cfg.exclude_system_folders && sys_name)
                            || cfg
                                .excluded_folders
                                .iter()
                                .any(|pat| pyjson::fnmatch_casefold(&path, pat));

                        let item_count = folder
                            .get_prop("Items")
                            .ok()
                            .and_then(|v| v.into_dispatch().ok())
                            .and_then(|it| it.get_prop("Count").ok())
                            .and_then(|v| v.as_i64())
                            .filter(|&c| c >= 0)
                            .map(|c| c as u64);
                        let mail_folder = folder.safe_i64("DefaultItemType", -1) == 0;
                        let included = mail_folder && !excluded_path;

                        folder_infos.push(json!({
                            "path": path,
                            "item_count": item_count,
                            "mail_folder": mail_folder,
                            "included": included,
                        }));

                        if excluded_path {
                            continue;
                        }
                        if mail_folder {
                            let f_store = folder.get_prop_retry("StoreID")?.as_string();
                            targets.push(FolderDescriptor {
                                path: path.clone(),
                                store_id: f_store,
                                entry_id: entry,
                                item_count,
                                mail_folder,
                                included,
                            });
                        }
                        if let Ok(children_val) = folder.get_prop("Folders")
                            && let Ok(children) = children_val.into_dispatch()
                        {
                            for child in children.iter_collection()? {
                                let cname = child.safe_str("Name", "");
                                stack.push((child, format!("{path}/{cname}"), depth + 1));
                            }
                        }
                    }
                    Ok(())
                })();

                if let Err(err) = walk_res {
                    errors.push(json!({
                        "store": name,
                        "error": err.error_type(),
                    }));
                }

                stores_json.push(json!({
                    "name": name,
                    "store_id": store_id,
                    "file_path": file_path,
                    "is_pst": is_pst,
                    "folders": folder_infos,
                }));
            }

            Ok(DiscoveryReport {
                report_json: json!({
                    "stores": stores_json,
                    "errors": errors,
                    "target_folders": targets.len(),
                }),
                targets,
            })
        }

        fn resolve_folder(&self, name: &str) -> Result<FolderDescriptor> {
            let known_id = |s: &str| -> Option<i32> {
                match s.to_lowercase().as_str() {
                    "inbox" => Some(6),
                    "sent" => Some(5),
                    "drafts" => Some(16),
                    "deleted" => Some(3),
                    "junk" => Some(23),
                    _ => None,
                }
            };

            let folder_obj = if let Some(kind) = known_id(name) {
                self.namespace
                    .call("GetDefaultFolder", &[DispArg::I32(kind)])?
                    .into_dispatch()?
            } else {
                let normalized = name.replace('\\', "/");
                let mut segments: Vec<&str> = normalized.split('/').collect();
                let inbox = self
                    .namespace
                    .call("GetDefaultFolder", &[DispArg::I32(6)])?
                    .into_dispatch()?;
                let mut root = inbox.get_prop("Parent")?.into_dispatch()?;
                let stores = self.namespace.get_prop("Stores")?.into_dispatch()?;
                for store in stores.iter_collection()? {
                    if store.safe_str("DisplayName", "").eq_ignore_ascii_case(segments[0]) {
                        if segments.len() == 2
                            && let Some(kind) = known_id(segments[1])
                        {
                            let f = store
                                .call("GetDefaultFolder", &[DispArg::I32(kind)])?
                                .into_dispatch()?;
                            return Ok(FolderDescriptor {
                                path: name.to_string(),
                                store_id: f.get_prop_retry("StoreID")?.as_string(),
                                entry_id: f.get_prop_retry("EntryID")?.as_string(),
                                item_count: f
                                    .get_prop("Items")
                                    .ok()
                                    .and_then(|v| v.into_dispatch().ok())
                                    .and_then(|it| it.get_prop("Count").ok())
                                    .and_then(|v| v.as_i64())
                                    .filter(|&c| c >= 0)
                                    .map(|c| c as u64),
                                mail_folder: true,
                                included: true,
                            });
                        }
                        root = store.call("GetRootFolder", &[])?.into_dispatch()?;
                        segments.remove(0);
                        break;
                    }
                }
                for part in segments {
                    let children = root.get_prop("Folders")?.into_dispatch()?;
                    let mut found = None;
                    for child in children.iter_collection()? {
                        if child.safe_str("Name", "").eq_ignore_ascii_case(part) {
                            found = Some(child);
                            break;
                        }
                    }
                    root = found
                        .ok_or_else(|| AppError::value(format!("Outlook folder not found: {name}")))?;
                }
                root
            };

            let item_count = folder_obj
                .get_prop("Items")
                .ok()
                .and_then(|v| v.into_dispatch().ok())
                .and_then(|it| it.get_prop("Count").ok())
                .and_then(|v| v.as_i64())
                .filter(|&c| c >= 0)
                .map(|c| c as u64);

            Ok(FolderDescriptor {
                path: name.to_string(),
                store_id: folder_obj.get_prop_retry("StoreID")?.as_string(),
                entry_id: folder_obj.get_prop_retry("EntryID")?.as_string(),
                item_count,
                mail_folder: folder_obj.safe_i64("DefaultItemType", 0) == 0,
                included: true,
            })
        }

        fn folder_item_count(&self, folder: &FolderDescriptor) -> Option<u64> {
            let f = self.get_folder_obj(folder).ok()?;
            f.get_prop("Items")
                .ok()?
                .into_dispatch()
                .ok()?
                .get_prop("Count")
                .ok()?
                .as_i64()
                .filter(|&c| c >= 0)
                .map(|c| c as u64)
        }

        fn count_window(
            &self,
            folder: &FolderDescriptor,
            days: u32,
            now: DateTime<FixedOffset>,
        ) -> Result<u64> {
            let f = self.get_folder_obj(folder)?;
            let cutoff = now - chrono::Duration::days(i64::from(days));
            let expr = format!("[ReceivedTime] >= '{}'", date_literal(cutoff)?);
            let value = if let Ok(tbl_val) = f.call("GetTable", &[DispArg::Str(expr.clone())])
                && let Ok(tbl) = tbl_val.into_dispatch()
                && let Ok(cnt_val) = tbl.call("GetRowCount", &[])
                && let Some(cnt) = cnt_val.as_i64()
            {
                cnt
            } else {
                let items = f.get_prop("Items")?.into_dispatch()?;
                let restricted = items
                    .call("Restrict", &[DispArg::Str(expr)])?
                    .into_dispatch()?;
                restricted
                    .get_prop("Count")?
                    .as_i64()
                    .ok_or_else(|| AppError::value("Outlook returned an invalid row count"))?
            };
            if value < 0 {
                return Err(AppError::value("Outlook returned an invalid row count"));
            }
            Ok(value as u64)
        }

        fn scan_metadata(
            &self,
            folder: &FolderDescriptor,
            filters: &[String],
        ) -> Result<Box<dyn Iterator<Item = Result<MetadataRow>>>> {
            let f = self.get_folder_obj(folder)?;
            let expr = filters.join(" AND ");

            // Try fast GetTable first; stream batches lazily via GetArray(64) so large folders
            // (100k+ items) never drain beyond the active scan/email/time budget.
            let table_opt: Option<DispObj> = (|| -> Result<DispObj> {
                let tbl = if expr.is_empty() {
                    f.call("GetTable", &[])?.into_dispatch()?
                } else {
                    f.call("GetTable", &[DispArg::Str(expr.clone())])?
                        .into_dispatch()?
                };
                let cols = tbl.get_prop("Columns")?.into_dispatch()?;
                let _ = cols.call("RemoveAll", &[])?;
                for name in ["EntryID", "MessageClass", MAPI_RECEIVED_UTC, MAPI_MODIFIED_UTC] {
                    let _ = cols.call("Add", &[DispArg::Str(name.into())])?;
                }
                let _ = tbl.call(
                    "Sort",
                    &[DispArg::Str("ReceivedTime".into()), DispArg::Bool(true)],
                )?;
                Ok(tbl)
            })()
            .ok();

            if let Some(tbl) = table_opt {
                return Ok(Box::new(WinComTableIter {
                    tbl,
                    buf: std::collections::VecDeque::new(),
                    done: false,
                }));
            }

            let items_raw = f.get_prop("Items")?.into_dispatch()?;
            let items = if expr.is_empty() {
                items_raw
            } else {
                items_raw
                    .call("Restrict", &[DispArg::Str(expr)])?
                    .into_dispatch()?
            };
            let _ = items.call(
                "Sort",
                &[DispArg::Str("[ReceivedTime]".into()), DispArg::Bool(true)],
            );
            let count = items.get_prop("Count")?.as_i64().unwrap_or(0).max(0) as i32;
            Ok(Box::new(WinComItemsIter {
                coll: items,
                index: 1,
                count,
            }))
        }

        fn resolve_canonical_id(&self, short_id: &str, store_id: &str) -> Result<String> {
            let item = self
                .namespace
                .call(
                    "GetItemFromID",
                    &[
                        DispArg::Str(short_id.to_string()),
                        DispArg::Str(store_id.to_string()),
                    ],
                )?
                .into_dispatch()?;
            Ok(item.get_prop_retry("EntryID")?.as_string())
        }

        #[allow(clippy::too_many_arguments)]
    fn read_mail(
            &self,
            entry_id: &str,
            store_id: &str,
            folder_name: &str,
            received: &str,
            modified: &str,
            index_attachments: bool,
            deadline: Instant,
            cancel_check: &dyn Fn() -> bool,
        ) -> Result<MailRecord> {
            let item = self
                .namespace
                .call(
                    "GetItemFromID",
                    &[
                        DispArg::Str(entry_id.to_string()),
                        DispArg::Str(store_id.to_string()),
                    ],
                )?
                .into_dispatch()?;
            self.read_item_full(
                &item,
                store_id,
                folder_name,
                received,
                modified,
                index_attachments,
                deadline,
                cancel_check,
            )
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
            let item = self
                .namespace
                .call(
                    "GetItemFromID",
                    &[
                        DispArg::Str(entry_id.to_string()),
                        DispArg::Str(store_id.to_string()),
                    ],
                )?
                .into_dispatch()?;
            let received = Self::item_date(&item, "ReceivedTime", MAPI_RECEIVED_UTC);
            let modified = Self::item_date(&item, "LastModificationTime", MAPI_MODIFIED_UTC);
            self.read_item_full(
                &item,
                store_id,
                folder_name,
                &received,
                &modified,
                index_attachments,
                deadline,
                cancel_check,
            )
        }

        fn read_mail_metadata_only(&self, entry_id: &str, store_id: &str) -> Result<MailMeta> {
            let item = self
                .namespace
                .call(
                    "GetItemFromID",
                    &[
                        DispArg::Str(entry_id.to_string()),
                        DispArg::Str(store_id.to_string()),
                    ],
                )?
                .into_dispatch()?;
            Ok(Self::read_mail_meta(&item))
        }
    }
}

/// Connect to the live Outlook Classic COM backend (Windows only).
pub fn connect_live_outlook() -> Result<Box<dyn OutlookBackend>> {
    #[cfg(windows)]
    {
        Ok(Box::new(win_com::WinComOutlook::connect()?))
    }
    #[cfg(not(windows))]
    {
        Err(AppError::Other(
            "Outlook Classic COM automation is only supported on Windows.".into(),
        ))
    }
}
