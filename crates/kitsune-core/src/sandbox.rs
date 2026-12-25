//! Sandbox de procesos del harness.
//!
//! En Windows cada subproceso se asigna a un **Job Object** con
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: al cerrar el Job (fin normal, timeout o
//! cancelación) muere todo el árbol de procesos descendientes, sin depender de
//! `taskkill`. Opcionalmente aplica límites de memoria por proceso y de
//! procesos activos configurables por entorno:
//! - `KITSUNE_SANDBOX_MEMORY_MB` (0 = sin límite; 64..=1 048 576 MB)
//! - `KITSUNE_SANDBOX_MAX_PROCESSES` (0 = sin límite; 1..=4096)
//!
//! En otros sistemas operativos la estructura es un no-op y se mantiene la
//! terminación por árbol existente.

/// Límites opcionales del sandbox de procesos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SandboxLimits {
    pub memory_mb: Option<usize>,
    pub max_processes: Option<u32>,
}

impl SandboxLimits {
    /// Lee los límites del entorno; `0`, vacío o inválido significa sin límite.
    pub fn from_env() -> Self {
        Self {
            memory_mb: parse_limit(
                std::env::var("KITSUNE_SANDBOX_MEMORY_MB").ok().as_deref(),
                64,
                1_048_576,
            ),
            max_processes: parse_limit(
                std::env::var("KITSUNE_SANDBOX_MAX_PROCESSES")
                    .ok()
                    .as_deref(),
                1,
                4096,
            )
            .map(|value| value as u32),
        }
    }
}

fn parse_limit(raw: Option<&str>, min: usize, max: usize) -> Option<usize> {
    let value = raw?.trim().parse::<usize>().ok()?;
    if value == 0 {
        return None;
    }
    Some(value.clamp(min, max))
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use super::SandboxLimits;

    type Handle = *mut c_void;

    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    // La estructura debe medir 144 bytes en x64 (64 + 48 + 32) y 112 en x86.
    const EXPECTED_LIMIT_INFO_SIZE: usize = if cfg!(target_pointer_width = "64") {
        144
    } else {
        112
    };
    const _: () =
        assert!(std::mem::size_of::<ExtendedLimitInformation>() == EXPECTED_LIMIT_INFO_SIZE);

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: u32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// Job Object de Windows que agrupa un subproceso y todos sus descendientes.
    pub struct ProcessSandbox {
        job: Handle,
    }

    // El handle de un Job Object puede usarse y cerrarse desde cualquier hilo.
    unsafe impl Send for ProcessSandbox {}
    unsafe impl Sync for ProcessSandbox {}

    impl ProcessSandbox {
        /// Asigna `child` a un Job Object nuevo con `KILL_ON_JOB_CLOSE` y los
        /// límites indicados. Devuelve `None` si el sistema no permite crear o
        /// asignar el Job (p. ej. el proceso ya vive dentro de otro Job no
        /// anidable); el llamador conserva entonces el `kill_tree` clásico.
        pub fn attach(child: &Child, limits: SandboxLimits) -> Option<Self> {
            let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if job.is_null() {
                return None;
            }
            let mut info = ExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Some(memory_mb) = limits.memory_mb {
                info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
                info.process_memory_limit = memory_mb.saturating_mul(1024 * 1024);
            }
            if let Some(max_processes) = limits.max_processes {
                info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                info.basic_limit_information.active_process_limit = max_processes;
            }
            let configured = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const ExtendedLimitInformation as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                )
            };
            let process = child.as_raw_handle() as Handle;
            let assigned = unsafe { AssignProcessToJobObject(job, process) };
            if configured == 0 || assigned == 0 {
                unsafe {
                    CloseHandle(job);
                }
                return None;
            }
            Some(Self { job })
        }

        /// Termina de inmediato todos los procesos del Job.
        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }
    }

    impl Drop for ProcessSandbox {
        fn drop(&mut self) {
            // Con KILL_ON_JOB_CLOSE, cerrar el Job elimina descendientes vivos.
            unsafe {
                CloseHandle(self.job);
            }
        }
    }

    impl std::fmt::Debug for ProcessSandbox {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ProcessSandbox")
                .field("job", &self.job)
                .finish()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::process::Child;

    use super::SandboxLimits;

    /// En sistemas sin Job Objects el sandbox es un no-op explícito.
    #[derive(Debug)]
    pub struct ProcessSandbox;

    impl ProcessSandbox {
        pub fn attach(_child: &Child, _limits: SandboxLimits) -> Option<Self> {
            None
        }

        pub fn terminate(&self) {}
    }
}

pub use imp::ProcessSandbox;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limites_del_entorno_se_acotan() {
        assert_eq!(parse_limit(None, 64, 1024), None);
        assert_eq!(parse_limit(Some(""), 64, 1024), None);
        assert_eq!(parse_limit(Some("0"), 64, 1024), None);
        assert_eq!(parse_limit(Some("abc"), 64, 1024), None);
        assert_eq!(parse_limit(Some("1"), 64, 1024), Some(64));
        assert_eq!(parse_limit(Some("512"), 64, 1024), Some(512));
        assert_eq!(parse_limit(Some("99999"), 64, 1024), Some(1024));
    }

    #[cfg(windows)]
    #[test]
    fn job_object_termina_el_arbol_y_deja_correr_procesos_normales() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut ok_child = Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let sandbox = ProcessSandbox::attach(&ok_child, SandboxLimits::default());
        let status = ok_child.wait().unwrap();
        assert!(status.success());
        drop(sandbox);

        let mut sleeper = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        if let Some(sandbox) = ProcessSandbox::attach(&sleeper, SandboxLimits::default()) {
            let started = Instant::now();
            sandbox.terminate();
            let status = sleeper.wait().unwrap();
            assert!(!status.success());
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "el Job debe terminar el proceso sin esperar 30 s"
            );
        } else {
            let _ = sleeper.kill();
            let _ = sleeper.wait();
        }
    }
}
