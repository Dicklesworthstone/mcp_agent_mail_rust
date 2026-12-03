//! Agent-facing robot commands and output types.
//!
//! The public command surface stays here; the existing implementations live in
//! `commands`. Overview reads prefer the serving daemon; cold fallback shares
//! its bounded collector without an in-process whole-mailbox cache.

#[path = "robot_commands.rs"]
mod commands;
mod overview;

pub use commands::*;

/// Execute a robot command, preserving the shared parser and output contract.
pub fn handle_robot(args: RobotArgs) -> Result<(), crate::CliError> {
    let RobotSubcommand::Overview { counts } = &args.command else {
        return commands::handle_robot(args);
    };
    let requested = args
        .format
        .or_else(|| args.json.then_some(OutputFormat::Json));
    if requested == Some(OutputFormat::Markdown) {
        // Keep the existing unsupported-format error and validate before any IO.
        return commands::handle_robot(args);
    }
    let format = OutputFormat::resolve(requested, false);
    let out = if *counts {
        if let Some(counts) = overview::counts_via_server(&mcp_agent_mail_core::Config::get())? {
            overview::render_counts(&counts, format)?
        } else {
            let conn = crate::open_db_sync_robot()?;
            overview::build_counts_output(&conn, format)?
        }
    } else {
        let projects = if let Some(projects) =
            overview::full_via_server(&mcp_agent_mail_core::Config::get())?
        {
            projects
        } else {
            let conn = crate::open_db_sync_robot()?;
            overview::build(&conn)?
        };
        overview::render(&projects, false, format)?
    };
    ftui_runtime::ftui_println!("{out}");
    Ok(())
}
