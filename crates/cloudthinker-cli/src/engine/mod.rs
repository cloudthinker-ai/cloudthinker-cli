//! Engine: exit-code mapping, login guidance, output rendering, and the generic watch loop.

pub mod confirm;
pub mod crash;
pub mod exit;
pub mod local_review;
pub mod login_guide;
pub mod login_menu;
pub mod login_mode;
pub mod output;
pub mod piped_input;
pub mod private_fs;
#[cfg(unix)]
pub mod remote;
pub mod render;
pub mod timing;
pub mod watch;
pub mod which;
