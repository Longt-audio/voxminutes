//! Windows job-object helper.
//!
//! Assigns FFmpeg (and the legacy Python backend) to a process-wide job with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so that all child processes are
//! terminated automatically when the Tauri parent process exits (including
//! crashes or force kills that bypass the normal `RunEvent::Exit` cleanup).

#![cfg(target_os = "windows")]

use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::sync::atomic::{AtomicUsize, Ordering};

// Raw FFI types
pub type HANDLE = *mut std::ffi::c_void;
pub type DWORD = u32;
pub type BOOL = i32;

#[repr(C)]
struct LARGE_INTEGER {
    low_part: DWORD,
    high_part: i32,
}

#[repr(C)]
struct IO_COUNTERS {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    per_process_user_time_limit: LARGE_INTEGER,
    per_job_user_time_limit: LARGE_INTEGER,
    limit_flags: DWORD,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: DWORD,
    affinity: usize,
    priority_class: DWORD,
    scheduling_class: DWORD,
}

#[repr(C)]
struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    basic_limit_information: JOBOBJECT_BASIC_LIMIT_INFORMATION,
    io_info: IO_COUNTERS,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x2000;
const TRUE: BOOL = 1;

extern "system" {
    fn CreateJobObjectW(lpJobAttributes: HANDLE, lpName: *const u16) -> HANDLE;
    fn SetInformationJobObject(
        hJob: HANDLE,
        JobObjectInfoClass: i32,
        lpJobObjectInfo: *const std::ffi::c_void,
        cbJobObjectInfoLength: DWORD,
    ) -> BOOL;
    fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
}

/// Put `child` into a kill-on-close job object.
pub fn assign_child_to_job(child: &Child) {
    assign_raw_handle_to_job(child.as_raw_handle() as HANDLE);
}

/// One process-wide job object shared by every FFmpeg child. The handle is
/// intentionally never closed: when the Tauri process exits, Windows closes it
/// and kills every process still in the job. Reusing one job avoids leaking a
/// kernel handle per checkpoint encode.
static JOB_HANDLE: AtomicUsize = AtomicUsize::new(0);

fn get_or_create_job() -> HANDLE {
    let existing = JOB_HANDLE.load(Ordering::Acquire);
    if existing != 0 {
        return existing as HANDLE;
    }
    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            log::warn!("CreateJobObjectW failed; children will not be auto-killed on parent exit");
            return std::ptr::null_mut();
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
        );
        if ok != TRUE {
            log::warn!("SetInformationJobObject failed; children will not be auto-killed on parent exit");
            CloseHandle(job);
            return std::ptr::null_mut();
        }

        match JOB_HANDLE.compare_exchange(0, job as usize, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                log::info!("Created process-wide kill-on-close job object");
                job
            }
            Err(existing) => {
                // Another thread won the race; close our duplicate.
                CloseHandle(job);
                existing as HANDLE
            }
        }
    }
}

/// Put an already-open process handle into the shared kill-on-close job object.
///
/// Used for `tokio::process::Child` (FFmpeg) where we only have a raw handle,
/// as well as for the legacy synchronous Python backend child.
pub fn assign_raw_handle_to_job(process_handle: HANDLE) {
    if process_handle.is_null() {
        log::warn!("Cannot assign null process handle to job object");
        return;
    }
    let job = get_or_create_job();
    if job.is_null() {
        return;
    }
    unsafe {
        let ok = AssignProcessToJobObject(job, process_handle);
        if ok != TRUE {
            // The parent may already be in a job (debugger, shell, etc.).
            log::warn!(
                "AssignProcessToJobObject failed; child will not be auto-killed on parent exit"
            );
            return;
        }
        log::info!("Child process assigned to kill-on-close job object");
    }
}
