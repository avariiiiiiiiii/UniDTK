//! Offline CLI bridge modes served directly by `unidtk.exe` before acquiring
//! the single-instance mutex or opening any database/window.
//!
//! Keeping module inventory (`--cli-manifest`) and dry-run module diagnostics
//! (`--doctor-modules`) inside `unidtk.exe` avoids duplicating ~10 MiB of
//! compiled module crates inside `udtk.exe` while preserving a single source of
//! truth (`r[modules.command-table]`, `r[ipc.one-contract]`).

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use unidtk_api::manifest::{DependencyKind, DependencySeverity};
use unidtk_api::{CheckResult, CheckStatus};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Checks if `unidtk.exe` was invoked in a short-lived headless CLI mode.
/// Returns `Some(exit_code)` when handled so `main()` exits immediately.
pub fn try_handle_cli_flag(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--cli-manifest") {
        let payload = build_cli_manifest();
        println!("{payload}");
        return Some(0);
    }
    if args.iter().any(|a| a == "--doctor-modules") {
        let repo_root = args
            .windows(2)
            .find(|w| w[0] == "--repo-root")
            .map(|w| std::path::PathBuf::from(&w[1]));
        let (all_ok, modules) = run_module_checks(repo_root.as_deref());
        let payload = json!({
            "all_ok": all_ok,
            "modules": modules,
        });
        println!("{payload}");
        return Some(0);
    }
    None
}

fn build_cli_manifest() -> serde_json::Value {
    let commands: Vec<serde_json::Value> = crate::registry::manifest()
        .into_iter()
        .map(crate::command_inventory::spec_to_json)
        .collect();
    let mut deps = Vec::new();
    for module in crate::registry::all_modules() {
        let mod_id = module.id();
        for dep in module.dependencies() {
            let sev = match dep.severity {
                DependencySeverity::Mandatory => "mandatory",
                DependencySeverity::Optional => "optional",
            };
            let entry = match &dep.kind {
                DependencyKind::DynamicLibrary {
                    file_name,
                    companions,
                    min_bytes,
                } => json!({
                    "module": mod_id,
                    "id": dep.id,
                    "description": dep.description,
                    "severity": sev,
                    "kind": "dll",
                    "file_name": file_name,
                    "companions": companions,
                    "min_bytes": min_bytes,
                }),
                DependencyKind::Executable {
                    file_name,
                    probe_args,
                } => json!({
                    "module": mod_id,
                    "id": dep.id,
                    "description": dep.description,
                    "severity": sev,
                    "kind": "exe",
                    "file_name": file_name,
                    "probe_args": probe_args,
                }),
                DependencyKind::ModelAsset {
                    relative_path,
                    min_bytes,
                    companion_files,
                } => json!({
                    "module": mod_id,
                    "id": dep.id,
                    "description": dep.description,
                    "severity": sev,
                    "kind": "model",
                    "relative_path": relative_path,
                    "min_bytes": min_bytes,
                    "companion_files": companion_files,
                }),
                DependencyKind::WindowsTask {
                    task_name,
                    require_elevated,
                } => json!({
                    "module": mod_id,
                    "id": dep.id,
                    "description": dep.description,
                    "severity": sev,
                    "kind": "task",
                    "task_name": task_name,
                    "require_elevated": require_elevated,
                }),
            };
            deps.push(entry);
        }
    }
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commands": commands,
        "dependencies": deps,
    })
}

