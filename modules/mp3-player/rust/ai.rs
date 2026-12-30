pub mod ai_dj;
#[cfg(windows)]
pub mod model_fetch;

/// Android stub: the ONNX model / ONNX Runtime downloader is Windows-only
/// (it fetches a Windows DLL and uses ureq→rustls→ring, which need a C toolchain).
#[cfg(not(windows))]
pub mod model_fetch {
    use std::path::{Path, PathBuf};

    #[derive(Clone, Debug, serde::Serialize)]
    pub struct Snapshot {
        pub phase: &'static str,
        pub error: Option<String>,
        pub file: Option<String>,
        pub bytes_done: u64,
        pub bytes_total: Option<u64>,
        pub attempt: u32,
        pub source: Option<&'static str>,
    }

    pub fn snapshot() -> Snapshot {
        Snapshot {
            phase: "idle",
            error: None,
            file: None,
            bytes_done: 0,
            bytes_total: None,
            attempt: 0,
            source: None,
        }
    }

    pub fn is_model_present() -> bool {
        false
    }

    pub fn start_download() -> Result<serde_json::Value, String> {
        Err("AI DJ model download is not available on Android".to_string())
    }

    pub fn verify_onnxruntime_integrity(_dll_path: &Path) -> Result<(), String> {
        Err("AI DJ ONNX unavailable on Android".to_string())
    }

    pub fn ensure_onnxruntime_downloaded() -> Result<PathBuf, String> {
        Err("AI DJ ONNX unavailable on Android".to_string())
    }

    pub fn verify_model_integrity(_graph_path: &Path) -> Result<(), String> {
        Err("AI DJ ONNX unavailable on Android".to_string())
    }
}
