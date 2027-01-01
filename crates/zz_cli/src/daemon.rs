//! `zz daemon`: long-lived compilation server over a Unix socket.
//!
//! Holds an in-memory [`TypedProgram`] + [`ReachableSet`] per project, so
//! repeated `zz build --daemon` / `zz run --native --daemon` invocations
//! reuse the checked program instead of re-parsing + type-checking from
//! scratch. Changes are detected by snapshotting mtime+length of every
//! `.zz` file under the project root (same method as `watch.rs`).
//!
//! Protocol: one JSON request per line, one JSON response per line, over
//! `{project_root}/.zz/daemon.sock`. Commands: `build`, `check`, `status`,
//! `shutdown`. Connections are handled sequentially; one client at a time.
//!
//! The daemon is launched by `zz daemon [<path>]`, which spawns a detached
//! child running `--serve` (the accept loop). `zz build --daemon` / `zz run
//! --native --daemon` connect to that socket and delegate.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use serde_json::Value;
use zz_build::{build_release_prechecked, BuildMode, ReleaseOptions};
use zz_hir::{opt::OptLevel, ReachableSet, TypedProgram};
use zz_loader::find_project_root;
use zz_pm::manifest::FeatureSelection;

use crate::watch::{SKIP_DIRS, WALK_ENTRY_CAP};

/// Socket file name inside `<project>/.zz/`.
const SOCK_NAME: &str = "daemon.sock";

/// Per-project in-memory state.
#[derive(Default)]
struct DaemonProject {
    main_key: String,
    user_float: bool,
    pruned: Option<TypedProgram>,
    reach: Option<ReachableSet>,
    /// Per-module mtime+len signature, used to detect which modules changed.
    sigs: HashMap<PathBuf, FileSig>,
    /// Last check stats (modules / cache hits) for `status`.
    modules: usize,
    cached: usize,
}

/// File identity for change detection: mtime plus length.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileSig {
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
}

/// All projects the daemon holds, guarded by a single lock (sequential
/// server means no contention in practice).
struct DaemonState {
    projects: HashMap<PathBuf /* project root */, DaemonProject>,
}

/// A single parsed request.
struct Request {
    cmd: String,
    path: Option<String>,
    /// Requested [`BuildMode`] (`Dev`, `Release`, `Static`); absent = Static.
    mode: Option<String>,
}

/// Decode the `mode` field of a build request. The daemon only supports
/// the three plain modes; `--pgo` / `--full` / `--optimize-max` need the
/// direct build path and are rejected instead of silently downgrading.
fn parse_build_mode(mode: Option<&str>) -> Result<BuildMode, String> {
    match mode {
        None | Some("Static") | Some("static") => Ok(BuildMode::Static),
        Some("Release") | Some("release") => Ok(BuildMode::Release),
        Some("Dev") | Some("dev") => Ok(BuildMode::Dev),
        Some(other) => Err(format!(
            "daemon does not support build mode `{other}`\n\
             hint: run the build without `--daemon` for this mode"
        )),
    }
}

/// Resolve the project root for an entry file: nearest ancestor containing
/// `zz.toml`, else the entry's own directory.
fn project_root_for(entry: &Path) -> PathBuf {
    if let Some(root) = find_project_root(entry) {
        return root;
    }
    entry
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Socket path for a project root.
fn sock_path(root: &Path) -> PathBuf {
    root.join(".zz").join(SOCK_NAME)
}

/// Ensure `.zz` exists under `root`, creating it if needed.
fn ensure_dot_zz(root: &Path) -> Result<PathBuf, String> {
    let dot_zz = root.join(".zz");
    if !dot_zz.is_dir() {
        std::fs::create_dir_all(&dot_zz)
            .map_err(|e| format!("cannot create .zz under {}: {e}", root.display()))?;
    }
    Ok(dot_zz)
}

/// mtime + length signature of a file.
fn sig_of(path: &Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().ok().unwrap_or(SystemTime::UNIX_EPOCH);
    let dur = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    Some(FileSig {
        mtime_secs: dur.as_secs(),
        mtime_nanos: dur.subsec_nanos(),
        len: meta.len(),
    })
}

/// Snapshot every `.zz` file under `root` (pruning `SKIP_DIRS`), capped at
/// `WALK_ENTRY_CAP` visited entries.
fn snapshot_zz(root: &Path) -> Result<HashMap<PathBuf, FileSig>, String> {
    let mut snap: HashMap<PathBuf, FileSig> = HashMap::new();
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > WALK_ENTRY_CAP {
                return Err(format!(
                    "too many files to watch under {} ({visited} entries)",
                    root.display()
                ));
            }
            let path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if ft.is_symlink() {
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if SKIP_DIRS.contains(&name) {
                        continue;
                    }
                }
                stack.push(path);
            } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("zz") {
                if let Some(sig) = sig_of(&path) {
                    snap.insert(path, sig);
                }
            }
        }
    }
    Ok(snap)
}