fn is_task_registered(task_name: &str) -> bool {
    if std::process::Command::new("schtasks")
        .args(["/query", "/tn", task_name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return true;
    }
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let task_file = Path::new(&system_root)
        .join("System32")
        .join("Tasks")
        .join(task_name.trim_start_matches('\\'));
    match std::fs::metadata(&task_file) {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

fn validate_pe_x64(path: &Path, min_bytes: u64) -> Result<u64, String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot open: {e}"))?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len < min_bytes {
        return Err(format!(
            "file size {len} bytes is below minimum required {min_bytes} bytes"
        ));
    }
    let mut mz = [0u8; 2];
    file.read_exact(&mut mz)
        .map_err(|e| format!("read error: {e}"))?;
    if &mz != b"MZ" {
        return Err("not a valid PE file (missing MZ signature)".to_string());
    }
    file.seek(SeekFrom::Start(0x3C))
        .map_err(|e| e.to_string())?;
    let mut pe_offset_bytes = [0u8; 4];
    file.read_exact(&mut pe_offset_bytes)
        .map_err(|e| e.to_string())?;
    let pe_offset = u32::from_le_bytes(pe_offset_bytes) as u64;
    file.seek(SeekFrom::Start(pe_offset))
        .map_err(|e| e.to_string())?;
    let mut pe_sig = [0u8; 4];
    file.read_exact(&mut pe_sig).map_err(|e| e.to_string())?;
    if &pe_sig != b"PE\0\0" {
        return Err("corrupt PE header (missing PE signature)".to_string());
    }
    let mut machine_bytes = [0u8; 2];
    file.read_exact(&mut machine_bytes)
        .map_err(|e| e.to_string())?;
    let machine = u16::from_le_bytes(machine_bytes);
    if machine != 0x8664 {
        return Err(format!(
            "architecture mismatch: expected x86_64 (0x8664), found 0x{machine:04X}"
        ));
    }
    Ok(len)
}

fn run_executable_probe(exe_path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new(exe_path);
    cmd.args(args);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn probe: {e}"))?;
    let start = std::time::Instant::now();
    let timeout = Duration::from_millis(1500);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut output = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_string(&mut output);
                }
                if status.success() {
                    let summary = output.lines().next().unwrap_or("OK").trim();
                    return Ok(if summary.is_empty() {
                        "OK".to_string()
                    } else {
                        summary.to_string()
                    });
                } else {
                    return Err(format!("probe exited with code {status}"));
                }
            }
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    return Err("probe timed out after 1500ms".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("error waiting for child process: {e}"));
            }
        }
    }
}

