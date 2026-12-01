use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixDatagram, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[derive(Clone, Deserialize, Serialize)]
struct Config {
    #[serde(default)]
    resident_model: bool,
    model: String,
    device: String,
    language: String,
    auto_input: bool,
    microphone: Option<String>,
    max_seconds: u64,
    #[serde(default)]
    show_panel: bool,
    #[serde(default = "default_compute")]
    compute_type: String,
    #[serde(default = "default_beam")]
    beam_size: u32,
    #[serde(default)]
    hotwords: String,
    #[serde(default = "default_punctuation")]
    rime_dictionary: bool,
    #[serde(default = "default_punctuation")]
    punctuation: bool,
    #[serde(default = "default_punctuation")]
    learning: bool,
    #[serde(default = "default_punctuation")]
    live_preview: bool,
    #[serde(default)]
    gpu_uuid: String,
    #[serde(default = "default_gpu_min_free")]
    gpu_min_free_mib: u64,
    #[serde(default = "default_idle_unload")]
    idle_unload_seconds: u64,
    #[serde(default)]
    auto_stop_silence_ms: u64,
    #[serde(default = "default_punctuation")]
    sound_feedback: bool,
    #[serde(default = "default_punctuation")]
    clipboard_fallback: bool,
    #[serde(default)]
    clean_fillers: bool,
    #[serde(default)]
    precise_model: String,
    #[serde(default)]
    speaker_verify: bool,
    #[serde(default = "default_speaker_threshold")]
    speaker_threshold: f32,
}
fn default_punctuation() -> bool {
    true
}
fn default_compute() -> String {
    "float16".into()
}
fn default_beam() -> u32 {
    5
}
fn default_gpu_min_free() -> u64 {
    6144
}
fn default_idle_unload() -> u64 {
    300
}
fn default_speaker_threshold() -> f32 {
    0.55
}
#[derive(Clone, Serialize, Deserialize)]
struct State {
    phase: String,
    message: String,
    text: String,
    started: f64,
}
struct Transcription {
    text: String,
    speaker_rejected: bool,
}
enum Event {
    Ready,
    Result(io::Result<Transcription>),
}
fn chinese_error(error: &io::Error) -> String {
    let raw = error.to_string();
    eprintln!("青音错误详情：{raw}");
    let lower = raw.to_lowercase();
    if lower.contains("out of memory") || lower.contains("显存不足") {
        return "显存不足，无法加载或运行识别模型。请关闭其他占用显存的软件，或在青音设置中将识别设备改为 CPU。".into();
    }
    if lower.contains("cuda") || lower.contains("cudnn") || lower.contains("cublas") {
        return "显卡识别引擎不可用，请检查 NVIDIA 驱动，或在青音设置中改用 CPU。".into();
    }
    if error.kind() == io::ErrorKind::NotFound || lower.contains("no such file") {
        return "所需文件或程序不存在，请检查模型路径和青音安装是否完整。".into();
    }
    if error.kind() == io::ErrorKind::PermissionDenied || lower.contains("permission denied") {
        return "没有访问权限，请检查相关文件或设备的权限。".into();
    }
    if raw.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        return raw;
    }
    "程序运行遇到错误，请重试。详细原因已记录在青音日志中。".into()
}
fn worker_reply(output: &mut impl BufRead) -> io::Result<Value> {
    let mut line = String::new();
    if output.read_line(&mut line)? == 0 {
        return Err(io::Error::other(
            "识别进程意外退出，请检查模型和运行环境；详细原因见青音日志。",
        ));
    }
    let value: Value = serde_json::from_str(&line)
        .map_err(|_| io::Error::other("识别进程返回了无效数据，请重试；详细原因见青音日志。"))?;
    if let Some(error) = value["error"].as_str() {
        return Err(io::Error::other(error.to_owned()));
    }
    Ok(value)
}
fn connect_resident(sock_path: &Path) -> io::Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(sock_path) {
        return Ok(stream);
    }
    let start = Command::new("systemctl")
        .args(["--user", "start", "qingyin-model.service"])
        .output()?;
    if !start.status.success() {
        return Err(io::Error::other(format!(
            "常驻模型服务启动失败：{}",
            String::from_utf8_lossy(&start.stderr).trim()
        )));
    }
    for _ in 0..250 {
        if let Ok(stream) = UnixStream::connect(sock_path) {
            return Ok(stream);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other(
        "常驻模型服务无法连接，请关闭常驻模式后重试",
    ))
}
struct Worker {
    child: Option<Child>,
    cancel_sock: Option<UnixStream>,
    job: Option<Sender<PathBuf>>,
    events: Receiver<Event>,
    reader: Option<thread::JoinHandle<()>>,
}
impl Worker {
    fn new(home: &Path, rt: &Path, cfg: &Config, context: String) -> io::Result<Self> {
        let compute = if cfg.device == "cpu" {
            "int8".to_owned()
        } else {
            cfg.compute_type.clone()
        };
        let (job, jobs) = mpsc::channel::<PathBuf>();
        let (tx, events) = mpsc::channel();
        let c = cfg.clone();

        if cfg.resident_model {
            let mut stream = connect_resident(&rt.join("model.sock"))?;
            let cancel_sock = stream.try_clone()?;
            let mut output = BufReader::new(stream.try_clone()?);
            let hello = json!({
                "model": c.model,
                "device": c.device,
                "compute": compute,
                "gpu_uuid": c.gpu_uuid,
                "gpu_min_free_mib": c.gpu_min_free_mib,
                "idle_unload_seconds": c.idle_unload_seconds,
            });
            writeln!(stream, "{hello}")?;
            stream.flush()?;
            let reader = thread::spawn(move || {
                let result = (|| -> io::Result<Transcription> {
                    let v = worker_reply(&mut output)?;
                    if v["ready"] != true {
                        return Err(io::Error::other("本地模型未就绪"));
                    }
                    let _ = tx.send(Event::Ready);
                    let path = jobs.recv().map_err(io::Error::other)?;
                    writeln!(
                        stream,
                        "{}",
                        json!({"path":path,"language":c.language,"beam_size":c.beam_size,"hotwords":c.hotwords,"rime_dictionary":c.rime_dictionary,"punctuation":c.punctuation,"learning":c.learning,"clean_fillers":c.clean_fillers,"speaker_verify":c.speaker_verify,"speaker_threshold":c.speaker_threshold,"context":context})
                    )?;
                    stream.flush()?;
                    let v = worker_reply(&mut output)?;
                    let text = v["text"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| io::Error::other("识别结果格式错误"))?;
                    Ok(Transcription {
                        text,
                        speaker_rejected: v["speaker_rejected"].as_bool().unwrap_or(false),
                    })
                })();
                let _ = tx.send(Event::Result(result));
            });
            return Ok(Self {
                child: None,
                cancel_sock: Some(cancel_sock),
                job: Some(job),
                events,
                reader: Some(reader),
            });
        }

        let mut child = Command::new(home.join(".venv/bin/python"))
            .arg(home.join("python/asr.py"))
            .arg(&cfg.model)
            .arg(&cfg.device)
            .arg(&compute)
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let reader = thread::spawn(move || {
            let result = (|| -> io::Result<Transcription> {
                let v = worker_reply(&mut output)?;
                if v["ready"] != true {
                    return Err(io::Error::other("本地模型未就绪"));
                }
                let _ = tx.send(Event::Ready);
                // A stop can arrive before loading finishes; queue the audio until ready.
                let path = jobs.recv().map_err(io::Error::other)?;
                writeln!(
                    input,
                    "{}",
                    json!({"path":path,"language":c.language,"beam_size":c.beam_size,"hotwords":c.hotwords,"rime_dictionary":c.rime_dictionary,"punctuation":c.punctuation,"learning":c.learning,"clean_fillers":c.clean_fillers,"speaker_verify":c.speaker_verify,"speaker_threshold":c.speaker_threshold,"context":context})
                )?;
                input.flush()?;
                let v = worker_reply(&mut output)?;
                let text = v["text"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("识别结果格式错误"))?;
                Ok(Transcription {
                    text,
                    speaker_rejected: v["speaker_rejected"].as_bool().unwrap_or(false),
                })
            })();
            let _ = tx.send(Event::Result(result));
        });
        Ok(Self {
            child: Some(child),
            cancel_sock: None,
            job: Some(job),
            events,
            reader: Some(reader),
        })
    }
    fn transcribe(&self, path: &Path) -> io::Result<()> {
        self.job
            .as_ref()
            .unwrap()
            .send(path.to_owned())
            .map_err(io::Error::other)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // Also interrupt loading or inference on cancellation, rather than waiting for it.
        self.job.take();
        if let Some(sock) = self.cancel_sock.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
fn runtime() -> PathBuf {
    PathBuf::from(env::var("XDG_RUNTIME_DIR").expect("需要图形用户会话 / XDG_RUNTIME_DIR"))
        .join("qingyin")
}
fn state_write(path: &Path, state: &State) {
    let tmp = path.with_extension("tmp");
    if let Ok(data) = serde_json::to_vec(state) {
        let _ = fs::write(&tmp, data);
        let _ = fs::rename(tmp, path);
    }
}
fn set_state(s: &Arc<Mutex<State>>, path: &Path, phase: &str, message: &str, text: &str) {
    let mut state = s.lock().unwrap();
    state.phase = phase.into();
    state.message = message.into();
    state.text = text.into();
    if phase == "recording" {
        state.started = now();
    }
    state_write(path, &state);
}
fn focused() -> Option<u64> {
    let out = Command::new("niri")
        .args(["msg", "--json", "windows"])
        .output()
        .ok()?;
    let windows: Vec<Value> = serde_json::from_slice(&out.stdout).ok()?;
    windows
        .iter()
        .find(|w| w["is_focused"] == true)?
        .get("id")?
        .as_u64()
}
fn same_input_target(
    original_window: Option<u64>,
    current_window: Option<u64>,
    original_context: &str,
    current_context: &str,
) -> bool {
    if !original_context.is_empty() {
        // Layer-shell launchers are not normal niri windows. The focused fcitx
        // input context identifies their text field without weakening protection.
        original_context == current_context
    } else {
        original_window.is_some() && original_window == current_window
    }
}
fn clipboard(text: &str) -> io::Result<()> {
    let exe = env::var("HOME").unwrap() + "/.local/bin/wl-copy";
    let mut c = Command::new(if Path::new(&exe).exists() {
        exe
    } else {
        "wl-copy".into()
    })
    .stdin(Stdio::piped())
    .spawn()?;
    c.stdin.take().unwrap().write_all(text.as_bytes())?;
    if !c.wait()?.success() {
        return Err(io::Error::other("复制失败"));
    }
    Ok(())
}
fn commit(text: &str, rt: &Path, event: Option<f64>) -> io::Result<()> {
    let local = rt.join("commit.sock");
    let _ = fs::remove_file(&local);
    let sock = UnixDatagram::bind(&local)?;
    sock.set_read_timeout(Some(Duration::from_millis(800)))?;
    let result = (|| {
        let payload = match event {
            Some(event) => format!("\u{1f}qingyin:learn:{event}\n{text}"),
            None => text.to_owned(),
        };
        sock.send_to(
            payload.as_bytes(),
            rt.parent().unwrap().join("qingyin-fcitx.sock"),
        )?;
        let mut buf = [0; 32];
        let n = sock.recv(&mut buf)?;
        match &buf[..n] {
            b"ok" => Ok(()),
            b"sensitive" => Err(io::Error::other("当前是密码或敏感输入框，已跳过自动输入")),
            _ => Err(io::Error::other("输入法未连接当前文本框，请先点击输入框")),
        }
    })();
    let _ = fs::remove_file(local);
    result
}
fn context_snapshot(rt: &Path) -> io::Result<Value> {
    let path = rt.join("context.sock");
    let _ = fs::remove_file(&path);
    let sock = UnixDatagram::bind(&path)?;
    sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    let result = (|| {
        sock.send_to(
            b"\x1fqingyin:context",
            rt.parent().unwrap().join("qingyin-fcitx.sock"),
        )?;
        let mut buffer = [0; 16384];
        let n = sock.recv(&mut buffer)?;
        let value: Value = serde_json::from_slice(&buffer[..n]).map_err(io::Error::other)?;
        Ok(value)
    })();
    let _ = fs::remove_file(path);
    result
}
fn start_context_watch(home: &Path) {
    // Separate bounded service: ASR still exits immediately after recognition.
    let _ = Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--quiet",
            "--unit=qingyin-learning",
            "--service-type=exec",
            "--property=RuntimeMaxSec=75",
            "--property=RestrictAddressFamilies=AF_UNIX AF_NETLINK",
            "/usr/bin/python3",
        ])
        .arg(home.join("python/context_watch.py"))
        .output();
}
fn cancel_context_watch() {
    if let Ok(socket) = UnixDatagram::unbound() {
        let _ = socket.send_to(
            b"\x1fqingyin:cancel-watch",
            runtime().parent().unwrap().join("qingyin-fcitx.sock"),
        );
    }
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "qingyin-learning.service"])
        .output();
}
fn stop_record(child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    for _ in 0..100 {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}
fn request(cmd: &str) -> io::Result<String> {
    let mut sock = UnixStream::connect(runtime().join("control.sock"))?;
    sock.set_read_timeout(Some(Duration::from_secs(3)))?;
    writeln!(sock, "{cmd}")?;
    let mut line = String::new();
    if BufReader::new(sock).read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "控制进程已退出",
        ));
    }
    Ok(line)
}
struct Preview {
    child: Option<Child>,
    sock: Option<UnixStream>,
    updates: Receiver<String>,
}
impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(sock) = self.sock.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
fn preview_ready(home: &Path) -> bool {
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var("HOME").unwrap_or_default()).join(".local/share")
        });
    let xasr_dir = base.join("qingyin/preview/x-asr-streaming-zh-en");
    let para_dir = base.join("qingyin/preview/streaming-paraformer-zh-en");
    let xasr_ok = [
        "encoder.int8.onnx",
        "decoder.onnx",
        "joiner.int8.onnx",
        "tokens.txt",
    ]
    .iter()
    .all(|name| xasr_dir.join(name).is_file());
    let para_ok = ["encoder.int8.onnx", "decoder.int8.onnx", "tokens.txt"]
        .iter()
        .all(|name| para_dir.join(name).is_file());
    (xasr_ok || para_ok) && home.join("python/preview.py").is_file()
}
/// Best-effort live preview. Prefers zero-cold-start resident preview socket when active.
fn start_preview(home: &Path, rt: &Path, audio: &Path, resident_model: bool) -> Option<Preview> {
    if !preview_ready(home) {
        return None;
    }
    if resident_model {
        let sock_path = rt.join("preview.sock");
        let mut connected = UnixStream::connect(&sock_path).ok();
        if connected.is_none() {
            for _ in 0..10 {
                thread::sleep(Duration::from_millis(15));
                if let Ok(s) = UnixStream::connect(&sock_path) {
                    connected = Some(s);
                    break;
                }
            }
        }
        if let Some(mut stream) = connected
            && writeln!(stream, "{}", json!({"wav": audio})).is_ok()
            && stream.flush().is_ok()
            && let Ok(read_stream) = stream.try_clone()
        {
            let (tx, updates) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(read_stream).lines().map_while(Result::ok) {
                    if let Ok(value) = serde_json::from_str::<Value>(&line)
                        && let Some(text) = value["text"].as_str()
                        && tx.send(text.to_owned()).is_err()
                    {
                        break;
                    }
                }
            });
            return Some(Preview {
                child: None,
                sock: Some(stream),
                updates,
            });
        }
    }
    let mut child = Command::new(home.join(".venv/bin/python"))
        .arg(home.join("python/preview.py"))
        .arg(audio)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let output = child.stdout.take()?;
    let (tx, updates) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && let Some(text) = value["text"].as_str()
                && tx.send(text.to_owned()).is_err()
            {
                break;
            }
        }
    });
    Some(Preview {
        child: Some(child),
        sock: None,
        updates,
    })
}
/// Fire-and-forget: the plugin never replies to the preview, and focus rules live there.
fn send_preedit(rt: &Path, text: Option<&str>) {
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    let payload = match text {
        Some(text) => format!("\u{1f}qingyin:preedit\n{text}"),
        None => "\u{1f}qingyin:preedit-clear".to_owned(),
    };
    let _ = sock.send_to(
        payload.as_bytes(),
        rt.parent().unwrap().join("qingyin-fcitx.sock"),
    );
}
struct Session {
    recorder: Option<Child>,
    worker: Option<Worker>,
    preview: Option<Preview>,
    rt: PathBuf,
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.preview.take().is_some() {
            send_preedit(&self.rt, None);
        }
        if let Some(mut recorder) = self.recorder.take() {
            stop_record(&mut recorder);
        }
        self.worker.take();
        let _ = fs::remove_file(self.rt.join("recording.wav"));
        let _ = fs::remove_file(self.rt.join("control.sock"));
    }
}
fn start_record(cfg: &Config, audio: &Path) -> io::Result<Child> {
    let _ = fs::remove_file(audio);
    let mut command = Command::new("pw-record");
    command.args([
        "--rate",
        "16000",
        "--channels",
        "1",
        "--format",
        "s16",
        "--media-role",
        "Communication",
    ]);
    if let Some(m) = &cfg.microphone {
        command.args(["--target", m]);
    }
    let mut child = command.arg(audio).stderr(Stdio::inherit()).spawn()?;
    for _ in 0..25 {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other("麦克风录音启动失败，请检查音频设备"));
        }
        if audio.metadata().map(|m| m.len() >= 44).unwrap_or(false) {
            return Ok(child);
        }
        thread::sleep(Duration::from_millis(10));
    }
    if child.try_wait()?.is_some() {
        return Err(io::Error::other("麦克风录音启动失败，请检查音频设备"));
    }
    Ok(child)
}
fn stop_and_transcribe(
    session: &mut Session,
    state: &Arc<Mutex<State>>,
    path: &Path,
) -> io::Result<()> {
    if let Some(mut child) = session.recorder.take() {
        stop_record(&mut child);
    }
    if session.preview.take().is_some() {
        send_preedit(&session.rt, None);
    }
    set_state(
        state,
        path,
        "transcribing",
        "正在本机识别（模型加载未完成时会稍等），不上传录音",
        "",
    );
    session
        .worker
        .as_ref()
        .ok_or_else(|| io::Error::other("模型未启动"))?
        .transcribe(&session.rt.join("recording.wav"))
}
fn notify(message: &str) {
    let _ = Command::new("notify-send").args(["青音", message]).status();
}
fn show_panel(home: &Path) -> io::Result<String> {
    let state = saved_state();
    if state.phase == "idle" {
        return Ok("当前没有转写结果".into());
    }
    // A separate, transient UI service can display the retained result after the core exits.
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "qingyin-panel.service"])
        .status()?;
    if !active.success() {
        let status = Command::new("systemd-run")
            .args([
                "--user",
                "--collect",
                "--quiet",
                "--unit=qingyin-panel",
                "--setenv=GDK_BACKEND=wayland",
            ])
            .arg("/usr/bin/python3")
            .arg(home.join("python/panel.py"))
            .arg(runtime().join("state.json"))
            .arg(env::current_exe()?)
            .arg("--once")
            .status()?;
        if !status.success() {
            return Err(io::Error::other("预览启动失败"));
        }
    }
    Ok("已显示预览".into())
}
fn idle_state() -> State {
    State {
        phase: "idle".into(),
        message: "按 Win+A 开始 · 按需启动".into(),
        text: String::new(),
        started: 0.0,
    }
}
fn saved_state() -> State {
    fs::read(runtime().join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(idle_state)
}
fn status_json(state: &State, running: bool) -> String {
    let mut v = serde_json::to_value(state).unwrap();
    v["running"] = json!(running);
    v.to_string()
}
fn write_chime_wav(path: &Path, freqs: &[f32], dur_ms: u32) -> io::Result<()> {
    let sr: u32 = 16000;
    let total = (sr * dur_ms / 1000) as usize;
    let seg = (total / freqs.len().max(1)).max(1);
    let mut pcm = Vec::with_capacity(total * 2);
    for i in 0..total {
        let f = freqs[(i / seg).min(freqs.len() - 1)];
        let t = i as f32 / sr as f32;
        let phase = (i as f32) / (total as f32);
        // Smooth Hann envelope so chimes have zero clicks.
        let env = 0.5 * (1.0 - (std::f32::consts::TAU * phase).cos());
        let sample = ((std::f32::consts::TAU * f * t).sin() * env * 9000.0) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    let data_len = pcm.len() as u32;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sr.to_le_bytes());
    wav.extend_from_slice(&(sr * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm);
    fs::write(path, wav)
}
fn play_chime(rt: &Path, start: bool) {
    let dir = rt.join("sfx");
    let _ = fs::create_dir_all(&dir);
    let file = dir.join(if start {
        "chime_start.wav"
    } else {
        "chime_stop.wav"
    });
    if !file.is_file() {
        let _ = if start {
            write_chime_wav(&file, &[659.25, 880.0], 42)
        } else {
            write_chime_wav(&file, &[587.33], 30)
        };
    }
    let _ = Command::new("pw-play")
        .args(["--volume", "0.35", "--media-role", "Notification"])
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
fn allow_clipboard_fallback(reason: &str, cfg: &Config) -> bool {
    !reason.contains("密码或敏感") && cfg.auto_input && cfg.clipboard_fallback
}
struct SilenceTracker {
    pos: u64,
    noise_floor: f32,
    speech_ms: u64,
    silence_ms: u64,
    last_check: Instant,
}
impl SilenceTracker {
    fn new() -> Self {
        Self {
            pos: 44,
            noise_floor: 0.008,
            speech_ms: 0,
            silence_ms: 0,
            last_check: Instant::now(),
        }
    }
    fn should_stop(&mut self, wav_path: &Path, limit_ms: u64) -> bool {
        if limit_ms == 0 || self.last_check.elapsed() < Duration::from_millis(60) {
            return false;
        }
        self.last_check = Instant::now();
        let Ok(mut file) = fs::File::open(wav_path) else {
            return false;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return false;
        };
        if len <= self.pos + 640 {
            return false;
        }
        let avail = ((len - self.pos) & !1).min(32000) as usize;
        if file.seek(SeekFrom::Start(self.pos)).is_err() {
            return false;
        }
        let mut buf = vec![0u8; avail];
        if file.read_exact(&mut buf).is_err() {
            return false;
        }
        self.pos += avail as u64;
        // Analyze in 20ms (320-sample = 640-byte) frames.
        for frame in buf.as_chunks::<640>().0 {
            let mut sum_sq = 0.0f32;
            for sample in frame.as_chunks::<2>().0 {
                let v = i16::from_le_bytes(*sample) as f32 / 32768.0;
                sum_sq += v * v;
            }
            let rms = (sum_sq / 320.0).sqrt();
            let threshold = (self.noise_floor * 2.8).max(0.015);
            if rms >= threshold {
                self.speech_ms += 20;
                self.silence_ms = 0;
            } else {
                // Slowly track ambient noise floor on quiet frames.
                self.noise_floor = (self.noise_floor * 0.96 + rms * 0.04).clamp(0.003, 0.03);
                if self.speech_ms >= 240 {
                    self.silence_ms += 20;
                }
            }
        }
        self.speech_ms >= 240 && self.silence_ms >= limit_ms
    }
}
fn resolve_precise_model(cfg: &Config) -> Option<String> {
    if !cfg.precise_model.is_empty() && Path::new(&cfg.precise_model).is_dir() {
        return Some(cfg.precise_model.clone());
    }
    let models_dir =
        PathBuf::from(env::var("HOME").unwrap_or_default()).join(".local/share/qingyin/models");
    for name in ["funasr-nano", "qwen3-asr-0.6b"] {
        let cand = models_dir.join(name);
        if cand.is_dir() && cand.to_string_lossy() != cfg.model {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}
fn daemon(home: PathBuf, mut cfg: Config, cli_precise: bool) -> io::Result<()> {
    let rt = runtime();
    fs::create_dir_all(&rt)?;
    fs::set_permissions(&rt, fs::Permissions::from_mode(0o700))?;
    let socket = rt.join("control.sock");
    if UnixStream::connect(&socket).is_ok() {
        return Ok(());
    }
    let precise_flag = rt.join("precise.flag");
    let precise = cli_precise || precise_flag.exists();
    let _ = fs::remove_file(&precise_flag);
    if precise && let Some(model_path) = resolve_precise_model(&cfg) {
        cfg.model = model_path;
        cfg.device = "cpu".into();
        // Run high-precision LLM-ASR one-shot so we never evict the warm X-ASR resident worker.
        cfg.resident_model = false;
        cfg.live_preview = false;
    }
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let mut session = Session {
        recorder: None,
        worker: None,
        preview: None,
        rt: rt.clone(),
    };
    let path = rt.join("state.json");
    let state = Arc::new(Mutex::new(idle_state()));
    let target = focused();
    let mut target_context = String::new();
    let mut silence = SilenceTracker::new();
    // Record before model initialization so speech at the first key press is preserved.
    let startup = (|| -> io::Result<()> {
        let wav_path = rt.join("recording.wav");
        session.recorder = Some(start_record(&cfg, &wav_path)?);
        if cfg.sound_feedback {
            play_chime(&rt, true);
        }
        set_state(
            &state,
            &path,
            "recording",
            if precise {
                "高精语义模式录音中 · 再按停止 · Win+Alt+Esc 取消"
            } else {
                "再按 Win+A 停止 · Win+Alt+Esc 取消"
            },
            "",
        );
        let snapshot = context_snapshot(&rt).unwrap_or(Value::Null);
        target_context = snapshot["token"].as_str().unwrap_or("").to_owned();
        let context = if cfg.learning {
            snapshot["text"].as_str().unwrap_or("").to_owned()
        } else {
            String::new()
        };
        session.worker = Some(Worker::new(&home, &rt, &cfg, context)?);
        if cfg.live_preview {
            session.preview = start_preview(&home, &rt, &wav_path, cfg.resident_model);
        }
        Ok(())
    })();
    if let Err(e) = startup {
        set_state(
            &state,
            &path,
            "error",
            &format!("启动失败：{}", chinese_error(&e)),
            "",
        );
        notify(&format!("启动失败：{}", chinese_error(&e)));
        return Ok(());
    }
    if cfg.show_panel {
        let _ = show_panel(&home);
    }
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                let mut cmd = String::new();
                if BufReader::new(&stream).read_line(&mut cmd).is_err() {
                    continue;
                }
                let phase = state.lock().unwrap().phase.clone();
                let mut exit = false;
                let reply = match cmd.trim() {
                    "status" => status_json(&state.lock().unwrap(), true),
                    "toggle" if session.recorder.is_some() => {
                        if cfg.sound_feedback {
                            play_chime(&rt, false);
                        }
                        if let Err(e) = stop_and_transcribe(&mut session, &state, &path) {
                            set_state(&state, &path, "error", &chinese_error(&e), "");
                            exit = true;
                        }
                        "正在转写".into()
                    }
                    "toggle" => "正在转写，请稍候（可取消）".into(),
                    "cancel" | "quit" => {
                        set_state(&state, &path, "idle", "已取消，资源已释放", "");
                        exit = true;
                        "已取消".into()
                    }
                    "dismiss" => {
                        if matches!(phase.as_str(), "result" | "error") {
                            set_state(&state, &path, "idle", "", "");
                        }
                        "ok".into()
                    }
                    _ => "命令：toggle / cancel / copy / show / dismiss / status / quit".into(),
                };
                let _ = writeln!(stream, "{reply}");
                if exit {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
        if let Some(preview) = session.preview.as_ref() {
            // Keep only the newest partial text; the final recognizer decides what is typed.
            let latest = preview.updates.try_iter().last();
            if let Some(text) = latest
                && session.recorder.is_some()
            {
                {
                    let mut current = state.lock().unwrap();
                    current.text = text.clone();
                    state_write(&path, &current);
                }
                send_preedit(&rt, Some(&text));
            }
        }
        let event = session.worker.as_ref().unwrap().events.try_recv().ok();
        if let Some(Event::Result(result)) = event {
            // Release the model and CUDA allocations before delivering the text.
            session.worker.take();
            if let Some(mut recorder) = session.recorder.take() {
                stop_record(&mut recorder);
            }
            let _ = fs::remove_file(rt.join("recording.wav"));
            match result {
                Ok(out) if out.speaker_rejected => {
                    set_state(&state, &path, "result", "已过滤非本人声音 · 录音已删除", "");
                    if !cfg.show_panel {
                        notify("未匹配本人声纹，已忽略非本人声音。");
                    }
                }
                Ok(out) if out.text.is_empty() => {
                    set_state(&state, &path, "result", "没有检测到语音，请检查麦克风", "");
                    if !cfg.show_panel {
                        notify("没有检测到语音，请检查麦克风。");
                    }
                }
                Ok(Transcription { text, .. }) => {
                    let delivery = if !cfg.auto_input {
                        Err("设置中已关闭自动输入".to_owned())
                    } else if !same_input_target(
                        target,
                        focused(),
                        &target_context,
                        context_snapshot(&rt).unwrap_or(Value::Null)["token"]
                            .as_str()
                            .unwrap_or(""),
                    ) {
                        Err("输入焦点已改变，为避免输入到其他文本框，已停止自动输入".to_owned())
                    } else {
                        commit(
                            &text,
                            &rt,
                            cfg.learning.then(|| state.lock().unwrap().started),
                        )
                        .map_err(|e| {
                            eprintln!("自动输入失败：{e}");
                            match e.kind() {
                                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                                    "输入法连接不可用，请重启 fcitx5 后重试".to_owned()
                                }
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                                    "输入法没有及时响应，请重试".to_owned()
                                }
                                _ => chinese_error(&e),
                            }
                        })
                    };
                    let message = match delivery {
                        Ok(()) => {
                            if cfg.learning {
                                start_context_watch(&home);
                            }
                            "已输入当前文本框 · 录音已删除".to_owned()
                        }
                        Err(reason) => {
                            eprintln!("青音自动输入：{reason}");
                            let copied =
                                allow_clipboard_fallback(&reason, &cfg) && clipboard(&text).is_ok();
                            let message = if copied {
                                format!("{reason}。已自动复制到剪贴板，按 Ctrl+V 即可粘贴。")
                            } else {
                                format!("{reason}。结果已保留，运行 qingyin copy 后粘贴。")
                            };
                            if !cfg.show_panel {
                                notify(&message);
                            }
                            message
                        }
                    };
                    set_state(&state, &path, "result", &message, &text);
                }
                Err(e) => {
                    set_state(
                        &state,
                        &path,
                        "error",
                        &format!("识别失败：{}", chinese_error(&e)),
                        "",
                    );
                    if !cfg.show_panel {
                        notify(&format!("识别失败：{}", chinese_error(&e)));
                    }
                }
            }
            return Ok(());
        }
        if let Some(recorder) = session.recorder.as_mut() {
            if recorder.try_wait()?.is_some() {
                set_state(&state, &path, "error", "麦克风录音意外停止，请检查设备", "");
                notify("麦克风录音意外停止，请检查设备。");
                return Ok(());
            }
            let expired = now() - state.lock().unwrap().started >= cfg.max_seconds as f64;
            let auto_stopped = cfg.auto_stop_silence_ms > 0
                && silence.should_stop(&rt.join("recording.wav"), cfg.auto_stop_silence_ms);
            if expired || auto_stopped {
                if cfg.sound_feedback {
                    play_chime(&rt, false);
                }
                if let Err(e) = stop_and_transcribe(&mut session, &state, &path) {
                    set_state(&state, &path, "error", &chinese_error(&e), "");
                    return Ok(());
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}
fn toggle(precise: bool) -> io::Result<String> {
    let rt = runtime();
    fs::create_dir_all(&rt)?;
    fs::set_permissions(&rt, fs::Permissions::from_mode(0o700))?;
    // Serialize rapid key presses while systemd is starting the first session.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(rt.join("launch.lock"))?;
    lock.lock()?;
    if let Ok(reply) = request("toggle") {
        return Ok(reply);
    }
    let flag = rt.join("precise.flag");
    if precise {
        let _ = fs::write(&flag, b"1");
    } else {
        let _ = fs::remove_file(&flag);
    }
    let result = Command::new("systemctl")
        .args(["--user", "start", "qingyin.service"])
        .output()?;
    if !result.status.success() {
        let _ = fs::remove_file(&flag);
        return Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).to_string(),
        ));
    }
    for _ in 0..500 {
        if let Ok(reply) = request("status") {
            let v: Value = serde_json::from_str(&reply).map_err(io::Error::other)?;
            return Ok(if v["phase"] == "recording" {
                if precise {
                    "开始录音（高精语义模式）".into()
                } else {
                    "开始录音（按需启动）".into()
                }
            } else {
                reply
            });
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(io::Error::other(
        "启动超时，请查看 journalctl --user -u qingyin",
    ))
}
fn run() -> io::Result<()> {
    let home = PathBuf::from(
        env::var("QINGYIN_HOME").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").into()),
    );
    let cfg_path = PathBuf::from(env::var("HOME").unwrap()).join(".config/qingyin/config.json");
    let args: Vec<String> = env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("toggle");
    let precise = args.iter().skip(2).any(|a| a == "--precise");
    if matches!(cmd, "cancel" | "quit") {
        cancel_context_watch();
    }
    let reply = match cmd {
        "edit" | "vocabulary" => {
            let mut editor = Command::new("/usr/bin/python3");
            editor
                .env("GDK_BACKEND", "wayland")
                .arg(home.join("python/editor.py"));
            if cmd == "vocabulary" {
                editor.arg("--vocabulary");
            }
            editor.spawn()?;
            "已打开纠正 / 个人词库窗口".into()
        }
        "settings" => {
            Command::new("/usr/bin/python3")
                .env("GDK_BACKEND", "wayland")
                .arg(home.join("python/settings.py"))
                .spawn()?;
            "已打开设置".into()
        }
        "model-server" => {
            let status = Command::new(home.join(".venv/bin/python"))
                .arg(home.join("python/resident.py"))
                .arg("serve")
                .env("QINGYIN_EXIT_ON_IDLE", "1")
                .status()?;
            if !status.success() {
                return Err(io::Error::other("常驻模型服务已退出"));
            }
            "常驻模型服务已停止".into()
        }
        "daemon" | "session" => {
            let cfg: Config =
                serde_json::from_slice(&fs::read(cfg_path)?).map_err(io::Error::other)?;
            return daemon(home, cfg, precise);
        }
        "cleanup" => {
            let _ = fs::remove_file(runtime().join("recording.wav"));
            let _ = fs::remove_file(runtime().join("control.sock"));
            let _ = fs::remove_file(runtime().join("precise.flag"));
            let state = saved_state();
            if matches!(
                state.phase.as_str(),
                "recording" | "loading" | "transcribing"
            ) {
                state_write(&runtime().join("state.json"), &idle_state());
            }
            "已清理".into()
        }
        "toggle" => toggle(precise)?,
        "show" => show_panel(&home)?,
        "copy" => {
            let text = saved_state().text;
            if text.is_empty() {
                "没有可复制的文字".into()
            } else {
                clipboard(&text)?;
                "已复制".into()
            }
        }
        "status" => request("status").unwrap_or_else(|_| {
            let mut state = saved_state();
            if matches!(
                state.phase.as_str(),
                "recording" | "loading" | "transcribing"
            ) {
                state = idle_state();
            }
            status_json(&state, false)
        }),
        "cancel" | "quit" | "dismiss" => request(cmd).unwrap_or_else(|_| {
            let _ = fs::create_dir_all(runtime());
            state_write(&runtime().join("state.json"), &idle_state());
            "已关闭".into()
        }),
        _ => return Err(io::Error::other("未知命令")),
    };
    println!("{}", reply.trim());
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("青音：{}", chinese_error(&error));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layer_shell_and_regular_text_fields_keep_focus_protection() {
        assert!(same_input_target(
            None,
            None,
            "launcher-field",
            "launcher-field"
        ));
        assert!(same_input_target(
            Some(1),
            None,
            "launcher-field",
            "launcher-field"
        ));
        assert!(!same_input_target(
            None,
            None,
            "launcher-field",
            "other-field"
        ));
        assert!(!same_input_target(Some(1), Some(1), "field-a", "field-b"));
        assert!(!same_input_target(Some(1), Some(1), "field-a", ""));
        assert!(same_input_target(Some(1), Some(1), "", ""));
        assert!(!same_input_target(Some(1), Some(2), "", ""));
        assert!(!same_input_target(None, None, "", ""));
    }
    #[test]
    fn model_startup_errors_reach_chinese_message() {
        let mut reply = io::Cursor::new(b"{\"error\":\"CUDA failed with error out of memory\"}\n");
        let error = worker_reply(&mut reply).unwrap_err();
        assert!(chinese_error(&error).starts_with("显存不足"));
    }
    #[test]
    fn exited_worker_and_bad_json_are_readable() {
        for bytes in [b"".as_slice(), b"invalid\n".as_slice()] {
            let error = worker_reply(&mut io::Cursor::new(bytes)).unwrap_err();
            assert!(chinese_error(&error).contains("识别进程"));
        }
        assert!(chinese_error(&io::Error::other("unknown backend exception")).contains("日志"));
    }
    #[test]
    fn clipboard_fallback_never_fires_for_sensitive_fields() {
        let cfg: Config = serde_json::from_str(
            r#"{"model":"x","device":"cpu","language":"zh","auto_input":true,"microphone":null,"max_seconds":60,"clipboard_fallback":true}"#,
        )
        .unwrap();
        assert!(allow_clipboard_fallback("输入法未连接当前文本框", &cfg));
        assert!(!allow_clipboard_fallback(
            "当前是密码或敏感输入框，已停止自动输入",
            &cfg
        ));
        let mut off = cfg.clone();
        off.clipboard_fallback = false;
        assert!(!allow_clipboard_fallback("输入法未连接当前文本框", &off));
    }
    #[test]
    fn silence_tracker_stops_only_after_speech_then_silence() {
        let dir = env::temp_dir().join(format!("qingyin-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let wav = dir.join("probe.wav");
        // Write 44-byte header + 300ms silence -> should not stop (no speech yet).
        let mut data = vec![0u8; 44 + 15 * 640];
        fs::write(&wav, &data).unwrap();
        let mut tracker = SilenceTracker::new();
        tracker.last_check = Instant::now() - Duration::from_secs(1);
        assert!(!tracker.should_stop(&wav, 400));
        // Append 320ms speech (16 frames of loud square wave) -> should not stop while speaking.
        for _ in 0..(16 * 320) {
            data.extend_from_slice(&12000i16.to_le_bytes());
        }
        fs::write(&wav, &data).unwrap();
        tracker.last_check = Instant::now() - Duration::from_secs(1);
        assert!(!tracker.should_stop(&wav, 400));
        // Append 440ms silence (22 frames) -> should trigger auto-stop!
        data.resize(data.len() + 22 * 640, 0);
        fs::write(&wav, &data).unwrap();
        tracker.last_check = Instant::now() - Duration::from_secs(1);
        assert!(tracker.should_stop(&wav, 400));
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn chime_wav_has_valid_header_and_size() {
        let dir = env::temp_dir().join(format!("qingyin-chime-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let wav = dir.join("chime.wav");
        write_chime_wav(&wav, &[659.25, 880.0], 40).unwrap();
        let bytes = fs::read(&wav).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        // 16000 Hz * 0.04s = 640 samples = 1280 bytes + 44 header
        assert_eq!(bytes.len(), 44 + 1280);
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn legacy_config_defaults_speaker_verify_safely() {
        let cfg: Config = serde_json::from_str(
            r#"{"model":"x","device":"cpu","language":"zh","auto_input":true,"microphone":null,"max_seconds":60}"#,
        )
        .unwrap();
        assert!(!cfg.speaker_verify);
        assert!((cfg.speaker_threshold - 0.55).abs() < 1e-4);
    }
}
