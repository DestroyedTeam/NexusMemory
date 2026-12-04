//! `nmsd` — Short daemon alias forwarding transparently to sibling `nexus-memory-systemd`.
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn resolve_target_bin(base_name: &str) -> PathBuf {
    let bin_name = format!("{base_name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(dir) = resolved.parent() {
            let sibling = dir.join(&bin_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(bin_name)
}

fn main() -> ExitCode {
    let target = resolve_target_bin("nexus-memory-systemd");
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut cmd = Command::new(&target);
    cmd.args(&args);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("nmsd: failed to exec '{}': {err}", target.display());
        ExitCode::from(127)
    }

    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
            Err(err) => {
                eprintln!("nmsd: failed to launch '{}': {err}", target.display());
                ExitCode::from(127)
            }
        }
    }
}