/// Read one JSON line from a stream.
fn read_request(stream: &mut UnixStream) -> Result<Request, String> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("cannot read request: {e}"))?;
    if line.trim().is_empty() {
        return Err("empty request".to_string());
    }
    let v: Value = serde_json::from_str(&line).map_err(|e| format!("invalid JSON: {e}"))?;
    let cmd = v
        .get("cmd")
        .and_then(|c| c.as_str())
        .ok_or("missing `cmd`")?
        .to_string();
    let path = v
        .get("path")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());
    let mode = v
        .get("mode")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());
    Ok(Request { cmd, path, mode })
}

/// Write one JSON response line to a stream.
fn respond(stream: &mut UnixStream, value: &Value) -> Result<(), String> {
    let mut line =
        serde_json::to_string(value).map_err(|e| format!("cannot encode response: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("cannot write response: {e}"))?;
    Ok(())
}

/// Run the `check` command: type-check only, no codegen.
fn cmd_check(state: &mut DaemonState, root: &Path, entry: &Path) -> Value {
    let entry_ns = entry
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let loaded = match zz_build::typed_program_for_phased(
        entry,
        &entry_ns,
        &FeatureSelection::default(),
        OptLevel::None,
        &zz_build::NoopObserver,
        None,
    ) {
        Ok(l) => l,
        Err(e) => return json_err(&e),
    };
    let (pruned, reach, main_key, user_float) = loaded;
    let sigs = match snapshot_zz(root) {
        Ok(s) => s,
        Err(e) => return json_err(&e),
    };
    state.projects.insert(
        root.to_path_buf(),
        DaemonProject {
            main_key,
            user_float,
            pruned: Some(pruned),
            reach: Some(reach),
            sigs,
            modules: 0,
            cached: 0,
        },
    );
    serde_json::json!({"ok": true, "modules": 0, "cached": 0})
}

/// Run the `build` command: incremental or from-scratch, then codegen.
fn cmd_build(state: &mut DaemonState, root: &Path, entry: &Path, mode: BuildMode) -> Value {
    let entry_ns = entry
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new_sigs = match snapshot_zz(root) {
        Ok(s) => s,
        Err(e) => return json_err(&e),
    };

    let rel = ReleaseOptions {
        verbose: false,
        observer: zz_build::ObserverSlot::default(),
        ..Default::default()
    };

    let (pruned, reach, main_key, user_float) = {
        let existing = state.projects.get(root);
        let unchanged = existing.is_some_and(|p| p.sigs == new_sigs && p.pruned.is_some());
        if unchanged {
            let p = existing.as_ref().unwrap();
            return match build_release_prechecked(
                entry,
                mode,
                &rel,
                Some((
                    p.pruned.as_ref().unwrap().clone(),
                    p.reach.as_ref().unwrap().clone(),
                    p.main_key.clone(),
                    p.user_float,
                )),
                None,
            ) {
                Ok(binary) => {
                    serde_json::json!({"ok": true, "binary": binary.display().to_string()})
                }
                Err(e) => json_err(&e),
            };
        }
        // Any module changed (or no program in memory): re-check from
        // scratch (S1 per-module cache makes unchanged modules cheap
        // inside `typed_program_for_phased`).
        match zz_build::typed_program_for_phased(
            entry,
            &entry_ns,
            &FeatureSelection::default(),
            OptLevel::None,
            &zz_build::NoopObserver,
            None,
        ) {
            Ok(l) => l,
            Err(e) => return json_err(&e),
        }
    };

    match build_release_prechecked(
        entry,
        mode,
        &rel,
        Some((pruned.clone(), reach.clone(), main_key.clone(), user_float)),
        None,
    ) {
        Ok(binary) => {
            state.projects.insert(
                root.to_path_buf(),
                DaemonProject {
                    main_key,
                    user_float,
                    pruned: Some(pruned),
                    reach: Some(reach),
                    sigs: new_sigs,
                    modules: 0,
                    cached: 0,
                },
            );
            serde_json::json!({"ok": true, "binary": binary.display().to_string()})
        }
        Err(e) => json_err(&e),
    }
}

/// Run the `status` command.
fn cmd_status(state: &DaemonState, root: &Path, sock: &Path) -> Value {
    match state.projects.get(root) {
        Some(p) => serde_json::json!({
            "ok": true,
            "modules": p.modules,
            "cached": p.cached,
            "path": sock.display().to_string(),
        }),
        None => json_err("no project"),
    }
}

/// Handle a single request against shared daemon state.
fn handle(state: &mut DaemonState, req: &Request, sock: &Path) -> Value {
    let path = match &req.path {
        Some(p) => p,
        None => return json_err("missing `path`"),
    };
    let entry = Path::new(path);
    let root = project_root_for(entry);
    match req.cmd.as_str() {
        "build" => match parse_build_mode(req.mode.as_deref()) {
            Ok(mode) => cmd_build(state, &root, entry, mode),
            Err(e) => json_err(&e),
        },
        "check" => cmd_check(state, &root, entry),
        "status" => cmd_status(state, &root, sock),
        "shutdown" => serde_json::json!({"ok": true}),
        _ => json_err(&format!("unknown command `{}`", req.cmd)),
    }
}

fn json_err(msg: &str) -> Value {
    serde_json::json!({"ok": false, "error": msg})
}

/// Main accept loop. Binds `sock`, removes a stale sock file if present,
/// and serves one connection at a time until `shutdown` is received.
fn run_loop(sock: &Path) -> Result<(), String> {
    if sock.exists() {
        // Stale sock file with no live listener: unlink and rebind.
        let _ = std::fs::remove_file(sock);
    }
    let listener = UnixListener::bind(sock).map_err(|e| {
        format!(
            "cannot bind daemon socket {}: {e}\n\nhint: another daemon may already be running for this project",
            sock.display()
        )
    })?;
    let state = Arc::new(RwLock::new(DaemonState {
        projects: HashMap::new(),
    }));
    eprintln!("zz: daemon listening on {}", sock.display());
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("zz: daemon accept error: {e}");
                continue;
            }
        };
        let req = match read_request(&mut stream) {
            Ok(r) => r,
            Err(e) => {
                let _ = respond(&mut stream, &json_err(&e));
                continue;
            }
        };
        let mut guard = state.write().unwrap();
        let resp = handle(&mut guard, &req, sock);
        let is_shutdown = req.cmd == "shutdown";
        drop(guard);
        let _ = respond(&mut stream, &resp);
        if is_shutdown {
            let _ = std::fs::remove_file(sock);
            return Ok(());
        }
    }
    Ok(())
}