fn run_module_checks(repo_root: Option<&Path>) -> (bool, Vec<(String, Vec<CheckResult>)>) {
    let modules = crate::registry::all_modules();
    let mut all_ok = true;
    let mut module_results = Vec::new();
    let mut active_modules = Vec::new();

    for module in modules {
        let mod_id = module.id().to_string();
        let mut checks = Vec::new();

        // Phase 1: Declarative Dependencies
        for dep in module.dependencies() {
            let check_name = format!("{mod_id}:dep:{}", dep.id);
            match &dep.kind {
                DependencyKind::DynamicLibrary {
                    file_name,
                    companions,
                    min_bytes,
                } => match unidtk_api::paths::resolve_binary(file_name) {
                    Some(dll_path) => match validate_pe_x64(&dll_path, *min_bytes) {
                        Ok(size) => {
                            let mut companions_ok = true;
                            let mut missing_comp = Vec::new();
                            for comp in *companions {
                                if unidtk_api::paths::resolve_binary(comp).is_none() {
                                    companions_ok = false;
                                    missing_comp.push(*comp);
                                }
                            }
                            if companions_ok {
                                checks.push(CheckResult::pass(
                                    check_name,
                                    format!(
                                        "{file_name} valid x64 PE ({size} bytes, {} companions OK)",
                                        companions.len()
                                    ),
                                ));
                            } else {
                                let msg = format!(
                                    "{file_name} present, but companions missing: {}",
                                    missing_comp.join(", ")
                                );
                                if dep.severity == DependencySeverity::Mandatory {
                                    checks.push(CheckResult::fail(check_name, msg));
                                } else {
                                    checks.push(CheckResult::warn(check_name, msg));
                                }
                            }
                        }
                        Err(err) => {
                            let msg = format!("{file_name} PE validation error: {err}");
                            if dep.severity == DependencySeverity::Mandatory {
                                checks.push(CheckResult::fail(check_name, msg));
                            } else {
                                checks.push(CheckResult::warn(check_name, msg));
                            }
                        }
                    },
                    None => {
                        let msg = format!("{file_name} missing ({})", dep.description);
                        if dep.severity == DependencySeverity::Mandatory {
                            checks.push(CheckResult::fail(check_name, msg));
                        } else {
                            checks.push(CheckResult::warn(check_name, msg));
                        }
                    }
                },
                DependencyKind::Executable {
                    file_name,
                    probe_args,
                } => match unidtk_api::paths::resolve_binary(file_name) {
                    Some(exe_path) => match probe_args {
                        Some(args) => match run_executable_probe(&exe_path, args) {
                            Ok(summary) => {
                                checks.push(CheckResult::pass(
                                    check_name,
                                    format!("{file_name} OK (probe: {summary})"),
                                ));
                            }
                            Err(err) => {
                                let msg = format!("{file_name} probe failed: {err}");
                                if dep.severity == DependencySeverity::Mandatory {
                                    checks.push(CheckResult::fail(check_name, msg));
                                } else {
                                    checks.push(CheckResult::warn(check_name, msg));
                                }
                            }
                        },
                        None => {
                            checks.push(CheckResult::pass(
                                check_name,
                                format!("{file_name} present at {}", exe_path.display()),
                            ));
                        }
                    },
                    None => {
                        let msg = format!("{file_name} missing ({})", dep.description);
                        if dep.severity == DependencySeverity::Mandatory {
                            checks.push(CheckResult::fail(check_name, msg));
                        } else {
                            checks.push(CheckResult::warn(check_name, msg));
                        }
                    }
                },
                DependencyKind::ModelAsset {
                    relative_path,
                    min_bytes,
                    companion_files,
                } => match unidtk_api::paths::resolve_asset(relative_path) {
                    Some(asset_path) => {
                        let size = std::fs::metadata(&asset_path).map(|m| m.len()).unwrap_or(0);
                        if size < *min_bytes {
                            let msg = format!("{relative_path} size {size} below minimum {min_bytes}");
                            if dep.severity == DependencySeverity::Mandatory {
                                checks.push(CheckResult::fail(check_name, msg));
                            } else {
                                checks.push(CheckResult::warn(check_name, msg));
                            }
                        } else {
                            let mut comp_ok = true;
                            let mut missing_comp = Vec::new();
                            for (comp, c_min) in *companion_files {
                                match unidtk_api::paths::resolve_asset(comp) {
                                    Some(cp) => {
                                        let c_size =
                                            std::fs::metadata(&cp).map(|m| m.len()).unwrap_or(0);
                                        if c_size < *c_min {
                                            comp_ok = false;
                                            missing_comp
                                                .push(format!("{comp} (size {c_size} < {c_min})"));
                                        }
                                    }
                                    None => {
                                        comp_ok = false;
                                        missing_comp.push(format!("{comp} (missing)"));
                                    }
                                }
                            }
                            if comp_ok {
                                checks.push(CheckResult::pass(
                                    check_name,
                                    format!(
                                        "{relative_path} valid ({size} bytes, {} companions OK)",
                                        companion_files.len()
                                    ),
                                ));
                            } else {
                                let msg = format!(
                                    "{relative_path} present, but companions invalid: {}",
                                    missing_comp.join(", ")
                                );
                                if dep.severity == DependencySeverity::Mandatory {
                                    checks.push(CheckResult::fail(check_name, msg));
                                } else {
                                    checks.push(CheckResult::warn(check_name, msg));
                                }
                            }
                        }
                    }
                    None => {
                        let msg = format!("{relative_path} missing ({})", dep.description);
                        if dep.severity == DependencySeverity::Mandatory {
                            checks.push(CheckResult::fail(check_name, msg));
                        } else {
                            checks.push(CheckResult::warn(check_name, msg));
                        }
                    }
                },
                DependencyKind::WindowsTask { task_name, .. } => {
                    if is_task_registered(task_name) {
                        checks.push(CheckResult::pass(
                            check_name,
                            format!("task '{task_name}' registered in Task Scheduler"),
                        ));
                    } else {
                        let msg = format!("task '{task_name}' missing ({})", dep.description);
                        if dep.severity == DependencySeverity::Mandatory {
                            checks.push(CheckResult::fail(check_name, msg));
                        } else {
                            checks.push(CheckResult::warn(check_name, msg));
                        }
                    }
                }
            }
        }

        // Phase 2: Lifecycle Dry-Run Init
        let db = Arc::new(unidtk_api::InMemoryModuleDb::new());
        let ctx = unidtk_api::ModuleContext::new_diagnostic(&mod_id, db);
        let module_arc = Arc::new(module);
        let mod_for_init = module_arc.clone();
        let (sender, receiver) = std::sync::mpsc::channel();

        let thread_handle = std::thread::spawn(move || {
            let res = unidtk_api::capture_logs_unwind(|| mod_for_init.init(ctx));
            let _ = sender.send(res);
        });

        let init_res = match receiver.recv_timeout(Duration::from_millis(2000)) {
            Ok((call_res, logs)) => {
                let _ = thread_handle.join();
                match call_res {
                    Ok(Ok(())) => {
                        active_modules.push((mod_id.clone(), module_arc.clone()));
                        CheckResult::pass(
                            format!("{mod_id}:init"),
                            "dry-run initialization OK (in-memory isolated)",
                        )
                        .with_logs(logs)
                    }
                    Ok(Err(err)) => CheckResult::fail(
                        format!("{mod_id}:init"),
                        format!("initialization failed: {err}"),
                    )
                    .with_logs(logs),
                    Err(panic_payload) => {
                        let panic_msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                            s.to_string()
                        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                            s.clone()
                        } else {
                            "unknown panic".to_string()
                        };
                        CheckResult::fail(
                            format!("{mod_id}:init"),
                            format!("panicked during init: {panic_msg}"),
                        )
                        .with_logs(logs)
                    }
                }
            }
            Err(_) => CheckResult::fail(
                format!("{mod_id}:init"),
                "timed out after 2000ms (potential deadlock or blocking I/O)",
            ),
        };
        checks.push(init_res);

        if checks.iter().any(|r| r.status == CheckStatus::Fail) {
            all_ok = false;
        }
        module_results.push((mod_id, checks));
    }

    // Phase 3: Lifecycle Shutdown in Reverse LIFO order
    for (mod_id, module_arc) in active_modules.into_iter().rev() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mod_for_shut = module_arc.clone();
        let thread_handle = std::thread::spawn(move || {
            let res =
                unidtk_api::capture_logs_unwind(|| mod_for_shut.shutdown(Duration::from_millis(1500)));
            let _ = sender.send(res);
        });

        let shut_res = match receiver.recv_timeout(Duration::from_millis(1500)) {
            Ok((call_res, logs)) => {
                let _ = thread_handle.join();
                match call_res {
                    Ok(Ok(())) => {
                        CheckResult::pass(format!("{mod_id}:shutdown"), "clean shutdown OK")
                            .with_logs(logs)
                    }
                    Ok(Err(err)) => CheckResult::fail(
                        format!("{mod_id}:shutdown"),
                        format!("shutdown failed: {err}"),
                    )
                    .with_logs(logs),
                    Err(panic_payload) => {
                        let panic_msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                            s.to_string()
                        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                            s.clone()
                        } else {
                            "unknown panic".to_string()
                        };
                        CheckResult::fail(
                            format!("{mod_id}:shutdown"),
                            format!("panicked during shutdown: {panic_msg}"),
                        )
                        .with_logs(logs)
                    }
                }
            }
            Err(_) => CheckResult::fail(
                format!("{mod_id}:shutdown"),
                "timed out after 1500ms during shutdown",
            ),
        };

        if shut_res.status == CheckStatus::Fail {
            all_ok = false;
        }
        if let Some((_, list)) = module_results.iter_mut().find(|(id, _)| id == &mod_id) {
            list.push(shut_res);
        }
    }

    // Phase 4: Disk vs Registry Cross-Check
    if let Some(root) = repo_root {
        let modules_dir = root.join("modules");
        if let Ok(entries) = std::fs::read_dir(modules_dir) {
            let active_ids: std::collections::HashSet<String> =
                module_results.iter().map(|(id, _)| id.clone()).collect();
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.join("rust").join("Cargo.toml").is_file() {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        if !active_ids.contains(name) {
                            all_ok = false;
                            module_results.push((
                                name.to_string(),
                                vec![CheckResult::fail(
                                    format!("{name}:inventory"),
                                    format!(
                                        "orphan Rust module at {} missing from registry!",
                                        p.display()
                                    ),
                                )],
                            ));
                        }
                    }
                }
            }
        }
    }

    (all_ok, module_results)
}
