// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Contain the suspended OpenSSH child before its first instruction. A single
//! non-inherited job handle covers every descendant, including Match exec.

use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::ptr::null;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

#[expect(
    unsafe_code,
    reason = "Win32 returns new kernel handles; OwnedHandle closes them"
)]
fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: Each caller supplies a freshly created, uniquely owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[expect(
    unsafe_code,
    reason = "Win32 job assignment and thread resumption have no std wrappers"
)]
pub(super) fn contain(child: &tokio::process::Child) -> io::Result<OwnedHandle> {
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("missing child ID"))?;
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("missing child handle"))?;
    // SAFETY: Null attributes create an unnamed non-inheritable job. All
    // handles below remain owned through each call. Both structs are plain
    // Win32 value types, initialized with their documented sizes.
    unsafe {
        let job = owned(CreateJobObjectW(null(), null()))?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits).try_into().expect("job limits size"),
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Tokio exposes the process handle but closes its initial thread
        // handle. The process was created suspended and has exactly one thread.
        let threads = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>()
                .try_into()
                .expect("thread entry size"),
            ..Default::default()
        };
        let mut found = Thread32First(threads.as_raw_handle(), &raw mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = owned(OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID))?;
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(job);
            }
            found = Thread32Next(threads.as_raw_handle(), &raw mut entry);
        }
        Err(io::Error::other(
            "could not locate the suspended SSH thread",
        ))
    }
}
