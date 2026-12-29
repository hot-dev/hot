//! Container/VM executor backends
//!
//! Provides pluggable backends for executing isolated workloads:
//! - **Docker**: Uses bollard (works on Mac, Linux, Windows)
//! - **Kata**: Uses Kata Containers with QEMU for microVM isolation (Linux with KVM only)

use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Semaphore;

/// Denied image patterns. Any image matching a prefix in this list is rejected.
/// Security-sensitive images that could escalate privileges or access host resources.
const DENIED_IMAGE_PREFIXES: &[&str] = &[
    "docker:", // Docker-in-Docker
    "docker.io/docker",
    "rancher/",
    "gcr.io/k8s-",
    "registry.k8s.io/",
    "quay.io/coreos/etcd",
];

/// Fully-denied image names (exact match).
const DENIED_IMAGES: &[&str] = &["docker", "docker:dind", "docker:latest", "privileged"];

/// Denied image tags that suggest elevated access requirements.
const DENIED_TAGS: &[&str] = &["dind", "privileged"];

/// Minimal capability set needed for writable package-install workloads.
const WRITABLE_ROOTFS_CAPS: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "SETGID",
    "SETUID",
    "SYS_CHROOT",
    "MKNOD",
];

/// Check whether an image is allowed under the denylist policy.
///
/// Everything is allowed by default except:
/// - Images matching denied prefixes (Docker-in-Docker, k8s infra, etc.)
/// - Images with denied tags (dind, privileged)
/// - Empty image names
pub fn is_image_allowed(image: &str) -> bool {
    if image.is_empty()
        || image.starts_with('-')
        || image.contains("://")
        || image
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }

    let image_lower = image.to_ascii_lowercase();
    // Strip optional @digest so `docker:dind@sha256:...` and `docker@sha256:...`
    // are checked against the same repository/tag rules.
    let without_digest = image_lower.split('@').next().unwrap_or(&image_lower);
    let canonical = without_digest
        .strip_prefix("index.docker.io/library/")
        .or_else(|| without_digest.strip_prefix("registry-1.docker.io/library/"))
        .or_else(|| without_digest.strip_prefix("docker.io/library/"))
        .or_else(|| without_digest.strip_prefix("index.docker.io/"))
        .or_else(|| without_digest.strip_prefix("registry-1.docker.io/"))
        .unwrap_or(without_digest);

    for candidate in [image_lower.as_str(), without_digest, canonical] {
        // Check exact deny
        if DENIED_IMAGES.contains(&candidate) {
            return false;
        }

        // Check prefix deny
        for prefix in DENIED_IMAGE_PREFIXES {
            if candidate.starts_with(prefix) {
                return false;
            }
        }
    }

    // Check tag deny (only on the last path segment so a registry port like
    // `registry:5000/app` is not mistaken for a tag).
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    if let Some((_, tag)) = last_segment.rsplit_once(':')
        && DENIED_TAGS.contains(&tag)
    {
        return false;
    }

    true
}

/// Give an image reference without a tag or digest the `latest` tag, as
/// `docker run` does: pulling a bare repository name asks the runtime for
/// every tag in it. Only the last path component can carry a tag, so a
/// registry port (`registry:5000/tool`) is not mistaken for one.
pub(crate) fn with_default_tag(image: &str) -> std::borrow::Cow<'_, str> {
    let name = image.rsplit('/').next().unwrap_or(image);
    if image.is_empty() || image.contains('@') || name.contains(':') {
        std::borrow::Cow::Borrowed(image)
    } else {
        std::borrow::Cow::Owned(format!("{image}:latest"))
    }
}

/// What a container task's result says about a failed image pull.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PullFailure {
    pub message: String,
    /// The worker, its network or its runtime failed, rather than the image
    /// reference or its credential.
    pub infra: bool,
}

/// Turn a runtime's pull error, already stripped of any credential, into a
/// reason the user can act on. The raw text stays in the worker log: it can
/// name worker hosts, mirrors and runtime internals. `registry_auth` is the
/// name of the task's registry-auth secret, if it has one.
///
/// Only Docker Hub's answers are told apart. The calling code names any other
/// registry, which can redirect the pull to an address that code may not
/// reach, so every failure from one reads the same, in `infra` too: the task's
/// result carries it, and telling a refusal from a dropped connection would
/// say what answered at that address.
pub(crate) fn describe_pull_failure(
    detail: &str,
    image: &str,
    registry_auth: Option<&str>,
) -> PullFailure {
    use hot::lang::hot::r#box::registry_auth::{DOCKER_HUB, image_registry};
    if image_registry(image) != DOCKER_HUB {
        return PullFailure {
            message: format!(
                "Could not pull image '{image}'. Check the image name and tag, that its \
                 registry is reachable from this worker, and, for a private image, its \
                 registry-auth"
            ),
            infra: false,
        };
    }

    // Match on the runtime's words, not on the image name inside them.
    let mut text = detail.to_lowercase();
    for name in [with_default_tag(image).into_owned(), image.to_string()] {
        if !name.is_empty() {
            text = text.replace(&name.to_lowercase(), "");
        }
    }
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    let user = |message: String| PullFailure {
        message,
        infra: false,
    };

    if has(&["4 gib", "compressed-size limit", "disk-growth budget"]) {
        return user(image_size_limit_message(max_image_bytes()));
    }
    if has(&["manifest.v1+prettyjws", "schema 1", "schema1"]) {
        return user(format!(
            "Image '{image}' uses the Docker schema 1 image format, which this worker can no \
             longer pull. Rebuild it, or push it again as a Docker v2 or OCI image"
        ));
    }
    if has(&["no matching manifest"]) {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        return user(format!(
            "Image '{image}' has no variant for this worker's platform (linux/{arch})"
        ));
    }
    if has(&["toomanyrequests", "rate limit"]) {
        return PullFailure {
            message: format!(
                "The registry rate-limited this worker's pull of '{image}'. Try again later"
            ),
            infra: true,
        };
    }
    if has(&["invalid reference format"]) {
        return user(format!("Image reference '{image}' is not valid"));
    }
    if has(&[
        "unauthorized",
        "authentication required",
        "incorrect username or password",
        "access denied",
        "insufficient_scope",
        "forbidden",
        ": denied",
        "may require 'docker login'",
    ]) {
        return user(match registry_auth {
            Some(entry) => format!(
                "The registry refused to pull '{image}' with registry-auth secret '{entry}'. \
                 Check that its username and token are current and can read this image"
            ),
            None => format!(
                "The registry refused to pull '{image}': the image does not exist, or it is \
                 private and needs registry-auth"
            ),
        });
    }
    if has(&[": not found", "manifest unknown", "not found:"]) {
        return user(format!(
            "Image '{image}' was not found. Check the image name and tag"
        ));
    }
    PullFailure {
        message: "Failed to pull container image".to_string(),
        infra: true,
    }
}

/// Waits between tries at an image Docker Hub failed to serve.
const HUB_RETRY_WAITS: [std::time::Duration; 2] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(3),
];

/// Whether Docker Hub is likely to serve a failed pull a moment later: it
/// answered with a server error, or the connection to it timed out or dropped.
/// A rate limit is not that, since every further try counts against it.
///
/// Docker Hub only, for the reason [`describe_pull_failure`] gives: with
/// another registry, the time the tries add would tell the calling code what
/// answered at its address.
fn is_brief_hub_failure(detail: &str, image: &str) -> bool {
    use hot::lang::hot::r#box::registry_auth::{DOCKER_HUB, image_registry};
    if image_registry(image) != DOCKER_HUB || !describe_pull_failure(detail, image, None).infra {
        return false;
    }
    // No image name holds a space, so none can be taken for these.
    let text = detail.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    !has(&["toomanyrequests", "too many requests", "rate limit"])
        && has(&[
            "500 internal server error",
            "502 bad gateway",
            "503 service unavailable",
            "504 gateway time",
            "i/o timeout",
            "tls handshake timeout",
            "client.timeout exceeded",
            "connection reset by peer",
            "unexpected eof",
            ": eof",
        ])
}

/// When a task stops trying a pull again: halfway through its time limit,
/// counted like the limit from when the worker claimed the task, so setup and
/// waiting before the pull use it up too. Later tries would leave the box little
/// time, or end the task as timed out and hide that the pull is what failed.
pub(crate) fn hub_retry_deadline(
    claimed_at: tokio::time::Instant,
    time_limit: std::time::Duration,
) -> tokio::time::Instant {
    claimed_at + time_limit / 2
}

/// Run `pull` for `image`, and again after a short wait if Docker Hub briefly
/// failed to serve it. Any other failure, and the last one, is returned as is.
async fn pull_with_hub_retry<F>(
    image: &str,
    retry_until: tokio::time::Instant,
    mut pull: impl FnMut() -> F,
) -> ExecutorResult<()>
where
    F: Future<Output = ExecutorResult<()>>,
{
    for wait in HUB_RETRY_WAITS {
        match pull().await {
            Err(ExecutorError::ImagePull(detail))
                if is_brief_hub_failure(&detail, image)
                    && tokio::time::Instant::now() + wait < retry_until =>
            {
                tracing::warn!(
                    image = %image,
                    wait_ms = wait.as_millis() as u64,
                    error = %detail,
                    "Docker Hub failed to serve a box image; pulling it again"
                );
                tokio::time::sleep(wait).await;
            }
            result => return result,
        }
    }
    pull().await
}

/// Execution output from a container or microVM.
#[derive(Debug)]
pub struct ContainerOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
    pub container_id: String,
    pub timed_out: bool,
    pub oom_killed: bool,
}

/// Describe the exit code in human-readable terms when it indicates a signal kill.
/// Returns `None` for normal exit codes (0-128).
pub fn describe_exit_code(exit_code: i64) -> Option<&'static str> {
    match exit_code {
        137 => Some("killed (likely OOM — out of memory)"),
        139 => Some("crashed (segmentation fault)"),
        134 => Some("aborted (SIGABRT)"),
        135 => Some("crashed (bus error)"),
        _ => None,
    }
}

/// Timing breakdown for container execution.
#[derive(Debug, Default)]
pub struct ContainerTimings {
    pub slot_wait_ms: i64,
    pub image_pull_ms: i64,
    pub runtime_start_ms: i64,
    pub execution_ms: i64,
    pub logs_collect_ms: i64,
    /// Monotonic bounds of the execution-slot wait (the executor-internal
    /// concurrency semaphore). `started_at` is stamped BEFORE the first
    /// await of the phase and `ended_at` when the phase resolves — on
    /// success AND on its own error paths (slot timeout, closed
    /// semaphore) — so callers computing the billable window can subtract
    /// the platform-owned wait even when it failed partway. A stamped
    /// start with `ended_at == None` means the caller's outer deadline
    /// cancelled the executor future mid-phase; billing treats such an
    /// open phase as running until the billing snapshot (in the user's
    /// favor). See `billed_ms_excluding_platform_phases` in lib.rs.
    pub slot_wait_started_at: Option<std::time::Instant>,
    pub slot_wait_ended_at: Option<std::time::Instant>,
    /// Monotonic bounds of the image pull, with the same stamping contract
    /// as the slot-wait pair above (start before the first await; end on
    /// success and on pull failure; open-ended when cancelled mid-pull).
    /// On Kata the pull phase also covers the devmapper disk-admission
    /// wait, matching what `image_pull_ms` has always measured.
    pub image_pull_started_at: Option<std::time::Instant>,
    pub image_pull_ended_at: Option<std::time::Instant>,
    pub workload_started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Monotonic instant when the workload finished — the wait on the
    /// task/VM resolved (normally or with an error) or the executor-internal
    /// timeout fired — captured BEFORE any executor-internal teardown (log
    /// finalize, kill/remove, VM/snapshot/netns cleanup). Callers billing an
    /// execution window must prefer this over a post-return snapshot, which
    /// would charge that teardown as user compute. Currently stamped by the
    /// Kata executor only (Docker container tasks are polled from the
    /// caller, which snapshots before its own teardown); `None` when the
    /// workload never started or the path doesn't stamp it — callers fall
    /// back to their own snapshot.
    pub workload_ended_at: Option<std::time::Instant>,
}

/// Backend selection for container execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    Docker,
    #[cfg(all(target_os = "linux", feature = "kata"))]
    Kata,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Docker => write!(f, "docker"),
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata => write!(f, "kata"),
        }
    }
}

impl std::str::FromStr for Backend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "docker" | "" => Ok(Self::Docker),
            #[cfg(all(target_os = "linux", feature = "kata"))]
            "kata" | "firecracker" | "fc" => Ok(Self::Kata),
            #[cfg(not(all(target_os = "linux", feature = "kata")))]
            "kata" | "firecracker" | "fc" => {
                Err("Kata backend requires Linux with KVM and the 'kata' feature flag".to_string())
            }
            _ => Err(format!(
                "Unknown container backend: '{}'. Available: docker, kata",
                s
            )),
        }
    }
}

/// The largest compressed image (manifest config plus layers) a box may use.
pub(crate) fn max_image_bytes() -> u64 {
    hot::lang::runtime::limits::operational_limit("HOT_BOX_MAX_IMAGE_BYTES", 4 * 1024 * 1024 * 1024)
        as u64
}

/// What a task is told when its image is over `max_bytes`, in the unit the
/// limit was set in.
pub(crate) fn image_size_limit_message(max_bytes: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];
    let size = UNITS
        .iter()
        .find(|(unit, _)| max_bytes >= *unit && max_bytes.is_multiple_of(*unit))
        .map_or_else(
            || format!("{max_bytes}-byte"),
            |(unit, name)| format!("{} {name}", max_bytes / unit),
        );
    format!("Image exceeds the worker's {size} compressed image size limit")
}

#[derive(Debug)]
pub enum ExecutorError {
    ImageNotAllowed(String),
    Connection(String),
    ImagePull(String),
    /// The image itself can't run as a box (no command, an invalid config,
    /// a USER it doesn't define, no variant for this platform, too large):
    /// the task's owner can fix it, so it is not an infrastructure failure.
    /// The message is meant for them. Only the Kata backend reads an image's
    /// config itself; Docker reports these as its own create errors.
    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    ImageConfig(String),
    Create(String),
    Start(String),
    SlotTimeout(u64),
    ContainerNotFound(String),
    Other(String),
}

impl std::fmt::Display for ExecutorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ImageNotAllowed(img) => write!(
                f,
                "Image '{}' is not allowed by the container image policy",
                img
            ),
            Self::Connection(e) => write!(f, "Failed to connect to backend: {}", e),
            Self::ImagePull(e) => write!(f, "Failed to pull image: {}", e),
            Self::ImageConfig(e) => write!(f, "{}", e),
            Self::Create(e) => write!(f, "Failed to create container/VM: {}", e),
            Self::Start(e) => write!(f, "Failed to start container/VM: {}", e),
            Self::SlotTimeout(secs) => {
                write!(f, "Timed out waiting for execution slot ({}s)", secs)
            }
            Self::ContainerNotFound(id) => {
                write!(f, "Container not found (removed or never created): {}", id)
            }
            Self::Other(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for ExecutorError {}

pub type ExecutorResult<T> = Result<T, ExecutorError>;

#[cfg(any(test, all(target_os = "linux", feature = "kata")))]
#[derive(Debug, Default)]
struct ImageDefaults {
    env: Vec<String>,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    working_dir: String,
    user: String,
}
#[cfg(any(test, all(target_os = "linux", feature = "kata")))]
impl ImageDefaults {
    fn from_config(config: &serde_json::Value) -> ExecutorResult<Self> {
        let strings = |field: &str| -> ExecutorResult<Vec<String>> {
            match &config[field] {
                serde_json::Value::Null => Ok(Vec::new()),
                serde_json::Value::Array(items) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .filter(|s| !s.contains('\0'))
                            .map(str::to_owned)
                            .ok_or_else(|| {
                                ExecutorError::ImageConfig(format!(
                                    "Image config has an invalid {field}"
                                ))
                            })
                    })
                    .collect(),
                _ => Err(ExecutorError::ImageConfig(format!(
                    "Image config has an invalid {field}"
                ))),
            }
        };
        let working_dir = config["WorkingDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_string();
        if !working_dir.starts_with('/') || working_dir.contains('\0') {
            return Err(ExecutorError::ImageConfig(
                "Image WorkingDir must be an absolute path".to_string(),
            ));
        }
        Ok(Self {
            env: strings("Env")?,
            entrypoint: strings("Entrypoint")?,
            cmd: strings("Cmd")?,
            working_dir,
            user: config["User"].as_str().unwrap_or("").to_string(),
        })
    }

    fn args(
        &self,
        cmd: Option<&[String]>,
        entrypoint: Option<&[String]>,
    ) -> ExecutorResult<Vec<String>> {
        let entry = entrypoint.unwrap_or(&self.entrypoint);
        let mut args = if entry == [String::new()] {
            Vec::new()
        } else {
            entry.to_vec()
        };
        let cmd = cmd.filter(|cmd| !cmd.is_empty()).unwrap_or_else(|| {
            if entrypoint.is_some_and(|entry| !entry.is_empty()) {
                &[]
            } else {
                &self.cmd
            }
        });
        args.extend_from_slice(cmd);
        if args.is_empty() || args[0].is_empty() || args.iter().any(|arg| arg.contains('\0')) {
            return Err(ExecutorError::ImageConfig(
                "No valid container command: provide cmd or an image ENTRYPOINT/CMD".to_string(),
            ));
        }
        Ok(args)
    }
}

#[cfg(any(test, all(target_os = "linux", feature = "kata")))]
fn image_user_ids(user: &str, passwd: &str, groups: &str) -> ExecutorResult<(u32, u32, Vec<u32>)> {
    let invalid = || {
        ExecutorError::ImageConfig(format!(
            "Image USER '{user}' does not name a valid user/group in the image"
        ))
    };
    let (user_name, group_name) = user
        .split_once(':')
        .map_or((user, None), |(user, group)| (user, Some(group)));
    let account = passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() < 4 {
                return None;
            }
            Some((
                fields[0],
                fields[2].parse::<u32>().ok()?,
                fields[3].parse::<u32>().ok()?,
            ))
        })
        .find(|(name, uid, _)| *name == user_name || user_name.parse::<u32>().ok() == Some(*uid));
    let uid = user_name
        .parse::<u32>()
        .ok()
        .or_else(|| account.map(|(_, uid, _)| uid))
        .or_else(|| (user_name == "root").then_some(0))
        .ok_or_else(invalid)?;
    let group_rows: Vec<_> = groups
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() < 4 {
                return None;
            }
            Some((fields[0], fields[2].parse::<u32>().ok()?, fields[3]))
        })
        .collect();
    let gid = match group_name {
        Some(group) => group
            .parse::<u32>()
            .ok()
            .or_else(|| {
                group_rows
                    .iter()
                    .find(|(name, _, _)| *name == group)
                    .map(|(_, gid, _)| *gid)
            })
            .ok_or_else(invalid)?,
        None => account.map_or(0, |(_, _, gid)| gid),
    };
    let additional = if group_name.is_none() {
        account
            .map(|(name, _, _)| {
                group_rows
                    .iter()
                    .filter(|(_, _, members)| members.split(',').any(|member| member == name))
                    .map(|(_, gid, _)| *gid)
                    .filter(|group| *group != gid)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok((uid, gid, additional))
}

#[cfg(any(test, all(target_os = "linux", feature = "kata")))]
fn check_image_manifest_size(manifest: &serde_json::Value) -> ExecutorResult<()> {
    let max_bytes = max_image_bytes();
    let mut bytes = manifest["config"]["size"].as_u64().unwrap_or(0);
    if let Some(layers) = manifest["layers"].as_array() {
        for layer in layers {
            bytes = bytes
                .checked_add(layer["size"].as_u64().ok_or_else(|| {
                    ExecutorError::ImageConfig(
                        "Image manifest has a layer with no valid size".to_string(),
                    )
                })?)
                .ok_or_else(|| ExecutorError::ImageConfig(image_size_limit_message(max_bytes)))?;
        }
    }
    if bytes > max_bytes {
        return Err(ExecutorError::ImageConfig(image_size_limit_message(
            max_bytes,
        )));
    }
    Ok(())
}

/// Extra bind mounts and env vars to inject into the container.
#[derive(Debug, Default, Clone)]
pub struct ContainerExtras {
    /// Bind mount specifications: `["host:container:ro", ...]`
    pub binds: Vec<String>,
    /// Additional environment variables: `["KEY=value", ...]`
    pub extra_env: Vec<String>,
    /// When true, the root filesystem is writable (needed for `apk add` etc.)
    pub writable_rootfs: bool,
    /// Override the image ENTRYPOINT (e.g. `["sh"]` for images with non-shell entrypoints).
    pub entrypoint: Option<Vec<String>>,
    /// Host path to the data volume mount point (bind-mounted at `/data` inside the container).
    pub data_volume_path: Option<String>,
    /// The task's file server, when it is a TCP port on this host: Docker
    /// Desktop and OrbStack carry no Unix sockets through bind mounts. See
    /// `docker_box_network` for how a box reaches it.
    pub host_file_server: Option<HostFileServer>,
    /// Credential for pulling a private image, opened from the task's sealed
    /// `registry-auth`. Used for the pull only; its `Debug` hides the secret.
    pub registry_auth: Option<Arc<hot::lang::hot::r#box::registry_auth::RegistryCredential>>,
}

/// A task's file server listening on a TCP port of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFileServer {
    pub port: u16,
    /// The hotbox binary mounted into the box, which its relay runs too.
    /// Without one nothing in the box uses the file server.
    pub hotbox: Option<String>,
}

/// How a Docker box gets its network, and the file server when it is a TCP
/// port of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DockerBoxNetwork {
    /// No network at all.
    None,
    /// Docker's bridge, with HOTBOX_URL when there is a file server, which a
    /// bridged container reaches at host.docker.internal.
    Bridge { hotbox_url: Option<String> },
    /// A network of its own that reaches nothing outside Docker, and a relay
    /// container on it, at `DOCKER_RELAY_ALIAS`, that forwards only to the
    /// file server's port. A box without a network keeps it: bridging it to
    /// reach the file server would give it the internet too.
    Relay { port: u16, hotbox: String },
}

/// The relay's name on a box's own network, and its port there.
pub(crate) const DOCKER_RELAY_ALIAS: &str = "hotbox";
pub(crate) const DOCKER_RELAY_PORT: u16 = 7400;

pub(crate) fn docker_box_network(
    wants_network: bool,
    file_server: Option<&HostFileServer>,
) -> DockerBoxNetwork {
    match file_server {
        None if wants_network => DockerBoxNetwork::Bridge { hotbox_url: None },
        None => DockerBoxNetwork::None,
        Some(server) if wants_network => DockerBoxNetwork::Bridge {
            hotbox_url: Some(format!(
                "HOTBOX_URL=http://host.docker.internal:{}",
                server.port
            )),
        },
        Some(HostFileServer { hotbox: None, .. }) => DockerBoxNetwork::None,
        Some(HostFileServer {
            port,
            hotbox: Some(hotbox),
        }) => DockerBoxNetwork::Relay {
            port: *port,
            hotbox: hotbox.clone(),
        },
    }
}

/// VMM selection within the Kata backend.
#[cfg(all(target_os = "linux", feature = "kata"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KataVmm {
    /// QEMU — works in nested KVM (EC2). Uses kernel AF_VSOCK.
    #[default]
    Qemu,
    /// Firecracker via runtime-rs/Dragonball — requires bare metal (no nested KVM).
    /// Uses hybrid vsock (Unix domain sockets on host side).
    Firecracker,
}

#[cfg(all(target_os = "linux", feature = "kata"))]
impl std::fmt::Display for KataVmm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Qemu => write!(f, "qemu"),
            Self::Firecracker => write!(f, "firecracker"),
        }
    }
}

