//! `stacker-plan` - the detect -> plan -> render engine behind `stacker init`,
//! the previews daemon and anything else that must turn source code into a
//! running stack.
//!
//! Deliberately a standalone library (decision 2026-12-08): pure logic, no
//! network, no DB, minimal dependencies - it compiles and tests independently
//! of the whole stacker binary, so both the CLI and the preview daemon can
//! embed it and iterate fast.
//!
//! Detection follows Railpack's proven priority chains; the plan is
//! deterministic; unknown projects are left to the AI fallback instead of
//! being guessed at.

pub mod detect;
pub mod plan;

pub use detect::{
    detect, Confidence, Detection, FileSource, Framework, FsSource, Kind, MemSource, PackageManager,
};
pub use plan::{node_image_tag, plan, python_image_tag, BuildPlan, DOCKERIGNORE};
