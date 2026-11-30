//! Prepares the Python environment the Qwen3-TTS service needs.
//!
//! PRD 9.11: enabling 语音播报 should end with a working speech engine, not with
//! a list of manual `pip install` commands. This module owns a virtualenv under
//! the app data directory, installs the documented requirements into it, and
//! reports progress through Tauri events so the UI can show real stages.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crate::application::media::MediaIoError;

const INSTALL_TIMEOUT_SECONDS: u64 = 3600;
pub const ENVIRONMENT_PROGRESS_EVENT: &str = "tts_environment_progress";

/// CUDA-enabled torch wheels. The pip mirror only carries the CPU build on
/// Windows, so GPU machines need one of these indexes. Newer CUDA needs a newer
/// driver, and Blackwell cards (RTX 50xx) need cu128 or later, so the index is
/// chosen from the installed driver instead of being hard-coded.
const CUDA_TORCH_INDEXES: [(&str, u32); 3] = [
    ("https://download.pytorch.org/whl/cu130", 580),
    ("https://download.pytorch.org/whl/cu128", 570),
    ("https://download.pytorch.org/whl/cu124", 550),
];

/// Packages the service imports at runtime (see services/qwen3-tts/requirements.txt).
const REQUIRED_MODULES: &str = "torch, huggingface_hub, qwen_tts, soundfile, numpy, modelscope";

pub struct Qwen3Environment {
    root: PathBuf,
    requirements: Option<PathBuf>,
    system_python: Option<PathBuf>,
    log_directory: PathBuf,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentStatus {
    /// True when the managed virtualenv can import every runtime dependency.
    pub ready: bool,
    /// Where the virtualenv lives; `None` when it has not been created yet.
    pub venv_python: Option<String>,
    /// Human readable hint describing what is missing.
    pub detail: String,
    /// True when this preparation replaced a CPU torch build with a CUDA one,
    /// which means the running service must restart to pick it up.
    pub cuda_installed: bool,
}

impl Qwen3Environment {
    pub fn for_current_app(root: PathBuf, log_directory: PathBuf) -> Self {
        Self {
            requirements: locate_requirements(),
            system_python: super::qwen3_service::locate_python(),
            root,
            log_directory,
        }
    }

    pub fn venv_python(&self) -> Option<PathBuf> {
        self.venv_python_path().filter(|path| path.is_file())
    }

    fn venv_python_path(&self) -> Option<PathBuf> {
        let venv = self.root.join("venv");
        let candidate = if cfg!(windows) {
            venv.join("Scripts").join("python.exe")
        } else {
            venv.join("bin").join("python")
        };
        Some(candidate)
    }

    /// Checks the managed environment without touching it.
    pub fn status(&self) -> EnvironmentStatus {
        let Some(python) = self.venv_python() else {
            return EnvironmentStatus {
                ready: false,
                venv_python: None,
                detail: "尚未创建语音运行环境".to_owned(),
                cuda_installed: false,
            };
        };
        if self.environment_is_warm() {
            return EnvironmentStatus {
                ready: true,
                venv_python: Some(python.display().to_string()),
                detail: "运行环境已就绪".to_owned(),
                cuda_installed: false,
            };
        }
        match probe_modules(&python) {
            Ok(()) => {
                self.mark_ready();
                EnvironmentStatus {
                    ready: true,
                    venv_python: Some(python.display().to_string()),
                    detail: "运行环境已就绪".to_owned(),
                    cuda_installed: false,
                }
            }
            Err(detail) => EnvironmentStatus {
                ready: false,
                venv_python: Some(python.display().to_string()),
                detail,
                cuda_installed: false,
            },
        }
    }

    /// Path of the marker that records a successful full probe.
    fn ready_marker(&self) -> PathBuf {
        self.root.join(".environment-ready")
    }

    /// Identifies the environment a marker belongs to: the interpreter plus the
    /// requirements file, so reinstalling either invalidates the marker.
    fn readiness_stamp(&self, python: &Path) -> Option<String> {
        let modified = std::fs::metadata(python).ok()?.modified().ok()?;
        let seconds = modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let requirements = self
            .requirements
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or_else(|| "0".to_owned(), |meta| meta.len().to_string());
        Some(format!("{seconds}:{requirements}"))
    }