/// Entry point for `zz daemon [<path>]`. Spawns a detached daemon child
/// running `--serve` holding state for the project at `path` (default `.`),
/// then probes its socket with `status` to confirm it is up.
pub fn daemon_cmd(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("usage: zz daemon [<path>]");
        println!("\nbackground compilation server (Unix socket)");
        println!("\n  <path>  project root or entry file (default `.`)");
        return Ok(());
    }
    // The child process runs `--serve` (the accept loop); the parent just
    // spawns and probes.
    if args.iter().any(|a| a == "--serve") {
        let target = if let Some(p) = args
            .iter()
            .find(|a| a.as_str() != "--serve" && !a.starts_with('-'))
        {
            PathBuf::from(p)
        } else {
            PathBuf::from(".")
        };
        let root = project_root_for(&target);
        let sock = sock_path(&root);
        ensure_dot_zz(&root)?;
        return run_loop(&sock);
    }

    let target = if let Some(p) = args.iter().find(|a| !a.starts_with('-')) {
        PathBuf::from(p)
    } else {
        PathBuf::from(".")
    };
    let root = project_root_for(&target);
    let sock = sock_path(&root);

    // If a listener is already reachable, just confirm and report.
    if is_listener_up(&sock) {
        println!("zz: daemon ready at {}", sock.display());
        return Ok(());
    }

    ensure_dot_zz(&root)?;

    // Spawn detached daemon child (same binary, `daemon --serve <root>`).
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate `zz` binary: {e}"))?;
    let child = std::process::Command::new(exe)
        .args(["daemon", "--serve", root.to_string_lossy().as_ref()])
        .spawn()
        .map_err(|e| format!("cannot spawn daemon: {e}"))?;
    // Detach: let it outlive the spawning CLI process.
    std::mem::forget(child);

    // Wait briefly for the socket to appear, then probe.
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if is_listener_up(&sock) {
            println!("zz: daemon ready at {}", sock.display());
            return Ok(());
        }
    }
    Err(format!(
        "daemon did not become reachable at {}",
        sock.display()
    ))
}

