//! Optional local topic classifier. Model files are data only. The user supplies llama-server.
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Copy)]
struct Model {
    size: &'static str,
    revision: &'static str,
    bytes: u64,
    digest: &'static str,
}

const MODELS: [Model; 2] = [
    Model {
        size: "0.5",
        revision: "9217f5db79a29953eb74d5343926648285ec7e67",
        bytes: 491_400_032,
        digest: "74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db",
    },
    Model {
        size: "1.5",
        revision: "91cad51170dc346986eccefdc2dd33a9da36ead9",
        bytes: 1_117_320_736,
        digest: "6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e",
    },
];
impl Model {
    fn file(self) -> String {
        format!("qwen2.5-{}b-instruct-q4_k_m.gguf", self.size)
    }
    fn url(self) -> String {
        format!(
            "https://huggingface.co/Qwen/Qwen2.5-{}B-Instruct-GGUF/resolve/{}/{}",
            self.size,
            self.revision,
            self.file()
        )
    }
}

#[derive(Default)]
struct Progress {
    cancel: AtomicBool,
    bytes: AtomicU64,
    partial: Mutex<Option<PathBuf>>,
}
impl Progress {
    fn cleanup(&self) {
        if let Some(path) = self.partial.lock().unwrap().take() {
            let _ = fs::remove_file(path);
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Relaxed) {
            Err("Cancelled".into())
        } else {
            Ok(())
        }
    }
}

fn verify(
    mut input: impl Read,
    mut output: impl Write,
    model: Model,
    progress: &Progress,
) -> Result<(), String> {
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    let mut total = 0;
    loop {
        progress.check()?;
        let n = input
            .read(&mut buf)
            .map_err(|_| "Could not read model data")?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > model.bytes {
            return Err("Model exceeds the published size".into());
        }
        hash.update(&buf[..n]);
        output
            .write_all(&buf[..n])
            .map_err(|_| "Could not save model. Check available disk space.")?;
        progress.bytes.store(total, Relaxed);
    }
    if total != model.bytes || format!("{:x}", hash.finalize()) != model.digest {
        return Err("Model size or SHA-256 mismatch. Remove the damaged file and retry.".into());
    }
    progress.check()
}

fn download(path: &Path, model: Model, progress: &Progress) -> Result<(), String> {
    let response = reqwest::blocking::Client::builder()
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(3600))
        .build()
        .and_then(|client| client.get(model.url()).send())
        .and_then(|r| r.error_for_status())
        .map_err(|_| "Download failed. Check access to Hugging Face.")?;
    if response.content_length().is_some_and(|n| n != model.bytes) {
        return Err("Unexpected model size".into());
    }
    cache(path, model, response, progress)
}

fn cache(path: &Path, model: Model, input: impl Read, progress: &Progress) -> Result<(), String> {
    progress.check()?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("{}.part", std::process::id()));
    let mut file = {
        let mut guard = progress.partial.lock().unwrap();
        progress.check()?;
        let file = File::create_new(&tmp).map_err(|e| e.to_string())?;
        *guard = Some(tmp.clone());
        file
    };
    let result = verify(input, &mut file, model, progress)
        .and_then(|_| file.sync_all().map_err(|e| e.to_string()))
        .and_then(|_| progress.check())
        .and_then(|_| fs::hard_link(&tmp, path).map_err(|e| e.to_string()));
    drop(file);
    progress.cleanup();
    result
}

struct Server {
    child: Child,
    port: u16,
    id: String,
    ready: bool,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn server_command(exe: &Path, path: &Path, port: u16, id: &str) -> Command {
    let mut cmd = Command::new(exe);
    // Keep parent credentials and llama-server overrides out of this process.
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LOCALAPPDATA",
        "XDG_RUNTIME_DIR",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.arg("-m")
        .arg(path)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--alias",
            id,
            "--ctx-size",
            "2048",
            "--offline",
            "--no-webui",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

enum Done {
    Download,
    Verified(PathBuf),
    Listening,
}
struct Work {
    progress: Arc<Progress>,
    rx: mpsc::Receiver<Result<Done, String>>,
    label: &'static str,
}
impl Drop for Work {
    fn drop(&mut self) {
        self.progress.cancel.store(true, Relaxed);
        self.progress.cleanup();
    }
}
impl Work {
    fn run(
        label: &'static str,
        job: impl FnOnce(&Progress) -> Result<Done, String> + Send + 'static,
    ) -> Self {
        let progress = Arc::new(Progress::default());
        let p = progress.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(job(&p));
        });
        Self {
            progress,
            rx,
            label,
        }
    }
}

