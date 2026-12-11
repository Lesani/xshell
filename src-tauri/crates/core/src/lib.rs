//! Tauri-free core of xshell: everything the desktop app and a remote host daemon share.

pub mod agent_context;
pub mod agent_status;
pub mod agent_surface;
pub mod agents;
pub mod antigravity;
pub mod chat;
pub mod claude;
pub mod codex;
pub mod companion_policy;
pub mod companion_reservation;
pub mod ctx;
pub mod cursor;
pub mod direct_exec;
pub mod dispatch;
pub mod files;
pub mod git;
pub mod installation;
#[cfg(windows)]
pub mod job;
pub mod last_line;
pub mod launch;
pub mod local_ipc;
pub mod log_file;
pub mod memories;
pub mod open_url;
pub mod opencode;
#[cfg(windows)]
pub mod parent_console;
pub mod past;
pub mod paths;
pub mod pi;
pub mod pipe;
pub mod private_fs;
pub mod prompt;
pub mod server;
pub mod session_end;
pub mod sessions;
pub mod skills;
pub mod startup_params;
pub mod stats;
pub mod terminal;
pub mod text_projection;
pub mod time;
pub mod transfer;

#[cfg(test)]
pub(crate) mod testutil;

pub use ctx::HostCtx;
pub use dispatch::{dispatch, METHODS};
pub use launch::{
    check_startup_parameters, first_message_args, plan_command, plan_command_agent,
    plan_command_first, plan_command_with, relaunch_spec, AgentSurface, CommandPlan, LaunchSpec,
    McpConfigFile, RelaunchChange, SurfaceSkipped, FIRST_MESSAGE_MAX_BYTES,
};
