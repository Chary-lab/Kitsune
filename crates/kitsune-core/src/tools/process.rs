//! Ejecución robusta de subprocesos: sin consola, con timeout, salida en vivo
//! (streaming por stdout/stderr), muerte del árbol y registro de procesos en
//! segundo plano para `exec_shell`/`shell`/`process`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::sandbox::{ProcessSandbox, SandboxLimits};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub cwd: Option<PathBuf>,
    /// Si está vacío, el subproceso hereda el entorno del proceso actual.
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    pub max_bytes: usize,
    pub stdin: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub truncated: bool,
}

fn build_command(program: &Path, args: &[String], opts: &RunOptions) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if opts.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &opts.cwd {
        cmd.current_dir(cwd);
    }
    if !opts.env.is_empty() {
        cmd.env_clear();
        for (key, value) in &opts.env {
            cmd.env(key, value);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Ejecuta un subproceso reenviando cada trozo de `stdout`/`stderr` al callback
/// (`is_stderr`, texto) en vivo, con timeout y muerte del árbol.
pub fn run_streaming(
    program: &Path,
    args: &[String],
    opts: &RunOptions,
    on_output: &mut dyn FnMut(bool, &str),
) -> Result<ProcessOutput, std::io::Error> {
    let mut cmd = build_command(program, args, opts);
    let mut child = cmd.spawn()?;
    let mut sandbox = ProcessSandbox::attach(&child, SandboxLimits::from_env());
    if let Some(input) = &opts.stdin {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input);
        }
    }

    let max = if opts.max_bytes == 0 {
        usize::MAX
    } else {
        opts.max_bytes
    };
    let mut out_pipe = child.stdout.take().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdout no disponible")
    })?;
    let mut err_pipe = child.stderr.take().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stderr no disponible")
    })?;
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>, bool)>();
    let tx_out = tx.clone();
    let tx_err = tx;
    let h_out = thread::spawn(move || drain_pipe(&mut out_pipe, false, &tx_out));
    let h_err = thread::spawn(move || drain_pipe(&mut err_pipe, true, &tx_err));

    let deadline = opts.timeout.map(|limit| Instant::now() + limit);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut truncated = false;
    let mut open_pipes = 2usize;
    let mut status = None;
    let mut timed_out = false;

    loop {
        let mut progressed = false;
        while let Ok((is_err, bytes, done)) = rx.try_recv() {
            progressed = true;
            if done {
                open_pipes = open_pipes.saturating_sub(1);
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            on_output(is_err, &text);
            let target = if is_err { &mut stderr } else { &mut stdout };
            if target.len() < max {
                let take = (max - target.len()).min(bytes.len());
                target.extend_from_slice(&bytes[..take]);
                if take < bytes.len() {
                    truncated = true;
                }
            } else {
                truncated = true;
            }
        }
        if status.is_none() {
            if let Some(found) = child.try_wait()? {
                status = Some(found);
                // El proceso principal terminó: cerrar el Job elimina cualquier
                // descendiente que mantuviera abiertos los pipes.
                if let Some(sandbox) = sandbox.take() {
                    sandbox.terminate();
                }
            }
        }
        if status.is_some() && open_pipes == 0 {
            break;
        }
        if let Some(deadline) = deadline {
            if Instant::now() >= deadline {
                if status.is_none() {
                    timed_out = true;
                    match &sandbox {
                        Some(sandbox) => sandbox.terminate(),
                        None => kill_tree(&mut child),
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                } else if let Some(sandbox) = sandbox.take() {
                    sandbox.terminate();
                }
                break;
            }
        }
        if !progressed {
            thread::sleep(Duration::from_millis(5));
        }
    }
    if timed_out {
        // Drena lo que quede pendiente en los lectores sin bloquear.
        while let Ok((is_err, bytes, _)) = rx.try_recv() {
            let target = if is_err { &mut stderr } else { &mut stdout };
            if target.len() < max {
                let take = (max - target.len()).min(bytes.len());
                target.extend_from_slice(&bytes[..take]);
            }
        }
        let _ = child.kill();
    }
    let _ = h_out.join();
    let _ = h_err.join();
    // Al cerrar el Job (KILL_ON_JOB_CLOSE) muere cualquier descendiente que
    // el comando haya dejado vivo tras terminar.
    drop(sandbox);

    Ok(ProcessOutput {
        code: status.and_then(|found| found.code()),
        stdout,
        stderr,
        timed_out,
        truncated,
    })
}

fn drain_pipe(pipe: &mut impl Read, is_err: bool, tx: &mpsc::Sender<(bool, Vec<u8>, bool)>) {
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send((is_err, chunk[..n].to_vec(), false)).is_err() {
                    break;
                }
            }
        }
    }
    let _ = tx.send((is_err, Vec::new(), true));
}

