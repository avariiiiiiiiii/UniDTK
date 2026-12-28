//! Frame-encoding, scanout-presentation, stage-observability, surface-statistics, and present-worker
//! timing machinery owned by `rune-present`.

pub mod build;
pub mod encoded;
pub mod fast_paths;

pub use build::{
    FrameAcquireTiming, LayerTargetAllocEvent, ObservationSpan, ObserverSession,
    PipelineBuildEvent, PresentWorkerTiming,
};
pub mod gpu;
pub mod presented;
mod scope;
pub mod stage;
pub mod stall;
pub mod surface_stats;
pub mod touch;
#[cfg(not(target_arch = "wasm32"))]
pub mod worker;
