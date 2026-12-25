//! Execution policy and formal rootless OCI sandbox backend for the model server.
//!
//! Production providers run under `IsolationPolicy::Required`:
//! - On Linux, `IsolationPolicy::Required` launches `llama-server` inside a
//!   rootless OCI container (`crun` / `runc`) with a read-only root filesystem,
//!   read-only bind mounts for the runtime directory, GGUF model, and key file,
//!   an isolated empty network namespace (no external network), cgroup v2
//!   memory/CPU/PID limits, `noNewPrivileges`, and a default-deny seccomp
//!   syscall allowlist.
//! - On Windows, `IsolationPolicy::Required` runs the server and its bridge in an
//!   AppContainer (no network capability, explicit grants only, a job object, and
//!   process mitigations). See `sandbox_windows`. Native rootless OCI is not
//!   provided on Windows, and the Linux policy is not reinterpreted there.
//! - On other hosts (macOS), `IsolationPolicy::Required` fails closed.
//!   See `docs/PUBLIC_NETWORK_LIMITATIONS.md` and `AGENT.md`.
//!
//! `IsolationPolicy::UnsafeDevelopmentHost` runs directly on the host without
//! container isolation and is intended only for local development/testing on a
//! machine controlled by the operator.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::server::RuntimeError;

/// Default memory limit if an OCI sandbox config omits one (4 GiB).
pub const DEFAULT_SANDBOX_MEMORY_LIMIT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default PID limit inside the sandbox container.
pub const DEFAULT_SANDBOX_PIDS_LIMIT: i64 = 128;
/// Default CPU quota period in microseconds (100 ms).
pub const DEFAULT_SANDBOX_CPU_PERIOD_US: u64 = 100_000;

/// Configuration for the Linux rootless OCI container sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciSandboxConfig {
    /// Path to the rootless OCI runtime binary (e.g., `/usr/bin/crun` or `/usr/bin/runc`).
    pub runtime_binary: PathBuf,
    /// Directory holding the read-only container root filesystem. `None` gives the container an empty one with
    /// only the host's shared libraries in it, read only.
    pub rootfs_dir: Option<PathBuf>,
    /// Cgroup v2 hard memory ceiling in bytes.
    pub memory_limit_bytes: u64,
    /// Cgroup v2 CPU quota in microseconds per `cpu_period_us` (0 = 1 core).
    pub cpu_quota_us: i64,
    /// Cgroup v2 CPU period in microseconds.
    pub cpu_period_us: u64,
    /// Maximum number of processes/threads inside the container.
    pub pids_limit: i64,
    /// Host UID/GID mapped to container rootless user.
    pub host_uid: u32,
    pub host_gid: u32,
    /// Whether to allow loopback-only IPC (external network is ALWAYS denied).
    pub deny_external_network: bool,
}

/// Where distributions install `runc` and `crun`. PATH is not consulted: it can name a writable directory.
#[cfg(target_os = "linux")]
const OCI_RUNTIMES: [&str; 6] = [
    "/usr/bin/runc",
    "/usr/sbin/runc",
    "/usr/bin/crun",
    "/usr/sbin/crun",
    "/usr/local/bin/runc",
    "/usr/local/bin/crun",
];

/// What the dynamic loader needs from the host. Programs, settings and user files are not among it.
const HOST_LIBRARIES: [&str; 5] = [
    "/usr/lib",
    "/usr/lib64",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
];

impl OciSandboxConfig {
    /// The sandbox of this computer, with nothing to set up besides having `runc` or `crun` installed.
    #[cfg(target_os = "linux")]
    pub fn detect() -> Result<Self, RuntimeError> {
        use std::os::unix::fs::MetadataExt;
        let runtime_binary = OCI_RUNTIMES
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .find(|path| path.is_file())
            .ok_or(RuntimeError::IsolationUnavailable(
                "hosted models run in a container on Linux: install the `runc` or `crun` package",
            ))?;
        let own = std::fs::metadata("/proc/self")?;
        Ok(Self {
            runtime_binary,
            rootfs_dir: None,
            memory_limit_bytes: DEFAULT_SANDBOX_MEMORY_LIMIT_BYTES,
            cpu_quota_us: 0,
            cpu_period_us: DEFAULT_SANDBOX_CPU_PERIOD_US,
            pids_limit: DEFAULT_SANDBOX_PIDS_LIMIT,
            host_uid: own.uid(),
            host_gid: own.gid(),
            deny_external_network: true,
        })
    }