/// Vsock setup information passed to the pre-start hook, varies by VMM.
#[cfg(all(target_os = "linux", feature = "kata"))]
pub enum VsockSetup {
    /// QEMU: kernel AF_VSOCK — host binds VMADDR_CID_ANY:port.
    AfVsock,
    /// Firecracker: hybrid vsock UDS — host binds to `<path>_<port>`.
    HybridUds { path: std::path::PathBuf },
}

/// Async callback invoked after the VM/container task is created but before
/// it is started. Receives vsock setup info so the caller can start the
/// appropriate listener (AF_VSOCK for QEMU, UDS for Firecracker).
#[cfg(all(target_os = "linux", feature = "kata"))]
pub type PreStartHook = Box<
    dyn FnOnce(
            VsockSetup,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send,
>;

#[cfg(not(all(target_os = "linux", feature = "kata")))]
pub type PreStartHook = Box<
    dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send,
>;

/// Unified executor dispatching to Docker or Kata.
pub enum BoxExecutor {
    Docker(docker::DockerExecutor),
    #[cfg(all(target_os = "linux", feature = "kata"))]
    Kata(kata::KataExecutor),
}

/// How long a Docker daemon has to answer when the worker connects to it.
const DOCKER_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(all(target_os = "linux", feature = "kata"))]
const DEFAULT_CONTAINERD_SOCKET: &str = "/run/kata-containerd/containerd.sock";

