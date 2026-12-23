use std::process::{Command, Stdio};

/// Open a URL or file in the system's default browser/handler.
///
/// Best-effort: errors are silently ignored.
/// Never invokes a shell (uses `Command::new` directly).
pub fn open_browser(target: &str) {
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[target])
    } else if cfg!(target_os = "windows") {
        ("rundll32", &["url.dll,FileProtocolHandler", target])
    } else {
        ("xdg-open", &[target])
    };

    // Match TS `openBrowser`: `stdio: "ignore", detached: true, cwd: "/"`.
    // A detached launcher has no controlling terminal, so the launched app
    // cannot read/write the TUI's terminal or join its foreground group; its
    // stdio must not be inherited either (an inherited stdout would let the
    // app paint over the alt-screen TUI).
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::utils::shell::spawn_in_new_session_std(&mut cmd);
    if cfg!(unix) {
        cmd.current_dir("/");
    }
    // Spawn and reap asynchronously (best-effort): don't block the TUI, and
    // do NOT call .kill() — that would stop the opener before it hands the
    // URL to the browser.
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}
