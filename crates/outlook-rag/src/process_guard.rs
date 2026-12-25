//! Windows Job Object ownership so helper/worker descendants are reaped even on abrupt death.

use crate::error::Result;

pub const JOB_ENV: &str = "_OUTLOOK_RAG_HELPER_JOB";

#[cfg(windows)]
pub struct JobGuard {
    handle: windows::Win32::Foundation::HANDLE,
    pub name: String,
}

#[cfg(windows)]
unsafe impl Send for JobGuard {}
#[cfg(windows)]
unsafe impl Sync for JobGuard {}

#[cfg(windows)]
impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
pub struct JobGuard {
    pub name: String,
}

/// Create a named Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
#[cfg(windows)]
pub fn create_kill_on_close_job() -> Result<JobGuard> {
    use crate::error::AppError;
    use std::ffi::c_void;
    use uuid::Uuid;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows::core::PCWSTR;

    let name = format!("outlook-rag-helper-{}", Uuid::new_v4().simple());
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateJobObjectW(None, PCWSTR(wide.as_ptr()))
            .map_err(|e| AppError::Other(format!("CreateJobObjectW failed: {e}")))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(handle);
            return Err(AppError::Other(format!("SetInformationJobObject failed: {e}")));
        }
        Ok(JobGuard { handle, name })
    }
}

#[cfg(not(windows))]
pub fn create_kill_on_close_job() -> Result<JobGuard> {
    Ok(JobGuard {
        name: String::new(),
    })
}

/// Assign a running child PID to a `JobGuard` (Windows).
#[cfg(windows)]
pub fn attach_pid(job: &JobGuard, pid: u32) -> Result<()> {
    use crate::error::AppError;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{AssignProcessToJobObject, IsProcessInJob};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    unsafe {
        let proc = OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION,
            false,
            pid,
        )
        .map_err(|e| AppError::Other(format!("OpenProcess failed: {e}")))?;
        let mut in_job = windows::core::BOOL(0);
        let check = IsProcessInJob(proc, Some(job.handle), &mut in_job);
        let res = if check.is_ok() && !in_job.as_bool() {
            AssignProcessToJobObject(job.handle, proc)
                .map_err(|e| AppError::Other(format!("AssignProcessToJobObject failed: {e}")))
        } else {
            Ok(())
        };
        let _ = CloseHandle(proc);
        res
    }
}

#[cfg(not(windows))]
pub fn attach_pid(_job: &JobGuard, _pid: u32) -> Result<()> {
    Ok(())
}

/// Register the current process into the parent-owned Job Object named by `_OUTLOOK_RAG_HELPER_JOB`,
/// then immediately close our temporary handle so the parent remains sole owner.
#[cfg(windows)]
pub fn join_job() -> Result<()> {
    use crate::error::AppError;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, IsProcessInJob, OpenJobObjectW,
    };
    const JOB_OBJECT_ASSIGN_PROCESS: u32 = 0x0001;
    const JOB_OBJECT_QUERY: u32 = 0x0004;
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::core::PCWSTR;

    let Some(name) = std::env::var(JOB_ENV).ok().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    unsafe {
        std::env::remove_var(JOB_ENV);
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let job = OpenJobObjectW(
            JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY,
            false,
            PCWSTR(wide.as_ptr()),
        )
        .map_err(|e| AppError::Other(format!("OpenJobObjectW failed: {e}")))?;
        let current = GetCurrentProcess();
        let mut in_job = windows::core::BOOL(0);
        let check = IsProcessInJob(current, Some(job), &mut in_job);
        let res = if check.is_ok() && !in_job.as_bool() {
            AssignProcessToJobObject(job, current)
                .map_err(|e| AppError::Other(format!("AssignProcessToJobObject failed: {e}")))
        } else {
            Ok(())
        };
        let _ = CloseHandle(job);
        res
    }
}

#[cfg(not(windows))]
pub fn join_job() -> Result<()> {
    Ok(())
}

/// Constrain the current process to a 1 GiB memory limit (used by `_attachment-worker`).
#[cfg(windows)]
pub fn constrain_memory_1gib() -> Result<JobGuard> {
    use crate::error::AppError;
    use std::ffi::c_void;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::core::PCWSTR;

    unsafe {
        let handle = CreateJobObjectW(None, PCWSTR::null())
            .map_err(|e| AppError::Other(format!("CreateJobObjectW failed: {e}")))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        info.ProcessMemoryLimit = 1024 * 1024 * 1024;
        if let Err(e) = SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(handle);
            return Err(AppError::Other(format!("SetInformationJobObject failed: {e}")));
        }
        let _ = AssignProcessToJobObject(handle, GetCurrentProcess());
        Ok(JobGuard {
            handle,
            name: String::new(),
        })
    }
}

#[cfg(not(windows))]
pub fn constrain_memory_1gib() -> Result<JobGuard> {
    Ok(JobGuard {
        name: String::new(),
    })
}

/// Query RSS (WorkingSetSize in bytes) of a running PID on Windows.
#[cfg(windows)]
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid).ok()?;
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let ok = GetProcessMemoryInfo(
            handle,
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok {
            Some(counters.WorkingSetSize as u64)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
pub fn process_rss_bytes(_pid: u32) -> Option<u64> {
    None
}