impl BoxExecutor {
    /// Connect to the backend, which must answer: Docker's daemon its version,
    /// Kata's containerd its devmapper snapshots. A backend that does not
    /// answer yet is an error, so the worker leaves box tasks queued and tries
    /// again later, rather than taking them on a client that cannot run them.
    pub async fn new(
        backend: Backend,
        max_concurrent: usize,
        slot_timeout_secs: u64,
        #[allow(unused_variables)] containerd_socket: Option<&str>,
        #[allow(unused_variables)] vmm: Option<&str>,
    ) -> ExecutorResult<Self> {
        match backend {
            Backend::Docker => {
                let executor =
                    docker::DockerExecutor::connect(max_concurrent, slot_timeout_secs).await?;
                Ok(Self::Docker(executor))
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Backend::Kata => {
                let socket = containerd_socket.unwrap_or(DEFAULT_CONTAINERD_SOCKET);
                let kata_vmm = match vmm.unwrap_or("qemu") {
                    "firecracker" | "fc" => KataVmm::Firecracker,
                    _ => KataVmm::Qemu,
                };
                let executor =
                    kata::KataExecutor::new(socket, max_concurrent, slot_timeout_secs, kata_vmm)
                        .await?;
                Ok(Self::Kata(executor))
            }
        }
    }

    /// A Docker executor that has not asked its daemon anything, for tests
    /// that need a connected one and run no box. bollard still refuses a socket
    /// path that does not exist.
    #[cfg(test)]
    pub fn docker_unanswered() -> ExecutorResult<Self> {
        Ok(Self::Docker(docker::DockerExecutor::new(1, 5)?))
    }

    /// Boxes on the Docker daemon behind `socket`.
    #[cfg(all(test, unix))]
    pub(crate) fn docker_at(socket: &std::path::Path) -> Self {
        let client = bollard::Docker::connect_with_socket(
            socket.to_str().unwrap(),
            120,
            bollard::API_DEFAULT_VERSION,
        );
        Self::Docker(docker::DockerExecutor::with_client(client.unwrap()))
    }

    /// Boxes on the containerd behind `socket`.
    #[cfg(all(test, target_os = "linux", feature = "kata"))]
    pub(crate) async fn kata_at(socket: &std::path::Path) -> Self {
        Self::Kata(kata::KataExecutor::connected_to(socket.to_str().unwrap()).await)
    }

    /// `timings` is caller-owned (rather than constructed here) so that
    /// phase stamps made before a cancellation point survive when the
    /// caller's outer deadline drops this future mid-flight — the partial
    /// slot-wait/pull bounds are what let billing exclude those
    /// platform-owned phases even on the cancellation path.
    /// `retry_pull_until` comes from [`hub_retry_deadline`].
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_with_extras(
        &self,
        image: &str,
        cmd: Option<Vec<String>>,
        env: Option<Vec<String>>,
        timeout_secs: u64,
        retry_pull_until: tokio::time::Instant,
        timings: &mut ContainerTimings,
        trace_id: Option<&str>,
        limits: Option<&crate::box_limits::BoxLimits>,
        extras: Option<&ContainerExtras>,
        #[allow(unused_variables)] pre_start_hook: Option<PreStartHook>,
    ) -> ExecutorResult<ContainerOutput> {
        match self {
            Self::Docker(e) => {
                e.execute_with_limits(
                    image,
                    cmd,
                    env,
                    timeout_secs,
                    retry_pull_until,
                    timings,
                    trace_id,
                    limits,
                    extras,
                )
                .await
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(e) => {
                e.execute(
                    image,
                    cmd,
                    env,
                    timeout_secs,
                    retry_pull_until,
                    timings,
                    trace_id,
                    limits,
                    extras,
                    pre_start_hook,
                )
                .await
            }
        }
    }

    /// Pull image, create container, start it, and return the container_id.
    /// The container continues running after this returns.
    /// Only supported for Docker backend.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_and_start(
        &self,
        image: &str,
        cmd: Option<Vec<String>>,
        env: Option<Vec<String>>,
        trace_id: Option<&str>,
        limits: Option<&crate::box_limits::BoxLimits>,
        extras: Option<&ContainerExtras>,
        retry_pull_until: tokio::time::Instant,
        timings: &mut ContainerTimings,
    ) -> ExecutorResult<String> {
        match self {
            Self::Docker(e) => {
                e.create_and_start(
                    image,
                    cmd,
                    env,
                    trace_id,
                    limits,
                    extras,
                    retry_pull_until,
                    timings,
                )
                .await
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => Err(ExecutorError::Other(
                "Phased execution not supported for Kata".into(),
            )),
        }
    }

    /// Check if a container is still running. Returns `Some(exit_code)` if stopped, `None` if running.
    pub async fn inspect_status(&self, container_id: &str) -> ExecutorResult<Option<i64>> {
        match self {
            Self::Docker(e) => e.inspect_status(container_id).await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => Err(ExecutorError::Other(
                "inspect_status not supported for Kata".into(),
            )),
        }
    }

    /// Resolves when the runtime reports the container stopped, or can no
    /// longer wait for it; the caller confirms with `inspect_status`. Never
    /// resolves for Kata, which runs its workload in `execute_with_extras`.
    pub async fn wait_not_running(&self, container_id: &str) {
        match self {
            Self::Docker(e) => e.wait_not_running(container_id).await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => std::future::pending::<()>().await,
        }
    }

    /// Collect logs from a container (running or stopped).
    pub async fn collect_logs(&self, container_id: &str) -> ExecutorResult<(String, String)> {
        match self {
            Self::Docker(e) => e.collect_logs(container_id).await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => Err(ExecutorError::Other(
                "collect_logs not supported for Kata".into(),
            )),
        }
    }

    /// Kill and remove a container.
    pub async fn kill_and_remove(&self, container_id: &str) {
        match self {
            Self::Docker(e) => e.kill_and_remove(container_id).await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => {}
        }
    }

    /// Remove a stopped container.
    pub async fn remove_container(&self, container_id: &str) {
        match self {
            Self::Docker(e) => {
                e.remove_container(container_id).await;
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => {}
        }
    }

    pub fn backend(&self) -> Backend {
        match self {
            Self::Docker(_) => Backend::Docker,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => Backend::Kata,
        }
    }

    #[cfg(all(target_os = "linux", feature = "kata"))]
    pub fn kata_vmm(&self) -> Option<KataVmm> {
        match self {
            Self::Kata(e) => Some(e.vmm()),
            _ => None,
        }
    }

    /// Backend-specific listing of containers that are still registered with
    /// the executor's runtime (Docker daemon / kata-containerd) and were
    /// created by a `hot-task-worker`.
    ///
    /// For Docker, this enumerates containers labeled
    /// `hot.dev/managed-by=hot-task-worker`; the `hot.dev/task-id` label is
    /// returned when present.  For Kata, this enumerates every container in
    /// the `hot-box` namespace (kata-containerd is a host service shared
    /// across worker generations, so any container found here belongs to a
    /// previous worker) — see `KataExecutor::list_orphan_containers` for the
    /// exact semantics.
    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    pub async fn list_orphan_containers(&self) -> ExecutorResult<Vec<(String, Option<String>)>> {
        match self {
            Self::Docker(_) => {
                // The Docker adoption path uses bollard's typed
                // `list_containers` directly inside `adopt_orphaned_containers`
                // (it needs more than just id+label — it also wants state).
                // For symmetry the helper still exists, but returns empty for
                // Docker so Docker continues to use the existing typed path.
                Ok(Vec::new())
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(e) => e.list_orphan_containers().await,
        }
    }

    /// Best-effort cleanup of any Kata VM state left behind when the
    /// caller's outer timeout cancels `execute_with_extras` mid-flight
    /// (dropping the future skips its internal cleanup). No-op for Docker,
    /// whose phased create/poll path owns the container lifecycle directly.
    pub async fn cleanup_after_timeout(
        &self,
        #[allow(unused_variables)] trace_id: &str,
        #[allow(unused_variables)] needs_network: bool,
    ) {
        match self {
            Self::Docker(_) => {}
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(e) => e.cleanup_after_timeout(trace_id, needs_network).await,
        }
    }

    /// Best-effort cleanup for Docker setup futures cancelled before they
    /// returned a container ID. The task label survives create/start races and
    /// lets the caller remove any container that appeared at the deadline.
    pub async fn cleanup_task_containers(&self, task_id: &str) {
        match self {
            Self::Docker(e) => e.cleanup_task_containers(task_id).await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => {}
        }
    }

    /// Remove the file-server relays and box networks a worker that stopped
    /// mid-box left on Docker. No-op for Kata, whose boxes need no relay.
    pub async fn sweep_box_relays(&self) {
        match self {
            Self::Docker(e) => e.sweep_relays().await,
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(_) => {}
        }
    }

    /// Remove the box snapshots and network state left without a container
    /// record by a previous worker (see `KataExecutor::remove_unrecorded`).
    /// Call at startup after the orphan containers are cleaned and before
    /// admitting tasks. No-op for Docker.
    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    pub async fn remove_unrecorded(&self) {
        match self {
            Self::Docker(_) => {}
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(e) => e.remove_unrecorded().await,
        }
    }

    /// Force-cleanup an orphan container previously returned by
    /// `list_orphan_containers`, of the task `task_id` if that is known.
    /// Best-effort; never returns an error.
    #[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
    pub async fn cleanup_orphan(
        &self,
        container_id: &str,
        #[allow(unused_variables)] task_id: Option<&str>,
    ) {
        match self {
            Self::Docker(e) => {
                e.kill_and_remove(container_id).await;
            }
            #[cfg(all(target_os = "linux", feature = "kata"))]
            Self::Kata(e) => {
                e.cleanup_orphan(container_id, task_id).await;
            }
        }
    }
}

mod docker {
    use super::*;
    use crate::log_accumulator::LogAccumulator;
    use bollard::Docker;
    use bollard::auth::DockerCredentials;
    use bollard::models::{
        ContainerCreateBody, EndpointSettings, HostConfig, NetworkConnectRequest,
        NetworkCreateRequest,
    };
    use bollard::query_parameters::{
        CreateImageOptionsBuilder, ListContainersOptionsBuilder, ListNetworksOptionsBuilder,
        PruneNetworksOptionsBuilder, RemoveContainerOptionsBuilder, WaitContainerOptionsBuilder,
    };
    use futures::stream::StreamExt;
    use std::collections::HashMap;

    pub struct DockerExecutor {
        pub(crate) docker: Docker,
        semaphore: Arc<Semaphore>,
        slot_timeout_secs: u64,
    }

    /// A box's relay to the file server: its container, and the box's own
    /// network, which the box container's labels name.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Relay {
        pub(crate) container: String,
        pub(crate) network: String,
    }

    /// `hot.dev/managed-by` on relay containers and box networks. Not the
    /// boxes' value, so a restarted worker never adopts a relay as a box.
    pub(crate) const RELAY_MANAGED_BY: &str = "hot-task-worker-relay";
    const RELAY_CONTAINER_LABEL: &str = "hot.dev/relay-container";
    const RELAY_NETWORK_LABEL: &str = "hot.dev/relay-network";

    fn relay_failed(error: bollard::errors::Error) -> ExecutorError {
        ExecutorError::Create(format!(
            "the box's file-server relay did not start: {error}"
        ))
    }

    impl DockerExecutor {
        pub fn new(max_concurrent: usize, slot_timeout_secs: u64) -> ExecutorResult<Self> {
            let docker = Docker::connect_with_local_defaults()
                .map_err(|e| ExecutorError::Connection(e.to_string()))?;

            Ok(Self {
                docker,
                semaphore: Arc::new(Semaphore::new(max_concurrent)),
                slot_timeout_secs,
            })
        }

        /// Connect to the local Docker daemon once it answers. Its socket can
        /// be there while the daemon does not answer: while Docker Desktop
        /// starts, or after the daemon stopped. The client speaks the daemon's
        /// API version when it is older than bollard's default, so older Docker
        /// Engines keep working: bollard puts its version in every request
        /// path, and a daemon rejects versions newer than it supports.
        pub async fn connect(
            max_concurrent: usize,
            slot_timeout_secs: u64,
        ) -> ExecutorResult<Self> {
            Self::new(max_concurrent, slot_timeout_secs)?
                .answered(DOCKER_ANSWER_TIMEOUT)
                .await
        }

        /// This executor once its daemon has answered `/version`, with the
        /// client set to the version negotiated.
        pub(super) async fn answered(
            mut self,
            timeout: std::time::Duration,
        ) -> ExecutorResult<Self> {
            self.docker = match tokio::time::timeout(
                timeout,
                self.docker.clone().negotiate_version(),
            )
            .await
            {
                Ok(Ok(docker)) => docker,
                Ok(Err(e)) => {
                    return Err(ExecutorError::Connection(format!(
                        "the Docker daemon did not answer: {e}"
                    )));
                }
                Err(_) => {
                    return Err(ExecutorError::Connection(format!(
                        "the Docker daemon did not answer within {timeout:?}"
                    )));
                }
            };
            Ok(self)
        }

        #[cfg(all(test, unix))]
        pub(super) fn with_client(docker: Docker) -> Self {
            Self {
                docker,
                semaphore: Arc::new(Semaphore::new(1)),
                slot_timeout_secs: 5,
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn execute_with_limits(
            &self,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            timeout_secs: u64,
            retry_pull_until: tokio::time::Instant,
            timings: &mut ContainerTimings,
            trace_id: Option<&str>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
        ) -> ExecutorResult<ContainerOutput> {
            if !is_image_allowed(image) {
                return Err(ExecutorError::ImageNotAllowed(image.to_string()));
            }
            let image = &*with_default_tag(image);

            let slot_start = Instant::now();
            timings.slot_wait_started_at = Some(slot_start);
            let slot_result = tokio::time::timeout(
                std::time::Duration::from_secs(self.slot_timeout_secs),
                self.semaphore.acquire(),
            )
            .await;
            // Stamp the phase end on every resolution — success, closed
            // semaphore, and slot timeout alike — so the elapsed wait is
            // measured at the source and billing can exclude it even when
            // the task fails right here.
            timings.slot_wait_ms = slot_start.elapsed().as_millis() as i64;
            timings.slot_wait_ended_at = Some(Instant::now());
            let permit = match slot_result {
                Ok(Ok(permit)) => {
                    tracing::debug!(
                        trace_id = trace_id,
                        image = %image,
                        slot_wait_ms = timings.slot_wait_ms,
                        "box.slot.acquired"
                    );
                    permit
                }
                Ok(Err(_)) => {
                    return Err(ExecutorError::Other(
                        "Container semaphore closed unexpectedly".into(),
                    ));
                }
                Err(_) => {
                    return Err(ExecutorError::SlotTimeout(self.slot_timeout_secs));
                }
            };

            let result = self
                .execute_inner(
                    image,
                    cmd,
                    env,
                    timeout_secs,
                    retry_pull_until,
                    timings,
                    trace_id,
                    limits,
                    extras,
                )
                .await;

            drop(permit);
            result
        }

        /// Pull image, create and start a container. Returns the container ID.
        #[allow(clippy::too_many_arguments)]
        pub async fn create_and_start(
            &self,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            trace_id: Option<&str>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
            retry_pull_until: tokio::time::Instant,
            timings: &mut ContainerTimings,
        ) -> ExecutorResult<String> {
            if !is_image_allowed(image) {
                return Err(ExecutorError::ImageNotAllowed(image.to_string()));
            }
            let image = &*with_default_tag(image);

            // No slot-wait phase here: phased Docker execution has no
            // executor-internal semaphore — the container-task path's only
            // concurrency gate is the worker's resource budget, acquired in
            // lib.rs before claim (and before the billing anchor), so the
            // slot-wait timing fields stay unset by design.
            let pull_start = Instant::now();
            timings.image_pull_started_at = Some(pull_start);
            let pull_result =
                pull_with_hub_retry(image, retry_pull_until, || self.pull_image(image, extras))
                    .await;
            // Stamp the phase end on success and mid-pull failure alike:
            // the time already spent pulling is platform-owned either way
            // and must be measurable for the billing deduction.
            timings.image_pull_ms = pull_start.elapsed().as_millis() as i64;
            timings.image_pull_ended_at = Some(Instant::now());
            pull_result?;
            let runtime_start = Instant::now();

            let memory_bytes =
                limits.map_or(512 * 1024 * 1024, |l| (l.memory_mb * 1024 * 1024) as i64);
            let cpu_quota = limits.map_or(50000, |l| l.cpu_quota as i64);
            let tmp_size = limits.map_or(500, |l| l.tmp_size_mb);
            let wants_network = limits.is_some_and(|l| l.network);
            let (network_mode, hotbox_url, relay) = self
                .prepare_box_network(image, wants_network, extras, trace_id)
                .await?;

            let merged_env = {
                let mut all_env = env.unwrap_or_default();
                if let Some(ext) = extras {
                    all_env.extend(ext.extra_env.iter().cloned());
                }
                all_env.extend(hotbox_url.iter().cloned());
                if all_env.is_empty() {
                    None
                } else {
                    Some(all_env)
                }
            };

            let binds = extras
                .filter(|ext| !ext.binds.is_empty())
                .map(|ext| ext.binds.clone());

            let mut labels = HashMap::new();
            labels.insert(
                "hot.dev/managed-by".to_string(),
                "hot-task-worker".to_string(),
            );
            if let Some(tid) = trace_id {
                labels.insert("hot.dev/task-id".to_string(), tid.to_string());
            }
            if let Some(relay) = &relay {
                labels.insert(RELAY_CONTAINER_LABEL.to_string(), relay.container.clone());
                labels.insert(RELAY_NETWORK_LABEL.to_string(), relay.network.clone());
            }

            let writable = extras.is_some_and(|e| e.writable_rootfs);
            let entrypoint = extras.and_then(|e| e.entrypoint.clone());
            let config = ContainerCreateBody {
                image: Some(image.to_string()),
                cmd,
                entrypoint,
                env: merged_env,
                labels: Some(labels),
                host_config: Some(HostConfig {
                    network_mode: Some(network_mode.clone()),
                    memory: Some(memory_bytes),
                    memory_swap: Some(memory_bytes),
                    cpu_quota: Some(cpu_quota),
                    pids_limit: Some(100i64),
                    readonly_rootfs: Some(!writable),
                    security_opt: Some(vec!["no-new-privileges".to_string()]),
                    cap_drop: Some(vec!["ALL".to_string()]),
                    cap_add: if writable {
                        Some(
                            WRITABLE_ROOTFS_CAPS
                                .iter()
                                .map(|cap| (*cap).to_string())
                                .collect(),
                        )
                    } else {
                        None
                    },
                    binds,
                    tmpfs: Some({
                        let mut map = HashMap::new();
                        map.insert("/tmp".to_string(), format!("size={}m", tmp_size));
                        map
                    }),
                    ..Default::default()
                }),
                user: if writable {
                    None
                } else {
                    Some("nobody".to_string())
                },
                ..Default::default()
            };

            let container = match self.docker.create_container(None, config).await {
                Ok(container) => container,
                Err(e) => {
                    if let Some(relay) = &relay {
                        self.teardown_relay(relay).await;
                    }
                    return Err(ExecutorError::Create(e.to_string()));
                }
            };

            let container_id = container.id.clone();

            if let Err(e) = self.docker.start_container(&container_id, None).await {
                // Remove the Created container so failed starts never leak
                // containers or stall cancellation-quota settlement.
                self.remove_container(&container_id).await;
                // Its relay too, which removal finds by inspecting the
                // container: here it is at hand, should that inspect fail.
                if let Some(relay) = &relay {
                    self.teardown_relay(relay).await;
                }
                return Err(ExecutorError::Start(e.to_string()));
            }
            timings.runtime_start_ms = runtime_start.elapsed().as_millis() as i64;
            timings.workload_started_at = Some(chrono::Utc::now());

            tracing::debug!(
                trace_id = trace_id,
                container_id = %container_id,
                image = %image,
                "box.container.started (phased)"
            );

            Ok(container_id)
        }

        /// Pull `image`, authenticating with the task's registry credential
        /// when it has one. Every task pulls, so the registry decides each
        /// time whether this task may use the image: a private image another
        /// environment already pulled onto this daemon is not usable without
        /// a credential the registry accepts.
        async fn pull_image(
            &self,
            image: &str,
            extras: Option<&ContainerExtras>,
        ) -> ExecutorResult<()> {
            let registry_auth = extras.and_then(|e| e.registry_auth.as_deref());
            let credentials = registry_auth.map(|auth| DockerCredentials {
                username: Some(auth.username.clone()),
                password: Some(auth.token.clone()),
                serveraddress: Some(auth.docker_server_address()),
                ..Default::default()
            });
            let create_image_options = CreateImageOptionsBuilder::default()
                .from_image(image)
                .build();
            let mut pull_stream =
                self.docker
                    .create_image(Some(create_image_options), None, credentials);
            while let Some(pull_result) = pull_stream.next().await {
                if let Err(e) = pull_result {
                    let detail = e.to_string();
                    let detail = match registry_auth {
                        Some(auth) => auth.redact(&detail),
                        None => detail,
                    };
                    return Err(ExecutorError::ImagePull(format!(
                        "Failed to pull image '{}': {}",
                        image, detail
                    )));
                }
            }
            Ok(())
        }

        /// Check container status. Returns `Some(exit_code)` if stopped, `None` if running.
        pub async fn inspect_status(&self, container_id: &str) -> ExecutorResult<Option<i64>> {
            let info = self
                .docker
                .inspect_container(container_id, None)
                .await
                .map_err(|e| {
                    if let bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    } = &e
                    {
                        ExecutorError::ContainerNotFound(container_id.to_string())
                    } else {
                        ExecutorError::Other(format!("inspect failed: {}", e))
                    }
                })?;

            let state = info
                .state
                .ok_or_else(|| ExecutorError::Other("Container has no state".into()))?;

            if state.running.unwrap_or(false) {
                Ok(None)
            } else {
                Ok(Some(state.exit_code.unwrap_or(-1)))
            }
        }

        pub async fn wait_not_running(&self, container_id: &str) {
            let options = WaitContainerOptionsBuilder::default()
                .condition("not-running")
                .build();
            // The stream ends once the container stops; bollard reports a
            // non-zero exit as an error item, so the items themselves are
            // not the status.
            let mut wait = self.docker.wait_container(container_id, Some(options));
            while wait.next().await.is_some() {}
        }

        /// Collect stdout and stderr from a container.
        pub async fn collect_logs(&self, container_id: &str) -> ExecutorResult<(String, String)> {
            let accumulator = LogAccumulator::from_docker_snapshot(&self.docker, container_id);
            let (stdout, stderr) = accumulator.finalize().await;
            Ok((stdout, stderr))
        }

        /// Kill and remove a container.
        pub async fn kill_and_remove(&self, container_id: &str) {
            let relay = self.relay_of(container_id).await;
            self.docker.kill_container(container_id, None).await.ok();
            self.docker.remove_container(container_id, None).await.ok();
            if let Some(relay) = relay {
                self.teardown_relay(&relay).await;
            }
        }

        /// Remove a stopped container, and its relay if it has one.
        pub async fn remove_container(&self, container_id: &str) {
            let relay = self.relay_of(container_id).await;
            self.docker.remove_container(container_id, None).await.ok();
            if let Some(relay) = relay {
                self.teardown_relay(&relay).await;
            }
        }

        /// The network mode for a box and the HOTBOX_URL it is given, after
        /// starting the relay to its file server when it needs one.
        async fn prepare_box_network(
            &self,
            image: &str,
            wants_network: bool,
            extras: Option<&ContainerExtras>,
            trace_id: Option<&str>,
        ) -> ExecutorResult<(String, Option<String>, Option<Relay>)> {
            let file_server = extras.and_then(|e| e.host_file_server.as_ref());
            match docker_box_network(wants_network, file_server) {
                DockerBoxNetwork::None => Ok(("none".to_string(), None, None)),
                DockerBoxNetwork::Bridge { hotbox_url } => {
                    Ok(("bridge".to_string(), hotbox_url, None))
                }
                DockerBoxNetwork::Relay { port, hotbox } => {
                    let relay = self.start_relay(image, port, &hotbox, trace_id).await?;
                    Ok((
                        relay.network.clone(),
                        Some(format!(
                            "HOTBOX_URL=http://{DOCKER_RELAY_ALIAS}:{DOCKER_RELAY_PORT}"
                        )),
                        Some(relay),
                    ))
                }
            }
        }

        /// Give a box without a network a network of its own, which reaches
        /// nothing outside Docker, and on it a relay that forwards only to its
        /// file server: a container on Docker's bridge, which reaches the host,
        /// running `hotbox relay`. The relay runs from the box's own image,
        /// which is pulled already; hotbox is static, so any image does.
        async fn start_relay(
            &self,
            image: &str,
            port: u16,
            hotbox: &str,
            trace_id: Option<&str>,
        ) -> ExecutorResult<Relay> {
            let network = format!("hot-box-{}", uuid::Uuid::new_v4().simple());
            let mut labels = HashMap::new();
            labels.insert(
                "hot.dev/managed-by".to_string(),
                RELAY_MANAGED_BY.to_string(),
            );
            if let Some(tid) = trace_id {
                labels.insert("hot.dev/task-id".to_string(), tid.to_string());
            }
            self.docker
                .create_network(NetworkCreateRequest {
                    name: network.clone(),
                    driver: Some("bridge".to_string()),
                    internal: Some(true),
                    labels: Some(labels.clone()),
                    ..Default::default()
                })
                .await
                .map_err(relay_failed)?;
            const RELAY_MEMORY: i64 = 64 * 1024 * 1024;
            let created = self
                .docker
                .create_container(
                    None,
                    ContainerCreateBody {
                        image: Some(image.to_string()),
                        entrypoint: Some(vec!["/hotbox".to_string()]),
                        cmd: Some(vec![
                            "relay".to_string(),
                            format!("0.0.0.0:{DOCKER_RELAY_PORT}"),
                            format!("host.docker.internal:{port}"),
                        ]),
                        labels: Some(labels),
                        user: Some("65534:65534".to_string()),
                        host_config: Some(HostConfig {
                            network_mode: Some("bridge".to_string()),
                            binds: Some(vec![format!("{hotbox}:/hotbox:ro")]),
                            memory: Some(RELAY_MEMORY),
                            memory_swap: Some(RELAY_MEMORY),
                            pids_limit: Some(64),
                            readonly_rootfs: Some(true),
                            security_opt: Some(vec!["no-new-privileges".to_string()]),
                            cap_drop: Some(vec!["ALL".to_string()]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await;
            let relay = match created {
                Ok(container) => Relay {
                    container: container.id,
                    network,
                },
                Err(e) => {
                    self.docker.remove_network(&network).await.ok();
                    return Err(relay_failed(e));
                }
            };
            let started = match self
                .docker
                .connect_network(
                    &relay.network,
                    NetworkConnectRequest {
                        container: relay.container.clone(),
                        endpoint_config: Some(EndpointSettings {
                            aliases: Some(vec![DOCKER_RELAY_ALIAS.to_string()]),
                            ..Default::default()
                        }),
                    },
                )
                .await
            {
                Ok(()) => self.docker.start_container(&relay.container, None).await,
                Err(e) => Err(e),
            };
            if let Err(e) = started {
                self.teardown_relay(&relay).await;
                return Err(relay_failed(e));
            }
            Ok(relay)
        }

        /// Remove a relay and its box's network. Best-effort: the box
        /// container goes first, since Docker keeps a network something uses.
        async fn teardown_relay(&self, relay: &Relay) {
            // With its anonymous volumes: the relay runs from the box's image,
            // whose VOLUMEs Docker makes one for each.
            let force = RemoveContainerOptionsBuilder::default()
                .force(true)
                .v(true)
                .build();
            self.docker
                .remove_container(&relay.container, Some(force))
                .await
                .ok();
            self.docker.remove_network(&relay.network).await.ok();
        }

        /// The relay a box container's labels name, if it has one.
        async fn relay_of(&self, container_id: &str) -> Option<Relay> {
            let labels = self
                .docker
                .inspect_container(container_id, None)
                .await
                .ok()?
                .config?
                .labels?;
            Some(Relay {
                container: labels.get(RELAY_CONTAINER_LABEL)?.clone(),
                network: labels.get(RELAY_NETWORK_LABEL)?.clone(),
            })
        }

        /// Remove what a worker that stopped mid-box left: a relay whose box
        /// is gone, and box networks nothing uses. Networks a minute old or
        /// more only, so one another worker on this daemon is setting up stays.
        pub async fn sweep_relays(&self) {
            let mut filters = HashMap::new();
            filters.insert(
                "label".to_string(),
                vec![format!("hot.dev/managed-by={RELAY_MANAGED_BY}")],
            );
            let options = ListContainersOptionsBuilder::default()
                .all(true)
                .filters(&filters)
                .build();
            let relays = self
                .docker
                .list_containers(Some(options))
                .await
                .unwrap_or_default();
            let now = chrono::Utc::now().timestamp();
            for relay in relays {
                let Some(id) = relay.id else { continue };
                // A relay a minute old or less may be another worker's on this
                // daemon, made before its box: kept, as its network is below.
                if relay.created.is_some_and(|created| now - created < 60) {
                    continue;
                }
                let task = relay
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get("hot.dev/task-id").cloned());
                let box_left = match task {
                    Some(task) => {
                        let mut filters = HashMap::new();
                        filters.insert(
                            "label".to_string(),
                            vec![
                                "hot.dev/managed-by=hot-task-worker".to_string(),
                                format!("hot.dev/task-id={task}"),
                            ],
                        );
                        let options = ListContainersOptionsBuilder::default()
                            .all(true)
                            .filters(&filters)
                            .build();
                        // An answer that fails keeps the relay.
                        self.docker
                            .list_containers(Some(options))
                            .await
                            .map_or(true, |boxes| !boxes.is_empty())
                    }
                    None => false,
                };
                if !box_left {
                    let force = RemoveContainerOptionsBuilder::default()
                        .force(true)
                        .v(true)
                        .build();
                    self.docker.remove_container(&id, Some(force)).await.ok();
                }
            }
            let mut filters = HashMap::new();
            filters.insert(
                "label".to_string(),
                vec![format!("hot.dev/managed-by={RELAY_MANAGED_BY}")],
            );
            filters.insert("until".to_string(), vec!["1m".to_string()]);
            let options = PruneNetworksOptionsBuilder::default()
                .filters(&filters)
                .build();
            if let Err(e) = self.docker.prune_networks(Some(options)).await {
                tracing::warn!("Failed to remove unused box networks: {e}");
            }
        }

        pub async fn cleanup_task_containers(&self, task_id: &str) {
            let mut filters = HashMap::new();
            filters.insert(
                "label".to_string(),
                vec![format!("hot.dev/task-id={}", task_id)],
            );
            let options = ListContainersOptionsBuilder::default()
                .all(true)
                .filters(&filters)
                .build();
            match self.docker.list_containers(Some(options)).await {
                Ok(containers) => {
                    for container_id in containers.into_iter().filter_map(|container| container.id)
                    {
                        self.kill_and_remove(&container_id).await;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        task_id,
                        "Failed to list Docker containers during timeout cleanup: {}",
                        e
                    );
                }
            }
            // A task cut short after its relay started and before its box
            // existed leaves the relay's network, which no box names: remove
            // it, now that the relay container above is gone.
            let mut filters = HashMap::new();
            filters.insert(
                "label".to_string(),
                vec![
                    format!("hot.dev/managed-by={RELAY_MANAGED_BY}"),
                    format!("hot.dev/task-id={task_id}"),
                ],
            );
            let options = ListNetworksOptionsBuilder::default()
                .filters(&filters)
                .build();
            match self.docker.list_networks(Some(options)).await {
                Ok(networks) => {
                    for name in networks.into_iter().filter_map(|network| network.name) {
                        self.docker.remove_network(&name).await.ok();
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        task_id,
                        "Failed to list box networks during timeout cleanup: {}",
                        e
                    );
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn execute_inner(
            &self,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            timeout_secs: u64,
            retry_pull_until: tokio::time::Instant,
            timings: &mut ContainerTimings,
            trace_id: Option<&str>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
        ) -> ExecutorResult<ContainerOutput> {
            let pull_start = Instant::now();
            timings.image_pull_started_at = Some(pull_start);
            tracing::debug!(trace_id = trace_id, image = %image, "box.image.pulling");
            let pull_result =
                pull_with_hub_retry(image, retry_pull_until, || self.pull_image(image, extras))
                    .await;
            // Stamp the phase end on success and mid-pull failure alike:
            // the time already spent pulling is platform-owned either way
            // and must be measurable for the billing deduction.
            timings.image_pull_ms = pull_start.elapsed().as_millis() as i64;
            timings.image_pull_ended_at = Some(Instant::now());
            pull_result?;
            let runtime_start = Instant::now();

            let memory_bytes =
                limits.map_or(512 * 1024 * 1024, |l| (l.memory_mb * 1024 * 1024) as i64);
            let cpu_quota = limits.map_or(50000, |l| l.cpu_quota as i64);
            let tmp_size = limits.map_or(500, |l| l.tmp_size_mb);
            let wants_network = limits.is_some_and(|l| l.network);
            let (network_mode, hotbox_url, relay) = self
                .prepare_box_network(image, wants_network, extras, trace_id)
                .await?;

            // Merge extra env vars from ContainerExtras (e.g. HOTBOX_SOCKET)
            let merged_env = {
                let mut all_env = env.clone().unwrap_or_default();
                if let Some(ext) = extras {
                    all_env.extend(ext.extra_env.iter().cloned());
                }
                all_env.extend(hotbox_url.iter().cloned());
                if all_env.is_empty() {
                    None
                } else {
                    Some(all_env)
                }
            };

            // Bind mounts from ContainerExtras (e.g. hotbox binary, socket)
            let binds = extras
                .filter(|ext| !ext.binds.is_empty())
                .map(|ext| ext.binds.clone());

            let mut labels = HashMap::new();
            labels.insert(
                "hot.dev/managed-by".to_string(),
                "hot-task-worker".to_string(),
            );
            if let Some(tid) = trace_id {
                labels.insert("hot.dev/task-id".to_string(), tid.to_string());
            }
            if let Some(relay) = &relay {
                labels.insert(RELAY_CONTAINER_LABEL.to_string(), relay.container.clone());
                labels.insert(RELAY_NETWORK_LABEL.to_string(), relay.network.clone());
            }

            let writable = extras.is_some_and(|e| e.writable_rootfs);
            let entrypoint = extras.and_then(|e| e.entrypoint.clone());
            let config = ContainerCreateBody {
                image: Some(image.to_string()),
                cmd: cmd.clone(),
                entrypoint,
                env: merged_env,
                labels: Some(labels),
                host_config: Some(HostConfig {
                    network_mode: Some(network_mode),
                    memory: Some(memory_bytes),
                    memory_swap: Some(memory_bytes),
                    cpu_quota: Some(cpu_quota),
                    pids_limit: Some(100i64),
                    readonly_rootfs: Some(!writable),
                    security_opt: Some(vec!["no-new-privileges".to_string()]),
                    cap_drop: Some(vec!["ALL".to_string()]),
                    cap_add: if writable {
                        Some(
                            WRITABLE_ROOTFS_CAPS
                                .iter()
                                .map(|cap| (*cap).to_string())
                                .collect(),
                        )
                    } else {
                        None
                    },
                    binds,
                    tmpfs: Some({
                        let mut map = HashMap::new();
                        map.insert("/tmp".to_string(), format!("size={}m", tmp_size));
                        map
                    }),
                    ..Default::default()
                }),
                user: if writable {
                    None
                } else {
                    Some("nobody".to_string())
                },
                ..Default::default()
            };

            let container = match self.docker.create_container(None, config).await {
                Ok(container) => container,
                Err(e) => {
                    if let Some(relay) = &relay {
                        self.teardown_relay(relay).await;
                    }
                    return Err(ExecutorError::Create(e.to_string()));
                }
            };

            let container_id = container.id.clone();

            let exec_start = Instant::now();
            if let Err(e) = self.docker.start_container(&container_id, None).await {
                // Remove the Created container so failed starts never leak
                // containers or stall cancellation-quota settlement.
                self.remove_container(&container_id).await;
                // Its relay too, which removal finds by inspecting the
                // container: here it is at hand, should that inspect fail.
                if let Some(relay) = &relay {
                    self.teardown_relay(relay).await;
                }
                return Err(ExecutorError::Start(e.to_string()));
            }
            timings.runtime_start_ms = runtime_start.elapsed().as_millis() as i64;
            timings.workload_started_at = Some(chrono::Utc::now());

            let accumulator = LogAccumulator::from_docker(&self.docker, &container_id);

            let wait_options = WaitContainerOptionsBuilder::default()
                .condition("not-running")
                .build();

            let docker_ref = &self.docker;
            let container_id_ref = &container_id;

            let wait_future = async {
                let mut wait_stream =
                    docker_ref.wait_container(container_id_ref, Some(wait_options));
                let mut exit_code = 0i64;
                while let Some(wait_result) = wait_stream.next().await {
                    match wait_result {
                        Ok(result) => {
                            exit_code = result.status_code;
                        }
                        Err(bollard::errors::Error::DockerContainerWaitError { code, .. }) => {
                            exit_code = code;
                        }
                        Err(e) => {
                            tracing::warn!(
                                container_id = %container_id_ref,
                                error = %e,
                                "box.container.wait_error"
                            );
                            exit_code = -1;
                        }
                    }
                }
                exit_code
            };

            match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), wait_future)
                .await
            {
                Ok(exit_code) => {
                    timings.execution_ms = exec_start.elapsed().as_millis() as i64;

                    let logs_start = Instant::now();
                    let (stdout, stderr) = accumulator.finalize().await;
                    timings.logs_collect_ms = logs_start.elapsed().as_millis() as i64;

                    let oom_killed = if exit_code == 137 {
                        self.docker
                            .inspect_container(&container_id, None)
                            .await
                            .ok()
                            .and_then(|info| info.state)
                            .and_then(|state| state.oom_killed)
                            .unwrap_or(true) // assume OOM if inspect fails on 137
                    } else {
                        false
                    };

                    self.remove_container(&container_id).await;

                    tracing::debug!(
                        trace_id = trace_id,
                        container_id = %container_id,
                        image = %image,
                        exit_code = exit_code,
                        oom_killed = oom_killed,
                        execution_ms = timings.execution_ms,
                        "box.container.completed"
                    );

                    Ok(ContainerOutput {
                        exit_code,
                        stdout,
                        stderr,
                        container_id,
                        timed_out: false,
                        oom_killed,
                    })
                }
                Err(_) => {
                    timings.execution_ms = exec_start.elapsed().as_millis() as i64;

                    let logs_start = Instant::now();
                    let (stdout, stderr) = accumulator.snapshot().await;
                    timings.logs_collect_ms = logs_start.elapsed().as_millis() as i64;

                    tracing::warn!(
                        trace_id = trace_id,
                        container_id = %container_id,
                        timeout_secs = timeout_secs,
                        "box.container.timeout"
                    );

                    self.kill_and_remove(&container_id).await;

                    Ok(ContainerOutput {
                        exit_code: -1,
                        stdout,
                        stderr,
                        container_id,
                        timed_out: true,
                        oom_killed: false,
                    })
                }
            }
        }
    }
}

/// Normalize a short image name to a fully qualified reference.
///
/// containerd/ctr (unlike Docker) doesn't auto-resolve short names.
/// `alpine:latest` must become `docker.io/library/alpine:latest`, and
/// `alpine` becomes `docker.io/library/alpine:latest` (see
/// [`with_default_tag`]).
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn normalize_image_ref(image: &str) -> String {
    if image.contains("://") {
        return image.to_string();
    }
    let qualified = match image.find('/') {
        Some(slash_pos) if image[..slash_pos].contains('.') || image[..slash_pos].contains(':') => {
            image.to_string()
        }
        Some(_) => format!("docker.io/{image}"),
        None => format!("docker.io/library/{image}"),
    };
    with_default_tag(&qualified).into_owned()
}

/// Where each box finds `hotbox`, and where a host image or a standalone
/// install keeps the copy it was built with. That copy can be older than this
/// worker, so a box uses it only when no agent installed one.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
const BAKED_HOTBOX: &str = "/usr/local/bin/hotbox";
/// Where the deploy agent installs the running release's own `hotbox` on the
/// host, before that release's task worker starts.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
const INSTALLED_HOTBOX: &str = "/var/lib/hot/kata/hotbox";
/// Runs a command in the host's mount namespace, where Kata's shim resolves a
/// bind mount's source. The task worker can run in a container that does not
/// mount either path.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
const IN_HOST_MOUNTS: &[&str] = &["nsenter", "-t", "1", "-m", "--"];

/// The host path to bind-mount as a box's `hotbox`: `installed` if it exists,
/// or `baked` if it does not. A check that cannot say is an error, not the
/// fallback, since another release's `hotbox` may not speak this worker's
/// protocol. `in_host` is the command that reaches the host's mounts.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
async fn kata_hotbox_source<'a>(
    in_host: &[&str],
    installed: &'a str,
    baked: &'a str,
) -> ExecutorResult<&'a str> {
    let output = tokio::process::Command::new(in_host[0])
        .args(&in_host[1..])
        .args([
            "sh",
            "-c",
            r#"if [ -e "$1" ]; then echo installed; else echo absent; fi"#,
            "sh",
            installed,
        ])
        .output()
        .await
        .map_err(|e| ExecutorError::Create(format!("hotbox check failed to start: {e}")))?;
    let answer = String::from_utf8_lossy(&output.stdout);
    match answer.trim() {
        "installed" if output.status.success() => Ok(installed),
        "absent" if output.status.success() => Ok(baked),
        _ => Err(ExecutorError::Create(format!(
            "hotbox check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

/// The OCI mount that gives a box `hotbox` from `source`, a host path.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
fn kata_hotbox_mount(source: &str) -> serde_json::Value {
    serde_json::json!({
        "destination": BAKED_HOTBOX,
        "type": "bind",
        "source": source,
        "options": ["rbind", "ro"]
    })
}

/// Derive the base container ID for a task from its trace/task ID: the
/// last 24 hex chars of the UUID (v7, where most randomness lives). Used
/// as both the containerd container_id and the Kata sandbox ID so shim
/// directories, snapshots, FIFOs, and logs are all directly traceable to
/// the task — and so a caller that cancelled `execute` mid-flight can
/// re-derive the ID for cleanup. 24 chars keeps the vsock listener path
/// at 99 chars, well under the 107-char Unix socket limit
/// (sun_path[108] - null).
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn container_id_for_trace(trace_id: Option<&str>) -> String {
    let s = trace_id
        .and_then(|tid| uuid::Uuid::try_parse(tid).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
        .simple()
        .to_string();
    s[s.len() - 24..].to_string()
}

/// Container ID for setup-retry attempt `attempt` (2, 3, ...). Replaces
/// the last two chars of the base ID with `r<attempt>`; `r` is outside
/// the hex alphabet of the base ID, so a retry ID can never collide with
/// the base (which previously happened 1-in-16 times when the base
/// happened to end in the attempt digit, silently reusing the stale
/// sandbox state the retry is meant to sidestep). Length is unchanged,
/// preserving the vsock-path budget documented on
/// [`container_id_for_trace`].
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn retry_container_id(base: &str, attempt: u32) -> String {
    format!("{}r{:x}", &base[..base.len() - 2], attempt)
}

/// Whether two container IDs are of attempts to set up the same box (see
/// [`retry_container_id`]).
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn same_box(a: &str, b: &str) -> bool {
    let shared = |id: &str| id.len().checked_sub(2);
    a.len() == b.len() && shared(a).is_some_and(|end| a.as_bytes()[..end] == b.as_bytes()[..end])
}

/// The ID a box's network goes by. That is the ID of the first attempt to set
/// up the box, which a later attempt's own ID doesn't tell, but its task does.
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn network_id(container_id: &str, task_id: Option<&str>) -> String {
    task_id
        .map(|task_id| container_id_for_trace(Some(task_id)))
        .filter(|first| same_box(first, container_id))
        .unwrap_or_else(|| container_id.to_string())
}

/// Whether `key` has the shape of a box container id: a
/// [`container_id_for_trace`] base (24 lowercase hex chars) or one of its
/// [`retry_container_id`] variants (22 hex chars, `r`, one hex digit).
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_box_container_id(key: &str) -> bool {
    let is_hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    key.len() == 24
        && key.is_char_boundary(22)
        && is_hex(&key[..22])
        && (is_hex(&key[22..]) || (key.as_bytes()[22] == b'r' && is_hex(&key[23..])))
}

/// Whether a devmapper snapshot is a box rootfs that no Container record
/// references any more, so the startup sweep may remove it.
///
/// Box snapshots are active snapshots keyed by their container id and
/// carry a gc root label ([`box_snapshot_labels`]), so containerd never
/// collects one. Teardown deletes the record even when removing the
/// snapshot failed or timed out, and startup recovery finds containers by
/// their records, so without this sweep such a snapshot would hold
/// thin-pool space until the host is replaced. Image layers are committed
/// snapshots, and containerd keys an unpack's working snapshots
/// `extract-… <chain id>`, so neither matches.
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_orphan_box_snapshot(key: &str, active: bool, gc_root: bool, has_record: bool) -> bool {
    active && gc_root && !has_record && is_box_container_id(key)
}

/// Labels for a box's active snapshot.
///
/// Nothing else references the snapshot until its Container record exists,
/// and CNI setup runs in that gap. containerd GC deletes unreferenced
/// snapshots, so without this root label a GC landing there removes it
/// under the box. Prod showed this as shim ENOENT on create and as boxes
/// running on another image's rootfs. Cleanup removes the snapshot by key.
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn box_snapshot_labels() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([(
        "containerd.io/gc.root".to_string(),
        chrono::Utc::now().to_rfc3339(),
    )])
}

/// Retry the full setup (snapshot → container → task) with a fresh
/// container ID on each attempt. The Kata Go shim has a known cgroup
/// cleanup bug where stale sandbox state from a failed attempt cannot
/// be removed because LoadResourceController and
/// NewSandboxResourceController use incompatible cgroup types. Using
/// a new ID sidesteps the stale state entirely.
const MAX_SETUP_ATTEMPTS: u32 = 3;

/// Per-step bound for the best-effort Kata cleanup sweeps
/// (`KataExecutor::cleanup_orphan` / `cleanup_after_timeout`). Each step is
/// one containerd gRPC call (kill task, delete task record, remove
/// snapshot, delete container record), one IO-FIFO removal pass, or one CNI
/// teardown. A healthy containerd answers these in milliseconds, so 5s is
/// generous; a call still pending after that is wedged, and every extra
/// second spent waiting on it starves the remaining steps of the sweep —
/// the all-or-nothing failure that leaves devmapper snapshots and CNI IPs
/// behind until the next worker startup's sweeps find them (see
/// `KATA_TIMEOUT_CLEANUP_ENVELOPE` in lib.rs). Sized so that even the worst case — every step of every sweep
/// timing out — fits inside that 120s envelope with margin: 19 steps × 5s
/// = 95s (see `kata_cleanup_worst_case` and the compile-time assertion
/// below).
const KATA_CLEANUP_STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Bounded steps in one `cleanup_orphan` sweep, in execution order. The
/// devmapper snapshot and CNI network are reclaimed *before* the container
/// record is deleted, so a sweep cut short (the worker dies mid-sweep)
/// leaves the record for startup recovery (`list_orphan_containers`) to
/// retry the whole teardown. The record also stays unless the task's record
/// is gone: containerd deletes a container's record even while its VM runs,
/// and then can't find the VM to stop it. The task's record goes once Kata has
/// taken the request to stop the VM, which it completes on its own, so a box
/// without a container record counts as stopped. Until then the box also keeps
/// its snapshot, and its firewall rules if it can't be taken off the network.
/// No other step that fails or times out keeps the record; the startup sweep
/// `remove_unrecorded` finds those leftovers on its own. The task kill/delete
/// steps come first because the snapshot device stays busy while the task
/// holds it.
///
/// Nothing waits for the box to exit between the two: containerd and Kata
/// delete the task of a box that still runs. Only containerd's Go client
/// library, which isn't used here, refuses to.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
const KATA_CLEANUP_STEP_ORDER: [&str; 6] = [
    "task-kill",
    "task-record",
    "devmapper-snapshot",
    "cni-network",
    "container-record",
    "io-fifos",
];

/// Number of bounded steps in one `cleanup_orphan` sweep
/// (`KATA_CLEANUP_STEP_ORDER.len()`, as a `u32` for const timeout math).
const KATA_CLEANUP_STEPS_PER_SWEEP: u32 = 6;

/// Worst-case wall clock for one full `cleanup_after_timeout` sweep when
/// every single step times out: `MAX_SETUP_ATTEMPTS` per-container-id
/// sweeps plus the final CNI teardown for network-enabled tasks.
const fn kata_cleanup_worst_case() -> std::time::Duration {
    KATA_CLEANUP_STEP_TIMEOUT.saturating_mul(MAX_SETUP_ATTEMPTS * KATA_CLEANUP_STEPS_PER_SWEEP + 1)
}

// If the worst-case sweep did not fit inside the caller's outer envelope
// (lib.rs bounds `cleanup_after_timeout` with
// `KATA_TIMEOUT_CLEANUP_ENVELOPE`), the envelope could cancel the sweep
// mid-way and the steps past the cancellation point would never be
// attempted — the exact all-or-nothing failure per-step bounding exists to
// prevent. Keep at least 10s of margin for scheduling and logging overhead.
const _: () = assert!(
    kata_cleanup_worst_case().as_secs() + 10 <= crate::KATA_TIMEOUT_CLEANUP_ENVELOPE.as_secs(),
    "kata cleanup worst case must fit inside KATA_TIMEOUT_CLEANUP_ENVELOPE with margin"
);

#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kata_root_readonly(writable_rootfs: bool) -> bool {
    !writable_rootfs
}

/// The OCI annotations for a box's Kata sandbox.
///
/// A box without a network runs in a new network namespace with only `lo`.
/// Kata's Rust runtime polls such a namespace for 5 seconds, waiting for
/// interfaces a hook might add, before it starts the box. Its "none"
/// networking model skips that wait, and attaches no network, which such a
/// box has none of anyway. Kata applies runtime annotations without
/// `enable_annotations`, which lists only hypervisor ones.
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kata_annotations(netns_path: Option<&str>) -> serde_json::Value {
    if netns_path.is_some() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "io.katacontainers.config.runtime.internetworking_model": "none" })
    }
}

/// Give every Kata sandbox its own cgroup.
///
/// When `linux.cgroupsPath` is omitted, the Kata runtime falls back to the
/// shared `/kata_vc` path. Parallel boxes then place unrelated QEMU/shim
/// processes in the same cgroup, so one box can interfere with another during
/// startup or cleanup.
#[cfg_attr(not(all(target_os = "linux", feature = "kata")), allow(dead_code))]
fn kata_cgroups_path(container_id: &str) -> String {
    format!("/hot-box/{container_id}")
}

/// Compute the OCI chain ID from a list of diff IDs.
/// For a single layer, chain ID = diff ID.
/// For multiple layers: chain_id(L0..Ln) = sha256(chain_id(L0..Ln-1) + " " + diff_id(Ln))
#[cfg(feature = "kata")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn compute_chain_id(diff_ids: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut chain = diff_ids[0].clone();
    for diff_id in &diff_ids[1..] {
        let input = format!("{chain} {diff_id}");
        let hash = Sha256::digest(input.as_bytes());
        chain = format!("sha256:{}", hex::encode(hash));
    }
    chain
}

#[cfg(all(target_os = "linux", feature = "kata"))]
mod kata {
    use super::*;
    use crate::log_accumulator::LogAccumulator;
    use containerd_client::tonic::transport::Channel;
    use containerd_client::tonic::{Code, Request, Status};
    use containerd_client::{
        connect,
        services::v1::{
            Container, CreateContainerRequest, CreateTaskRequest, DeleteContainerRequest,
            DeleteImageRequest, DeleteTaskRequest, GetImageRequest, KillRequest,
            ListContainersRequest, ListImagesRequest, ReadContentRequest, StartRequest,
            WaitRequest,
            containers_client::ContainersClient,
            content_client::ContentClient,
            images_client::ImagesClient,
            snapshots::{
                self, PrepareSnapshotRequest, RemoveSnapshotRequest,
                snapshots_client::SnapshotsClient,
            },
            tasks_client::TasksClient,
        },
        with_namespace,
    };
    use hot::lang::hot::r#box::registry_auth::RegistryCredential;

    const NAMESPACE: &str = "hot-box";
    const SNAPSHOTTER: &str = "devmapper";
    const CONTAINERD_TRANSFER_REQUIRED: &str = "this worker's containerd has no Transfer \
        service, which pulling with registry-auth needs (containerd 1.7 or later)";

    /// containerd's name for this host's CPU architecture.
    fn containerd_arch() -> &'static str {
        match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        }
    }
    const KATA_IO_DIR: &str = "/tmp/hot-box-io";
    const KATA_VC_DIR: &str = "/run/vc/firecracker";
    const DEVMAPPER_MIN_FREE_RESERVE_MB: u64 = 2_048;

    /// Ceiling on listing what an earlier worker left in containerd.
    const ORPHAN_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Run one best-effort cleanup step under `KATA_CLEANUP_STEP_TIMEOUT`.
    ///
    /// A wedged step (e.g. a containerd gRPC call that never completes) is
    /// abandoned with a warning naming the resource class and container id
    /// it may have leaked, and the caller continues with the remaining
    /// steps — one stuck call must not consume the outer cleanup envelope
    /// and abandon everything scheduled after it.
    async fn bounded_cleanup_step<F>(container_id: &str, resource: &str, step: F)
    where
        F: std::future::Future<Output = ()>,
    {
        if tokio::time::timeout(KATA_CLEANUP_STEP_TIMEOUT, step)
            .await
            .is_err()
        {
            tracing::warn!(
                container_id,
                resource,
                timeout_secs = KATA_CLEANUP_STEP_TIMEOUT.as_secs(),
                "kata.cleanup.step_timeout — resource may be leaked until worker restart"
            );
        }
    }

    /// Log the outcome of one best-effort containerd cleanup call.
    /// `NotFound` is the common, expected case — the timeout sweep also
    /// probes setup-retry container ids that never existed — so it stays at
    /// debug; any other error is a real failure naming the resource left
    /// behind. Returns whether the resource is gone.
    fn log_cleanup_outcome<T>(
        container_id: &str,
        resource: &str,
        result: Result<T, Status>,
    ) -> bool {
        match result {
            Ok(_) => true,
            Err(status) if status.code() == Code::NotFound => {
                tracing::debug!(container_id, resource, "kata.cleanup.not_found");
                true
            }
            Err(status) => {
                tracing::warn!(
                    container_id,
                    resource,
                    error = %status,
                    "kata.cleanup.step_failed — resource may be leaked until worker restart"
                );
                false
            }
        }
    }

    /// Pull `image` through containerd's Transfer service, unpacked into
    /// `snapshotter` like `ctr images pull`. `ctr` can take a
    /// password only in its arguments, where any process on the host can
    /// read it; here containerd asks for the credential over a gRPC stream
    /// instead, and it is answered only for the image's own registry.
    async fn pull_with_registry_auth(
        channel: Channel,
        image: &str,
        auth: Arc<RegistryCredential>,
        snapshotter: &str,
    ) -> ExecutorResult<()> {
        use containerd_client::services::v1::{
            StreamInit, TransferRequest, streaming_client::StreamingClient,
            transfer_client::TransferClient,
        };
        use containerd_client::to_any;
        use containerd_client::types::Platform;
        use containerd_client::types::transfer::{
            AuthRequest, AuthResponse, AuthType, ImageStore, OciRegistry, RegistryResolver,
            UnpackConfiguration,
        };

        let pull_error = |detail: String| {
            ExecutorError::ImagePull(format!(
                "Failed to pull image '{}': {}",
                image,
                auth.redact(&detail)
            ))
        };
        let unsupported = |status: &Status| {
            status.code() == Code::Unimplemented
                || (status.code() == Code::NotFound && status.message().contains("stream"))
        };

        // Open the credential stream and wait for containerd to register it.
        let stream_id = format!("hot-box-creds-{}", uuid::Uuid::new_v4());
        let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::channel::<prost_types::Any>(4);
        outbound_tx
            .send(to_any(&StreamInit {
                id: stream_id.clone(),
            }))
            .await
            .map_err(|_| pull_error("credential stream closed".to_string()))?;
        let outbound = futures::stream::poll_fn(move |cx| outbound_rx.poll_recv(cx));
        let mut inbound = StreamingClient::new(channel.clone())
            .stream(with_namespace!(outbound, NAMESPACE))
            .await
            .map_err(|status| {
                if unsupported(&status) {
                    pull_error(CONTAINERD_TRANSFER_REQUIRED.to_string())
                } else {
                    pull_error(format!("credential stream: {}", status.message()))
                }
            })?
            .into_inner();
        inbound
            .message()
            .await
            .map_err(|status| pull_error(format!("credential stream: {}", status.message())))?
            .ok_or_else(|| pull_error("credential stream closed".to_string()))?;

        // Answer each credential request for the image's registry; any
        // other host (a mirror from containerd's hosts config, say) gets
        // none and pulls anonymously.
        let responder_auth = Arc::clone(&auth);
        let responder = tokio::spawn(async move {
            while let Ok(Some(mut message)) = inbound.message().await {
                // containerd names Any types without the `/` prefix
                // that prost's type URL check requires.
                if !message.type_url.contains('/') {
                    message.type_url.insert(0, '/');
                }
                let response = match message.to_msg::<AuthRequest>() {
                    Ok(request) if responder_auth.serves_host(&request.host) => AuthResponse {
                        auth_type: AuthType::Credentials as i32,
                        username: responder_auth.username.clone(),
                        secret: responder_auth.token.clone(),
                        expire_at: None,
                    },
                    _ => AuthResponse::default(),
                };
                if outbound_tx.send(to_any(&response)).await.is_err() {
                    break;
                }
            }
        });

        let _abort_responder = AbortResponder(responder.abort_handle());

        let platform = Platform {
            os: "linux".to_string(),
            architecture: containerd_arch().to_string(),
            ..Default::default()
        };
        let source = OciRegistry {
            reference: image.to_string(),
            resolver: Some(RegistryResolver {
                auth_stream: stream_id,
                ..Default::default()
            }),
        };
        let destination = ImageStore {
            name: image.to_string(),
            platforms: vec![platform.clone()],
            unpacks: vec![UnpackConfiguration {
                platform: Some(platform),
                snapshotter: snapshotter.to_string(),
            }],
            ..Default::default()
        };
        let request = TransferRequest {
            source: Some(to_any(&source)),
            destination: Some(to_any(&destination)),
            options: None,
        };
        let result = TransferClient::new(channel)
            .transfer(with_namespace!(request, NAMESPACE))
            .await;
        // Dropping the responder ends the stream, so containerd forgets it.
        responder.abort();
        result.map(|_| ()).map_err(|status| {
            if unsupported(&status) {
                pull_error(CONTAINERD_TRANSFER_REQUIRED.to_string())
            } else if status.message().contains("no unpack platforms defined") {
                // containerd's Transfer service unpacks only into the
                // platform/snapshotter pairs its config lists.
                pull_error(format!(
                    "this worker's containerd can't unpack into the {snapshotter} snapshotter \
                     through its Transfer service; add an `unpack_config` entry with platform \
                     \"linux/{}\" and snapshotter \"{snapshotter}\" under \
                     [plugins.\"io.containerd.transfer.v1.local\"]",
                    containerd_arch()
                ))
            } else {
                pull_error(status.message().to_string())
            }
        })
    }

    /// Resolve names from an image's account files without executing anything
    /// from that image on the host. The snapshot is not running and is mounted
    /// read-only; absolute/escaping symlinks and special files are refused.
    async fn read_image_accounts(
        rootfs: &[containerd_client::types::Mount],
    ) -> ExecutorResult<(String, String)> {
        const READER: &str = r#"
import json, os, pathlib, subprocess, sys, tempfile
class ImageError(Exception):
    pass
mounts = json.load(sys.stdin)
if len(mounts) != 1 or mounts[0]['type'] not in ('ext4', 'xfs'):
    raise RuntimeError('unsupported image snapshot mount')
mount = mounts[0]
root = pathlib.Path(tempfile.mkdtemp(prefix='hot-image-user-'))
mounted = False
try:
    options = [o for o in mount['options'] if o not in ('rw', 'exec', 'suid', 'dev')]
    options += ['ro', 'noexec', 'nosuid', 'nodev']
    if mount['type'] == 'ext4':
        options += ['noload']
    elif mount['type'] == 'xfs':
        options += ['nouuid', 'norecovery']
    subprocess.run(['mount', '-t', mount['type'], '-o', ','.join(options), mount['source'], str(root)], check=True, timeout=10, stdout=subprocess.DEVNULL)
    mounted = True
    def read(name):
        path = (root / 'etc' / name).resolve()
        if not path.is_relative_to(root):
            raise ImageError('image account file escapes the root filesystem')
        if not path.exists():
            return ''
        if not path.is_file():
            raise ImageError('image account file is not a regular file')
        with path.open('rb') as file:
            data = file.read(1048577)
        if len(data) > 1048576:
            raise ImageError('image account file exceeds 1 MiB')
        return data.decode('utf-8', errors='replace')
    try:
        print(json.dumps([read('passwd'), read('group')]))
    except ImageError as error:
        print(error, file=sys.stderr)
        sys.exit(3)
finally:
    if mounted:
        res = subprocess.run(['umount', str(root)], timeout=10, stdout=subprocess.DEVNULL)
        if res.returncode != 0:
            subprocess.run(['umount', '-l', str(root)], check=True, timeout=10, stdout=subprocess.DEVNULL)
    root.rmdir()
"#;
        let mounts: Vec<_> = rootfs.iter().map(|mount| serde_json::json!({"type": mount.r#type, "source": mount.source, "options": mount.options})).collect();
        let child = crate::cni::host_command("python3", &["-c", READER])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| {
                ExecutorError::Create(format!("Cannot resolve image USER: {error}"))
            })?;
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::cni::write_stdin_and_wait(child, &serde_json::to_string(&mounts).unwrap()),
        )
        .await
        .map_err(|_| ExecutorError::Create("Timed out resolving image USER".to_string()))?
        .map_err(ExecutorError::Create)?;
        if !output.status.success() {
            // Exit 3: the image's own account files are unusable.
            let image_error = output.status.code() == Some(3);
            let detail = format!(
                "Cannot resolve image USER: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Err(if image_error {
                ExecutorError::ImageConfig(detail)
            } else {
                ExecutorError::Create(detail)
            });
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|error| ExecutorError::Create(format!("Invalid image account data: {error}")))
    }

    struct ActiveImage {
        active: Arc<parking_lot::Mutex<std::collections::HashMap<String, usize>>>,
        image: String,
    }
    impl ActiveImage {
        fn new(
            active: &Arc<parking_lot::Mutex<std::collections::HashMap<String, usize>>>,
            image: &str,
        ) -> Self {
            *active.lock().entry(image.to_string()).or_default() += 1;
            Self {
                active: active.clone(),
                image: image.to_string(),
            }
        }
    }
    impl Drop for ActiveImage {
        fn drop(&mut self) {
            let mut active = self.active.lock();
            if let Some(count) = active.get_mut(&self.image) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&self.image);
                }
            }
        }
    }
    struct AbortResponder(tokio::task::AbortHandle);
    impl Drop for AbortResponder {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    pub struct KataExecutor {
        image_maintenance: tokio::sync::Mutex<()>,
        active_images: Arc<parking_lot::Mutex<std::collections::HashMap<String, usize>>>,
        image_last_used: parking_lot::Mutex<std::collections::HashMap<String, i64>>,
        socket_path: String,
        channel: Channel,
        semaphore: Arc<Semaphore>,
        slot_timeout_secs: u64,
        vmm: KataVmm,
    }

    impl KataExecutor {
        pub async fn new(
            socket_path: &str,
            max_concurrent: usize,
            slot_timeout_secs: u64,
            vmm: KataVmm,
        ) -> ExecutorResult<Self> {
            let channel =
                tokio::time::timeout(std::time::Duration::from_secs(10), connect(socket_path))
                    .await
                    .map_err(|_| {
                        ExecutorError::Connection(format!(
                            "Timed out connecting to containerd socket {socket_path}"
                        ))
                    })?
                    .map_err(|e| ExecutorError::Connection(e.to_string()))?;

            // Verify containerd + devmapper snapshotter are ready before accepting work.
            // The content store may not be initialized immediately after
            // kata-containerd starts, especially on fresh instances.
            let max_attempts = 10;
            for attempt in 1..=max_attempts {
                let mut snapshots = SnapshotsClient::new(channel.clone());
                let req = with_namespace!(
                    snapshots::ListSnapshotsRequest {
                        snapshotter: SNAPSHOTTER.to_string(),
                        ..Default::default()
                    },
                    NAMESPACE
                );
                match tokio::time::timeout(std::time::Duration::from_secs(10), snapshots.list(req))
                    .await
                {
                    Ok(Ok(_)) => {
                        tracing::debug!("kata.containerd.ready after {attempt} attempt(s)");
                        break;
                    }
                    Ok(Err(e)) if attempt == max_attempts => {
                        return Err(ExecutorError::Connection(format!(
                            "containerd snapshotter not ready after {max_attempts} attempts: {e}"
                        )));
                    }
                    Err(_) if attempt == max_attempts => {
                        return Err(ExecutorError::Connection(format!(
                            "containerd snapshotter timed out after {max_attempts} attempts"
                        )));
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(
                            attempt,
                            error = %e,
                            "kata.containerd.snapshotter_not_ready, retrying..."
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    Err(_) => {
                        tracing::warn!(attempt, "kata.containerd.snapshotter_timeout, retrying...");
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                }
            }

            // Ensure iptables MASQUERADE + fail-closed FORWARD rules exist for
            // the kata bridge BEFORE any orphan VMs are reaped. Stale per-task
            // CNI/iptables cleanup runs AFTER `cleanup_kata_orphans` reaps
            // surviving VMs so live orphan VMs never lose firewall protection.
            crate::cni::ensure_iptables()
                .await
                .map_err(|e| ExecutorError::Connection(format!("CNI policy setup failed: {e}")))?;

            // Write a resolv.conf derived from the host's DNS config so Kata VMs
            // get correct DNS (the rootfs may have stale DNS from the build env).
            crate::cni::write_resolv_conf()
                .await
                .map_err(|e| ExecutorError::Connection(format!("guest DNS setup failed: {e}")))?;

            tracing::debug!(vmm = %vmm, "kata.executor.initialized");

            Ok(Self {
                image_maintenance: tokio::sync::Mutex::new(()),
                active_images: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
                image_last_used: parking_lot::Mutex::new(std::collections::HashMap::new()),
                socket_path: socket_path.to_string(),
                channel,
                semaphore: Arc::new(Semaphore::new(max_concurrent)),
                slot_timeout_secs,
                vmm,
            })
        }

        #[cfg(test)]
        pub(super) async fn connected_to(socket_path: &str) -> Self {
            Self {
                image_maintenance: Default::default(),
                active_images: Default::default(),
                image_last_used: Default::default(),
                socket_path: socket_path.to_string(),
                channel: connect(socket_path).await.unwrap(),
                semaphore: Arc::new(Semaphore::new(1)),
                slot_timeout_secs: 5,
                vmm: KataVmm::Qemu,
            }
        }

        pub fn vmm(&self) -> KataVmm {
            self.vmm
        }

        /// List every container currently registered in the `hot-box`
        /// namespace, returning each `(container_id, task_id_label)` pair.
        ///
        /// Used at worker startup to find containers leaked by a previous
        /// worker that died without cleaning up. The `task_id` is read from
        /// the `hot.dev/task-id` label set by `create_container`; older
        /// containers (predating that label) will report `None` and the
        /// caller can still force-cleanup the container.
        pub async fn list_orphan_containers(
            &self,
        ) -> ExecutorResult<Vec<(String, Option<String>)>> {
            let mut client = ContainersClient::new(self.channel.clone());
            let req = with_namespace!(ListContainersRequest { filters: vec![] }, NAMESPACE);
            let resp = client
                .list(req)
                .await
                .map_err(|e| ExecutorError::Other(format!("kata.list_containers: {e}")))?;

            let out = resp
                .into_inner()
                .containers
                .into_iter()
                .map(|c| {
                    let task_id = c.labels.get("hot.dev/task-id").cloned();
                    (c.id, task_id)
                })
                .collect();
            Ok(out)
        }

        /// Remove the box snapshots and the network state that no Container
        /// record references. Runs at worker startup after `cleanup_orphan`
        /// has reaped every container left by a previous worker and before any
        /// task is admitted, so no box can be between preparing its snapshot
        /// and creating its record. Best-effort: a listing failure skips the
        /// sweep, and each removal of a snapshot is bounded by
        /// `KATA_CLEANUP_STEP_TIMEOUT`.
        pub async fn remove_unrecorded(&self) {
            let records: std::collections::HashSet<String> = match tokio::time::timeout(
                ORPHAN_LIST_TIMEOUT,
                self.list_orphan_containers(),
            )
            .await
            {
                Ok(Ok(containers)) => containers.into_iter().map(|(id, _)| id).collect(),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "kata.orphans.unrecorded.list_containers_failed");
                    return;
                }
                Err(_) => {
                    tracing::warn!("kata.orphans.unrecorded.list_containers_timeout");
                    return;
                }
            };
            self.remove_orphan_snapshots(&records).await;
            crate::cni::cleanup_stale(&records).await;
        }

        /// The part of `remove_unrecorded` for snapshots
        /// (`is_orphan_box_snapshot`).
        async fn remove_orphan_snapshots(&self, records: &std::collections::HashSet<String>) {
            let mut snapshots = SnapshotsClient::new(self.channel.clone());
            let listed = tokio::time::timeout(ORPHAN_LIST_TIMEOUT, async {
                let req = with_namespace!(
                    snapshots::ListSnapshotsRequest {
                        snapshotter: SNAPSHOTTER.to_string(),
                        filters: vec![],
                    },
                    NAMESPACE
                );
                let mut stream = snapshots.list(req).await?.into_inner();
                let mut orphans = Vec::new();
                while let Some(page) = stream.message().await? {
                    orphans.extend(
                        page.info
                            .into_iter()
                            .filter(|info| {
                                is_orphan_box_snapshot(
                                    &info.name,
                                    info.kind == snapshots::Kind::Active as i32,
                                    info.labels.contains_key("containerd.io/gc.root"),
                                    records.contains(&info.name),
                                )
                            })
                            .map(|info| info.name),
                    );
                }
                Ok::<_, Status>(orphans)
            })
            .await;
            let orphans = match listed {
                Ok(Ok(orphans)) => orphans,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "kata.orphans.snapshots.list_failed");
                    return;
                }
                Err(_) => {
                    tracing::warn!("kata.orphans.snapshots.list_timeout");
                    return;
                }
            };
            if orphans.is_empty() {
                return;
            }

            tracing::warn!(
                count = orphans.len(),
                "kata.orphans.snapshots: removing box snapshots with no container record"
            );
            let [_, _, snapshot, _, _, _] = KATA_CLEANUP_STEP_ORDER;
            for key in &orphans {
                bounded_cleanup_step(key, snapshot, async {
                    let req = with_namespace!(
                        RemoveSnapshotRequest {
                            snapshotter: SNAPSHOTTER.to_string(),
                            key: key.clone(),
                        },
                        NAMESPACE
                    );
                    log_cleanup_outcome(key, snapshot, snapshots.remove(req).await);
                })
                .await;
            }
        }

        /// Force-clean a single container in the `hot-box` namespace:
        /// best-effort kill its task, then delete the task record, remove
        /// the devmapper snapshot, tear down CNI, delete the container
        /// record, and remove any leftover IO FIFOs.
        ///
        /// Safe to call on a container whose task has already exited or
        /// whose snapshot is missing — every step is best-effort and ignores
        /// "not found" errors. The container record stays if the task may still
        /// run (see `KATA_CLEANUP_STEP_ORDER`), so call this again then.
        ///
        /// Each step is individually bounded by `KATA_CLEANUP_STEP_TIMEOUT`:
        /// a step that wedges or fails logs the resource class it may have
        /// leaked and the sweep continues, so one stuck containerd gRPC call
        /// cannot consume the caller's outer envelope
        /// (`KATA_TIMEOUT_CLEANUP_ENVELOPE` in lib.rs) and abandon the
        /// remaining steps. Steps run in `KATA_CLEANUP_STEP_ORDER`: the
        /// snapshot and CNI network are reclaimed before the container
        /// record, so a sweep cut short is retried from the record at the
        /// next worker startup, and `remove_unrecorded` then catches what a
        /// failed step left behind.
        pub async fn cleanup_orphan(&self, container_id: &str, task_id: Option<&str>) {
            let network = network_id(container_id, task_id);
            self.cleanup_by_id(container_id, Some(&network)).await;
        }

        /// [`Self::cleanup`] of a box that only its ID is known of.
        async fn cleanup_by_id(&self, container_id: &str, cni_id: Option<&str>) -> bool {
            let stdout_fifo = format!("{}/{}-stdout.fifo", KATA_IO_DIR, container_id);
            let stderr_fifo = format!("{}/{}-stderr.fifo", KATA_IO_DIR, container_id);
            self.cleanup(
                &mut TasksClient::new(self.channel.clone()),
                &mut ContainersClient::new(self.channel.clone()),
                &mut SnapshotsClient::new(self.channel.clone()),
                container_id,
                Some((&stdout_fifo, &stderr_fifo)),
                cni_id,
            )
            .await
        }

        /// Best-effort cleanup after the caller's wall-clock timeout
        /// cancelled `execute` mid-flight. Dropping the execute future skips
        /// its internal cleanup, which would otherwise leak the microVM
        /// (shim + QEMU), devmapper snapshot, IO FIFOs, and CNI netns until
        /// worker restart — the orphan reaper can't reach a leaked shim
        /// because its parent is kata-containerd, not PID 1.
        ///
        /// The container ID is re-derived from the trace/task ID (see
        /// `container_id_for_trace`), and every setup-retry variant is
        /// swept since we can't know which attempt was in flight.
        ///
        /// Every step of every per-id sweep is bounded by
        /// `KATA_CLEANUP_STEP_TIMEOUT` and continues past failures (see
        /// `cleanup_orphan`), so the worst case — every step of every sweep
        /// timing out — is `kata_cleanup_worst_case()` (95s), which fits
        /// inside the caller's `KATA_TIMEOUT_CLEANUP_ENVELOPE` (120s) with
        /// margin. Even a fully wedged containerd therefore cannot make the
        /// envelope cancel this sweep before the leakiest steps (snapshot
        /// removal, CNI teardown) have been attempted for every id.
        pub async fn cleanup_after_timeout(&self, trace_id: &str, needs_network: bool) {
            let base = container_id_for_trace(Some(trace_id));
            self.cleanup_attempts(&base, needs_network).await;
        }

        /// Clean up after every attempt to set up the box `base`. They share
        /// one network, which goes last: any of them may still run.
        async fn cleanup_attempts(&self, base: &str, needs_network: bool) {
            let mut stopped = true;
            for attempt in 1..=MAX_SETUP_ATTEMPTS {
                let cid = if attempt == 1 {
                    base.to_string()
                } else {
                    retry_container_id(base, attempt)
                };
                stopped &= self.cleanup_by_id(&cid, None).await;
            }
            if needs_network {
                // It may also be there without a container.
                let [_, _, _, cni, _, _] = KATA_CLEANUP_STEP_ORDER;
                bounded_cleanup_step(base, cni, crate::cni::teardown(base, stopped)).await;
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn execute(
            &self,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            timeout_secs: u64,
            retry_pull_until: tokio::time::Instant,
            timings: &mut ContainerTimings,
            trace_id: Option<&str>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
            pre_start_hook: Option<PreStartHook>,
        ) -> ExecutorResult<ContainerOutput> {
            if !is_image_allowed(image) {
                return Err(ExecutorError::ImageNotAllowed(image.to_string()));
            }

            let slot_start = Instant::now();
            timings.slot_wait_started_at = Some(slot_start);
            let slot_result = tokio::time::timeout(
                std::time::Duration::from_secs(self.slot_timeout_secs),
                self.semaphore.acquire(),
            )
            .await;
            // Stamp the phase end on every resolution — success, closed
            // semaphore, and slot timeout alike — so the elapsed wait is
            // measured at the source and billing can exclude it even when
            // the task fails right here.
            timings.slot_wait_ms = slot_start.elapsed().as_millis() as i64;
            timings.slot_wait_ended_at = Some(Instant::now());
            let permit = match slot_result {
                Ok(Ok(permit)) => {
                    tracing::debug!(
                        trace_id = trace_id,
                        image = %image,
                        slot_wait_ms = timings.slot_wait_ms,
                        "kata.slot.acquired"
                    );
                    permit
                }
                Ok(Err(_)) => {
                    return Err(ExecutorError::Other("Semaphore closed unexpectedly".into()));
                }
                Err(_) => {
                    return Err(ExecutorError::SlotTimeout(self.slot_timeout_secs));
                }
            };

            let result = self
                .execute_inner(
                    image,
                    cmd,
                    env,
                    timeout_secs,
                    retry_pull_until,
                    timings,
                    trace_id,
                    limits,
                    extras,
                    pre_start_hook,
                )
                .await;

            drop(permit);
            result
        }

        #[allow(clippy::too_many_arguments)]
        async fn execute_inner(
            &self,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            timeout_secs: u64,
            retry_pull_until: tokio::time::Instant,
            timings: &mut ContainerTimings,
            trace_id: Option<&str>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
            pre_start_hook: Option<PreStartHook>,
        ) -> ExecutorResult<ContainerOutput> {
            let image = &normalize_image_ref(image);
            let _active_image = ActiveImage::new(&self.active_images, image);
            let container_id = container_id_for_trace(trace_id);

            let mut images = ImagesClient::new(self.channel.clone());
            let mut containers = ContainersClient::new(self.channel.clone());
            let mut tasks = TasksClient::new(self.channel.clone());
            let mut snapshots = SnapshotsClient::new(self.channel.clone());
            let mut content = ContentClient::new(self.channel.clone());

            let pull_start = Instant::now();
            timings.image_pull_started_at = Some(pull_start);
            // Counted in the pull phase, which is platform time, not the box's.
            if let Err(error) = wait_for_containerd(
                &self.channel,
                CONTAINERD_RESTART_WAIT,
                std::time::Duration::from_secs(1),
            )
            .await
            {
                timings.image_pull_ms = pull_start.elapsed().as_millis() as i64;
                timings.image_pull_ended_at = Some(Instant::now());
                return Err(error);
            }
            tracing::debug!(trace_id = trace_id, image = %image, "kata.image.pulling");
            let requested_disk_mb = limits
                .map_or(crate::box_limits::BoxLimits::DEFAULT_DISK_SIZE_MB, |l| {
                    l.disk_size_mb
                });
            let pull_result = self
                .ensure_image(
                    &mut images,
                    image,
                    extras.and_then(|e| e.registry_auth.clone()),
                    // /data is not in the pool: see `pool_admission_mb`.
                    crate::resource_budget::pool_admission_mb(requested_disk_mb),
                    retry_pull_until,
                )
                .await;
            // Stamp the phase end on success and mid-pull failure alike
            // (devmapper admission or the pull itself): the time already
            // spent is platform-owned either way and must be measurable
            // for the billing deduction.
            timings.image_pull_ms = pull_start.elapsed().as_millis() as i64;
            timings.image_pull_ended_at = Some(Instant::now());
            pull_result?;
            let runtime_start = Instant::now();

            let (chain_id, image_defaults) = self
                .get_image_chain_id(&mut images, &mut content, image)
                .await?;
            tracing::debug!(
                trace_id = trace_id,
                image = %image,
                chain_id = %chain_id,
                "kata.image.chain_id"
            );

            let rootfs = self
                .prepare_snapshot(&mut snapshots, &container_id, &chain_id)
                .await?;

            tracing::debug!(
                trace_id = trace_id,
                container_id = %container_id,
                image = %image,
                "kata.container.creating"
            );

            // Set up CNI networking if the task requires internet access.
            // This creates a netns with a veth pair + bridge so Kata's
            // tcfilter model can wire it into the VM.
            let needs_network = limits.is_some_and(|l| l.network);
            let mut netns_path = if needs_network {
                match crate::cni::setup(&container_id).await {
                    Ok(path) => {
                        tracing::debug!(
                            trace_id = trace_id,
                            container_id = %container_id,
                            netns = %path,
                            "kata.cni.setup.ok"
                        );
                        Some(path)
                    }
                    Err(e) => {
                        tracing::error!(
                            trace_id = trace_id,
                            container_id = %container_id,
                            error = %e,
                            "kata.cni.setup.failed"
                        );
                        self.cleanup(
                            &mut tasks,
                            &mut containers,
                            &mut snapshots,
                            &container_id,
                            None,
                            None,
                        )
                        .await;
                        return Err(ExecutorError::Start(format!(
                            "public-only network setup failed: {e}"
                        )));
                    }
                }
            } else {
                None
            };

            // See MAX_SETUP_ATTEMPTS for why setup retries use a fresh
            // container ID on each attempt.
            let setup_result: ExecutorResult<(String, String, String)> = async {
                let mut last_err = None;
                for attempt in 1..=MAX_SETUP_ATTEMPTS {
                    let cid = if attempt == 1 {
                        container_id.clone()
                    } else {
                        retry_container_id(&container_id, attempt)
                    };

                    let attempt_rootfs = if attempt == 1 {
                        rootfs.clone()
                    } else {
                        tracing::warn!(
                            container_id = %cid,
                            prev_container_id = %container_id,
                            attempt = attempt,
                            error = %last_err.as_ref().unwrap(),
                            "kata.setup_retry with fresh container ID"
                        );
                        self.prepare_snapshot(&mut snapshots, &cid, &chain_id)
                            .await?
                    };

                    self.create_container(
                        &mut containers,
                        &cid,
                        image,
                        cmd.clone(),
                        env.clone(),
                        limits,
                        extras,
                        netns_path.as_deref(),
                        &image_defaults,
                        &attempt_rootfs,
                        trace_id,
                    )
                    .await?;

                    let fifos = self.create_io_fifos(&cid).await?;

                    match self
                        .create_task(&mut tasks, &cid, &attempt_rootfs, &fifos.0, &fifos.1)
                        .await
                    {
                        Ok(()) => {
                            if attempt > 1 {
                                // Make recovery quantifiable: the per-attempt warn
                                // above shows failures, this shows how many boots
                                // ultimately needed a retry to succeed.
                                tracing::info!(
                                    trace_id = trace_id,
                                    container_id = %cid,
                                    attempts = attempt,
                                    "kata.setup_recovered after retry with fresh container ID"
                                );
                            }
                            return Ok((cid, fifos.0, fifos.1));
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            let is_transient = msg.contains("no such file or directory")
                                || msg.contains("not found");

                            let cleaned = self.cleanup(
                                &mut tasks,
                                &mut containers,
                                &mut snapshots,
                                &cid,
                                Some((&fifos.0, &fifos.1)),
                                if needs_network && netns_path.is_some() {
                                    Some(container_id.as_str())
                                } else {
                                    None
                                },
                            );
                            let stopped = cleaned.await;
                            if stopped {
                                Self::remove_kata_state(&cid).await;
                            }
                            if needs_network {
                                netns_path = None;
                            }

                            // Another attempt would take over the network of
                            // one that may still run.
                            if is_transient && stopped && attempt < MAX_SETUP_ATTEMPTS {
                                // Recreate the CNI netns only when another attempt
                                // will actually run — never on a terminal error or
                                // final attempt.
                                if needs_network {
                                    match crate::cni::setup(&container_id).await {
                                        Ok(path) => {
                                            tracing::debug!(
                                                container_id = %container_id,
                                                attempt = attempt,
                                                netns = %path,
                                                "kata.cni.retry_setup.ok"
                                            );
                                            netns_path = Some(path);
                                        }
                                        Err(e2) => {
                                            tracing::error!(
                                                container_id = %container_id,
                                                error = %e2,
                                                "kata.cni.retry_setup.failed"
                                            );
                                            return Err(ExecutorError::Start(format!(
                                                "public-only network retry setup failed: {e2}"
                                            )));
                                        }
                                    }
                                }
                                let delay =
                                    std::time::Duration::from_millis(500 * 2u64.pow(attempt - 1));
                                tokio::time::sleep(delay).await;
                                last_err = Some(e);
                                continue;
                            }
                            return Err(e);
                        }
                    }
                }
                Err(last_err.unwrap())
            }
            .await;

            // Save the original container_id for CNI teardown — the retry
            // loop may produce a different cid for containerd, but the netns
            // is always keyed by the original one.
            let cni_container_id = container_id.clone();
            let cni_id = needs_network.then_some(cni_container_id.as_str());

            let (container_id, stdout_fifo, stderr_fifo) = match setup_result {
                Ok(result) => result,
                Err(e) => {
                    self.cleanup_attempts(&container_id, needs_network).await;
                    return Err(e);
                }
            };

            if let Some(hook) = pre_start_hook {
                let vsock_setup = match self.vmm {
                    KataVmm::Qemu => VsockSetup::AfVsock,
                    KataVmm::Firecracker => {
                        let vsock_path = std::path::PathBuf::from(format!(
                            "{}/{}/root/kata.hvsock",
                            KATA_VC_DIR, container_id
                        ));
                        if let Some(parent) = vsock_path.parent()
                            && let Err(e) = tokio::fs::create_dir_all(parent).await
                        {
                            self.cleanup(
                                &mut tasks,
                                &mut containers,
                                &mut snapshots,
                                &container_id,
                                Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                                cni_id,
                            )
                            .await;
                            return Err(ExecutorError::Other(format!(
                                "failed to create vsock dir {}: {}",
                                parent.display(),
                                e
                            )));
                        }
                        VsockSetup::HybridUds { path: vsock_path }
                    }
                };

                if let Err(e) = hook(vsock_setup).await {
                    self.cleanup(
                        &mut tasks,
                        &mut containers,
                        &mut snapshots,
                        &container_id,
                        Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                        cni_id,
                    )
                    .await;
                    return Err(ExecutorError::Other(format!("pre-start hook failed: {e}")));
                }

                if self.vmm == KataVmm::Firecracker {
                    let vsock_path = std::path::PathBuf::from(format!(
                        "{}/{}/root/kata.hvsock",
                        KATA_VC_DIR, container_id
                    ));
                    for attempt in 1..=50u32 {
                        if vsock_path.exists() {
                            break;
                        }
                        if attempt == 50 {
                            self.cleanup(
                                &mut tasks,
                                &mut containers,
                                &mut snapshots,
                                &container_id,
                                Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                                cni_id,
                            )
                            .await;
                            return Err(ExecutorError::Other(format!(
                                "VM vsock {} did not appear after 5s — VM may have failed to boot",
                                vsock_path.display()
                            )));
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }

            // Open FIFO read side BEFORE starting the task. The containerd
            // shim opens the write side during create_task, so the blocking
            // File::open() calls in from_fifos resolve once create_task
            // completes. Starting the accumulator before start_task ensures
            // we capture all output from the first byte — otherwise data
            // written before our reader opens is lost (FIFOs don't buffer
            // without a reader).
            let accumulator = LogAccumulator::from_fifos(stdout_fifo.clone(), stderr_fifo.clone());

            if let Err(e) = self.start_task(&mut tasks, &container_id).await {
                self.cleanup(
                    &mut tasks,
                    &mut containers,
                    &mut snapshots,
                    &container_id,
                    Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                    cni_id,
                )
                .await;
                return Err(e);
            }

            timings.runtime_start_ms = runtime_start.elapsed().as_millis() as i64;
            timings.workload_started_at = Some(chrono::Utc::now());
            let exec_start = Instant::now();

            tracing::debug!(
                trace_id = trace_id,
                container_id = %container_id,
                "kata.container.started"
            );

            let wait_result = tokio::time::timeout(
                std::time::Duration::from_secs(timeout_secs),
                self.wait_task(&mut tasks, &container_id),
            )
            .await;

            // Stamp the workload end the moment the wait resolves (or the
            // internal timeout fires, below) — everything after this point
            // (log finalize, kill, container/snapshot/CNI cleanup) is
            // executor-internal teardown that must not be billed.
            let exit_code = match wait_result {
                Ok(Ok(code)) => {
                    timings.workload_ended_at = Some(Instant::now());
                    timings.execution_ms = exec_start.elapsed().as_millis() as i64;
                    code
                }
                Ok(Err(e)) => {
                    timings.workload_ended_at = Some(Instant::now());
                    self.cleanup(
                        &mut tasks,
                        &mut containers,
                        &mut snapshots,
                        &container_id,
                        Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                        cni_id,
                    )
                    .await;
                    return Err(e);
                }
                Err(_) => {
                    timings.workload_ended_at = Some(Instant::now());
                    timings.execution_ms = exec_start.elapsed().as_millis() as i64;
                    let logs_start = Instant::now();
                    let (stdout, stderr) = accumulator.snapshot().await;
                    timings.logs_collect_ms = logs_start.elapsed().as_millis() as i64;

                    tracing::warn!(
                        trace_id = trace_id,
                        container_id = %container_id,
                        timeout_secs = timeout_secs,
                        "kata.container.timeout"
                    );
                    self.cleanup(
                        &mut tasks,
                        &mut containers,
                        &mut snapshots,
                        &container_id,
                        Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                        cni_id,
                    )
                    .await;
                    return Ok(ContainerOutput {
                        exit_code: -1,
                        stdout,
                        stderr,
                        container_id,
                        timed_out: true,
                        oom_killed: false,
                    });
                }
            };

            let logs_start = Instant::now();
            let (stdout, stderr) = accumulator.finalize().await;
            timings.logs_collect_ms = logs_start.elapsed().as_millis() as i64;

            self.cleanup(
                &mut tasks,
                &mut containers,
                &mut snapshots,
                &container_id,
                Some((stdout_fifo.as_str(), stderr_fifo.as_str())),
                cni_id,
            )
            .await;

            let oom_killed = exit_code == 137;

            tracing::debug!(
                trace_id = trace_id,
                container_id = %container_id,
                exit_code = exit_code,
                oom_killed = oom_killed,
                execution_ms = timings.execution_ms,
                "kata.container.completed"
            );

            Ok(ContainerOutput {
                exit_code,
                stdout,
                stderr,
                container_id,
                timed_out: false,
                oom_killed,
            })
        }

        async fn reclaim_image_space(
            &self,
            client: &mut ImagesClient<Channel>,
            current: &str,
            required_mb: u64,
        ) -> ExecutorResult<()> {
            let max_cached_images =
                hot::lang::runtime::limits::operational_limit("HOT_BOX_MAX_CACHED_IMAGES", 128);
            let images = client
                .list(with_namespace!(
                    ListImagesRequest { filters: vec![] },
                    NAMESPACE
                ))
                .await
                .map_err(|e| ExecutorError::ImagePull(format!("list cached images: {e}")))?
                .into_inner()
                .images;
            let containers = ContainersClient::new(self.channel.clone())
                .list(with_namespace!(
                    ListContainersRequest { filters: vec![] },
                    NAMESPACE
                ))
                .await
                .map_err(|e| ExecutorError::ImagePull(format!("list image users: {e}")))?
                .into_inner()
                .containers;
            let in_use: std::collections::HashSet<_> = containers
                .into_iter()
                .map(|container| container.image)
                .collect();
            let active: std::collections::HashSet<_> =
                self.active_images.lock().keys().cloned().collect();
            let last_used = self.image_last_used.lock().clone();
            let mut total = images.len();
            let already_cached = images.iter().any(|image| image.name == current);
            let mut candidates: Vec<_> = images
                .into_iter()
                .filter(|image| {
                    image.name != current
                        && !in_use.contains(&image.name)
                        && !active.contains(&image.name)
                })
                .collect();
            candidates.sort_by_key(|image| {
                last_used
                    .get(&image.name)
                    .copied()
                    .unwrap_or_else(|| image.updated_at.as_ref().map_or(0, |at| at.seconds))
            });
            for image in candidates {
                if total < max_cached_images
                    && ensure_devmapper_capacity(required_mb).await.is_ok()
                    && content_available_mb().await? >= DEVMAPPER_MIN_FREE_RESERVE_MB
                {
                    break;
                }
                let name = image.name;
                client
                    .delete(with_namespace!(
                        DeleteImageRequest {
                            name: name.clone(),
                            sync: true,
                            target: image.target
                        },
                        NAMESPACE
                    ))
                    .await
                    .map_err(|e| {
                        ExecutorError::ImagePull(format!("evict unused image {name}: {e}"))
                    })?;
                total -= 1;
                self.image_last_used.lock().remove(&name);
                tracing::info!(image = %name, "Evicted least-recently-used idle box image");
            }
            ensure_devmapper_capacity(required_mb).await?;
            if content_available_mb().await? < DEVMAPPER_MIN_FREE_RESERVE_MB {
                return Err(ExecutorError::ImagePull(
                    "Container content store is below its free-space reserve".to_string(),
                ));
            }
            if total >= max_cached_images && !already_cached {
                return Err(ExecutorError::ImagePull(
                    "Image cache is full of images still in use".to_string(),
                ));
            }
            Ok(())
        }

        async fn ensure_image(
            &self,
            client: &mut ImagesClient<Channel>,
            image: &str,
            registry_auth: Option<Arc<RegistryCredential>>,
            required_mb: u64,
            retry_until: tokio::time::Instant,
        ) -> ExecutorResult<()> {
            // Serialize eviction decisions and deletes only. Pulls run concurrently;
            // ActiveImage protects them through container registration.
            {
                let _maintenance = self.image_maintenance.lock().await;
                self.reclaim_image_space(client, image, required_mb).await?;
            }
            let pull = pull_with_hub_retry(image, retry_until, || async {
                if let Some(auth) = registry_auth.clone() {
                    return pull_with_registry_auth(self.channel.clone(), image, auth, SNAPSHOTTER)
                        .await;
                }
                // `--local` keeps the pull in `ctr` itself, as 1.7's `ctr` did.
                // The 2.x default pulls through the daemon's Transfer service,
                // which unpacks only into the platforms its config lists.
                let output = tokio::process::Command::new("ctr")
                    .args([
                        "--address",
                        self.socket_path.as_str(),
                        "-n",
                        NAMESPACE,
                        "images",
                        "pull",
                        "--local",
                        "--snapshotter",
                        SNAPSHOTTER,
                        "--",
                        image,
                    ])
                    .kill_on_drop(true)
                    .output()
                    .await
                    .map_err(|e| ExecutorError::ImagePull(e.to_string()))?;
                if !output.status.success() {
                    return Err(ExecutorError::ImagePull(
                        String::from_utf8_lossy(&output.stderr).to_string(),
                    ));
                }
                Ok(())
            });
            tokio::pin!(pull);
            let mut poll = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                tokio::select! {
                    result = &mut pull => { result?; break; }
                    _ = poll.tick() => {
                        ensure_devmapper_capacity(required_mb).await?;
                        let free = content_available_mb().await?;
                        if free < DEVMAPPER_MIN_FREE_RESERVE_MB {
                            return Err(ExecutorError::ImagePull("Content store is below its free-space reserve".to_string()));
                        }
                        // This is a shared store: growth includes other concurrent
                        // pulls, so it cannot enforce an individual image's budget.
                        // Per-image compressed sizes are checked from its manifest.
                    }
                }
            }
            ensure_devmapper_capacity(required_mb).await?;
            self.image_last_used
                .lock()
                .insert(image.to_string(), chrono::Utc::now().timestamp());
            Ok(())
        }

        /// Get the OCI chain ID for an image's topmost layer and the image's
        /// embedded environment variables (from `config.config.Env`).
        ///
        /// Reads the image manifest and config from the containerd content store,
        /// extracts the diff IDs, and computes the chain ID per the OCI spec.
        async fn get_image_chain_id(
            &self,
            images: &mut ImagesClient<Channel>,
            content: &mut ContentClient<Channel>,
            image: &str,
        ) -> ExecutorResult<(String, ImageDefaults)> {
            let get_req = with_namespace!(
                GetImageRequest {
                    name: image.to_string(),
                },
                NAMESPACE
            );
            let image_resp = images
                .get(get_req)
                .await
                .map_err(|e| ExecutorError::Create(format!("get image: {e}")))?;
            let image_info = image_resp
                .into_inner()
                .image
                .ok_or_else(|| ExecutorError::Create("image not found in response".into()))?;
            let target = image_info
                .target
                .ok_or_else(|| ExecutorError::Create("image has no target descriptor".into()))?;

            let manifest_data = self.read_content(content, &target.digest).await?;
            let manifest: serde_json::Value = serde_json::from_slice(&manifest_data)
                .map_err(|e| ExecutorError::Create(format!("parse manifest: {e}")))?;

            if let Err(refused) = check_image_manifest_size(&manifest) {
                self.discard_refused_image(images, image, &target).await;
                return Err(refused);
            }
            // Handle manifest list (multi-platform images) vs single manifest
            let config_digest = if manifest.get("manifests").is_some() {
                let manifests = manifest["manifests"]
                    .as_array()
                    .ok_or_else(|| ExecutorError::Create("invalid manifest list".into()))?;
                let architecture = match std::env::consts::ARCH {
                    "x86_64" => "amd64",
                    "aarch64" => "arm64",
                    other => other,
                };
                let platform_manifest = manifests
                    .iter()
                    .find(|m| {
                        m["platform"]["architecture"].as_str() == Some(architecture)
                            && m["platform"]["os"].as_str() == Some("linux")
                    })
                    .ok_or_else(|| {
                        ExecutorError::ImageConfig(format!(
                            "Image '{image}' has no variant for this worker's platform \
                             (linux/{architecture})"
                        ))
                    })?;
                let inner_digest = platform_manifest["digest"]
                    .as_str()
                    .ok_or_else(|| ExecutorError::Create("manifest has no digest".into()))?;
                let inner_data = self.read_content(content, inner_digest).await?;
                let inner: serde_json::Value = serde_json::from_slice(&inner_data)
                    .map_err(|e| ExecutorError::Create(format!("parse platform manifest: {e}")))?;
                if let Err(refused) = check_image_manifest_size(&inner) {
                    self.discard_refused_image(images, image, &target).await;
                    return Err(refused);
                }
                inner["config"]["digest"]
                    .as_str()
                    .ok_or_else(|| ExecutorError::Create("manifest has no config digest".into()))?
                    .to_string()
            } else {
                manifest["config"]["digest"]
                    .as_str()
                    .ok_or_else(|| ExecutorError::Create("manifest has no config digest".into()))?
                    .to_string()
            };

            let config_data = self.read_content(content, &config_digest).await?;
            let config: serde_json::Value = serde_json::from_slice(&config_data)
                .map_err(|e| ExecutorError::Create(format!("parse image config: {e}")))?;

            let diff_ids: Vec<String> = config["rootfs"]["diff_ids"]
                .as_array()
                .ok_or_else(|| ExecutorError::Create("config has no rootfs.diff_ids".into()))?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();

            if diff_ids.is_empty() {
                return Err(ExecutorError::Create("image has no layers".into()));
            }

            let defaults = ImageDefaults::from_config(&config["config"])?;
            Ok((compute_chain_id(&diff_ids), defaults))
        }

        /// Drop an image its size refuses, so it doesn't hold cache space every
        /// later task of it would be refused too. Its layers are known only once
        /// pulled: the pull path doesn't see the manifest first. An image
        /// another task or container is using stays.
        async fn discard_refused_image(
            &self,
            images: &mut ImagesClient<Channel>,
            image: &str,
            target: &containerd_client::types::Descriptor,
        ) {
            let _maintenance = self.image_maintenance.lock().await;
            if self.active_images.lock().get(image).copied().unwrap_or(0) > 1 {
                return;
            }
            let in_use = match ContainersClient::new(self.channel.clone())
                .list(with_namespace!(
                    ListContainersRequest { filters: vec![] },
                    NAMESPACE
                ))
                .await
            {
                Ok(response) => response
                    .into_inner()
                    .containers
                    .iter()
                    .any(|container| container.image == image),
                Err(error) => {
                    tracing::warn!(image, %error, "Kept a refused box image: can't list its users");
                    return;
                }
            };
            if in_use {
                return;
            }
            match images
                .delete(with_namespace!(
                    DeleteImageRequest {
                        name: image.to_string(),
                        sync: true,
                        target: Some(target.clone()),
                    },
                    NAMESPACE
                ))
                .await
            {
                Ok(_) => {
                    self.image_last_used.lock().remove(image);
                    tracing::info!(image, "Removed a box image over the size limit");
                }
                Err(error) => {
                    tracing::warn!(image, %error, "Could not remove a box image over the size limit")
                }
            }
        }

        async fn read_content(
            &self,
            client: &mut ContentClient<Channel>,
            digest: &str,
        ) -> ExecutorResult<Vec<u8>> {
            let req = with_namespace!(
                ReadContentRequest {
                    digest: digest.to_string(),
                    ..Default::default()
                },
                NAMESPACE
            );
            let response = client
                .read(req)
                .await
                .map_err(|e| ExecutorError::Create(format!("read content {digest}: {e}")))?;
            let mut data = Vec::new();
            let mut stream = response.into_inner();
            while let Some(chunk) = stream
                .message()
                .await
                .map_err(|e| ExecutorError::Create(format!("read content stream: {e}")))?
            {
                if chunk.data.len() > (4 * 1024 * 1024usize).saturating_sub(data.len()) {
                    return Err(ExecutorError::Create(
                        "Image metadata exceeds 4 MiB limit".to_string(),
                    ));
                }
                data.extend_from_slice(&chunk.data);
            }
            Ok(data)
        }

        /// Prepare a writable snapshot for the container, returning the rootfs mounts.
        async fn prepare_snapshot(
            &self,
            snapshots: &mut SnapshotsClient<Channel>,
            container_id: &str,
            parent_chain_id: &str,
        ) -> ExecutorResult<Vec<containerd_client::types::Mount>> {
            let req = with_namespace!(
                PrepareSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_string(),
                    key: container_id.to_string(),
                    parent: parent_chain_id.to_string(),
                    labels: box_snapshot_labels(),
                },
                NAMESPACE
            );
            let resp = match snapshots.prepare(req).await {
                Ok(response) => response,
                Err(e) => {
                    let cleanup_req = with_namespace!(
                        RemoveSnapshotRequest {
                            snapshotter: SNAPSHOTTER.to_string(),
                            key: container_id.to_string(),
                        },
                        NAMESPACE
                    );
                    snapshots.remove(cleanup_req).await.ok();
                    return Err(ExecutorError::Create(format!("prepare snapshot: {e}")));
                }
            };
            Ok(resp.into_inner().mounts)
        }

        #[allow(clippy::too_many_arguments)]
        async fn create_container(
            &self,
            client: &mut ContainersClient<Channel>,
            id: &str,
            image: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
            netns_path: Option<&str>,
            image_defaults: &ImageDefaults,
            rootfs: &[containerd_client::types::Mount],
            task_id: Option<&str>,
        ) -> ExecutorResult<()> {
            let hotbox = kata_hotbox_source(IN_HOST_MOUNTS, INSTALLED_HOTBOX, BAKED_HOTBOX).await?;
            tracing::debug!(container_id = id, hotbox, "kata.hotbox.source");
            let args = image_defaults.args(
                cmd.as_deref(),
                extras.and_then(|extra| extra.entrypoint.as_deref()),
            )?;
            let mut spec = self.build_spec(
                id,
                Some(args),
                env,
                limits,
                extras,
                netns_path,
                &image_defaults.env,
                hotbox,
            );
            spec["process"]["cwd"] = serde_json::json!(image_defaults.working_dir);
            if extras.is_some_and(|extra| extra.writable_rootfs) && !image_defaults.user.is_empty()
            {
                // Skip host-side read-only snapshot mount when USER is already
                // a fully numeric `uid:gid` pair (no /etc/passwd or /etc/group
                // lookup needed).
                let (uid, gid, additional) = if let Some((u, g)) = image_defaults
                    .user
                    .split_once(':')
                    .and_then(|(u, g)| Some((u.parse::<u32>().ok()?, g.parse::<u32>().ok()?)))
                {
                    (u, g, Vec::new())
                } else {
                    let (passwd, groups) = read_image_accounts(rootfs).await?;
                    image_user_ids(&image_defaults.user, &passwd, &groups)?
                };
                spec["process"]["user"] =
                    serde_json::json!({"uid": uid, "gid": gid, "additionalGids": additional});
            }
            let spec_json =
                serde_json::to_vec(&spec).map_err(|e| ExecutorError::Create(e.to_string()))?;

            // Tag the containerd container with `hot.dev/managed-by` and the
            // originating task UUID. Used by `list_orphan_containers` at
            // worker startup so a fresh worker can clean up containers left
            // behind by a previous worker that died abruptly.
            let mut labels = std::collections::HashMap::new();
            labels.insert(
                "hot.dev/managed-by".to_string(),
                "hot-task-worker".to_string(),
            );
            if let Some(tid) = task_id {
                labels.insert("hot.dev/task-id".to_string(), tid.to_string());
            }

            let container = Container {
                id: id.to_string(),
                labels,
                image: image.to_string(),
                snapshotter: SNAPSHOTTER.to_string(),
                snapshot_key: id.to_string(),
                runtime: Some(containerd_client::services::v1::container::Runtime {
                    name: match self.vmm {
                        KataVmm::Qemu => "io.containerd.kata.v2",
                        KataVmm::Firecracker => "io.containerd.kata-fc.v2",
                    }
                    .to_string(),
                    options: None,
                }),
                spec: Some(prost_types::Any {
                    type_url: "types.containerd.io/opencontainers/runtime-spec/1/Spec".to_string(),
                    value: spec_json,
                }),
                ..Default::default()
            };

            let req = with_namespace!(
                CreateContainerRequest {
                    container: Some(container),
                },
                NAMESPACE
            );

            client
                .create(req)
                .await
                .map_err(|e| ExecutorError::Create(e.to_string()))?;

            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn build_spec(
            &self,
            container_id: &str,
            cmd: Option<Vec<String>>,
            env: Option<Vec<String>>,
            limits: Option<&crate::box_limits::BoxLimits>,
            extras: Option<&ContainerExtras>,
            netns_path: Option<&str>,
            image_env: &[String],
            hotbox_source: &str,
        ) -> serde_json::Value {
            // Start with the image's embedded ENV, then overlay user/extras env.
            // User-provided vars win over image vars for the same key.
            let mut env_vec: Vec<String> = image_env.to_vec();
            if let Some(user_env) = env {
                for var in &user_env {
                    if let Some(key) = var.split('=').next() {
                        env_vec.retain(|e| e.split('=').next() != Some(key));
                    }
                }
                env_vec.extend(user_env);
            }
            if let Some(ext) = extras {
                for var in &ext.extra_env {
                    if let Some(key) = var.split('=').next() {
                        env_vec.retain(|e| e.split('=').next() != Some(key));
                    }
                }
                env_vec.extend(ext.extra_env.iter().cloned());
                if !ext.binds.is_empty() {
                    tracing::warn!(
                        bind_count = ext.binds.len(),
                        "Kata: ignoring host bind mounts (not supported for microVMs)"
                    );
                }
            }
            if !env_vec.iter().any(|v| v.starts_with("PATH=")) {
                env_vec.push(
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                );
            }

            let memory_bytes = limits.map_or(
                (crate::box_limits::BoxLimits::DEFAULT_MEMORY_MB * 1024 * 1024) as i64,
                |l| (l.memory_mb * 1024 * 1024) as i64,
            );
            let cpu_quota = limits.map_or(
                crate::box_limits::BoxLimits::DEFAULT_CPU_QUOTA as i64,
                |l| l.cpu_quota as i64,
            );
            let tmp_size_mb = limits
                .map_or(crate::box_limits::BoxLimits::DEFAULT_TMP_SIZE_MB, |l| {
                    l.tmp_size_mb
                });

            let writable = extras.is_some_and(|e| e.writable_rootfs);

            // Match Docker's security model: writable containers run as root
            // with capabilities (needed for apk add, apt install, etc.);
            // read-only containers run as nobody with all caps dropped.
            let (uid, gid) = if writable { (0, 0) } else { (65534, 65534) };

            let capabilities = if writable {
                serde_json::json!({
                    "bounding": ["CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_FOWNER",
                                 "CAP_FSETID", "CAP_SETGID", "CAP_SETUID",
                                 "CAP_NET_BIND_SERVICE",
                                 "CAP_SYS_CHROOT", "CAP_MKNOD", "CAP_KILL"],
                    "effective": ["CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_FOWNER",
                                  "CAP_FSETID", "CAP_SETGID", "CAP_SETUID",
                                  "CAP_NET_BIND_SERVICE",
                                  "CAP_SYS_CHROOT", "CAP_MKNOD", "CAP_KILL"],
                    "inheritable": [],
                    "permitted": ["CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_FOWNER",
                                  "CAP_FSETID", "CAP_SETGID", "CAP_SETUID",
                                  "CAP_NET_BIND_SERVICE",
                                  "CAP_SYS_CHROOT", "CAP_MKNOD", "CAP_KILL"],
                    "ambient": []
                })
            } else {
                serde_json::json!({
                    "bounding": [],
                    "effective": [],
                    "inheritable": [],
                    "permitted": [],
                    "ambient": []
                })
            };

            let mut namespaces = vec![
                serde_json::json!({ "type": "pid" }),
                serde_json::json!({ "type": "ipc" }),
                serde_json::json!({ "type": "uts" }),
                serde_json::json!({ "type": "mount" }),
            ];
            if let Some(path) = netns_path {
                namespaces.push(serde_json::json!({ "type": "network", "path": path }));
            } else {
                namespaces.push(serde_json::json!({ "type": "network" }));
            }

            let mut mounts = vec![
                serde_json::json!({
                    "destination": "/proc",
                    "type": "proc",
                    "source": "proc",
                    "options": ["nosuid", "nodev", "noexec"]
                }),
                serde_json::json!({
                    "destination": "/dev",
                    "type": "tmpfs",
                    "source": "tmpfs",
                    "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]
                }),
                serde_json::json!({
                    "destination": "/dev/pts",
                    "type": "devpts",
                    "source": "devpts",
                    "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"]
                }),
                serde_json::json!({
                    "destination": "/dev/shm",
                    "type": "tmpfs",
                    "source": "shm",
                    "options": ["nosuid", "noexec", "nodev", "mode=1777",
                                format!("size={}k", if writable { 262144 } else { 65536 })]
                }),
                serde_json::json!({
                    "destination": "/sys",
                    "type": "sysfs",
                    "source": "sysfs",
                    "options": ["nosuid", "noexec", "nodev", "ro"]
                }),
                serde_json::json!({
                    "destination": "/tmp",
                    "type": "tmpfs",
                    "source": "tmpfs",
                    "options": ["nosuid", "nodev", format!("size={}m", tmp_size_mb)]
                }),
                serde_json::json!({
                    "destination": "/etc/resolv.conf",
                    "type": "bind",
                    "source": crate::cni::RESOLV_CONF_HOST_PATH,
                    "options": ["rbind", "ro"]
                }),
            ];

            if let Some(ext) = extras
                && let Some(ref dvp) = ext.data_volume_path
            {
                mounts.push(serde_json::json!({
                    "destination": "/data",
                    "type": "bind",
                    "source": dvp,
                    "options": ["rbind", "rw"]
                }));
            }

            mounts.push(kata_hotbox_mount(hotbox_source));

            serde_json::json!({
                "ociVersion": "1.0.0",
                "process": {
                    "terminal": false,
                    "user": { "uid": uid, "gid": gid },
                    "args": cmd.unwrap_or_else(|| vec!["/bin/sh".to_string()]),
                    "env": env_vec,
                    "cwd": "/",
                    "capabilities": capabilities,
                    "noNewPrivileges": !writable
                },
                "root": {
                    "path": "rootfs",
                    "readonly": kata_root_readonly(writable)
                },
                "linux": {
                    "resources": {
                        "memory": { "limit": memory_bytes },
                        "cpu": { "quota": cpu_quota, "period": 100000 },
                        "pids": { "limit": if writable { 512 } else { 100 } }
                    },
                    "cgroupsPath": kata_cgroups_path(container_id),
                    "namespaces": namespaces
                },
                "mounts": mounts,
                "annotations": kata_annotations(netns_path)
            })
        }

        async fn create_task(
            &self,
            client: &mut TasksClient<Channel>,
            container_id: &str,
            rootfs: &[containerd_client::types::Mount],
            stdout_fifo: &str,
            stderr_fifo: &str,
        ) -> ExecutorResult<()> {
            let req = with_namespace!(
                CreateTaskRequest {
                    container_id: container_id.to_string(),
                    rootfs: rootfs.to_vec(),
                    stdout: stdout_fifo.to_string(),
                    stderr: stderr_fifo.to_string(),
                    ..Default::default()
                },
                NAMESPACE
            );

            client
                .create(req)
                .await
                .map_err(|e| ExecutorError::Start(e.to_string()))?;

            Ok(())
        }

        async fn start_task(
            &self,
            client: &mut TasksClient<Channel>,
            container_id: &str,
        ) -> ExecutorResult<()> {
            let req = with_namespace!(
                StartRequest {
                    container_id: container_id.to_string(),
                    ..Default::default()
                },
                NAMESPACE
            );

            client
                .start(req)
                .await
                .map_err(|e| ExecutorError::Start(e.to_string()))?;

            Ok(())
        }

        async fn wait_task(
            &self,
            client: &mut TasksClient<Channel>,
            container_id: &str,
        ) -> ExecutorResult<i64> {
            let req = with_namespace!(
                WaitRequest {
                    container_id: container_id.to_string(),
                    ..Default::default()
                },
                NAMESPACE
            );

            let response = client
                .wait(req)
                .await
                .map_err(|e| ExecutorError::Other(e.to_string()))?;

            Ok(response.into_inner().exit_status as i64)
        }

        /// Remove what Kata itself may leave of a box that could not be set up
        /// and has stopped.
        async fn remove_kata_state(container_id: &str) {
            // Kata's Go runtime, on older host images, keeps a sandbox in
            // /run/vc, which the worker has bound.
            for dir in &[
                format!("/run/vc/sbs/{container_id}"),
                format!("/run/vc/vm/{container_id}"),
                format!("/run/kata-containers/shared/sandboxes/{container_id}"),
            ] {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
            // Its Rust runtime keeps one in /run/kata on the host, reached
            // through PID 1's mounts, as hotbox is. Bounded, as a cleanup step
            // is, and never into a mount left below it, such as a box's /data.
            let _ = tokio::time::timeout(
                KATA_CLEANUP_STEP_TIMEOUT,
                tokio::process::Command::new(IN_HOST_MOUNTS[0])
                    .args(&IN_HOST_MOUNTS[1..])
                    .args([
                        "rm",
                        "-rf",
                        "--one-file-system",
                        "--",
                        &format!("/run/kata/{container_id}"),
                    ])
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
        }

        /// One sweep over what a box holds, in `KATA_CLEANUP_STEP_ORDER`.
        /// Returns whether the box counts as stopped. If it doesn't, all that
        /// it may still use stays, but for its network.
        async fn cleanup(
            &self,
            tasks: &mut TasksClient<Channel>,
            containers: &mut ContainersClient<Channel>,
            snapshots: &mut SnapshotsClient<Channel>,
            container_id: &str,
            io_fifos: Option<(&str, &str)>,
            cni_id: Option<&str>,
        ) -> bool {
            let [
                kill,
                task_record,
                snapshot,
                cni,
                container_record,
                io_fifos_step,
            ] = KATA_CLEANUP_STEP_ORDER;

            bounded_cleanup_step(container_id, kill, async {
                let kill_req = with_namespace!(
                    KillRequest {
                        container_id: container_id.to_string(),
                        signal: 9,
                        ..Default::default()
                    },
                    NAMESPACE
                );
                log_cleanup_outcome(container_id, kill, tasks.kill(kill_req).await);
            })
            .await;

            let mut stopped = false;
            bounded_cleanup_step(container_id, task_record, async {
                let task_req = with_namespace!(
                    DeleteTaskRequest {
                        container_id: container_id.to_string(),
                    },
                    NAMESPACE
                );
                let deleted = tasks.delete(task_req).await;
                stopped = log_cleanup_outcome(container_id, task_record, deleted);
            })
            .await;

            if stopped {
                bounded_cleanup_step(container_id, snapshot, async {
                    let snap_req = with_namespace!(
                        RemoveSnapshotRequest {
                            snapshotter: SNAPSHOTTER.to_string(),
                            key: container_id.to_string(),
                        },
                        NAMESPACE
                    );
                    log_cleanup_outcome(container_id, snapshot, snapshots.remove(snap_req).await);
                })
                .await;
            }

            if let Some(cni_id) = cni_id {
                let teardown = crate::cni::teardown(cni_id, stopped);
                bounded_cleanup_step(container_id, cni, teardown).await;
            }

            if !stopped {
                return false;
            }

            bounded_cleanup_step(container_id, container_record, async {
                let container_req = with_namespace!(
                    DeleteContainerRequest {
                        id: container_id.to_string(),
                    },
                    NAMESPACE
                );
                log_cleanup_outcome(
                    container_id,
                    container_record,
                    containers.delete(container_req).await,
                );
            })
            .await;

            if let Some((stdout_fifo, stderr_fifo)) = io_fifos {
                bounded_cleanup_step(container_id, io_fifos_step, async {
                    let _ = tokio::fs::remove_file(stdout_fifo).await;
                    let _ = tokio::fs::remove_file(stderr_fifo).await;
                })
                .await;
            }
            true
        }

        async fn create_io_fifos(&self, container_id: &str) -> ExecutorResult<(String, String)> {
            tokio::fs::create_dir_all(KATA_IO_DIR)
                .await
                .map_err(|e| ExecutorError::Create(format!("failed to create io dir: {}", e)))?;

            let stdout_fifo = format!("{}/{}-stdout.fifo", KATA_IO_DIR, container_id);
            let stderr_fifo = format!("{}/{}-stderr.fifo", KATA_IO_DIR, container_id);

            for path in [&stdout_fifo, &stderr_fifo] {
                let _ = tokio::fs::remove_file(path).await;

                let status = match tokio::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .await
                {
                    Ok(status) => status,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&stdout_fifo).await;
                        let _ = tokio::fs::remove_file(&stderr_fifo).await;
                        return Err(ExecutorError::Create(format!(
                            "failed to run mkfifo for {}: {}",
                            path, e
                        )));
                    }
                };

                if !status.success() {
                    let _ = tokio::fs::remove_file(&stdout_fifo).await;
                    let _ = tokio::fs::remove_file(&stderr_fifo).await;
                    return Err(ExecutorError::Create(format!(
                        "mkfifo failed for {} with status {}",
                        path, status
                    )));
                }
            }

            Ok((stdout_fifo, stderr_fifo))
        }
    }

    pub(super) fn parse_thin_pool_sectors(status: &str) -> Option<(u64, u64)> {
        let fields: Vec<_> = status.split_whitespace().collect();
        if fields.get(2) != Some(&"thin-pool") {
            return None;
        }

        let total_sectors: u64 = fields.get(1)?.parse().ok()?;
        let (used_blocks, total_blocks) = fields.get(5)?.split_once('/')?;
        let used_blocks: u64 = used_blocks.parse().ok()?;
        let total_blocks: u64 = total_blocks.parse().ok()?;
        if total_blocks == 0 || used_blocks > total_blocks {
            return None;
        }

        let used_sectors = u64::try_from(
            u128::from(total_sectors) * u128::from(used_blocks) / u128::from(total_blocks),
        )
        .ok()?;
        Some((used_sectors, total_sectors))
    }

    /// How long a box waits for Kata's containerd to answer before it starts.
    /// systemd restarts containerd 5 s after it exits, so this rides out a
    /// crash or a restart instead of failing every box task that arrives
    /// meanwhile; a containerd that stays down still fails the task.
    const CONTAINERD_RESTART_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Wait up to `budget` for containerd to answer its version call. Any
    /// answer will do, even an error: only an unreachable daemon (the socket
    /// gone or refusing while systemd restarts it) waits.
    async fn wait_for_containerd(
        channel: &Channel,
        budget: std::time::Duration,
        retry: std::time::Duration,
    ) -> ExecutorResult<()> {
        let started = Instant::now();
        let mut warned = false;
        loop {
            let mut client = containerd_client::services::v1::version_client::VersionClient::new(
                channel.clone(),
            );
            let call = client.version(Request::new(()));
            let error = match tokio::time::timeout(
                retry.max(std::time::Duration::from_secs(1)),
                call,
            )
            .await
            {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(status)) if status.code() != Code::Unavailable => return Ok(()),
                Ok(Err(status)) => status.message().to_string(),
                Err(_) => "no answer".to_string(),
            };
            if started.elapsed() + retry > budget {
                return Err(ExecutorError::Connection(format!(
                    "Kata's containerd did not answer for {}s: {error}",
                    budget.as_secs()
                )));
            }
            if !warned {
                tracing::warn!(%error, "kata.containerd.unavailable, waiting before the box starts");
                warned = true;
            }
            tokio::time::sleep(retry).await;
        }
    }

    async fn content_available_mb() -> ExecutorResult<u64> {
        let output = crate::cni::host_command("df", &["-Pm", "/var/lib/kata/containerd"])
            .output()
            .await
            .map_err(|error| {
                ExecutorError::ImagePull(format!("content-store capacity check: {error}"))
            })?;
        if !output.status.success() {
            return Err(ExecutorError::ImagePull(
                "Cannot inspect content-store free space".to_string(),
            ));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .last()
            .and_then(|line| line.split_whitespace().nth(3))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| {
                ExecutorError::ImagePull("Invalid content-store capacity result".to_string())
            })
    }

    async fn ensure_devmapper_capacity(required_mb: u64) -> ExecutorResult<()> {
        let output = tokio::process::Command::new("nsenter")
            .args([
                "-t",
                "1",
                "-m",
                "--",
                "dmsetup",
                "status",
                "--target",
                "thin-pool",
                "hot-devpool",
            ])
            .output()
            .await
            .map_err(|e| {
                ExecutorError::Create(format!("devmapper capacity check failed to start: {e}"))
            })?;
        if !output.status.success() {
            return Err(ExecutorError::Create(format!(
                "devmapper capacity check failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let status = String::from_utf8_lossy(&output.stdout);
        let (used_sectors, total_sectors) = parse_thin_pool_sectors(&status).ok_or_else(|| {
            ExecutorError::Create("could not parse devmapper thin-pool capacity".to_string())
        })?;
        let available_mb = total_sectors.saturating_sub(used_sectors) / 2_048;
        let total_mb = total_sectors / 2_048;
        let reserve_mb = DEVMAPPER_MIN_FREE_RESERVE_MB.max(total_mb / 10);
        if available_mb < required_mb.saturating_add(reserve_mb) {
            return Err(ExecutorError::Create(format!(
                "insufficient devmapper space: {available_mb}MB free, \
                 {required_mb}MB requested plus {reserve_mb}MB reserve"
            )));
        }
        Ok(())
    }

    #[cfg(test)]
    mod containerd_wait_tests {
        use super::*;

        /// A containerd that doesn't answer fails the box with a connection
        /// error once the wait runs out, not at once and not forever.
        #[tokio::test]
        async fn unreachable_containerd_fails_after_the_wait() {
            // Port 1 on loopback refuses, as a missing socket does.
            let channel =
                containerd_client::tonic::transport::Endpoint::from_static("http://127.0.0.1:1")
                    .connect_lazy();
            let started = Instant::now();
            let result = wait_for_containerd(
                &channel,
                std::time::Duration::from_millis(600),
                std::time::Duration::from_millis(200),
            )
            .await;
            let waited = started.elapsed();
            match result {
                Err(ExecutorError::Connection(message)) => {
                    assert!(message.contains("did not answer"), "{message}");
                }
                other => panic!("expected a connection error, got {other:?}"),
            }
            assert!(
                waited >= std::time::Duration::from_millis(400),
                "{waited:?}"
            );
            assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
        }
    }

    #[cfg(test)]
    mod registry_auth_tests {
        use super::*;

        fn env(name: &str) -> String {
            std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
        }

        /// Pulls a private image through containerd's Transfer service: a
        /// wrong token is refused without echoing it, the right one pulls.
        /// Needs containerd and a registry that requires a login:
        /// `HOT_TEST_CONTAINERD_SOCKET`, `HOT_TEST_PRIVATE_IMAGE`,
        /// `HOT_TEST_REGISTRY_USER`, `HOT_TEST_REGISTRY_TOKEN`, and
        /// optionally `HOT_TEST_SNAPSHOTTER` (default `overlayfs`).
        #[tokio::test]
        #[ignore = "needs containerd and a private registry"]
        async fn transfer_pull_authenticates_with_the_registry_credential() {
            let channel = connect(env("HOT_TEST_CONTAINERD_SOCKET")).await.unwrap();
            let image = normalize_image_ref(&env("HOT_TEST_PRIVATE_IMAGE"));
            let snapshotter =
                std::env::var("HOT_TEST_SNAPSHOTTER").unwrap_or_else(|_| "overlayfs".into());
            let registry = hot::lang::hot::r#box::registry_auth::image_registry(&image);
            let credential = |token: String| {
                Arc::new(RegistryCredential {
                    registry: registry.clone(),
                    username: env("HOT_TEST_REGISTRY_USER"),
                    token,
                })
            };

            let wrong = "hot-test-wrong-token-value".to_string();
            let refused = pull_with_registry_auth(
                channel.clone(),
                &image,
                credential(wrong.clone()),
                &snapshotter,
            )
            .await
            .expect_err("a wrong token must not pull");
            let refused = refused.to_string();
            assert!(!refused.contains(&wrong), "{refused}");
            eprintln!("wrong token: {refused}");

            pull_with_registry_auth(
                channel.clone(),
                &image,
                credential(env("HOT_TEST_REGISTRY_TOKEN")),
                &snapshotter,
            )
            .await
            .expect("the registry credential pulls the image");
            let mut images = ImagesClient::new(channel);
            images
                .get(with_namespace!(
                    GetImageRequest {
                        name: image.clone()
                    },
                    NAMESPACE
                ))
                .await
                .expect("the pulled image is in the hot-box namespace");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "kata")]
    #[test]
    fn test_box_container_ids_cover_bases_and_retries_only() {
        let base = super::container_id_for_trace(Some("0198c9a2-5b7e-7c21-b0f3-9d4e8a1c6f02"));
        assert!(super::is_box_container_id(&base));
        for attempt in 2..=3u32 {
            assert!(super::is_box_container_id(&super::retry_container_id(
                &base, attempt
            )));
        }
        for key in [
            "",
            "0198c9a25b7e7c21b0f39d4",   // too short
            "0198c9a25b7e7c21b0f39d4e0", // too long
            "0198C9A25B7E7C21B0F39D4E",  // upper case is never generated
            "0198c9a25b7e7c21b0f39dr",   // retry marker, but too short
            "0198c9a25b7e7c21b0f39drg",  // retry digit not hex
            "0198c9a25b7e7c21b0f3r9d4",  // marker in the wrong place
            "sha256:0198c9a25b7e7c21b0",
            "extract-123456789 sha256:",
            "0198c9a25b7e7c21b0f39é4", // 24 bytes, no char boundary at 22
        ] {
            assert!(!super::is_box_container_id(key), "{key:?}");
        }
    }

    #[cfg(feature = "kata")]
    #[test]
    fn test_only_unreferenced_box_snapshots_are_orphans() {
        let id = "0198c9a25b7e7c21b0f39d4e";
        assert!(super::is_orphan_box_snapshot(id, true, true, false));
        // A record means container cleanup owns it (and retries it).
        assert!(!super::is_orphan_box_snapshot(id, true, true, true));
        // Committed layers, and active snapshots without the box gc root.
        assert!(!super::is_orphan_box_snapshot(id, false, true, false));
        assert!(!super::is_orphan_box_snapshot(id, true, false, false));
        // Anything not keyed like a box is left alone.
        assert!(!super::is_orphan_box_snapshot(
            "extract-1 sha256:ab",
            true,
            true,
            false
        ));
    }

    #[test]
    fn image_defaults_follow_entrypoint_command_workdir_and_user() {
        let defaults = ImageDefaults::from_config(&serde_json::json!({"Entrypoint": ["/app/worker"], "Cmd": ["serve"], "Env": ["APP=prod"], "WorkingDir": "/app", "User": "app"})).unwrap();
        let words = |items: &[&str]| {
            items
                .iter()
                .map(|item| item.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            defaults.args(None, None).unwrap(),
            words(&["/app/worker", "serve"])
        );
        assert_eq!(
            defaults.args(Some(&words(&["check"])), None).unwrap(),
            words(&["/app/worker", "check"])
        );
        assert_eq!(
            defaults
                .args(Some(&words(&["-c", "echo hi"])), Some(&words(&["sh"])))
                .unwrap(),
            words(&["sh", "-c", "echo hi"])
        );
        assert_eq!(
            defaults.args(None, Some(&words(&["sh"]))).unwrap(),
            words(&["sh"])
        );
        assert_eq!(
            defaults
                .args(Some(&words(&["true"])), Some(&words(&[""])))
                .unwrap(),
            words(&["true"])
        );
        assert_eq!(defaults.working_dir, "/app");
        assert_eq!(defaults.env, words(&["APP=prod"]));
        assert_eq!(defaults.user, "app");
        // What the image gets wrong is its owner's to fix, not a platform failure.
        assert!(matches!(
            ImageDefaults::default().args(None, None),
            Err(ExecutorError::ImageConfig(_))
        ));
        assert!(matches!(
            ImageDefaults::from_config(&serde_json::json!({"WorkingDir": "relative"})),
            Err(ExecutorError::ImageConfig(_))
        ));
        assert!(matches!(
            ImageDefaults::from_config(&serde_json::json!({"Cmd": ["a\0b"]})),
            Err(ExecutorError::ImageConfig(_))
        ));
    }
    #[test]
    fn image_user_ids_resolve_named_and_numeric_accounts() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\napp:x:1001:1002::/app:/bin/false\n";
        let groups = "app:x:1002:\nextra:x:1003:app\n";
        assert_eq!(
            image_user_ids("app", passwd, groups).unwrap(),
            (1001, 1002, vec![1003])
        );
        assert_eq!(
            image_user_ids("1001:1004", passwd, groups).unwrap(),
            (1001, 1004, vec![])
        );
        assert_eq!(
            image_user_ids("1005", passwd, groups).unwrap(),
            (1005, 0, vec![])
        );
        assert!(matches!(
            image_user_ids("missing", passwd, groups),
            Err(ExecutorError::ImageConfig(_))
        ));
    }
    #[test]
    fn oversized_image_layers_are_refused() {
        match check_image_manifest_size(
            &serde_json::json!({"layers": [{"size": 4_u64 * 1024 * 1024 * 1024 + 1}]}),
        ) {
            Err(ExecutorError::ImageConfig(message)) => assert_eq!(
                message,
                image_size_limit_message(max_image_bytes()),
                "the refusal names the limit the worker applies"
            ),
            other => panic!("expected an image refusal, got {other:?}"),
        }
        assert!(
            check_image_manifest_size(
                &serde_json::json!({"layers": [{"size": u64::MAX}, {"size": 1}]})
            )
            .is_err()
        );
        assert!(
            check_image_manifest_size(
                &serde_json::json!({"config": {"size": 100}, "layers": [{"size": 1000}]})
            )
            .is_ok()
        );
    }

    #[test]
    fn image_size_limit_message_names_the_configured_limit() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(
            image_size_limit_message(4 * gib),
            "Image exceeds the worker's 4 GiB compressed image size limit"
        );
        assert_eq!(
            image_size_limit_message(gib / 2),
            "Image exceeds the worker's 512 MiB compressed image size limit"
        );
        assert_eq!(
            image_size_limit_message(1000),
            "Image exceeds the worker's 1000-byte compressed image size limit"
        );
        let failure =
            describe_pull_failure("Image exceeds compressed-size limit", "alpine:3.20", None);
        assert_eq!(failure.message, image_size_limit_message(max_image_bytes()));
        assert!(!failure.infra);
    }

    /// A Docker socket that is there is not enough: the worker counts Docker
    /// as connected only once the daemon behind it answers, and then speaks
    /// the daemon's API version.
    #[cfg(unix)]
    #[tokio::test]
    async fn docker_counts_as_connected_only_once_its_daemon_answers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A socket path has to be short: macOS's temporary directory is too
        // deep for one.
        let directory = std::path::PathBuf::from("/tmp").join(format!(
            "hot-docker-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            // Takes the connection and says nothing, as Docker Desktop's
            // socket can while its engine starts.
            let (_silent, _) = listener.accept().await.unwrap();
            // Hangs up.
            drop(listener.accept().await.unwrap());
            // Answers as an Engine whose newest API is older than bollard's.
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            let body = r#"{"ApiVersion":"1.47","Version":"27.5.1"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.read(&mut request).await;
        });
        let executor = || {
            let client = bollard::Docker::connect_with_socket(
                socket.to_str().unwrap(),
                120,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            docker::DockerExecutor::with_client(client)
        };
        let timeout = std::time::Duration::from_millis(200);

        let silent = executor().answered(timeout).await.err().unwrap();
        assert!(
            silent.to_string().contains("did not answer within"),
            "{silent}"
        );
        let hung_up = executor().answered(timeout).await.err().unwrap();
        assert!(hung_up.to_string().contains("did not answer"), "{hung_up}");

        let answered = executor().answered(timeout).await.unwrap();
        let version = answered.docker.client_version();
        assert_eq!((version.major_version, version.minor_version), (1, 47));

        daemon.abort();
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_image_denylist_allows_common_images() {
        assert!(is_image_allowed("alpine:latest"));
        assert!(is_image_allowed("alpine:3.21"));
        assert!(is_image_allowed("ubuntu:22.04"));
        assert!(is_image_allowed("ubuntu:24.04"));
        assert!(is_image_allowed("python:3.12-alpine"));
        assert!(is_image_allowed("node:22-alpine"));
        assert!(is_image_allowed("debian:bookworm-slim"));
        assert!(is_image_allowed("nginx:latest"));
        assert!(is_image_allowed("redis:7-alpine"));
        assert!(is_image_allowed("ffmpeg:latest"));
        assert!(is_image_allowed("ghcr.io/user/custom-image:v1"));
    }

    #[test]
    fn test_image_denylist_blocks_dangerous_images() {
        assert!(!is_image_allowed("docker:dind"));
        assert!(!is_image_allowed("docker:latest"));
        assert!(!is_image_allowed("docker"));
        assert!(!is_image_allowed("docker.io/docker:latest"));
        assert!(!is_image_allowed("rancher/rancher:latest"));
        assert!(!is_image_allowed("registry.k8s.io/kube-apiserver:v1.29"));
        assert!(!is_image_allowed("some-image:dind"));
        assert!(!is_image_allowed("some-image:privileged"));
        assert!(!is_image_allowed(""));
    }

    #[test]
    fn test_backend_from_str() {
        assert_eq!("docker".parse::<Backend>().unwrap(), Backend::Docker);
        assert_eq!("Docker".parse::<Backend>().unwrap(), Backend::Docker);
        assert_eq!("".parse::<Backend>().unwrap(), Backend::Docker);
        assert!("invalid".parse::<Backend>().is_err());
    }

    #[test]
    fn test_kata_cgroup_path_is_unique_per_container() {
        assert_eq!(kata_cgroups_path("container-a"), "/hot-box/container-a");
        assert_ne!(
            kata_cgroups_path("container-a"),
            kata_cgroups_path("container-b")
        );
    }

    #[test]
    fn test_backend_display() {
        assert_eq!(Backend::Docker.to_string(), "docker");
    }

    #[test]
    fn untagged_images_default_to_latest() {
        assert_eq!(with_default_tag("alpine"), "alpine:latest");
        assert_eq!(with_default_tag("my-org/tool"), "my-org/tool:latest");
        assert_eq!(
            with_default_tag("ghcr.io/my-org/tool"),
            "ghcr.io/my-org/tool:latest"
        );
        // A registry port is not a tag.
        assert_eq!(
            with_default_tag("registry:5000/tool"),
            "registry:5000/tool:latest"
        );
        for unchanged in [
            "alpine:3.21",
            "registry:5000/tool:1.2",
            "alpine@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1",
            "alpine:3.21@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1",
            "",
        ] {
            assert_eq!(with_default_tag(unchanged), unchanged);
        }
    }

    #[test]
    fn pull_failures_name_the_users_fix_and_only_worker_causes_are_infra() {
        let image = "acme/tool:1";
        let cases = [
            // Docker 29 (containerd image store) for a missing tag.
            (
                "Failed to pull image 'alpine:nope': Docker responded with status code 404: \
                 failed to resolve reference \"docker.io/library/alpine:nope\": \
                 docker.io/library/alpine:nope: not found",
                "alpine:nope",
                None,
                "was not found",
            ),
            (
                "Docker responded with status code 404: pull access denied for acme/private, \
                 repository does not exist or may require 'docker login'",
                "acme/private",
                None,
                "private and needs registry-auth",
            ),
            (
                "Docker responded with status code 500: error from registry: denied",
                image,
                Some("hub-pull"),
                "registry-auth secret 'hub-pull'",
            ),
            (
                "Docker responded with status code 500: authentication required - incorrect \
                 username or password",
                "acme/private:2",
                Some("hub"),
                "registry-auth secret 'hub'",
            ),
            (
                "Docker responded with status code 501: not implemented: media type \
                 \"application/vnd.docker.distribution.manifest.v1+prettyjws\" is no longer \
                 supported since containerd v2.1",
                "alpine:2.6",
                None,
                "schema 1",
            ),
            (
                "no matching manifest for linux/arm64/v8 in the manifest list entries",
                image,
                None,
                "no variant for this worker's platform",
            ),
        ];
        // The third field names the ctx entry registry-auth reads, never its value.
        for (detail, image, auth_entry, expected) in cases {
            let failure = describe_pull_failure(detail, image, auth_entry);
            assert!(
                failure.message.contains(expected),
                "{detail} -> {}",
                failure.message
            );
            assert!(!failure.infra, "{detail} is the user's to fix");
        }

        for detail in [
            "Docker responded with status code 500: Get \"https://registry-1.docker.io/v2/\": \
             dial tcp: i/o timeout",
            "this worker's containerd has no Transfer service, which pulling with \
             registry-auth needs (containerd 1.7 or later)",
            "toomanyrequests: You have reached your pull rate limit",
        ] {
            assert!(describe_pull_failure(detail, image, None).infra, "{detail}");
        }

        // An image whose name holds a keyword is judged by the runtime's words.
        let failure = describe_pull_failure(
            "Failed to pull image 'acme/unauthorized-tool': dial tcp: i/o timeout",
            "acme/unauthorized-tool",
            None,
        );
        assert!(failure.infra);
    }

    #[test]
    fn pull_failures_from_other_registries_say_nothing_of_what_answered() {
        // What a redirected pull could meet at an address the code may not
        // reach, and what a registry itself says.
        let details = [
            "failed to do request: Head \"http://10.0.3.7:6379/v2/x/manifests/y\": dial tcp \
             10.0.3.7:6379: connect: connection refused",
            "dial tcp 10.0.3.7:5432: i/o timeout",
            "unexpected status from HEAD request to http://10.0.3.7:80/v2/: 401 Unauthorized",
            "pull access denied, repository does not exist or may require 'docker login'",
            "http://10.0.3.7/v2/x/manifests/y: not found",
            "toomanyrequests: You have reached your pull rate limit",
            "no matching manifest for linux/amd64 in the manifest list entries",
            "media type \"application/vnd.docker.distribution.manifest.v1+prettyjws\"",
            "invalid reference format",
            "this worker's containerd has no Transfer service",
            "",
        ];
        for image in [
            "ghcr.io/acme/tool:1",
            "registry.attacker.example/x:y",
            "docker.io.attacker.example/x:y",
            "docker.io:443/x:y",
            "docker.io@attacker.example/x:y",
            "valkey:6379/x:y",
            "10.68.4.10:5432/x:y",
            "[::1]:5000/x:y",
            "localhost:5000/x",
            "localhost/x",
            "LOCALHOST/x:y",
            "FOO/x:y",
            "https://registry.attacker.example/x:y",
        ] {
            let expected = describe_pull_failure("", image, None);
            assert!(expected.message.contains(image), "{}", expected.message);
            assert!(!expected.infra, "{image}");
            for detail in details {
                for auth_entry in [None, Some("pull-secret")] {
                    assert_eq!(
                        describe_pull_failure(detail, image, auth_entry),
                        expected,
                        "{image}: {detail}"
                    );
                }
            }
            // The one message is the same words for every registry.
            assert_eq!(
                expected.message.replace(image, "IMAGE"),
                describe_pull_failure("", "ghcr.io/acme/tool:1", None)
                    .message
                    .replace("ghcr.io/acme/tool:1", "IMAGE")
            );
        }

        // Docker Hub, by any of its names, still says what is wrong.
        for image in [
            "alpine:nope",
            "acme/tool:nope",
            "docker.io/library/alpine:nope",
            "index.docker.io/acme/tool:nope",
            "registry-1.docker.io/acme/tool:nope",
        ] {
            let failure = describe_pull_failure("resolve failed: x: not found", image, None);
            assert!(failure.message.contains("was not found"), "{image}");
        }
    }

    /// What Kata's `ctr` and Docker say when Docker Hub briefly fails, the
    /// first two as logged in production.
    const BRIEF_HUB_FAILURES: &[&str] = &[
        "time=\"2026-12-28T11:00:15Z\" level=info msg=\"fetch failed after status: 502 Bad \
         Gateway\" host=registry-1.docker.io method=HEAD \
         url=\"https://registry-1.docker.io/v2/library/alpine/manifests/latest\"\nctr: failed to \
         resolve reference \"docker.io/library/alpine:latest\": unexpected status from HEAD \
         request to https://registry-1.docker.io/v2/library/alpine/manifests/latest: 502 Bad \
         Gateway\n",
        "ctr: failed to resolve reference \"docker.io/library/alpine:latest\": failed to \
         authorize: failed to fetch anonymous token: unexpected status from GET request to \
         https://auth.docker.io/token?scope=repository%3Alibrary%2Falpine%3Apull&\
         service=registry.docker.io: 502 Bad Gateway\n",
        "Failed to pull image 'alpine:latest': Docker responded with status code 500: received \
         unexpected HTTP status: 503 Service Unavailable",
        "Docker stream error: unexpected status code \
         https://registry-1.docker.io/v2/library/alpine/blobs/sha256:0a: 504 Gateway Timeout",
        "Docker responded with status code 500: Get \"https://registry-1.docker.io/v2/\": dial \
         tcp: i/o timeout",
        "Docker responded with status code 500: Get \"https://registry-1.docker.io/v2/\": EOF",
        "Docker stream error: read tcp 10.0.0.2:51000->3.94.224.37:443: read: connection reset \
         by peer",
    ];

    #[test]
    fn only_brief_docker_hub_failures_are_pulled_again() {
        for detail in BRIEF_HUB_FAILURES {
            for image in ["alpine:latest", "docker.io/library/alpine:latest"] {
                assert!(is_brief_hub_failure(detail, image), "{image}: {detail}");
            }
            // Tries at another registry would tell the task what answered.
            for image in ["ghcr.io/acme/tool:1", "10.0.3.7:5432/x:y", "localhost/x"] {
                assert!(!is_brief_hub_failure(detail, image), "{image}: {detail}");
            }
        }
        for detail in [
            // The user's to fix.
            "ctr: failed to resolve reference \"docker.io/library/alpine:nope\": \
             docker.io/library/alpine:nope: not found",
            "Docker responded with status code 500: authentication required - incorrect username \
             or password",
            "pull access denied, repository does not exist or may require 'docker login'",
            "no matching manifest for linux/amd64 in the manifest list entries",
            // Each try counts against the limit.
            "toomanyrequests: You have reached your pull rate limit",
            "unexpected status from HEAD request to https://registry-1.docker.io/v2/: 429 Too \
             Many Requests",
            // The worker's own trouble, which a second pull doesn't cure. The
            // daemon's status code is not Docker Hub's.
            "Docker responded with status code 500: no space left on device",
            "Content store is below its free-space reserve",
            "Image cache is full of images still in use",
            "",
        ] {
            assert!(!is_brief_hub_failure(detail, "alpine:nope"), "{detail}");
        }
    }

    /// Pull `image` against `answers`, one per try, and return the result with
    /// the number of tries and the time they took.
    async fn pull_answered_with(
        image: &str,
        retry_until: tokio::time::Instant,
        answers: &[Result<(), &str>],
    ) -> (ExecutorResult<()>, usize, std::time::Duration) {
        let started = tokio::time::Instant::now();
        let mut tries = 0;
        let result = pull_with_hub_retry(image, retry_until, || {
            let answer = answers[tries].map_err(|e| ExecutorError::ImagePull(e.to_string()));
            tries += 1;
            async move { answer }
        })
        .await;
        (result, tries, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_brief_hub_failure_is_tried_three_times_at_most() {
        let secs = std::time::Duration::from_secs;
        let far = tokio::time::Instant::now() + secs(3600);
        let brief = Err(BRIEF_HUB_FAILURES[0]);

        let (result, tries, took) = pull_answered_with("alpine", far, &[Ok(())]).await;
        assert!(result.is_ok());
        assert_eq!((tries, took), (1, secs(0)));

        let (result, tries, took) = pull_answered_with("alpine", far, &[brief, Ok(())]).await;
        assert!(result.is_ok());
        assert_eq!(tries, 2);
        assert!(took >= secs(1) && took < secs(2), "{took:?}");

        // The last failure is the one reported.
        let last = Err("unexpected status: 503 Service Unavailable");
        let (result, tries, took) = pull_answered_with("alpine", far, &[brief, brief, last]).await;
        assert!(result.unwrap_err().to_string().contains("503"));
        assert_eq!(tries, 3);
        assert!(took >= secs(4) && took < secs(5), "{took:?}");

        // A failure that is not brief ends the tries, first or later.
        let missing = Err("docker.io/library/alpine:latest: not found");
        let (result, tries, took) = pull_answered_with("alpine", far, &[missing]).await;
        assert!(result.unwrap_err().to_string().contains("not found"));
        assert_eq!((tries, took), (1, secs(0)));
        let (result, tries, _) = pull_answered_with("alpine", far, &[brief, missing]).await;
        assert!(result.unwrap_err().to_string().contains("not found"));
        assert_eq!(tries, 2);

        let (result, tries, took) = pull_answered_with("ghcr.io/acme/tool:1", far, &[brief]).await;
        assert!(result.is_err());
        assert_eq!((tries, took), (1, secs(0)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pull_is_not_tried_again_past_half_the_tasks_time_limit() {
        let secs = std::time::Duration::from_secs;
        let claimed = tokio::time::Instant::now();
        assert_eq!(hub_retry_deadline(claimed, secs(60)), claimed + secs(30));

        // The waits themselves have to end before then: 1 second, then 3 more.
        let brief = Err(BRIEF_HUB_FAILURES[0]);
        for (left, expected_tries) in [(0, 1), (1, 1), (3, 2), (4, 2), (5, 3), (60, 3)] {
            let retry_until = tokio::time::Instant::now() + secs(left);
            let (result, tries, _) =
                pull_answered_with("alpine", retry_until, &[brief, brief, brief]).await;
            assert!(result.unwrap_err().to_string().contains("502 Bad Gateway"));
            assert_eq!(tries, expected_tries, "{left}s left");
        }
    }

    /// The Docker path asks its daemon for the image again, and counts the
    /// wait as pull time, which is never billed.
    #[cfg(unix)]
    #[tokio::test]
    async fn docker_pulls_again_when_docker_hub_briefly_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = std::path::PathBuf::from("/tmp").join(format!(
            "hot-docker-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let pulls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&pulls);
        let daemon = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 16 * 1024];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let (status, body) = if !request.contains("/images/create") {
                    // Past the pull: enough to see that the box went on.
                    (
                        "500 Internal Server Error",
                        r#"{"message":"no boxes here"}"#,
                    )
                } else if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        "500 Internal Server Error",
                        r#"{"message":"unexpected status from HEAD request to https://registry-1.docker.io/v2/library/alpine/manifests/latest: 502 Bad Gateway"}"#,
                    )
                } else {
                    ("200 OK", r#"{"status":"Image is up to date"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = bollard::Docker::connect_with_socket(
            socket.to_str().unwrap(),
            120,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let mut timings = ContainerTimings::default();
        let error = docker::DockerExecutor::with_client(client)
            .create_and_start(
                "alpine",
                None,
                None,
                None,
                None,
                None,
                tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                &mut timings,
            )
            .await
            .unwrap_err();
        assert!(!matches!(error, ExecutorError::ImagePull(_)), "{error}");
        assert_eq!(pulls.load(Ordering::SeqCst), 2);
        assert!(timings.image_pull_ms >= 1000, "{}", timings.image_pull_ms);
        assert!(timings.image_pull_ended_at.is_some());

        daemon.abort();
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[tokio::test]
    async fn a_box_uses_the_installed_hotbox_unless_it_is_absent() {
        let directory = std::env::temp_dir().join(format!("hot-hotbox-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let installed = directory.join("hotbox");
        let installed = installed.to_str().unwrap();
        // `env` runs the rest of its arguments, as nsenter does in the host's mounts.
        let here = &["env"][..];

        // A standalone install: no agent, so the copy it was built with.
        assert_eq!(
            kata_hotbox_source(here, installed, BAKED_HOTBOX)
                .await
                .unwrap(),
            BAKED_HOTBOX
        );

        std::fs::write(installed, b"hotbox").unwrap();
        assert_eq!(
            kata_hotbox_source(here, installed, BAKED_HOTBOX)
                .await
                .unwrap(),
            installed
        );

        // A check that cannot reach the host's mounts is no sign that the file
        // is absent, whichever way it fails.
        for broken in [&["false"][..], &["hot-no-such-command"][..]] {
            assert!(
                matches!(
                    kata_hotbox_source(broken, installed, BAKED_HOTBOX).await,
                    Err(ExecutorError::Create(_))
                ),
                "{broken:?}"
            );
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_box_always_finds_hotbox_at_the_same_path_read_only() {
        let mount = kata_hotbox_mount(INSTALLED_HOTBOX);
        assert_eq!(mount["destination"], "/usr/local/bin/hotbox");
        assert_eq!(mount["source"], "/var/lib/hot/kata/hotbox");
        assert_eq!(mount["type"], "bind");
        assert_eq!(mount["options"], serde_json::json!(["rbind", "ro"]));
        // The agent installs it at this path on the host's data disk.
        assert_eq!(INSTALLED_HOTBOX, "/var/lib/hot/kata/hotbox");
    }

    #[test]
    fn test_kata_cleanup_step_budget_fits_outer_envelope() {
        // `MAX_SETUP_ATTEMPTS` per-id sweeps of `KATA_CLEANUP_STEPS_PER_SWEEP`
        // bounded steps each, plus the final CNI teardown for network tasks.
        let steps = MAX_SETUP_ATTEMPTS * KATA_CLEANUP_STEPS_PER_SWEEP + 1;
        assert_eq!(kata_cleanup_worst_case(), KATA_CLEANUP_STEP_TIMEOUT * steps);
        // The worst case must leave real margin inside the outer envelope:
        // otherwise the envelope cancels the sweep mid-way and every step
        // past the cancellation point is never attempted — the exact
        // all-or-nothing failure per-step bounding exists to prevent.
        assert!(
            kata_cleanup_worst_case() + std::time::Duration::from_secs(10)
                <= crate::KATA_TIMEOUT_CLEANUP_ENVELOPE
        );
    }

    #[test]
    fn test_kata_cleanup_order_reclaims_leaky_resources_before_discovery_key() {
        let pos = |name: &str| {
            KATA_CLEANUP_STEP_ORDER
                .iter()
                .position(|r| *r == name)
                .unwrap_or_else(|| panic!("step {name} missing from cleanup order"))
        };
        // The snapshot and CNI network must be attempted before the
        // container record is deleted, so a sweep cut short leaves the record
        // for startup recovery to retry the whole teardown.
        assert!(pos("devmapper-snapshot") < pos("container-record"));
        assert!(pos("cni-network") < pos("container-record"));
        // The task must be killed and its record deleted first: the snapshot
        // device stays busy while the task holds it.
        assert_eq!(pos("task-kill"), 0);
        assert_eq!(pos("task-record"), 1);
        // The timeout-math constant must track the real step list.
        assert_eq!(
            KATA_CLEANUP_STEP_ORDER.len(),
            KATA_CLEANUP_STEPS_PER_SWEEP as usize
        );
    }

    /// Exercises the cleanup path used when the task worker's outer deadline
    /// cancels container setup/execution. Run explicitly on a Docker host with:
    /// `cargo test -p hot_task_worker docker_outer_timeout_cleanup_removes_container -- --ignored`
    #[test]
    fn test_a_box_without_a_network_reaches_its_file_server_only_through_a_relay() {
        let server = |hotbox: Option<&str>| HostFileServer {
            port: 52001,
            hotbox: hotbox.map(str::to_string),
        };
        assert_eq!(
            docker_box_network(true, None),
            DockerBoxNetwork::Bridge { hotbox_url: None }
        );
        assert_eq!(docker_box_network(false, None), DockerBoxNetwork::None);
        assert_eq!(
            docker_box_network(true, Some(&server(Some("/hotbox")))),
            DockerBoxNetwork::Bridge {
                hotbox_url: Some("HOTBOX_URL=http://host.docker.internal:52001".to_string())
            }
        );
        // Never the bridge, which would give it the internet as well.
        assert_eq!(
            docker_box_network(false, Some(&server(Some("/hotbox")))),
            DockerBoxNetwork::Relay {
                port: 52001,
                hotbox: "/hotbox".to_string()
            }
        );
        // No hotbox in the box: nothing there uses the file server.
        assert_eq!(
            docker_box_network(false, Some(&server(None))),
            DockerBoxNetwork::None
        );
    }

    /// Runs on Docker Desktop or OrbStack, whose file servers are host TCP
    /// ports, with a Linux hotbox built by `scripts/build-hotbox.sh`.
    #[tokio::test]
    #[ignore = "requires Docker Desktop or OrbStack and target/hotbox-linux-*"]
    async fn docker_box_without_a_network_reaches_only_its_file_server() {
        use tokio::io::AsyncWriteExt;
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x86_64"
        };
        let hotbox = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/hotbox-linux-{arch}"))
            .canonicalize()
            .expect("build hotbox with scripts/build-hotbox.sh");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                stream.write_all(b"file-server-ok\n").await.ok();
            }
        });
        let executor = docker::DockerExecutor::new(1, 5).expect("connect to Docker");
        let task_id = uuid::Uuid::now_v7().to_string();
        let limits = crate::box_limits::BoxLimits {
            tmp_size_mb: 16,
            disk_size_mb: 64,
            memory_mb: 64,
            timeout_secs: 60,
            cpu_quota: 50_000,
            network: false,
            size: crate::box_limits::BoxSize::Nano,
        };
        let extras = ContainerExtras {
            host_file_server: Some(HostFileServer {
                port,
                hotbox: Some(hotbox.to_string_lossy().into_owned()),
            }),
            ..Default::default()
        };
        // HOTBOX_URL names the relay: http://hotbox:7400.
        let script = "echo \"$HOTBOX_URL\"; nc hotbox 7400 </dev/null; \
            wget -q -T 4 -O /dev/null http://1.1.1.1 && echo egress-open || echo egress-blocked"
            .to_string();
        let mut timings = ContainerTimings::default();
        let container_id = executor
            .create_and_start(
                "alpine:3.21",
                Some(vec!["/bin/sh".to_string(), "-c".to_string(), script]),
                None,
                Some(&task_id),
                Some(&limits),
                Some(&extras),
                tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                &mut timings,
            )
            .await
            .expect("start the box and its relay");
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            executor.wait_not_running(&container_id),
        )
        .await
        .expect("box finished");
        let (stdout, stderr) = executor.collect_logs(&container_id).await.unwrap();
        let relay = executor
            .docker
            .inspect_container(&container_id, None)
            .await
            .unwrap()
            .config
            .unwrap()
            .labels
            .unwrap();
        let (relay_container, network) = (
            relay["hot.dev/relay-container"].clone(),
            relay["hot.dev/relay-network"].clone(),
        );
        executor.remove_container(&container_id).await;
        assert!(stdout.contains("http://hotbox:7400"), "{stdout} {stderr}");
        assert!(stdout.contains("file-server-ok"), "{stdout} {stderr}");
        assert!(stdout.contains("egress-blocked"), "{stdout} {stderr}");
        // The relay and the box's network go with the box.
        assert!(
            executor
                .docker
                .inspect_container(&relay_container, None)
                .await
                .is_err()
        );
        assert!(
            executor
                .docker
                .inspect_network(&network, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "requires a local Docker daemon and may pull alpine:3.21"]
    async fn docker_outer_timeout_cleanup_removes_container() {
        let executor = docker::DockerExecutor::new(1, 5).expect("connect to Docker");
        let task_id = uuid::Uuid::now_v7().to_string();
        let mut timings = ContainerTimings::default();
        let container_id = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            executor.create_and_start(
                "alpine:3.21",
                Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "sleep 60".to_string(),
                ]),
                None,
                Some(&task_id),
                None,
                None,
                tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                &mut timings,
            ),
        )
        .await
        .expect("Docker setup exceeded test deadline")
        .expect("start test container");

        assert_eq!(executor.inspect_status(&container_id).await.unwrap(), None);

        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            executor.cleanup_task_containers(&task_id),
        )
        .await
        .expect("timeout cleanup exceeded deadline");

        assert!(matches!(
            executor.inspect_status(&container_id).await,
            Err(ExecutorError::ContainerNotFound(_))
        ));
    }
}

#[cfg(all(test, target_os = "linux", feature = "kata"))]
mod kata_tests {
    use super::normalize_image_ref;

    #[test]
    fn test_normalize_image_ref() {
        assert_eq!(
            normalize_image_ref("alpine:latest"),
            "docker.io/library/alpine:latest"
        );
        assert_eq!(
            normalize_image_ref("alpine"),
            "docker.io/library/alpine:latest"
        );
        assert_eq!(
            normalize_image_ref("ubuntu:22.04"),
            "docker.io/library/ubuntu:22.04"
        );
        assert_eq!(
            normalize_image_ref("python:3.12-alpine"),
            "docker.io/library/python:3.12-alpine"
        );
        assert_eq!(
            normalize_image_ref("user/repo:v1"),
            "docker.io/user/repo:v1"
        );
        assert_eq!(
            normalize_image_ref("myorg/myimage"),
            "docker.io/myorg/myimage:latest"
        );
        assert_eq!(
            normalize_image_ref("localhost:5000/image"),
            "localhost:5000/image:latest"
        );
        // Already fully qualified -- unchanged
        assert_eq!(
            normalize_image_ref("docker.io/library/alpine:latest"),
            "docker.io/library/alpine:latest"
        );
        assert_eq!(
            normalize_image_ref("ghcr.io/user/image:v1"),
            "ghcr.io/user/image:v1"
        );
        assert_eq!(
            normalize_image_ref("registry.example.com/image:tag"),
            "registry.example.com/image:tag"
        );
        assert_eq!(
            normalize_image_ref("localhost:5000/image:tag"),
            "localhost:5000/image:tag"
        );
    }

    #[test]
    fn test_container_id_for_trace_is_deterministic() {
        let tid = "0198c9a2-5b7e-7c21-b0f3-9d4e8a1c6f02";
        let a = super::container_id_for_trace(Some(tid));
        let b = super::container_id_for_trace(Some(tid));
        assert_eq!(a, b);
        assert_eq!(a.len(), 24);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_box_snapshot_is_a_gc_root() {
        assert!(super::box_snapshot_labels().contains_key("containerd.io/gc.root"));
    }

    #[cfg(feature = "kata")]
    #[test]
    fn a_box_set_up_again_keeps_the_network_of_the_first_attempt() {
        let task = uuid::Uuid::now_v7().to_string();
        let first = super::container_id_for_trace(Some(&task));
        let second = super::retry_container_id(&first, 2);
        for id in [&first, &second] {
            assert_eq!(super::network_id(id, Some(&task)), first);
        }
        // Without its task, or with another's, a box has only its own ID.
        let other = uuid::Uuid::now_v7().to_string();
        for task in [None, Some("not a task"), Some(other.as_str())] {
            assert_eq!(super::network_id(&second, task), second);
        }
    }

    #[test]
    fn test_retry_container_id_never_collides_with_base() {
        // Regression: the old scheme replaced only the last char with the
        // attempt digit, so a base ending in that digit reused its own ID.
        for last in "0123456789abcdef".chars() {
            let base = format!("00000000000000000000000{}", last);
            for attempt in 2..=3u32 {
                let retry = super::retry_container_id(&base, attempt);
                assert_ne!(retry, base);
                assert_eq!(retry.len(), base.len());
            }
        }
        // Distinct attempts must also get distinct IDs.
        let base = "0198c9a25b7e7c21b0f39d4e";
        assert_ne!(
            super::retry_container_id(base, 2),
            super::retry_container_id(base, 3)
        );
    }

    #[test]
    fn test_a_box_without_a_network_skips_katas_interface_wait() {
        assert_eq!(
            super::kata_annotations(None),
            serde_json::json!({ "io.katacontainers.config.runtime.internetworking_model": "none" })
        );
        // A box with a network keeps the configured model, which attaches it.
        assert_eq!(
            super::kata_annotations(Some("/var/run/netns/box")),
            serde_json::json!({})
        );
    }

    #[test]
    fn test_kata_rootfs_follows_explicit_writable_setting() {
        assert!(super::kata_root_readonly(false));
        assert!(!super::kata_root_readonly(true));
    }

    #[test]
    fn test_compute_chain_id_single_layer() {
        let diff_ids = vec!["sha256:aaa".to_string()];
        assert_eq!(super::compute_chain_id(&diff_ids), "sha256:aaa");
    }

    #[test]
    fn test_compute_chain_id_multi_layer() {
        let diff_ids = vec!["sha256:aaa".to_string(), "sha256:bbb".to_string()];
        // ChainID(L1|L2) = "sha256:" + hex(SHA256(ChainID(L1) + " " + DiffID(L2)))
        assert_eq!(
            super::compute_chain_id(&diff_ids),
            "sha256:56efb1d4f6c79b745d37d6eff87e3ed8dd2be28104e124ba73fd6e6c4892c792"
        );
    }

    #[test]
    fn test_parse_thin_pool_sectors() {
        let status = "0 209715200 thin-pool 0 4919/2621440 84509/1638400 - rw discard_passdown";
        assert_eq!(
            super::kata::parse_thin_pool_sectors(status),
            Some((10_817_152, 209_715_200))
        );
    }

    #[test]
    fn test_parse_thin_pool_sectors_rejects_invalid_data_usage() {
        let status = "0 209715200 thin-pool 0 4919/2621440 2/1 - rw";
        assert_eq!(super::kata::parse_thin_pool_sectors(status), None);
    }
}