fn hardware() -> (usize, String) {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    #[cfg(target_os = "macos")]
    let ram = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok()?.trim().parse::<u64>().ok())
        .map(|n| n >> 20);
    #[cfg(target_os = "linux")]
    let ram = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
        })
        .map(|n| n >> 10);
    #[cfg(windows)]
    let ram: Option<u64> = None;
    let recommended = usize::from(threads >= 4 && ram.is_some_and(|m| m >= 7168));
    let memory = ram
        .map(|m| format!(" · {:.1} GiB RAM", m as f64 / 1024.))
        .unwrap_or_default();
    (
        recommended,
        format!(
            "{} {} · {threads} logical CPUs{memory}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    )
}

#[derive(Default)]
pub struct Local {
    hardware: Option<(usize, String)>,
    choice: usize,
    exe: rune::TextEdit,
    cache_path: Option<PathBuf>,
    installed: bool,
    notice: String,
    work: Option<Work>,
    server: Option<Server>,
}

impl Local {
    pub fn endpoint(&self) -> Option<(u16, String)> {
        self.server
            .as_ref()
            .filter(|s| s.ready)
            .map(|s| (s.port, s.id.clone()))
    }

    fn start(&mut self, path: PathBuf) -> Result<(), String> {
        let exe = Path::new(self.exe.text.trim());
        if !exe.is_absolute() || !exe.is_file() {
            return Err("Enter the full path of your installed llama-server executable.".into());
        }
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|s| s.local_addr())
            .map_err(|e| e.to_string())?
            .port();
        let id = format!("ballast-topic-{}-{port}", std::process::id());
        let child = server_command(exe, &path, port, &id)
            .spawn()
            .map_err(|e| format!("Could not start llama-server. {e}"))?;
        self.server = Some(Server {
            child,
            port,
            id: id.clone(),
            ready: false,
        });
        self.work = Some(Work::run("Loading model", move |p| {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(90) {
                p.check()?;
                if crate::analyst::models(port).is_ok_and(|ids| ids.contains(&id)) {
                    return Ok(Done::Listening);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err("Server did not become ready. Check your llama.cpp version.".into())
        }));
        Ok(())
    }

    fn poll(&mut self) -> Result<bool, String> {
        if let Some(s) = &mut self.server {
            if s.child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Err("llama-server exited. Check its version and available memory.".into());
            }
        }
        let Some(work) = &self.work else {
            return Ok(false);
        };
        let result = match work.rx.try_recv() {
            Ok(done) => done?,
            Err(mpsc::TryRecvError::Empty) => return Ok(false),
            Err(_) => return Err("Model setup interrupted".into()),
        };
        self.work = None;
        match result {
            Done::Download => {
                self.installed = true;
                self.notice = "Verified and saved locally.".into();
            }
            Done::Verified(path) => self.start(path)?,
            Done::Listening => {
                if let Some(s) = &mut self.server {
                    s.ready = true;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn prepare(&mut self) {
        if self.hardware.is_none() {
            let hardware = hardware();
            self.choice = hardware.0;
            self.hardware = Some(hardware);
            if let Some(path) = find_server() {
                self.exe.replace_text(path.to_string_lossy().into_owned());
            }
        }
        self.locate();
    }

    fn locate(&mut self) {
        self.cache_path = directories::ProjectDirs::from("dev", "Ballast", "Ballast").map(|dirs| {
            dirs.data_local_dir()
                .join("models")
                .join(MODELS[self.choice].file())
        });
        self.installed = self.cache_path.as_ref().is_some_and(|p| p.is_file());
    }

    pub fn refresh(&mut self, tx: &mut rune::Tx) -> bool {
        let active = self.work.is_some();
        if !active && self.server.is_none() {
            return false;
        }
        let failed = if let Err(e) = self.poll() {
            self.server = None;
            self.work = None;
            self.notice = e;
            true
        } else {
            false
        };
        if self.work.is_some() {
            tx.wake_after(Duration::from_millis(200));
        } else if self.server.is_some() {
            tx.wake_after(Duration::from_secs(2));
        }
        active || failed
    }

    pub fn show(&self, k: crate::Ink) -> rune::El {
        use crate::{style::*, Desk};
        let mut panel = rune::col().gap(12.);
        if let Some((port, _)) = self.endpoint() {
            return panel.child(
                line()
                    .child(k.dot(k.up))
                    .child(k.body(format!("Running on 127.0.0.1 · port {port}")))
                    .child(
                        k.button("stop-local", "Stop server", false)
                            .on_press(|s: &mut Desk| s.local.server = None),
                    ),
            );
        }
        if let Some((index, details)) = &self.hardware {
            panel = panel.child(
                k.label(format!("{details} · Recommended {}B", MODELS[*index].size))
                    .wrap(),
            );
        }
        if let Some(work) = &self.work {
            let progress =
                work.progress.bytes.load(Relaxed) as f32 / MODELS[self.choice].bytes as f32;
            return panel
                .child(
                    line()
                        .child(k.body(work.label))
                        .child(k.label(format!("{:.0}%", progress * 100.)))
                        .child(space())
                        .child(k.button("cancel-setup", "Cancel", false).on_press(
                            |s: &mut Desk| {
                                s.local.work = None;
                                s.local.server = None;
                                s.local.notice = "Cancelled".into();
                                s.local.locate();
                            },
                        )),
                )
                .child(
                    rune::el().h(4.).fill(k.rule).child(
                        rune::el()
                            .h_full()
                            .w_frac(progress.clamp(0., 1.))
                            .fill(k.up),
                    ),
                );
        }
        panel = panel.child(flow().children(MODELS.iter().enumerate().map(|(i, m)| {
            k.button(
                format!("local-model-{i}"),
                format!("Qwen 2.5 {}B · {} MB", m.size, m.bytes / 1_000_000),
                self.choice == i,
            )
            .on_press(move |s: &mut Desk| {
                s.local.choice = i;
                s.local.notice.clear();
                s.local.locate();
            })
        })));
        let Some(path) = self.cache_path.clone() else {
            return panel.child(k.label("Model folder unavailable."));
        };
        let model = MODELS[self.choice];
        panel=panel.child(k.label(path.display().to_string()).wrap().selectable(true))
            .child(k.label("Q4_K_M weights require a separate llama.cpp installation. Quitting Ballast stops its local server.").wrap());
        if self.installed {
            panel = panel
                .child(
                    k.field("model-server", "Full path to llama-server", &self.exe)
                        .on_edit(|s: &mut Desk| &mut s.local.exe),
                )
                .child(
                    k.button("start-local", "Verify and start on loopback", false)
                        .self_start()
                        .disabled(self.exe.text.trim().is_empty())
                        .on_press(move |s: &mut Desk| {
                            let path = path.clone();
                            s.local.notice.clear();
                            s.local.work = Some(Work::run("Checking SHA-256", move |p| {
                                verify(
                                    File::open(&path).map_err(|e| e.to_string())?,
                                    std::io::sink(),
                                    model,
                                    p,
                                )?;
                                Ok(Done::Verified(path))
                            }));
                        }),
                );
        } else {
            panel = panel.child(
                k.button(
                    "download-local",
                    "Download GGUF from Qwen on Hugging Face",
                    false,
                )
                .self_start()
                .on_press(move |s: &mut Desk| {
                    let path = path.clone();
                    s.local.notice.clear();
                    s.local.work = Some(Work::run("Downloading and checking SHA-256", move |p| {
                        download(&path, model, p)?;
                        Ok(Done::Download)
                    }));
                }),
            );
        }
        if !self.notice.is_empty() {
            panel = panel.child(k.label(&self.notice).wrap().color(k.gold));
        }
        panel
    }
}

fn find_server() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths)
        .chain([
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ])
        .filter(|p| p.is_absolute())
        .map(|dir| dir.join(format!("llama-server{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_publishes_only_verified_data_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("model.gguf");
        let model = Model {
            bytes: 3,
            digest: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ..MODELS[0]
        };
        for bad in ["ab", "abd", "abcd"] {
            assert!(cache(&path, model, bad.as_bytes(), &Progress::default()).is_err());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        }
        let cancelled = Progress::default();
        cancelled.cancel.store(true, Relaxed);
        assert!(cache(&path, model, b"abc".as_slice(), &cancelled).is_err());
        assert!(!path.exists());
        cache(&path, model, b"abc".as_slice(), &Progress::default()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        fs::write(&path, b"existing file").unwrap();
        assert!(cache(&path, model, b"abc".as_slice(), &Progress::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing file");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn download_sources_are_pinned_and_setup_is_opt_in() {
        let local = Local::default();
        assert!(local.work.is_none() && local.server.is_none());
        assert!(local.endpoint().is_none());
        for model in MODELS {
            assert!(model.url().starts_with("https://huggingface.co/Qwen/"));
            assert!(model
                .url()
                .contains(&format!("/resolve/{}/", model.revision)));
            assert_eq!(model.revision.len(), 40);
            assert_eq!(model.digest.len(), 64);
            assert!(model.digest.bytes().all(|c| c.is_ascii_hexdigit()));
            assert!(model.bytes < 1_200_000_000);
        }
    }

    #[test]
    fn local_server_uses_loopback_only_and_no_parent_secrets() {
        let cmd = server_command(
            Path::new("llama-server"),
            Path::new("model.gguf"),
            54321,
            "test",
        );
        let args = cmd
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>();
        assert!(args.windows(2).any(|pair| pair == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|pair| pair == ["--port", "54321"]));
        assert!(args.contains(&"--offline") && args.contains(&"--no-webui"));
        assert!(cmd
            .get_envs()
            .all(|(k, _)| !k.to_string_lossy().contains("KEY")));
    }
}