pub fn run(
    program: &Path,
    args: &[String],
    opts: &RunOptions,
) -> Result<ProcessOutput, std::io::Error> {
    run_streaming(program, args, opts, &mut |_, _| {})
}

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("taskkill.exe");
        cmd.args(["/F", "/T", "/PID", &child.id().to_string()]);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        cmd.creation_flags(0x0800_0000);
        let _ = cmd.status();
    }
    let _ = child.kill();
}

const BG_MAX_BYTES: usize = 1024 * 1024;

struct BgProcess {
    id: String,
    command: String,
    child: std::process::Child,
    sandbox: Option<ProcessSandbox>,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<AtomicBool>,
    started: Instant,
    exit_code: Option<i32>,
    exited: bool,
}

/// Información serializable del estado de un proceso en segundo plano.
#[derive(Debug, Clone, Default)]
pub struct BackgroundInfo {
    pub id: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

static BACKGROUND: OnceLock<Mutex<HashMap<String, BgProcess>>> = OnceLock::new();
static NEXT_BG: AtomicU64 = AtomicU64::new(0);

fn background_registry() -> &'static Mutex<HashMap<String, BgProcess>> {
    BACKGROUND.get_or_init(|| Mutex::new(HashMap::new()))
}

fn snapshot(process: &BgProcess) -> BackgroundInfo {
    BackgroundInfo {
        id: process.id.clone(),
        command: process.command.clone(),
        running: !process.exited,
        exit_code: process.exit_code,
        stdout: String::from_utf8_lossy(
            &process.stdout.lock().map(|v| v.clone()).unwrap_or_default(),
        )
        .to_string(),
        stderr: String::from_utf8_lossy(
            &process.stderr.lock().map(|v| v.clone()).unwrap_or_default(),
        )
        .to_string(),
        truncated: process.truncated.load(Ordering::SeqCst),
        elapsed_ms: process.started.elapsed().as_millis() as u64,
    }
}

fn refresh(process: &mut BgProcess) {
    if process.exited {
        return;
    }
    if let Ok(Some(status)) = process.child.try_wait() {
        process.exit_code = status.code();
        process.exited = true;
    }
}

