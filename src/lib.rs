//! claude-permissions-hook: splitting a compound Bash/PowerShell command into simple parts.

pub mod analyze;
pub mod bash;
pub mod check;
pub mod cmd;
pub mod config;
pub mod decide;
pub mod fs;
pub mod hook;
pub mod loopguard;
pub mod model;
pub mod paths;
pub mod pattern;
pub mod powershell;
pub mod secrets;
pub mod settings;
pub mod shadow;
pub mod wrappers;

pub use analyze::analyze;
pub use model::*;