    /// True when a previous probe passed for this exact environment. Importing
    /// the model stack takes tens of seconds, and preparation runs on every 播报
    /// toggle, so the successful probe is remembered instead of repeated.
    fn environment_is_warm(&self) -> bool {
        let Some(python) = self.venv_python_path() else {
            return false;
        };
        let Some(stamp) = self.readiness_stamp(&python) else {
            return false;
        };
        std::fs::read_to_string(self.ready_marker())
            .is_ok_and(|stored| stored.trim() == stamp)
    }

    fn mark_ready(&self) {
        let Some(python) = self.venv_python_path() else {
            return;
        };
        if let Some(stamp) = self.readiness_stamp(&python) {
            let _ = std::fs::write(self.ready_marker(), stamp);
        }
    }

    /// Creates the virtualenv when needed and installs the runtime requirements.
    ///
    /// `progress` receives `(stage, message)` pairs so the caller can stream them.
    pub async fn prepare(
        &self,
        index_url: Option<&str>,
        progress: impl Fn(&str, &str) + Send + 'static,
    ) -> Result<EnvironmentStatus, MediaIoError> {
        if self.status().ready {
            // A ready environment can still be CPU-only: the pip mirror serves
            // CPU torch on Windows, so the machine's GPU would never be used.
            let repaired = self.repair_cuda_torch(&progress).await;
            progress("ready", "运行环境已就绪");
            let mut status = self.status();
            status.cuda_installed = repaired;
            return Ok(status);
        }
        let system_python = self.system_python.clone().ok_or_else(|| {
            MediaIoError::coded(
                "TTS_SERVICE_PYTHON_MISSING",
                "未检测到 Python 3，请先安装 Python 3.10 及以上版本",
                false,
            )
        })?;
        let venv_python = self.venv_python_path().ok_or_else(unavailable)?;

        if !venv_python.is_file() {
            progress("venv", "正在创建独立运行环境…");
            tokio::fs::create_dir_all(&self.root)
                .await
                .map_err(|_| unavailable())?;
            let venv_directory = self.root.join("venv");
            let log = self.log_file("venv.log");
            run(
                &system_python,
                &[
                    "-m",
                    "venv",
                    &venv_directory.display().to_string(),
                ],
                &self.root,
                log,
                600,
            )
            .await?;
        }
        if !venv_python.is_file() {
            return Err(unavailable());
        }

        progress("pip", "正在准备安装工具…");
        let log = self.log_file("pip.log");
        run(
            &venv_python,
            &["-m", "pip", "install", "--upgrade", "pip"],
            &self.root,
            log,
            INSTALL_TIMEOUT_SECONDS,
        )
        .await?;

        let requirements = self.requirements.as_deref().ok_or_else(|| {
            MediaIoError::coded(
                "TTS_SERVICE_SCRIPT_MISSING",
                "未找到依赖清单 requirements.txt，请重新安装应用",
                false,
            )
        })?;
        progress("deps", "正在安装语音运行依赖（torch 等，首次约 2–3 GB）…");
        let log = self.log_file("deps.log");
        let requirements_path = requirements.display().to_string();
        let mut arguments = vec![
            "-m",
            "pip",
            "install",
            "--disable-pip-version-check",
            "-r",
            requirements_path.as_str(),
        ];
        if let Some(index_url) = index_url {
            arguments.push("--index-url");
            arguments.push(index_url);
        }
        run(&venv_python, &arguments, &self.root, log, INSTALL_TIMEOUT_SECONDS).await?;

        // Requirements pulled torch from the mirror, which is the CPU build on
        // Windows; upgrade it before the environment is declared ready.
        let repaired = self.repair_cuda_torch(&progress).await;

        progress("verify", "正在校验运行环境…");
        match probe_modules(&venv_python) {
            Ok(()) => {
                progress("ready", "运行环境已就绪");
                let mut status = self.status();
                status.cuda_installed = repaired;
                Ok(status)
            }
            Err(detail) => Err(MediaIoError::coded(
                "TTS_ENVIRONMENT_INCOMPLETE",
                &format!("依赖安装后仍无法导入：{detail}"),
                true,
            )),
        }
    }

    /// True when a preparation would replace a CPU torch build with a CUDA one.
    /// The service must be stopped first: on Windows a running process keeps the
    /// torch DLLs locked, so pip cannot overwrite them.
    pub async fn needs_cuda_torch(&self) -> bool {
        if !nvidia_gpu_present() {
            return false;
        }
        let Some(python) = self.venv_python_path() else {
            return false;
        };
        python.is_file() && !torch_has_cuda(&python).await
    }