fn reader_thread(
    mut pipe: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    truncated: Arc<AtomicBool>,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = buffer.lock() {
                    if guard.len() < BG_MAX_BYTES {
                        let take = (BG_MAX_BYTES - guard.len()).min(n);
                        guard.extend_from_slice(&chunk[..take]);
                        if take < n {
                            truncated.store(true, Ordering::SeqCst);
                        }
                    } else {
                        truncated.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }
}

/// Lanza un proceso en segundo plano y devuelve su identificador (`bg-N`).
pub fn start_background(
    program: &Path,
    args: &[String],
    opts: &RunOptions,
    label: impl Into<String>,
) -> Result<String, std::io::Error> {
    let mut cmd = build_command(program, args, opts);
    let mut child = cmd.spawn()?;
    let sandbox = ProcessSandbox::attach(&child, SandboxLimits::from_env());
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let truncated = Arc::new(AtomicBool::new(false));
    if let Some(pipe) = child.stdout.take() {
        let buffer = stdout.clone();
        let flag = truncated.clone();
        thread::spawn(move || reader_thread(pipe, buffer, flag));
    }
    if let Some(pipe) = child.stderr.take() {
        let buffer = stderr.clone();
        let flag = truncated.clone();
        thread::spawn(move || reader_thread(pipe, buffer, flag));
    }
    let id = format!("bg-{}", NEXT_BG.fetch_add(1, Ordering::SeqCst) + 1);
    let mut entry = BgProcess {
        id: id.clone(),
        command: label.into(),
        child,
        sandbox,
        stdout,
        stderr,
        truncated,
        started: Instant::now(),
        exit_code: None,
        exited: false,
    };
    match background_registry().lock() {
        Ok(mut guard) => {
            guard.insert(id.clone(), entry);
            Ok(id)
        }
        Err(_) => {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
            Err(std::io::Error::other(
                "registro de procesos en segundo plano bloqueado",
            ))
        }
    }
}

/// Lista los procesos en segundo plano (actualizando su estado).
pub fn background_list() -> Vec<BackgroundInfo> {
    let mut out = Vec::new();
    if let Ok(mut guard) = background_registry().lock() {
        for process in guard.values_mut() {
            refresh(process);
            out.push(snapshot(process));
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Estado de un proceso concreto.
pub fn background_info(id: &str) -> Option<BackgroundInfo> {
    let mut guard = background_registry().lock().ok()?;
    let process = guard.get_mut(id)?;
    refresh(process);
    Some(snapshot(process))
}

/// Termina un proceso en segundo plano (árbol completo en Windows).
pub fn background_kill(id: &str) -> Result<bool, String> {
    let mut guard = background_registry()
        .lock()
        .map_err(|_| "registro de procesos bloqueado".to_string())?;
    let process = guard
        .get_mut(id)
        .ok_or_else(|| format!("no existe el proceso '{id}'"))?;
    refresh(process);
    if process.exited {
        return Ok(false);
    }
    match &process.sandbox {
        Some(sandbox) => sandbox.terminate(),
        None => kill_tree(&mut process.child),
    }
    let _ = process.child.kill();
    if let Ok(status) = process.child.wait() {
        process.exit_code = status.code();
    }
    process.exited = true;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn shell(script: &str) -> (PathBuf, Vec<String>) {
        (
            PathBuf::from("powershell.exe"),
            vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ],
        )
    }

    #[cfg(not(windows))]
    fn shell(script: &str) -> (PathBuf, Vec<String>) {
        (PathBuf::from("sh"), vec!["-c".into(), script.into()])
    }

    #[test]
    fn streaming_recibe_trozos_y_timeout_mata() {
        let (program, args) = shell("Write-Output 'hola-stream'");
        #[cfg(not(windows))]
        let (program, args) = {
            let _ = (program, args);
            shell("echo hola-stream")
        };
        let mut chunks = Vec::new();
        let output = run_streaming(
            &program,
            &args,
            &RunOptions {
                timeout: Some(Duration::from_secs(15)),
                max_bytes: 4096,
                ..Default::default()
            },
            &mut |is_err, text| chunks.push((is_err, text.to_string())),
        )
        .unwrap();
        assert!(!output.timed_out);
        assert_eq!(output.code, Some(0));
        assert!(output.stdout.windows(11).any(|w| w == b"hola-stream"));
        assert!(chunks.iter().any(|(_, text)| text.contains("hola-stream")));

        let (program, args) = shell("Start-Sleep -Seconds 30");
        #[cfg(not(windows))]
        let (program, args) = {
            let _ = (program, args);
            shell("sleep 30")
        };
        let killed = run(
            &program,
            &args,
            &RunOptions {
                timeout: Some(Duration::from_millis(300)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(killed.timed_out);
    }

    #[cfg(windows)]
    #[test]
    fn descendiente_que_retiene_pipes_no_bloquea_el_cierre() {
        let program = PathBuf::from("cmd.exe");
        let args = vec![
            "/C".to_string(),
            "start /B powershell.exe -NoProfile -Command Start-Sleep -Seconds 30 & echo padre-fin"
                .to_string(),
        ];
        let started = Instant::now();
        let output = run(
            &program,
            &args,
            &RunOptions {
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no debe esperar al descendiente de 30 s"
        );
        assert!(
            output.stdout.windows(9).any(|w| w == b"padre-fin"),
            "code={:?} stdout={:?} stderr={:?}",
            output.code,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn proceso_en_segundo_plano_se_lista_y_termina() {
        let (program, args) = shell("Write-Output 'bg-hola'; Start-Sleep -Seconds 30");
        #[cfg(not(windows))]
        let (program, args) = {
            let _ = (program, args);
            shell("echo bg-hola; sleep 30")
        };
        let id = start_background(&program, &args, &RunOptions::default(), "prueba-bg").unwrap();
        let mut seen = None;
        for _ in 0..100 {
            let info = background_info(&id).unwrap();
            if info.stdout.contains("bg-hola") {
                seen = Some(info);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let info = seen.expect("el proceso debe escribir en segundo plano");
        assert!(info.running);
        let killed = background_kill(&id).unwrap();
        assert!(killed);
        let after = background_info(&id).unwrap();
        assert!(!after.running);
        assert!(background_list().iter().any(|item| item.id == id));
    }
}
