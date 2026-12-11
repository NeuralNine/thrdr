use std::io;
use std::path::Path;
use std::process::Command;

use crate::model::{Session, Tool};

/// Prompt passed to interactive agent CLIs when handing off an imported transcript.
pub fn handoff_prompt(md_path: &Path) -> String {
    format!(
        "Read the previous conversation transcript at {} to restore full context. Briefly summarize where we left off, then wait for my next instruction.",
        md_path.display()
    )
}

/// Human-readable resume command shown in the preview header.
pub fn command_preview(session: &Session) -> String {
    if let Some(md_path) = &session.imported_transcript {
        let md_name = md_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "transcript.md".to_string());
        return match session.tool {
            Tool::Omp => format!("omp --resume={}", session.path.display()),
            Tool::Agy => format!("agy -i \"Continue from {md_name}\""),
            Tool::Claude => format!("claude \"Continue from {md_name}\""),
            Tool::Codex => format!("codex \"Continue from {md_name}\""),
        };
    }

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

fn build_resume_command(session: &Session) -> Command {
    let mut cmd = if let Some(md_path) = &session.imported_transcript {
        match session.tool {
            Tool::Omp => {
                let mut c = Command::new("omp");
                c.arg(format!("--resume={}", session.path.display()));
                c
            }
            Tool::Agy => {
                let mut c = Command::new("agy");
                c.args(["-i", &handoff_prompt(md_path)]);
                c
            }
            Tool::Claude => {
                let mut c = Command::new("claude");
                c.arg(handoff_prompt(md_path));
                c
            }
            Tool::Codex => {
                let mut c = Command::new("codex");
                c.arg(handoff_prompt(md_path));
                c
            }
        }
    } else {
        match session.tool {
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
        }
    };

    if let Some(cwd) = &session.cwd {
        let dir = Path::new(cwd);
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }

    cmd
}

/// Hand off the terminal directly to the session's official CLI.
pub fn resume_session(session: &Session) -> io::Result<()> {
    let mut cmd = build_resume_command(session);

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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn command_preview_and_args_handle_native_and_handoff() {
        let native_agy = Session::new(
            "abc-1".to_string(),
            Tool::Agy,
            "Native".to_string(),
            None,
            None,
            PathBuf::from("/tmp/transcript.jsonl"),
            Vec::new(),
        );
        assert_eq!(command_preview(&native_agy), "agy --resume abc-1");

        let md = PathBuf::from("/home/u/.local/share/thrdr/imported/agy_abc-1/transcript.md");
        let handoff_agy = native_agy.with_imported_transcript(Some(md.clone()));
        assert_eq!(
            command_preview(&handoff_agy),
            "agy -i \"Continue from transcript.md\""
        );
        let cmd = build_resume_command(&handoff_agy);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[0], "-i");
        assert!(args[1].contains(&md.display().to_string()));

        let handoff_omp = Session::new(
            "omp-1".to_string(),
            Tool::Omp,
            "Omp".to_string(),
            None,
            None,
            PathBuf::from("/home/u/.local/share/thrdr/imported/omp_omp-1/s.jsonl"),
            Vec::new(),
        )
        .with_imported_transcript(Some(md.clone()));
        assert_eq!(
            command_preview(&handoff_omp),
            "omp --resume=/home/u/.local/share/thrdr/imported/omp_omp-1/s.jsonl"
        );

        let handoff_claude = Session::new(
            "c-1".to_string(),
            Tool::Claude,
            "Claude".to_string(),
            None,
            None,
            PathBuf::from("/tmp/c.jsonl"),
            Vec::new(),
        )
        .with_imported_transcript(Some(md.clone()));
        assert_eq!(
            command_preview(&handoff_claude),
            "claude \"Continue from transcript.md\""
        );

        let handoff_codex = Session::new(
            "x-1".to_string(),
            Tool::Codex,
            "Codex".to_string(),
            None,
            None,
            PathBuf::from("/tmp/x.jsonl"),
            Vec::new(),
        )
        .with_imported_transcript(Some(md));
        assert_eq!(
            command_preview(&handoff_codex),
            "codex \"Continue from transcript.md\""
        );
    }
}