    /// Installs CUDA-enabled torch when the machine has an NVIDIA GPU but the
    /// virtualenv only holds the CPU build. Best effort: a failure keeps the
    /// working CPU environment instead of breaking speech entirely.
    async fn repair_cuda_torch(&self, progress: &impl Fn(&str, &str)) -> bool {
        if !nvidia_gpu_present() {
            return false;
        }
        let Some(venv_python) = self.venv_python_path() else {
            return false;
        };
        if !venv_python.is_file() || torch_has_cuda(&venv_python).await {
            return false;
        }
        progress(
            "gpu",
            "检测到 NVIDIA 显卡，正在安装 GPU 版 PyTorch（约 2.5 GB，首次较慢）…",
        );
        let index = cuda_torch_index(nvidia_driver_major());
        log::info!("installing CUDA-enabled torch from {index}");
        // A single stream to the wheel index is much slower than the line
        // allows, so fetch the ranges in parallel and install the local files;
        // any problem falls through to the plain pip command below.
        match super::wheel_download::fetch_and_install(
            &venv_python,
            index,
            &self.root,
            &["torch", "torchaudio"],
            progress,
        )
        .await
        {
            Ok(()) => {
                log::info!("installed CUDA-enabled torch from {index} (parallel download)");
                return true;
            }
            Err(error) => log::warn!(
                "parallel wheel download failed ({}: {}), falling back to pip",
                error.code,
                error.message
            ),
        }
        let log = self.log_file("pip-gpu.log");
        let result = run(
            &venv_python,
            &[
                "-m",
                "pip",
                "install",
                "--disable-pip-version-check",
                "--upgrade",
                "--force-reinstall",
                "--no-deps",
                "--index-url",
                index,
                "torch",
                "torchaudio",
            ],
            &self.root,
            log,
            INSTALL_TIMEOUT_SECONDS,
        )
        .await;
        match result {
            Ok(()) => {
                log::info!("installed CUDA-enabled torch from {index}");
                true
            }
            Err(error) => {
                log::warn!(
                    "cuda torch install failed, keeping the cpu build: {}",
                    error.code
                );
                false
            }
        }
    }

    fn log_file(&self, name: &str) -> std::fs::File {        let _ = std::fs::create_dir_all(&self.log_directory);
        std::fs::File::create(self.log_directory.join(name)).unwrap_or_else(|_| {
            std::fs::File::open(std::env::temp_dir()).unwrap_or_else(|_| {
                // `/dev/null` equivalent; a closed file is good enough here.
                std::fs::File::create(std::env::temp_dir().join("biliLiveHelper-null.log"))
                    .expect("temporary log file")
            })
        })
    }
}

fn unavailable() -> MediaIoError {
    MediaIoError::coded(
        "TTS_ENVIRONMENT_INCOMPLETE",
        "无法创建语音运行环境，请检查磁盘空间与权限",
        true,
    )
}

/// True when the NVIDIA driver reports at least one adapter.
fn nvidia_gpu_present() -> bool {
    let output = crate::infrastructure::process::quiet("nvidia-smi")
        .arg("-L")
        .output();
    match output {
        Ok(output) if output.status.success() => {
            nvidia_gpu_listed(&String::from_utf8_lossy(&output.stdout))
        }
        _ => false,
    }
}

/// The driver's major version, e.g. `621` from `621.40`.
fn nvidia_driver_major() -> Option<u32> {
    let output = crate::infrastructure::process::quiet("nvidia-smi")
        .args(["--query-gpu=driver_version", "--format=csv,noheader"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_driver_major(&String::from_utf8_lossy(&output.stdout))
}

fn parse_driver_major(stdout: &str) -> Option<u32> {
    stdout
        .lines()
        .find_map(|line| line.trim().split('.').next()?.trim().parse().ok())
}

/// Newest CUDA build the driver can run; the oldest index is the floor.
fn cuda_torch_index(driver_major: Option<u32>) -> &'static str {
    let major = driver_major.unwrap_or(0);
    CUDA_TORCH_INDEXES
        .iter()
        .find(|(_, minimum)| major >= *minimum)
        .map_or(CUDA_TORCH_INDEXES[CUDA_TORCH_INDEXES.len() - 1].0, |(index, _)| *index)
}

/// `nvidia-smi -L` prints one `GPU 0: NVIDIA GeForce RTX ...` line per adapter.
fn nvidia_gpu_listed(stdout: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.trim_start().starts_with("GPU "))
}

/// Whether the virtualenv's torch was built with CUDA support.
async fn torch_has_cuda(venv_python: &std::path::Path) -> bool {
    // Importing torch costs about four seconds, and preparation runs on every
    // 播报 toggle; the build's own version file answers the same question.
    if let Some(has_cuda) = torch_has_cuda_fast(venv_python) {
        return has_cuda;
    }
    let output = crate::infrastructure::process::quiet_tokio(venv_python)
        .args(["-c", "import torch;print(1 if torch.version.cuda else 0)"])
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim() == "1"
        }
        _ => false,
    }
}