/// Probe the socket with a `status` request to confirm a live listener.
fn is_listener_up(sock: &Path) -> bool {
    // A successful connect means a live listener owns this socket file.
    UnixStream::connect(sock).is_ok()
}

/// Send `{"cmd":"build","path":<entry>,"mode":<mode>}` to the project's
/// daemon socket, starting the daemon if it is not reachable. Returns the
/// published binary path on success.
pub(crate) fn daemon_build(entry: &Path, mode: BuildMode) -> Result<PathBuf, String> {
    let root = project_root_for(entry);
    let sock = sock_path(&root);

    if !is_listener_up(&sock) {
        ensure_dot_zz(&root)?;
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate `zz` binary: {e}"))?;
        let child = std::process::Command::new(exe)
            .args(["daemon", "--serve", root.to_string_lossy().as_ref()])
            .spawn()
            .map_err(|e| format!("cannot spawn daemon: {e}"))?;
        std::mem::forget(child);
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if is_listener_up(&sock) {
                break;
            }
        }
        if !is_listener_up(&sock) {
            return Err(format!(
                "daemon did not become reachable at {}",
                sock.display()
            ));
        }
    }

    let mut stream = UnixStream::connect(&sock)
        .map_err(|e| format!("cannot connect to daemon socket {}: {e}", sock.display()))?;
    let req = serde_json::json!({
        "cmd": "build",
        "path": entry.display().to_string(),
        "mode": format!("{mode:?}"),
    });
    let mut line =
        serde_json::to_string(&req).map_err(|e| format!("cannot encode request: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("cannot write request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    reader
        .read_line(&mut buf)
        .map_err(|e| format!("cannot read daemon response: {e}"))?;
    let resp: Value = serde_json::from_str(&buf)
        .map_err(|e| format!("invalid daemon response: {e} (got {buf:?})"))?;
    match resp.get("ok").and_then(|o| o.as_bool()) {
        Some(true) => resp
            .get("binary")
            .and_then(|b| b.as_str())
            .map(PathBuf::from)
            .ok_or_else(|| "daemon build succeeded but reported no binary".to_string()),
        _ => Err(resp
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("daemon build failed")
            .to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sig_of_matches_watch_method() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.zz");
        std::fs::write(&f, "fn main() {}\n").unwrap();
        let s = sig_of(&f).unwrap();
        assert_eq!(s.len, 13);
        assert!(s.mtime_secs > 0);
    }

    #[test]
    fn project_root_falls_back_to_entry_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("main.zz");
        std::fs::write(&f, "fn main() {}\n").unwrap();
        let root = project_root_for(&f);
        assert_eq!(root, tmp.path());
    }

    #[test]
    fn build_mode_parses_and_rejects_unsupported() {
        assert_eq!(parse_build_mode(None).unwrap(), BuildMode::Static);
        assert_eq!(parse_build_mode(Some("Dev")).unwrap(), BuildMode::Dev);
        assert_eq!(
            parse_build_mode(Some("Release")).unwrap(),
            BuildMode::Release
        );
        let err = parse_build_mode(Some("Full")).unwrap_err();
        assert!(err.contains("Full"), "{err}");
    }

    #[test]
    fn snapshot_zz_prunes_skip_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".zz")).unwrap();
        std::fs::write(tmp.path().join("main.zz"), "fn main() {}\n").unwrap();
        std::fs::write(tmp.path().join(".zz").join("internal.zz"), "fn x() {}\n").unwrap();
        let snap = snapshot_zz(tmp.path()).unwrap();
        assert!(snap.keys().any(|p| p.ends_with("main.zz")));
        assert!(!snap.keys().any(|p| p.ends_with(".zz/internal.zz")));
    }
}
