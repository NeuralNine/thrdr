use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use crate::model::{Session, Tool};

/// Action chosen by the user when exiting the TUI to launch a coding agent.
#[derive(Debug, Clone)]
pub enum LaunchAction {
    Resume(Session),
    Handoff { session: Session, target: Tool },
}

fn binary_name(tool: Tool) -> &'static str {
    match tool {
        Tool::Claude => "claude",
        Tool::Codex => "codex",
        Tool::Agy => "agy",
        Tool::Omp => "omp",
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Check if `bin` exists as an executable file in `path_env` purely via filesystem metadata.
/// Never spawns or executes any binary.
pub fn is_binary_in_path(bin: &str, path_env: Option<&OsStr>) -> bool {
    if bin.is_empty() {
        return false;
    }
    let Some(path_env) = path_env else {
        return false;
    };
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if is_executable_file(&dir.join(bin)) {
            return true;
        }
    }
    false
}

/// Check whether a harness CLI binary is available in `PATH` without executing it.
pub fn is_tool_available(tool: Tool) -> bool {
    let path_env = std::env::var_os("PATH");
    is_binary_in_path(binary_name(tool), path_env.as_deref())
}

/// Return all harness tools whose CLI binary is currently available in `PATH`.
pub fn available_tools() -> Vec<Tool> {
    Tool::ALL
        .into_iter()
        .filter(|&tool| is_tool_available(tool))
        .collect()
}

/// Prompt passed to interactive agent CLIs when handing off a conversation transcript.
pub fn handoff_prompt(md_path: &Path) -> String {
    format!(
        "Read the previous conversation transcript at {} to restore full context. Briefly summarize where we left off, then wait for my next instruction.",
        md_path.display()
    )
}

/// Human-readable handoff command preview for a target harness and transcript path.
pub fn handoff_command_preview(target: Tool, transcript_path: &Path) -> String {
    let md_name = transcript_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "transcript.md".to_string());
    match target {
        Tool::Agy => format!("agy -i \"Continue from {md_name}\""),
        Tool::Claude => format!("claude \"Continue from {md_name}\""),
        Tool::Codex => format!("codex \"Continue from {md_name}\""),
        Tool::Omp => format!("omp \"Continue from {md_name}\""),
    }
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

fn build_handoff_command(session: &Session, target: Tool, transcript_path: &Path) -> Command {
    let prompt = handoff_prompt(transcript_path);
    let mut cmd = match target {
        Tool::Agy => {
            let mut c = Command::new("agy");
            c.args(["-i", &prompt]);
            c
        }
        Tool::Claude => {
            let mut c = Command::new("claude");
            c.arg(prompt);
            c
        }
        Tool::Codex => {
            let mut c = Command::new("codex");
            c.arg(prompt);
            c
        }
        Tool::Omp => {
            let mut c = Command::new("omp");
            c.arg(prompt);
            c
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

fn exec_command(mut cmd: Command) -> io::Result<()> {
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

/// Hand off the terminal directly to the session's official CLI.
pub fn resume_session(session: &Session) -> io::Result<()> {
    exec_command(build_resume_command(session))
}

/// Launch `target`'s official CLI interactively with a handoff prompt referencing `transcript_path`.
pub fn handoff_session(session: &Session, target: Tool, transcript_path: &Path) -> io::Result<()> {
    exec_command(build_handoff_command(session, target, transcript_path))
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
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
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

    #[test]
    fn is_binary_in_path_checks_executable_metadata_only() {
        let base =
            std::env::temp_dir().join(format!("thrdr-resume-path-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let bin_dir_a = base.join("bin_a");
        let bin_dir_b = base.join("bin_b");
        fs::create_dir_all(&bin_dir_a).unwrap();
        fs::create_dir_all(&bin_dir_b).unwrap();

        let exec_file = bin_dir_b.join("fake-exec");
        fs::write(&exec_file, "#!/bin/sh\nexit 1\n").unwrap();
        let non_exec_file = bin_dir_a.join("fake-noexec");
        fs::write(&non_exec_file, "plain file\n").unwrap();
        let dir_entry = bin_dir_a.join("fake-dir");
        fs::create_dir_all(&dir_entry).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exec_file, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&non_exec_file, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let joined = std::env::join_paths([&bin_dir_a, &bin_dir_b]).unwrap();
        assert!(is_binary_in_path("fake-exec", Some(joined.as_os_str())));
        assert!(!is_binary_in_path("missing-bin", Some(joined.as_os_str())));
        assert!(!is_binary_in_path("fake-dir", Some(joined.as_os_str())));
        assert!(!is_binary_in_path("fake-exec", None));
        assert!(!is_binary_in_path("", Some(joined.as_os_str())));
        #[cfg(unix)]
        assert!(!is_binary_in_path("fake-noexec", Some(joined.as_os_str())));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn build_handoff_command_args_for_all_four_tools() {
        let existing_cwd = std::env::temp_dir();
        let session = Session::new(
            "sess-42".to_string(),
            Tool::Claude,
            "Debug parser".to_string(),
            Some(existing_cwd.to_string_lossy().into_owned()),
            None,
            PathBuf::from("/tmp/sess-42.jsonl"),
            Vec::new(),
        );
        let transcript = PathBuf::from("/home/u/.local/share/thrdr/handoffs/claude_sess-42.md");
        let transcript_str = transcript.display().to_string();

        let agy_cmd = build_handoff_command(&session, Tool::Agy, &transcript);
        assert_eq!(agy_cmd.get_program(), "agy");
        assert_eq!(agy_cmd.get_current_dir(), Some(existing_cwd.as_path()));
        let agy_args: Vec<_> = agy_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(agy_args.len(), 2);
        assert_eq!(agy_args[0], "-i");
        assert!(agy_args[1].contains(&transcript_str));
        assert_eq!(
            handoff_command_preview(Tool::Agy, &transcript),
            "agy -i \"Continue from claude_sess-42.md\""
        );

        for (tool, expected_bin) in [
            (Tool::Claude, "claude"),
            (Tool::Codex, "codex"),
            (Tool::Omp, "omp"),
        ] {
            let cmd = build_handoff_command(&session, tool, &transcript);
            assert_eq!(cmd.get_program(), expected_bin);
            assert_eq!(cmd.get_current_dir(), Some(existing_cwd.as_path()));
            let args: Vec<_> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(args.len(), 1);
            assert!(args[0].contains(&transcript_str));
            assert_eq!(
                handoff_command_preview(tool, &transcript),
                format!("{expected_bin} \"Continue from claude_sess-42.md\"")
            );
        }

        // Non-existent cwd should not set current_dir.
        let missing_cwd_session = Session::new(
            "sess-43".to_string(),
            Tool::Codex,
            "Missing dir".to_string(),
            Some("/nonexistent/thrdr/path/does/not/exist".to_string()),
            None,
            PathBuf::from("/tmp/sess-43.jsonl"),
            Vec::new(),
        );
        let cmd = build_handoff_command(&missing_cwd_session, Tool::Omp, &transcript);
        assert_eq!(cmd.get_current_dir(), None);
    }
}