/// Reads `torch/version.py`; `None` means the layout was not recognised.
fn torch_has_cuda_fast(venv_python: &std::path::Path) -> Option<bool> {
    let packages = site_packages(venv_python)?;
    let text = std::fs::read_to_string(packages.join("torch").join("version.py")).ok()?;
    parse_torch_cuda(&text)
}

/// `cuda = '13.0'` / `cuda: Optional[str] = '13.0'` on a CUDA build,
/// `cuda = None` on the CPU one.
fn parse_torch_cuda(version_py: &str) -> Option<bool> {
    version_py.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("cuda")?;
        // Guard against a longer identifier such as `cuda_version`.
        if !rest.starts_with([' ', ':', '=', '\t']) {
            return None;
        }
        let value = rest.split_once('=')?.1.trim().trim_matches(['"', '\'']);
        Some(!value.is_empty() && value != "None")
    })
}

/// `<venv>/Lib/site-packages` on Windows, `<venv>/lib/pythonX.Y/...` elsewhere.
fn site_packages(venv_python: &std::path::Path) -> Option<PathBuf> {
    let root = venv_python.parent()?.parent()?;
    let windows = root.join("Lib").join("site-packages");
    if windows.is_dir() {
        return Some(windows);
    }
    let lib = root.join("lib");
    let entry = std::fs::read_dir(lib)
        .ok()?
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with("python"))?;
    Some(entry.path().join("site-packages"))
}

/// Runs a Python tool, appending its output to `log`, and maps failures to a
/// coded error that includes the log path so the operator can inspect it.
async fn run(
    program: &Path,
    arguments: &[&str],
    working_directory: &Path,
    log: std::fs::File,
    timeout_seconds: u64,
) -> Result<(), MediaIoError> {
    let mut command = crate::infrastructure::process::quiet_tokio(program);
    command
        .args(arguments)
        .current_dir(working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().map_err(|_| unavailable())?))
        .stderr(Stdio::from(log));
    log::info!(
        "running {} {} in {}",
        program.display(),
        arguments.join(" "),
        working_directory.display()
    );
    let child = command.spawn().map_err(|error| {
        log::warn!("python helper spawn failed: {error}");
        MediaIoError::coded(
            "TTS_ENVIRONMENT_INCOMPLETE",
            "无法启动 Python，请确认安装完整",
            true,
        )
    })?;
    let status = tokio::time::timeout(
        Duration::from_secs(timeout_seconds),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| {
        MediaIoError::coded(
            "TTS_ENVIRONMENT_INCOMPLETE",
            "依赖安装超时，请检查网络后重试",
            true,
        )
    })?
    .map_err(|_| unavailable())?;
    if status.status.success() {
        Ok(())
    } else {
        Err(MediaIoError::coded(
            "TTS_ENVIRONMENT_INCOMPLETE",
            &format!("依赖安装失败（退出码 {}），请查看日志", status.status),
            true,
        ))
    }
}

fn probe_modules(python: &Path) -> Result<(), String> {
    let output = crate::infrastructure::process::quiet(python)
        .args(["-c", &format!("import {REQUIRED_MODULES}")])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("无法执行 Python：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let missing = stderr
            .lines()
            .find(|line| line.contains("ModuleNotFoundError") || line.contains("ImportError"))
            .unwrap_or("缺少运行依赖")
            .trim()
            .to_owned();
        Err(missing)
    }
}

