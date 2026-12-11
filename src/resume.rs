use std::io;
use std::path::Path;
use std::process::Command;

use crate::model::{Session, Tool};

/// Human-readable resume command shown in the preview header.
pub fn command_preview(session: &Session) -> String {
    match session.tool {
        Tool::Claude => {
            let target = session.parent_id.as_deref().unwrap_or(&session.id);
            format!("claude --resume {target}")
        }
        Tool::Codex => format!("codex resume {}", session.id),
        Tool::Agy => format!("agy --resume {}", session.id),
        Tool::Omp => format!("omp --resume={}", session.id),
    }
}

/// Hand off the terminal directly to the session's official CLI.
pub fn resume_session(session: &Session) -> io::Result<()> {
    let mut cmd = match session.tool {
        Tool::Claude => {
            let target = session.parent_id.as_deref().unwrap_or(&session.id);
            let mut c = Command::new("claude");
            c.args(["--resume", target]);
            c
        }
        Tool::Codex => {
            let mut c = Command::new("codex");
            c.args(["resume", &session.id]);
            c
        }
        Tool::Agy => {
            let mut c = Command::new("agy");
            c.args(["--resume", &session.id]);
            c
        }
        Tool::Omp => {
            let mut c = Command::new("omp");
            c.arg(format!("--resume={}", session.path.display()));
            c
        }
    };

    if let Some(cwd) = &session.cwd {
        let dir = Path::new(cwd);
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec() replaces the thrdr process directly; it only returns on error.
        Err(cmd.exec())
    }

    #[cfg(not(unix))]
    {
        cmd.status()?;
        Ok(())
    }
}
