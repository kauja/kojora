#![cfg(unix)]

//! Exercise the real standalone daemon, not merely an in-process IPC server.
use kojora_studio::worker::WorkerClient;
use kojora_studio::{AgentMode, AgentProvider, TaskStatus};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct WorkerGuard(Child);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn worker_help_is_available_without_home() -> io::Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_kojora-worker"))
        .arg("--help")
        .env_remove("HOME")
        .output()?;
    assert!(result.status.success());
    let help = String::from_utf8(result.stdout).map_err(io::Error::other)?;
    assert!(help.contains("--data-dir"));
    assert!(help.contains("--enable-checks"));
    Ok(())
}

#[test]
fn worker_process_runs_account_profiles_and_outlives_clients() -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    // Leave space for the socket name under a long macOS temporary path.
    let root: PathBuf = std::env::temp_dir().join(format!("kjp-{}-{now:x}", std::process::id()));
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let bin_dir = root.join("bin");
    fs::create_dir(&bin_dir)?;
    let provider = bin_dir.join("claude");
    fs::write(
        &provider,
        r#"#!/bin/sh
set -eu
test -z "${ANTHROPIC_API_KEY+x}"
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"%s"}]}}\n' "${CLAUDE_CONFIG_DIR##*/}"
"#,
    )?;
    fs::set_permissions(provider, fs::Permissions::from_mode(0o700))?;
    let workspace = root.join("workspace");
    fs::create_dir(&workspace)?;

    // The macOS launcher can already map more than 8 GiB of virtual space.
    let address_space_mib = if cfg!(target_os = "macos") {
        1024 * 1024
    } else {
        8192
    };
    let binary = env!("CARGO_BIN_EXE_kojora-worker");
    let child = Command::new(binary)
        .args([
            "--data-dir",
            root.to_str()
                .ok_or_else(|| io::Error::other("test directory is not UTF-8"))?,
            "--address-space-mib",
            &address_space_mib.to_string(),
            "--cpu-seconds",
            "120",
        ])
        .env_remove("HOME")
        .env("PATH", &bin_dir)
        .env("ANTHROPIC_API_KEY", "test-parent-secret")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut guard = WorkerGuard(child);

    let socket = root.join("worker.sock");
    let mut client = None;
    for _ in 0..200 {
        match WorkerClient::connect(&socket) {
            Ok(connected) => {
                client = Some(connected);
                break;
            }
            Err(_) => thread::sleep(Duration::from_millis(15)),
        }
    }
    let client = client
        .ok_or_else(|| io::Error::other("standalone worker must accept local connections"))?;
    let first_pid = client.status()?.pid;
    assert_eq!(first_pid, guard.0.id());
    assert_eq!(client.status()?.address_space_mib, Some(address_space_mib));
    assert_eq!(client.status()?.cpu_seconds, Some(120));
    assert!(client.snapshot()?.bots.is_empty());

    let mut completed = Vec::new();
    for name in ["claude-personal", "claude-work"] {
        let profile = root.join(name);
        fs::create_dir(&profile)?;
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o700))?;
        let bot = client.add_bot_with_provider(
            name,
            workspace.clone(),
            profile,
            AgentProvider::ClaudeCode,
        )?;
        let task = client.submit_with_mode(bot, "Verify account profile", AgentMode::Inspect)?;
        for _ in 0..200 {
            if client.status()?.active_count == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let state = client.snapshot()?;
        let record = state
            .tasks
            .iter()
            .find(|record| record.id == task)
            .ok_or_else(|| io::Error::other(format!("task {task} is missing")))?;
        assert_eq!(record.status, TaskStatus::Succeeded, "{:?}", state.runs);
        completed.push((task, name));
    }

    // Drop the first GUI-like client; the daemon and task store survive.
    drop(client);
    let second = WorkerClient::connect(&socket)?;
    assert_eq!(second.status()?.pid, first_pid);
    let state = second.snapshot()?;
    assert_eq!(state.bots.len(), 2);
    assert_eq!(state.tasks.len(), 2);
    for (task, name) in completed {
        let output = second.read_log_tail(task, false)?;
        assert_eq!(AgentProvider::ClaudeCode.extract_text(&output), name);
    }
    second.shutdown()?;

    for _ in 0..100 {
        if let Some(status) = guard.0.try_wait()? {
            assert!(status.success());
            assert!(!socket.exists());
            fs::remove_dir_all(root)?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(io::Error::other(
        "daemon did not exit after authenticated local shutdown",
    ))
}