    /// Limits for one model on a detected sandbox. An operator's own configuration keeps its limits.
    #[must_use]
    pub fn sized_for(mut self, model_bytes: u64, threads: u32) -> Self {
        if self.rootfs_dir.is_none() {
            // The memory plan sizes the context; this only stops a runaway process.
            self.memory_limit_bytes = model_bytes
                .saturating_mul(3)
                .max(crate::server::SANDBOX_MIN_MEMORY_BYTES);
            let threads = i64::from(threads.max(1));
            self.cpu_quota_us =
                threads * i64::try_from(self.cpu_period_us).unwrap_or(i64::MAX / 4096);
            self.pids_limit = DEFAULT_SANDBOX_PIDS_LIMIT + 2 * threads.min(1024);
        }
        self
    }

    /// Validates sandbox configuration invariants before building a spec.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.runtime_binary.as_os_str().is_empty() {
            return Err(RuntimeError::IsolationUnavailable(
                "OCI runtime binary path is empty",
            ));
        }
        if self
            .rootfs_dir
            .as_ref()
            .is_some_and(|dir| dir.as_os_str().is_empty())
        {
            return Err(RuntimeError::IsolationUnavailable(
                "OCI rootfs directory path is empty",
            ));
        }
        if !self.deny_external_network {
            return Err(RuntimeError::IsolationUnavailable(
                "external network access cannot be enabled under IsolationPolicy::Required",
            ));
        }
        if self.memory_limit_bytes < 64 * 1024 * 1024 {
            return Err(RuntimeError::IsolationUnavailable(
                "OCI memory limit must be at least 64 MiB",
            ));
        }
        if self.pids_limit <= 0 || self.pids_limit > 4096 {
            return Err(RuntimeError::IsolationUnavailable(
                "OCI pids limit must be between 1 and 4096",
            ));
        }
        if self.cpu_period_us == 0 {
            return Err(RuntimeError::IsolationUnavailable(
                "OCI cpu_period_us must be positive",
            ));
        }
        Ok(())
    }
}

/// Bind mounts prepared for a sandboxed `llama-server` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxMounts {
    pub runtime_dir: PathBuf,
    pub model_file: PathBuf,
    pub api_key_file: PathBuf,
    /// The one writable directory: the server puts the socket it listens on there.
    pub socket_dir: PathBuf,
}

/// Container-internal mount paths used inside the OCI spec.
pub const CONTAINER_RUNTIME_DIR: &str = "/opt/hivemind/runtime";
pub const CONTAINER_MODEL_FILE: &str = "/opt/hivemind/model/model.gguf";
pub const CONTAINER_API_KEY_FILE: &str = "/run/hivemind/api.key";
pub const CONTAINER_SOCKET_DIR: &str = "/run/hivemind/socket";

/// The root directory made inside the bundle when none is configured.
pub(crate) const BUNDLE_ROOTFS: &str = "rootfs";

/// System calls a server needs to listen and answer. A process that only uses its stdin and stdout gets none of them.
const SOCKET_SYSCALLS: &[&str] = &[
    "accept",
    "accept4",
    "bind",
    "getsockname",
    "getsockopt",
    "listen",
    "recvfrom",
    "recvmsg",
    "sendmsg",
    "sendto",
    "setsockopt",
    "shutdown",
    "socket",
];

/// Builds a rootless OCI `config.json` specification enforcing:
/// - read-only rootfs
/// - read-only bind mounts for runtime, model, and API key file
/// - `noNewPrivileges` and dropped Linux capabilities
/// - isolated `network`, `pid`, `ipc`, `uts`, `mount`, `user` namespaces
/// - cgroup v2 memory, CPU, and PIDs hard limits
/// - default-deny seccomp policy with a minimal allowlist for `llama-server`, which may open only Unix sockets
pub fn build_oci_spec(
    sandbox: &OciSandboxConfig,
    mounts: &SandboxMounts,
    container_args: &[String],
) -> Result<Value, RuntimeError> {
    build_spec(
        sandbox,
        &mounts.runtime_dir,
        &[
            (CONTAINER_MODEL_FILE, &mounts.model_file),
            (CONTAINER_API_KEY_FILE, &mounts.api_key_file),
        ],
        container_args,
        Some(&mounts.socket_dir),
    )
}

