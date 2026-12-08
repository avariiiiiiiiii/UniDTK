#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Dedicated lazy out-of-process TDLib host (`unidtk-tg-worker.exe`).
//! Spawned on demand by `unidtk.exe` under a Win32 Job Object (`KILL_ON_JOB_CLOSE`)
//! and unloaded after idle timeout so Windows reclaims all TDLib / SQLite Commit.

fn main() {
    std::process::exit(unidtk_mod_telegram::run_worker_stdio());
}
