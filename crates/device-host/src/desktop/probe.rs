//! TOC: exclusive (one desktop duplication per process at a time) · usage (thread
//! count and private memory of this test process, read the same way Task Manager
//! does) for resource-leak regressions.
use std::sync::{Mutex, MutexGuard};

/// A second DuplicateOutput of the same output in one process fails with
/// E_INVALIDARG, so tests that capture the desktop must not overlap.
pub fn exclusive() -> MutexGuard<'static, ()> {
    static DESKTOP: Mutex<()> = Mutex::new(());
    DESKTOP.lock().unwrap_or_else(|e| e.into_inner())
}
pub fn usage() -> (u32, u64) {
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "$p=Get-Process -Id {}; \"$($p.Threads.Count) $([math]::Round($p.PrivateMemorySize64/1MB))\"",
                std::process::id()
            ),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = text.split_whitespace().map(|v| v.parse::<u64>().unwrap());
    (fields.next().unwrap() as u32, fields.next().unwrap())
}