/// The same specification for a process that talks over stdin and stdout only: it cannot even create a socket.
/// `files` pairs a path inside the container with the host file mounted there, read only.
pub fn build_pipe_oci_spec(
    sandbox: &OciSandboxConfig,
    runtime_dir: &Path,
    files: &[(&str, &Path)],
    container_args: &[String],
) -> Result<Value, RuntimeError> {
    build_spec(sandbox, runtime_dir, files, container_args, None)
}

fn build_spec(
    sandbox: &OciSandboxConfig,
    runtime_dir: &Path,
    files: &[(&str, &Path)],
    container_args: &[String],
    socket_dir: Option<&Path>,
) -> Result<Value, RuntimeError> {
    sandbox.validate()?;
    if container_args.is_empty() {
        return Err(RuntimeError::InvalidConfig(
            "OCI container args must not be empty",
        ));
    }

    let cpu_quota = if sandbox.cpu_quota_us <= 0 {
        sandbox.cpu_period_us as i64
    } else {
        sandbox.cpu_quota_us
    };

    let allowed_syscalls: &[&str] = &[
        "accept",
        "accept4",
        "access",
        "arch_prctl",
        "bind",
        "brk",
        "clock_gettime",
        "clock_nanosleep",
        "clone",
        "clone3",
        "close",
        "epoll_create1",
        "epoll_ctl",
        "epoll_pwait",
        "epoll_wait",
        "eventfd2",
        "execve",
        "exit",
        "exit_group",
        "faccessat",
        "fcntl",
        "fstat",
        // runc checks /proc with this and `readlinkat` between loading the filter and starting the program.
        "fstatfs",
        "futex",
        "getdents64",
        "getegid",
        "geteuid",
        "getgid",
        "getpid",
        "getrandom",
        "getrlimit",
        "getsockname",
        "getsockopt",
        "gettid",
        "getuid",
        "ioctl",
        "listen",
        "lseek",
        "madvise",
        "mmap",
        "mprotect",
        "munmap",
        "nanosleep",
        "newfstatat",
        "openat",
        "pipe2",
        "poll",
        "pread64",
        "prlimit64",
        "read",
        // The engine finds the library for this CPU beside its own executable, through /proc/self/exe.
        "readlink",
        "readlinkat",
        "recvfrom",
        "recvmsg",
        "rseq",
        "rt_sigaction",
        "rt_sigprocmask",
        "rt_sigreturn",
        "sched_getaffinity",
        "sched_yield",
        "sendmsg",
        "sendto",
        "set_robust_list",
        "set_tid_address",
        "setsockopt",
        "shutdown",
        "sigaltstack",
        "socket",
        "statx",
        "tgkill",
        "uname",
        "write",
        "writev",
    ];
    let mut all_mounts_socket = None;
    let allowed_syscalls: Vec<&str> = allowed_syscalls
        .iter()
        .copied()
        .filter(|name| *name != "socket")
        .filter(|name| socket_dir.is_some() || !SOCKET_SYSCALLS.contains(name))
        .collect();
    let mut seccomp_rules = vec![json!({ "names": allowed_syscalls, "action": "SCMP_ACT_ALLOW" })];
    if let Some(dir) = socket_dir {
        const AF_UNIX: u32 = 1;
        seccomp_rules.push(json!({
            "names": ["socket"],
            "action": "SCMP_ACT_ALLOW",
            "args": [{ "index": 0, "value": AF_UNIX, "op": "SCMP_CMP_EQ" }]
        }));
        all_mounts_socket = Some(json!({
            "destination": CONTAINER_SOCKET_DIR,
            "type": "bind",
            "source": dir.to_string_lossy(),
            "options": ["bind", "rw", "nosuid", "noexec", "nodev"]
        }));
    }
    let mut all_mounts: Vec<Value> = Vec::new();
    if sandbox.rootfs_dir.is_none() {
        all_mounts.extend(
            HOST_LIBRARIES
                .iter()
                .filter(|path| Path::new(path).exists())
                .map(|path| {
                    json!({
                        "destination": path,
                        "type": "bind",
                        "source": path,
                        "options": ["rbind", "ro", "nosuid", "nodev"]
                    })
                }),
        );
    }
    all_mounts.extend(all_mounts_socket);
    all_mounts.extend([
        json!({
            "destination": "/proc",
            "type": "proc",
            "source": "proc",
            "options": ["nosuid", "noexec", "nodev"]
        }),
        json!({
            "destination": "/tmp",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["nosuid", "noexec", "nodev", "size=64m"]
        }),
        json!({
            "destination": CONTAINER_RUNTIME_DIR,
            "type": "bind",
            "source": runtime_dir.to_string_lossy(),
            "options": ["bind", "ro", "nosuid", "nodev"]
        }),
    ]);
    all_mounts.extend(files.iter().map(|(destination, source)| {
        json!({
            "destination": destination,
            "type": "bind",
            "source": source.to_string_lossy(),
            "options": ["bind", "ro", "nosuid", "noexec", "nodev"]
        })
    }));

    Ok(json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": container_args,
            "env": [
                "PATH=/usr/local/bin:/usr/bin:/bin",
                "HOME=/tmp"
            ],
            "cwd": "/tmp",
            "capabilities": {
                "bounding": [],
                "effective": [],
                "inheritable": [],
                "permitted": [],
                "ambient": []
            },
            "rlimits": [
                { "type": "RLIMIT_NOFILE", "hard": 1024, "soft": 1024 }
            ],
            "noNewPrivileges": true
        },
        "root": {
            // A relative path is inside the bundle.
            "path": sandbox
                .rootfs_dir
                .as_deref()
                .unwrap_or(Path::new(BUNDLE_ROOTFS))
                .to_string_lossy(),
            "readonly": true
        },
        "hostname": "hivemind-llm-sandbox",
        "mounts": all_mounts,
        "linux": {
            "uidMappings": [
                { "containerID": 0, "hostID": sandbox.host_uid, "size": 1 }
            ],
            "gidMappings": [
                { "containerID": 0, "hostID": sandbox.host_gid, "size": 1 }
            ],
            "namespaces": [
                { "type": "pid" },
                { "type": "network" },
                { "type": "ipc" },
                { "type": "uts" },
                { "type": "mount" },
                { "type": "user" }
            ],
            "resources": {
                "memory": {
                    "limit": sandbox.memory_limit_bytes,
                    "swap": sandbox.memory_limit_bytes
                },
                "cpu": {
                    "quota": cpu_quota,
                    "period": sandbox.cpu_period_us
                },
                "pids": {
                    "limit": sandbox.pids_limit
                }
            },
            "seccomp": {
                "defaultAction": "SCMP_ACT_ERRNO",
                "architectures": ["SCMP_ARCH_X86_64", "SCMP_ARCH_AARCH64"],
                "syscalls": seccomp_rules
            }
        }
    }))
}