/// The requirements file ships beside `server.py`.
fn locate_requirements() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("QWEN3_TTS_REQUIREMENTS") {
        let path = PathBuf::from(override_path);
        if path.is_file() {
            return Some(path);
        }
    }
    let server = super::qwen3_service::locate_script()?;
    let path = server.parent()?.join("requirements.txt");
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::{
        cuda_torch_index, nvidia_gpu_listed, parse_driver_major, parse_torch_cuda,
        CUDA_TORCH_INDEXES, Qwen3Environment,
    };

    #[test]
    fn the_torch_build_reports_cuda_from_its_version_file() {
        assert_eq!(
            parse_torch_cuda("__version__ = '2.14.1+cu130'\ncuda: Optional[str] = '13.0'\n"),
            Some(true)
        );
        assert_eq!(
            parse_torch_cuda("__version__ = '2.15.0+cpu'\ncuda: Optional[str] = None\n"),
            Some(false)
        );
        assert_eq!(parse_torch_cuda("cuda = '13.0'\n"), Some(true));
        // A longer identifier must not be mistaken for the field.
        assert_eq!(parse_torch_cuda("cuda_version = '13.0'\n"), None);
        assert_eq!(parse_torch_cuda("__version__ = '2.15.0'\n"), None);
    }

    #[test]
    fn the_cuda_index_follows_the_driver_version() {
        assert_eq!(cuda_torch_index(Some(621)), CUDA_TORCH_INDEXES[0].0);
        assert_eq!(cuda_torch_index(Some(580)), CUDA_TORCH_INDEXES[0].0);
        // Blackwell cards need cu128+, older drivers still get cu124.
        assert_eq!(cuda_torch_index(Some(575)), CUDA_TORCH_INDEXES[1].0);
        assert_eq!(cuda_torch_index(Some(550)), CUDA_TORCH_INDEXES[2].0);
        // Unknown or ancient drivers fall back to the oldest index.
        assert_eq!(cuda_torch_index(None), CUDA_TORCH_INDEXES[2].0);
        assert_eq!(cuda_torch_index(Some(470)), CUDA_TORCH_INDEXES[2].0);
    }

    #[test]
    fn the_driver_major_is_read_from_the_query_output() {
        assert_eq!(parse_driver_major("621.40\n"), Some(621));
        assert_eq!(parse_driver_major("  535.104.05\n"), Some(535));
        assert_eq!(parse_driver_major(""), None);
        assert_eq!(parse_driver_major("unknown"), None);
    }

    #[test]
    fn nvidia_smi_output_is_recognised_only_when_an_adapter_is_listed() {
        assert!(nvidia_gpu_listed(
            "GPU 0: NVIDIA GeForce RTX 4070 (UUID: GPU-1234)\n"
        ));
        assert!(nvidia_gpu_listed(
            "GPU 0: NVIDIA GeForce RTX 3060 (UUID: GPU-a)\nGPU 1: NVIDIA GeForce RTX 3060 (UUID: GPU-b)\n"
        ));
        // A driver that answers but exposes no adapter must not trigger the
        // multi-gigabyte CUDA download.
        assert!(!nvidia_gpu_listed(""));
        assert!(!nvidia_gpu_listed(
            "NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver."
        ));
    }

    #[test]
    fn reports_missing_environment_before_anything_is_installed() {
        let directory = tempfile::tempdir().unwrap();
        let environment = Qwen3Environment::for_current_app(
            directory.path().to_path_buf(),
            directory.path().to_path_buf(),
        );
        let status = environment.status();
        assert!(!status.ready);
        assert!(status.venv_python.is_none());
    }

    #[test]
    fn venv_python_path_follows_the_platform_layout() {
        let directory = tempfile::tempdir().unwrap();
        let environment = Qwen3Environment::for_current_app(
            directory.path().to_path_buf(),
            directory.path().to_path_buf(),
        );
        let path = environment.venv_python_path().unwrap();
        assert!(path.starts_with(directory.path().join("venv")));
        let expected = if cfg!(windows) { "python.exe" } else { "python" };
        assert_eq!(path.file_name().unwrap(), expected);
    }
}

/// Publishes one preparation stage to the UI. Both the on-demand path and the
/// start-up path use it, so the progress panel looks identical either way.
pub fn emit_progress(app: &tauri::AppHandle, stage: &str, message: &str) {
    use tauri::Emitter;
    let _ = app.emit(
        ENVIRONMENT_PROGRESS_EVENT,
        serde_json::json!({ "stage": stage, "message": message }),
    );
}