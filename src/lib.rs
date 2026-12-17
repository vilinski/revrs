//! revrs: a supervised multi-agent review runner. See README.md for the contract and
//! OPTIMIZATIONS.md for what is optimized and how.

pub mod app;
pub mod archive;
pub mod check;
pub mod cli;
pub mod exec;
pub mod finding;
pub mod frontmatter;
mod offline;
pub mod pipeline;
pub mod progress;
pub mod prompt;
mod reuse;
pub mod task;
pub mod util;