/// Checks whether a host path is safe to mount (exists and is not a symlink).
pub fn verify_no_symlink(path: &Path) -> Result<(), RuntimeError> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| {
        RuntimeError::IsolationUnavailable("sandbox path does not exist or cannot be inspected")
    })?;
    if meta.file_type().is_symlink() {
        return Err(RuntimeError::IsolationUnavailable(
            "symlinks are refused as OCI sandbox mount sources",
        ));
    }
    Ok(())
}

/// How the model server may be executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationPolicy {
    /// Required for production providers.
    ///
    /// On Windows, runs the server in an AppContainer (see `sandbox_windows`). On Linux, runs it in a rootless
    /// container (see [`OciSandboxConfig::detect`]). Other hosts fail closed.
    Required,
    /// Required production isolation with an explicit rootless OCI sandbox config.
    RequiredOci(Box<OciSandboxConfig>),
    /// Runs the server directly on the host without a sandbox. Development and tests only.
    UnsafeDevelopmentHost,
}

/// Where the server runs once a policy is checked against this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionBackend {
    /// Directly on the host. Development and tests only.
    Host,
    /// A rootless OCI container on Linux.
    Oci(Box<OciSandboxConfig>),
    /// An AppContainer on Windows.
    WindowsAppContainer,
}

