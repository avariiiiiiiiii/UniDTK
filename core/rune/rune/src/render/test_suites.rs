//! Test harness wiring [`rune_render`]'s GPU/runtime-integrated unit tests inside `crates/rune`.

#![allow(unused_imports)]

use crate::pixels::ImageAtlas;
use crate::render::device;
use crate::render::*;
use crate::text::{ATLAS_SIZE, Atlas};

#[path = "."]
mod backdrop_blur_suite {
    use bytemuck::{Pod, Zeroable};

    use crate::render::*;
    use rune_render_fx::backdrop_blur::*;
    use rune_render_core::pass;
}

#[path = "."]
mod breaker_suite {
    use std::sync::{Arc, Mutex};

    use crate::machine::{Attempt, Effects, Seq};
    use crate::render::*;
    use rune_render_core::breaker::*;
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "."]
mod csd_corners_suite {
    use rune_render_core::csd_corners::*;
}

#[path = "."]
mod damaged_suite {
    use crate::pixels::ImageAtlas;
    use crate::render::*;
    use crate::text::Atlas;
    use rune_render_core::damaged::*;


    #[path = "damaged"]
    mod cull_mod {
        use crate::render::*;
        use rune_render_core::damaged::cull::*;
        use rune_render_core::damaged::*;
    }

    #[path = "damaged"]
    mod hazards_mod {
        use crate::render::*;
        use rune_render_core::damaged::cull::{
            effect_pixel_bounds, rect_empty, rect_union, u32_rect_to_i32,
        };
        use rune_render_core::damaged::hazards::*;
        use rune_render_core::damaged::*;
    }

    #[path = "damaged"]
    mod restore_mod {
        use crate::render::*;
        use rune_render_core::damaged::restore::*;
        use rune_render_core::damaged::*;
    }

    #[path = "damaged"]
    mod retained_mod {
        use crate::render::*;
        use rune_render_core::damaged::hazards::RetainedHazards;
        use rune_render_core::damaged::retained::*;
        use rune_render_core::damaged::*;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[path = "damaged"]
    mod scroll_blit_mod {
        use crate::render::*;
        use rune_render_core::damaged::*;
    }
}

#[path = "draw"]
mod draw_suite {
    use crate::render::*;
    use rune_render_core::draw::*;

    #[path = "."]
    mod ground_mod {
        use rune_render_core::draw::ground::*;
    }
}

#[cfg(target_os = "windows")]
#[path = "."]
mod dxbc_suite {
    use crate::render::*;
    use rune_render_core::dxbc::*;
    use rune_render_fx::fx_passes::*;
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "."]
mod effect_warm_suite {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::JoinHandle;

    use crate::machine::Effects;
    use crate::render::*;
    use rune_render_fx::effect_warm::*;
}

#[path = "element_shader"]
mod element_shader_suite {
    use std::mem::size_of;

    use crate::render::*;
    use rune_render_core::element_shader::abi::{UniformBlock, build_base, build_pipeline};
    use rune_render_core::element_shader::*;
}

#[path = "."]
mod instance_suite {
    use crate::render::*;
    use rune_render_core::instance::*;
}

#[path = "."]
mod layers_suite {
    use bytemuck::Zeroable;

    use crate::pixels::ImageAtlas;
    use crate::render::*;
    use crate::text::Atlas;
    use rune_render_fx::layers::*;


    #[path = "layers"]
    mod descriptor_mod {
        use crate::render::*;
        use rune_render_fx::layers::descriptor::*;
        use rune_render_fx::layers::*;
    }

    #[path = "layers"]
    mod scan_mod {
        use crate::pixels::ImageAtlas;
        use crate::render::*;
        use crate::text::Atlas;
        use rune_render_fx::layers::scan::*;
        use rune_render_fx::layers::*;
    }

    #[path = "layers"]
    mod tiles_mod {
        use std::collections::HashMap;
        use std::ops::Range;

        use crate::render::*;
        use rune_render_fx::layers::plan::{Layer, Planned, bucket_of, rect_of};
        use rune_render_fx::layers::tiles::*;
        use rune_render_fx::layers::*;
    }
}

#[path = "."]
pub(crate) mod metallib_suite {
    use crate::render::*;
    use rune_render_core::metallib::*;
}

#[path = "."]
mod outlines_suite {
    use crate::render::*;
    use crate::text::Atlas;
    use rune_render_core::outlines::*;
    use rune_staging::Staging;
}

#[path = "pass"]
mod pass_suite {
    use crate::render::*;
    use rune_render_core::pass::*;

    #[path = "."]
    mod blit_mod {
        use crate::render::*;
        use rune_render_core::pass::blit::*;
        use rune_render_core::pass::*;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[path = "."]
    mod split_mod {
        use crate::render::*;
        use rune_render_core::pass::blit::{BackdropCopyMode, BackdropCopyPath};
        use rune_render_core::pass::*;
    }
}

#[path = "pipelines"]
mod pipelines_suite {
    use crate::render::*;
    use rune_render_core::pipelines::*;

    #[path = "."]
    mod cache_mod {
        #[cfg(not(target_arch = "wasm32"))]
        use std::sync::{
            Arc, Mutex, Weak,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        use crate::render::*;
        use rune_render_core::pipelines::cache::*;
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[path = "."]
    mod vulkan_cache_mod {
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        use crate::render::*;
        use rune_render_core::pipelines::vulkan_cache::*;
    }
}

#[path = "."]
mod residency_suite {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    use crate::pixels::ImageAtlas;
    use crate::render::*;
    use crate::text::Atlas;
    use rune_render_core::residency::*;
}

#[path = "."]
mod shader_check_suite {
    use std::sync::{Arc, Mutex};

    use crate::machine::{Attempt, Effects, Seq};
    use crate::render::*;
    use rune_render_core::shader_check::*;
}

#[path = "upload"]
mod upload_suite {
    use std::sync::atomic::{AtomicU64, Ordering};

    use bytemuck::Zeroable;

    use crate::pixels::ImageAtlas;
    use crate::render::*;
    use crate::text::{ATLAS_SIZE, Atlas};
    use rune_render_core::BatchBind;
    use rune_render_core::upload::*;
    use rune_staging::Staging;
}