impl IsolationPolicy {
    /// Fails unless the policy has an execution backend available on this host.
    pub fn require_backend(&self) -> Result<ExecutionBackend, RuntimeError> {
        match self {
            Self::Required if cfg!(windows) => Ok(ExecutionBackend::WindowsAppContainer),
            #[cfg(target_os = "linux")]
            Self::Required => {
                Self::RequiredOci(Box::new(OciSandboxConfig::detect()?)).require_backend()
            }
            #[cfg(not(target_os = "linux"))]
            Self::Required => Err(RuntimeError::IsolationUnavailable(
                "hosted models can be sandboxed on Windows and Linux only",
            )),
            Self::RequiredOci(config) => {
                config.validate()?;
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = config;
                    Err(RuntimeError::IsolationUnavailable(
                        "rootless OCI sandbox is only supported on Linux; non-Linux hosts cannot satisfy IsolationPolicy::Required",
                    ))
                }
                #[cfg(target_os = "linux")]
                {
                    verify_no_symlink(&config.runtime_binary)?;
                    if let Some(rootfs) = &config.rootfs_dir {
                        verify_no_symlink(rootfs)?;
                        if !rootfs.is_dir() {
                            return Err(RuntimeError::IsolationUnavailable(
                                "OCI rootfs path must be a directory",
                            ));
                        }
                    }
                    Ok(ExecutionBackend::Oci(config.clone()))
                }
            }
            Self::UnsafeDevelopmentHost => Ok(ExecutionBackend::Host),
        }
    }

    /// Short label for logs and output.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Required | Self::RequiredOci(_) => "required",
            Self::UnsafeDevelopmentHost => "unsafe-development-host",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_oci_config(dir: &Path) -> OciSandboxConfig {
        let runtime = dir.join("crun");
        let rootfs = dir.join("rootfs");
        std::fs::write(&runtime, b"stub").expect("write runtime");
        std::fs::create_dir_all(&rootfs).expect("mkdir rootfs");
        OciSandboxConfig {
            runtime_binary: runtime,
            rootfs_dir: Some(rootfs),
            memory_limit_bytes: DEFAULT_SANDBOX_MEMORY_LIMIT_BYTES,
            cpu_quota_us: 200_000,
            cpu_period_us: DEFAULT_SANDBOX_CPU_PERIOD_US,
            pids_limit: DEFAULT_SANDBOX_PIDS_LIMIT,
            host_uid: 1000,
            host_gid: 1000,
            deny_external_network: true,
        }
    }

    #[test]
    fn required_is_the_platform_sandbox_or_nothing() {
        if cfg!(windows) {
            assert!(matches!(
                IsolationPolicy::Required.require_backend(),
                Ok(ExecutionBackend::WindowsAppContainer)
            ));
        } else {
            // Without a container runtime Linux fails closed too.
            match IsolationPolicy::Required.require_backend() {
                Ok(backend) => assert!(matches!(backend, ExecutionBackend::Oci(_))),
                Err(error) => assert!(matches!(error, RuntimeError::IsolationUnavailable(_))),
            }
        }
    }

    #[test]
    fn required_oci_enforces_host_os_boundary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sample_oci_config(dir.path());
        let policy = IsolationPolicy::RequiredOci(Box::new(cfg));
        #[cfg(target_os = "linux")]
        assert!(policy.require_backend().is_ok());
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(
            policy.require_backend(),
            Err(RuntimeError::IsolationUnavailable(_))
        ));
    }

    #[test]
    fn oci_spec_enforces_readonly_root_no_network_cgroups_and_seccomp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sample_oci_config(dir.path());
        let mounts = SandboxMounts {
            runtime_dir: dir.path().join("rt"),
            model_file: dir.path().join("m.gguf"),
            api_key_file: dir.path().join("api.key"),
            socket_dir: dir.path().join("socket"),
        };
        let args = vec![
            format!("{CONTAINER_RUNTIME_DIR}/llama-server"),
            "-m".into(),
            CONTAINER_MODEL_FILE.into(),
            "--api-key-file".into(),
            CONTAINER_API_KEY_FILE.into(),
        ];
        let spec = build_oci_spec(&cfg, &mounts, &args).expect("spec builds");
        assert_eq!(spec["root"]["readonly"], true);
        assert_eq!(spec["process"]["noNewPrivileges"], true);
        assert_eq!(
            spec["linux"]["resources"]["memory"]["limit"],
            DEFAULT_SANDBOX_MEMORY_LIMIT_BYTES
        );
        assert_eq!(
            spec["linux"]["resources"]["pids"]["limit"],
            DEFAULT_SANDBOX_PIDS_LIMIT
        );
        assert_eq!(spec["linux"]["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
        let rules = spec["linux"]["seccomp"]["syscalls"]
            .as_array()
            .expect("rules");
        let socket: Vec<_> = rules
            .iter()
            .filter(|rule| {
                rule["names"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|name| name == "socket"))
            })
            .collect();
        assert_eq!(socket.len(), 1, "one rule decides which sockets there are");
        assert_eq!(socket[0]["args"][0]["value"], 1, "Unix sockets only");
        let namespaces = spec["linux"]["namespaces"].as_array().expect("namespaces");
        assert!(namespaces.iter().any(|ns| ns["type"] == "network"));
        assert!(namespaces.iter().any(|ns| ns["type"] == "user"));
        let mount_list = spec["mounts"].as_array().expect("mounts");
        for dest in [
            CONTAINER_RUNTIME_DIR,
            CONTAINER_MODEL_FILE,
            CONTAINER_API_KEY_FILE,
        ] {
            let entry = mount_list
                .iter()
                .find(|m| m["destination"] == dest)
                .expect("mount present");
            let opts = entry["options"].as_array().expect("options");
            assert!(
                opts.iter().any(|o| o == "ro"),
                "mount {dest} must be read-only"
            );
        }
    }

    #[test]
    fn without_a_root_directory_only_host_libraries_are_shown_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = sample_oci_config(dir.path());
        cfg.rootfs_dir = None;
        let args = ["/opt/hivemind/runtime/layer-engine".to_owned()];
        let spec = build_pipe_oci_spec(&cfg, dir.path(), &[], &args).expect("spec builds");
        assert_eq!(spec["root"]["path"], BUNDLE_ROOTFS);
        for mount in spec["mounts"].as_array().expect("mounts") {
            let destination = mount["destination"].as_str().expect("destination");
            if ["/proc", "/tmp"].contains(&destination) {
                continue;
            }
            assert!(
                destination == CONTAINER_RUNTIME_DIR || HOST_LIBRARIES.contains(&destination),
                "{destination} is shown to the model"
            );
            let options = mount["options"].as_array().expect("options");
            assert!(options.iter().any(|option| option == "ro"), "{destination}");
        }
    }

    #[test]
    fn a_pipe_only_process_gets_its_files_read_only_and_no_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = sample_oci_config(dir.path());
        let part = dir.path().join("part.gguf");
        let args = ["/opt/hivemind/runtime/layer-engine".to_owned()];
        let spec = build_pipe_oci_spec(&cfg, dir.path(), &[("/part.gguf", &part)], &args)
            .expect("spec builds");
        let names = spec["linux"]["seccomp"]["syscalls"][0]["names"]
            .as_array()
            .expect("names");
        assert!(names.iter().any(|name| name == "read"));
        for call in SOCKET_SYSCALLS {
            assert!(!names.iter().any(|name| name == call), "{call} is allowed");
        }
        let mounts = spec["mounts"].as_array().expect("mounts");
        let file = mounts
            .iter()
            .find(|mount| mount["destination"] == "/part.gguf")
            .expect("mounted");
        assert!(file["options"]
            .as_array()
            .expect("options")
            .iter()
            .any(|option| option == "ro"));
        assert!(!mounts
            .iter()
            .any(|mount| mount["destination"] == CONTAINER_API_KEY_FILE));
    }

    #[test]
    fn oci_config_refuses_external_network_or_tiny_memory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut bad_net = sample_oci_config(dir.path());
        bad_net.deny_external_network = false;
        assert!(matches!(
            bad_net.validate(),
            Err(RuntimeError::IsolationUnavailable(_))
        ));
        let mut bad_mem = sample_oci_config(dir.path());
        bad_mem.memory_limit_bytes = 1024;
        assert!(matches!(
            bad_mem.validate(),
            Err(RuntimeError::IsolationUnavailable(_))
        ));
    }

    #[test]
    fn the_development_policy_is_labeled_so_it_cannot_pass_as_isolated() {
        assert!(IsolationPolicy::UnsafeDevelopmentHost
            .require_backend()
            .is_ok());
        assert_eq!(
            IsolationPolicy::UnsafeDevelopmentHost.label(),
            "unsafe-development-host"
        );
    }
}
