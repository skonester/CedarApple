//! The converter: video re-encoded on the GPU by FFmpeg, nothing on the CPU.
//!
//! Ported from RefractPlayer's src/convert.rs (MIT, Copyright (c) 2026 The
//! RefractPlayer contributors; licenses/MIT-RefractPlayer.txt): finding the
//! hardware encoders that really work with a tiny test encode, the per-vendor
//! encoder arguments and quality steps, and reading progress from
//! `-progress pipe:1`. What changed: only the GPU paths are kept (no libx264,
//! libx265, SVT-AV1 or VP9, no GIF or audio-only presets); every working GPU is
//! offered rather than the first one, so a convert can be put on the onboard
//! GPU (AMF on a Radeon iGPU, QSV on Intel) while the discrete one plays;
//! VAAPI is added for Linux; and when no FFmpeg is found, a GPL build is
//! downloaded from FFmpeg-Builds and SHA-256 verified, as Lumtub's tools are.

use crate::{AppWindow, ConvertState};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The codecs a GPU can be asked for, as (FFmpeg name, label).
const CODECS: [(&str, &str); 3] = [("h264", "H.264"), ("hevc", "HEVC"), ("av1", "AV1")];
const QUALITIES: [&str; 3] = ["Best", "Balanced", "Small"];
/// Tried in this order; the first that works is the default. AMF leads, as
/// in RefractPlayer, so an AMD onboard GPU takes the work when there is one.
const VENDORS: [&str; 4] = ["amf", "nvenc", "qsv", "vaapi"];

const FFMPEG_REPO: &str = "FFmpeg-Builds/FFmpeg-Builds";

/// One GPU encoder family and the codecs it really encodes on this PC.
#[derive(Clone, Debug)]
struct Gpu {
    vendor: &'static str,
    codecs: Vec<&'static str>,
}

fn vendor_label(vendor: &str) -> &'static str {
    match vendor {
        "amf" => "AMD (AMF)",
        "nvenc" => "NVIDIA (NVENC)",
        "qsv" => "Intel (Quick Sync)",
        "vaapi" => "VA-API",
        _ => "GPU",
    }
}

fn codec_label(codec: &str) -> &'static str {
    CODECS.iter().find(|(c, _)| *c == codec).map_or("", |(_, l)| l)
}

#[derive(Default)]
struct Inner {
    ffmpeg: Option<PathBuf>,
    gpus: Vec<Gpu>,
    gpu: usize,
    codec: &'static str,
    quality: usize,
    source: Option<PathBuf>,
    output: Option<PathBuf>,
    child: Option<Arc<Mutex<Option<Child>>>>,
    cancelled: Option<Arc<Mutex<bool>>>,
    checked: bool,
    busy: bool,
}

static STATE: Mutex<Option<Inner>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Inner) -> R) -> R {
    let mut g = STATE.lock().unwrap();
    f(g.get_or_insert_with(|| Inner { quality: 1, ..Default::default() }))
}

// ---- Finding FFmpeg -------------------------------------------------------

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn cache_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "CedarApple").map(|p| p.cache_dir().join("ffmpeg"))
}

/// FFmpeg beside the program, then the one CedarApple downloaded, then PATH.
fn find_ffmpeg() -> Option<PathBuf> {
    let file = exe("ffmpeg");
    let mut places = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        places.push(dir.join(&file));
        places.push(dir.join("ffmpeg").join("bin").join(&file));
        places.push(dir.join("ffmpeg").join(&file));
    }
    if let Some(dir) = cache_dir() {
        places.push(dir.join("bin").join(&file));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        places.extend(std::env::split_paths(&paths).map(|p| p.join(&file)));
    }
    places.into_iter().find(|p| p.is_file())
}

fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd.stdin(Stdio::null())
}

// ---- Encoder arguments ----------------------------------------------------

/// The arguments that go before `-i` (a device to upload to) and after it
/// (the encoder), for one vendor, codec and quality step (0 best .. 2 small).
fn encoder_args(vendor: &str, codec: &str, quality: usize) -> (Vec<String>, Vec<String>) {
    let q = quality.min(2);
    let pick = |v: [u32; 3]| v[q].to_string();
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    let mut pre = Vec::new();
    let mut a = Vec::new();
    match vendor {
        "amf" => {
            let qp = match codec { "h264" => pick([20, 24, 28]), "hevc" => pick([22, 26, 30]), _ => pick([24, 30, 36]) };
            a = s(&["-c:v", &format!("{codec}_amf"), "-quality", "quality", "-rc", "cqp", "-qp_i", &qp, "-qp_p", &qp]);
            if codec != "av1" {
                a.extend(s(&["-qp_b", &qp]));
            }
            a.extend(s(&["-pix_fmt", "nv12"]));
        }
        "nvenc" => {
            let cq = match codec { "h264" => pick([19, 23, 28]), "hevc" => pick([21, 26, 31]), _ => pick([24, 30, 36]) };
            a = s(&["-c:v", &format!("{codec}_nvenc"), "-preset", "p5", "-rc", "vbr", "-cq", &cq, "-b:v", "0", "-pix_fmt", "nv12"]);
        }
        "qsv" => {
            let gq = match codec { "h264" => pick([20, 24, 28]), "hevc" => pick([22, 26, 30]), _ => pick([24, 30, 36]) };
            a = s(&["-c:v", &format!("{codec}_qsv"), "-global_quality", &gq, "-pix_fmt", "nv12"]);
        }
        "vaapi" => {
            pre = s(&["-vaapi_device", "/dev/dri/renderD128"]);
            let qp = match codec { "h264" => pick([20, 24, 28]), "hevc" => pick([22, 26, 30]), _ => pick([24, 30, 36]) };
            a = s(&["-vf", "format=nv12,hwupload", "-c:v", &format!("{codec}_vaapi"), "-rc_mode", "CQP", "-qp", &qp]);
        }
        _ => {}
    }
    if codec == "hevc" {
        a.extend(s(&["-tag:v", "hvc1"]));
    }
    (pre, a)
}

/// Every GPU encoder family that encodes a test clip on this PC. FFmpeg's
/// list says what it was built with; the test says what the drivers allow.
fn detect(ff: &Path) -> Vec<Gpu> {
    let Ok(out) = hidden(Command::new(ff).args(["-hide_banner", "-encoders"])).stderr(Stdio::null()).output() else {
        return Vec::new();
    };
    let built = String::from_utf8_lossy(&out.stdout).into_owned();
    let works = |vendor: &str, codec: &str| -> bool {
        let name = format!("{codec}_{vendor}");
        if !built.contains(&name) {
            return false;
        }
        let (pre, args) = encoder_args(vendor, codec, 1);
        hidden(Command::new(ff).args(["-hide_banner", "-v", "error"]).args(pre).args([
            "-f", "lavfi", "-i", "color=black:s=320x240:d=0.2",
        ]))
        .args(args)
        .args(["-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    };
    let mut gpus = Vec::new();
    for vendor in VENDORS {
        let codecs: Vec<&'static str> = CODECS.iter().map(|(c, _)| *c).filter(|c| works(vendor, c)).collect();
        if !codecs.is_empty() {
            eprintln!("[CedarApple] GPU encoder {vendor}: {codecs:?}");
            gpus.push(Gpu { vendor, codecs });
        }
    }
    if gpus.is_empty() {
        eprintln!("[CedarApple] no working GPU encoder");
    }
    gpus
}

/// A free output name next to the source: `name - HEVC.mp4`, then `name - HEVC (2).mp4`, ...
fn output_for(input: &Path, codec: &str) -> PathBuf {
    let dir = input.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into());
    let base = format!("{stem} - {}", codec_label(codec));
    let first = dir.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    (2..).map(|n| dir.join(format!("{base} ({n}).mp4"))).find(|p| !p.exists()).unwrap_or(first)
}

/// `Duration: 01:02:03.45` from FFmpeg's input report.
fn parse_duration(line: &str) -> Option<f64> {
    let rest = line.trim().strip_prefix("Duration:")?.trim();
    let hms = rest.split(',').next()?;
    let mut parts = hms.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

fn fmt_eta(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02} left", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02} left", s / 60, s % 60)
    }
}

// ---- The GPU the user picked, kept between runs ---------------------------

fn prefs_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "CedarApple").map(|p| p.data_dir().join("convert.json"))
}

fn saved_vendor() -> Option<String> {
    let bytes = std::fs::read(prefs_path()?).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v["gpu"].as_str().map(str::to_owned)
}

fn save_vendor(vendor: &str) {
    if let Some(path) = prefs_path() {
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(path, serde_json::json!({ "gpu": vendor }).to_string());
    }
}

// ---- The UI ---------------------------------------------------------------

/// Push the chosen settings into ConvertState.
fn refresh(ui: &AppWindow) {
    let st = ui.global::<ConvertState>();
    with(|s| {
        let gpu_names: Vec<SharedString> = s.gpus.iter().map(|g| vendor_label(g.vendor).into()).collect();
        st.set_gpus(ModelRc::from(Rc::new(VecModel::from(gpu_names))));
        let gpu = s.gpus.get(s.gpu);
        st.set_gpu(gpu.map_or("", |g| vendor_label(g.vendor)).into());
        if let Some(g) = gpu
            && !g.codecs.contains(&s.codec)
        {
            s.codec = g.codecs[0];
        }
        let formats: Vec<SharedString> = gpu.map_or(vec![], |g| g.codecs.iter().map(|c| codec_label(c).into()).collect());
        st.set_formats(ModelRc::from(Rc::new(VecModel::from(formats))));
        st.set_format(codec_label(s.codec).into());
        st.set_quality(QUALITIES[s.quality].into());
        st.set_source(s.source.as_ref().and_then(|p| p.file_name()).map_or(String::new(), |n| n.to_string_lossy().into_owned()).into());
        let out = s.source.as_ref().filter(|_| !s.codec.is_empty()).map(|p| output_for(p, s.codec));
        if !s.busy {
            st.set_output(out.as_ref().and_then(|p| p.file_name()).map_or(String::new(), |n| n.to_string_lossy().into_owned()).into());
        }
    });
}

/// Find FFmpeg and test the GPUs once, in the background.
fn check(ui: &AppWindow) {
    if with(|s| s.checked) {
        refresh(ui);
        return;
    }
    let st = ui.global::<ConvertState>();
    st.set_stage("checking".into());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let ff = find_ffmpeg();
        let gpus = ff.as_deref().map(detect).unwrap_or_default();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let found = ff.is_some();
            let any = !gpus.is_empty();
            let saved = saved_vendor();
            with(|s| {
                s.ffmpeg = ff;
                s.gpu = gpus.iter().position(|g| saved.as_deref() == Some(g.vendor)).unwrap_or(0);
                s.gpus = gpus;
                s.checked = found;
            });
            let st = ui.global::<ConvertState>();
            st.set_stage(if !found { "no-ffmpeg" } else if any { "ready" } else { "no-gpu" }.into());
            refresh(&ui);
        });
    });
}

fn can_download() -> bool {
    download_asset().is_some()
}

fn download_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("ffmpeg-master-latest-win64-gpl-shared.zip"),
        ("windows", "aarch64") => Some("ffmpeg-master-latest-winarm64-gpl-shared.zip"),
        _ => None,
    }
}

/// Download FFmpeg-Builds' GPL build, check it against the SHA-256 GitHub
/// publishes for it, and unpack its bin/ folder into CedarApple's cache.
async fn download_ffmpeg(progress: impl Fn(u64, u64) + Send + 'static) -> Result<(), String> {
    let asset = download_asset().ok_or("Install FFmpeg with your package manager.")?;
    let root = cache_dir().ok_or("Could not find CedarApple's cache folder")?;
    let client = reqwest::Client::builder().user_agent("CedarApple-Convert").build().map_err(|e| e.to_string())?;
    let release: serde_json::Value = client
        .get(format!("https://api.github.com/repos/{FFMPEG_REPO}/releases/latest"))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let info = release["assets"]
        .as_array()
        .and_then(|l| l.iter().find(|v| v["name"] == asset))
        .ok_or_else(|| format!("No {asset} in the latest FFmpeg build"))?;
    let digest = info["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("The FFmpeg download has no SHA-256 checksum")?
        .to_owned();
    let url = info["browser_download_url"].as_str().ok_or("Missing download address")?;
    if !url.starts_with(&format!("https://github.com/{FFMPEG_REPO}/releases/download/")) {
        return Err("Unexpected FFmpeg download address".into());
    }
    let total = info["size"].as_u64().unwrap_or(0);

    tokio::fs::create_dir_all(&root).await.map_err(|e| e.to_string())?;
    let zip_path = root.join("ffmpeg.zip.download");
    let mut resp = client.get(url).send().await.and_then(|r| r.error_for_status()).map_err(|e| e.to_string())?;
    let mut file = std::fs::File::create(&zip_path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut got = 0u64;
    let mut last = Instant::now();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        use std::io::Write;
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        got += chunk.len() as u64;
        if last.elapsed().as_millis() > 150 {
            last = Instant::now();
            progress(got, total);
        }
    }
    drop(file);
    if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(&digest) {
        let _ = std::fs::remove_file(&zip_path);
        return Err("The FFmpeg download failed SHA-256 verification".into());
    }
    progress(total, total);

    let bin = root.join("bin");
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
        let f = std::fs::File::open(&zip_path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_owned();
            let mut parts = name.rsplit('/');
            let (Some(file), Some("bin")) = (parts.next(), parts.next()) else { continue };
            if file.is_empty() || file.contains('\\') || file.contains("..") {
                continue;
            }
            let mut out = std::fs::File::create(bin.join(file)).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        }
        let _ = std::fs::remove_file(&zip_path);
        if bin.join(exe("ffmpeg")).is_file() { Ok(()) } else { Err("The FFmpeg download had no ffmpeg in it".into()) }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn start(ui: &AppWindow) {
    let st = ui.global::<ConvertState>();
    let Some((ff, gpu, codec, quality, input)) = with(|s| {
        Some((s.ffmpeg.clone()?, s.gpus.get(s.gpu)?.vendor, s.codec, s.quality, s.source.clone()?))
    }) else {
        return;
    };
    let output = output_for(&input, codec);
    let (pre, args) = encoder_args(gpu, codec, quality);
    let mut cmd = Command::new(&ff);
    hidden(&mut cmd)
        .args(["-hide_banner", "-nostdin", "-n"])
        .args(pre)
        .arg("-i")
        .arg(&input)
        .args(["-map", "0:v:0", "-map", "0:a?"])
        .args(args)
        // Audio is small work; AAC keeps the MP4 playable everywhere.
        .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(&output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    eprintln!("[CedarApple] convert: {cmd:?}");
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            st.set_error(format!("Could not start FFmpeg: {e}").into());
            return;
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(Some(child)));
    let cancelled = Arc::new(Mutex::new(false));
    with(|s| {
        s.child = Some(child.clone());
        s.cancelled = Some(cancelled.clone());
        s.output = Some(output.clone());
        s.busy = true;
    });
    st.set_running(true);
    st.set_progress(0.0);
    st.set_detail(format!("Starting on {}…", vendor_label(gpu)).into());
    st.set_error("".into());
    st.set_done("".into());
    st.set_output(output.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()).into());

    let duration = Arc::new(Mutex::new(None::<f64>));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let err_thread = stderr.map(|err| {
        let (duration, errors) = (duration.clone(), errors.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if let Some(d) = parse_duration(&line) {
                    duration.lock().unwrap().get_or_insert(d);
                }
                let mut e = errors.lock().unwrap();
                e.push(line);
                if e.len() > 40 {
                    e.remove(0);
                }
            }
        })
    });

    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let started = Instant::now();
        if let Some(out) = stdout {
            let (mut at, mut speed) = (0.0f64, String::new());
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(v) = line.strip_prefix("out_time_us=") {
                    at = v.trim().parse::<f64>().unwrap_or(0.0) / 1e6;
                } else if let Some(v) = line.strip_prefix("speed=") {
                    speed = v.trim().to_owned();
                } else if line.starts_with("progress=") {
                    let d = *duration.lock().unwrap();
                    let done = d.filter(|d| *d > 0.0).map_or(0.0, |d| (at / d).clamp(0.0, 1.0) as f32);
                    let rate = at / started.elapsed().as_secs_f64().max(0.001);
                    let eta = d.filter(|_| rate > 0.0).map(|d| fmt_eta((d - at) / rate));
                    let detail = [Some(format!("{:.0}%", done * 100.0)), (!speed.is_empty() && speed != "N/A").then(|| speed.clone()), eta]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("  ·  ");
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let st = ui.global::<ConvertState>();
                        if st.get_running() {
                            st.set_progress(done);
                            st.set_detail(detail.into());
                        }
                    });
                }
            }
        }
        let exit = child.lock().unwrap().take().map(|mut c| c.wait());
        if let Some(t) = err_thread {
            let _ = t.join();
        }
        let was_cancelled = *cancelled.lock().unwrap();
        let secs = started.elapsed().as_secs_f64();
        let ok = matches!(exit, Some(Ok(code)) if code.success());
        let message = if ok || was_cancelled {
            String::new()
        } else {
            let _ = std::fs::remove_file(&output);
            let text = errors.lock().unwrap().join("\n");
            eprintln!("[CedarApple] convert failed:\n{text}");
            let last: Vec<String> = errors.lock().unwrap().iter().filter(|l| !l.trim().is_empty()).rev().take(3).cloned().collect();
            let msg = last.into_iter().rev().collect::<Vec<_>>().join("\n");
            if msg.is_empty() { "FFmpeg stopped with an error".into() } else { msg }
        };
        if was_cancelled {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = std::fs::remove_file(&output);
        }
        let _ = weak.upgrade_in_event_loop(move |ui| {
            with(|s| {
                s.child = None;
                s.cancelled = None;
                s.busy = false;
            });
            let st = ui.global::<ConvertState>();
            st.set_running(false);
            if ok {
                st.set_progress(1.0);
                st.set_detail(format!("Done in {}", fmt_eta(secs).trim_end_matches(" left")).into());
                st.set_done(output.to_string_lossy().into_owned().into());
            } else {
                st.set_progress(0.0);
                st.set_detail("".into());
                st.set_error(if was_cancelled { "Cancelled".into() } else { message.into() });
                refresh(&ui);
            }
        });
    });
}

fn cancel() {
    let (child, flag) = with(|s| (s.child.clone(), s.cancelled.clone()));
    if let Some(f) = flag {
        *f.lock().unwrap() = true;
    }
    if let Some(c) = child
        && let Some(c) = c.lock().unwrap().as_mut()
    {
        let _ = c.kill();
    }
}

pub fn install(ui: &AppWindow) {
    let st = ui.global::<ConvertState>();
    st.set_can_download(can_download());

    let w = ui.as_weak();
    st.on_opened(move || {
        let Some(ui) = w.upgrade() else { return };
        ui.global::<ConvertState>().set_open(true);
        check(&ui);
    });
    let w = ui.as_weak();
    st.on_closed(move || {
        // A running convert carries on; reopening shows it.
        if let Some(ui) = w.upgrade() {
            ui.global::<ConvertState>().set_open(false);
        }
    });
    let w = ui.as_weak();
    st.on_gpu_picked(move |name| {
        with(|s| {
            if let Some(i) = s.gpus.iter().position(|g| vendor_label(g.vendor) == name.as_str()) {
                s.gpu = i;
                save_vendor(s.gpus[i].vendor);
            }
        });
        if let Some(ui) = w.upgrade() {
            refresh(&ui);
        }
    });
    let w = ui.as_weak();
    st.on_format_picked(move |name| {
        with(|s| {
            if let Some((c, _)) = CODECS.iter().find(|(_, l)| *l == name.as_str()) {
                s.codec = c;
            }
        });
        if let Some(ui) = w.upgrade() {
            ui.global::<ConvertState>().set_done("".into());
            refresh(&ui);
        }
    });
    let w = ui.as_weak();
    st.on_quality_picked(move |name| {
        with(|s| s.quality = QUALITIES.iter().position(|q| *q == name.as_str()).unwrap_or(1));
        if let Some(ui) = w.upgrade() {
            refresh(&ui);
        }
    });
    let w = ui.as_weak();
    st.on_pick_source(move || {
        let w = w.clone();
        tokio::spawn(async move {
            let picked = tokio::task::spawn_blocking(|| {
                rfd::FileDialog::new()
                    .add_filter("Video", crate::torrent_ui::VIDEO_EXTENSIONS)
                    .add_filter("All files", &["*"])
                    .pick_file()
            })
            .await
            .ok()
            .flatten();
            let Some(p) = picked else { return };
            let _ = w.upgrade_in_event_loop(move |ui| {
                with(|s| s.source = Some(p));
                let st = ui.global::<ConvertState>();
                st.set_done("".into());
                st.set_error("".into());
                st.set_detail("".into());
                st.set_progress(0.0);
                refresh(&ui);
            });
        });
    });
    let w = ui.as_weak();
    st.on_start(move || {
        if let Some(ui) = w.upgrade() {
            start(&ui);
        }
    });
    st.on_cancel(cancel);
    st.on_reveal(|path| crate::playback::reveal(path.as_str()));
    let w = ui.as_weak();
    st.on_download(move || {
        let Some(ui) = w.upgrade() else { return };
        let st = ui.global::<ConvertState>();
        st.set_stage("downloading".into());
        st.set_progress(0.0);
        st.set_error("".into());
        let w = w.clone();
        tokio::spawn(async move {
            let wp = w.clone();
            let result = download_ffmpeg(move |got, total| {
                let _ = wp.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<ConvertState>();
                    st.set_progress(if total > 0 { got as f32 / total as f32 } else { 0.0 });
                    st.set_detail(format!("{:.0} of {:.0} MB", got as f64 / 1e6, total as f64 / 1e6).into());
                });
            })
            .await;
            let _ = w.upgrade_in_event_loop(move |ui| {
                let st = ui.global::<ConvertState>();
                st.set_progress(0.0);
                st.set_detail("".into());
                match result {
                    Ok(()) => check(&ui),
                    Err(e) => {
                        st.set_stage("no-ffmpeg".into());
                        st.set_error(e.into());
                    }
                }
            });
        });
    });
}

/// `cedarapple --convert-check`: which FFmpeg the converter would use and which
/// GPUs pass the test encode, for checking an install (and the release build).
pub fn self_check() -> String {
    let Some(ff) = find_ffmpeg() else { return "ffmpeg: not found".into() };
    let mut out = format!("ffmpeg: {}\n", ff.display());
    let gpus = detect(&ff);
    if gpus.is_empty() {
        out.push_str("gpu: none\n");
    }
    for g in gpus {
        out.push_str(&format!("gpu: {} {:?}\n", vendor_label(g.vendor), g.codecs));
    }
    out
}

/// A convert still running when CedarApple closes is stopped with it.
pub fn shutdown() {
    cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "downloads FFmpeg and encodes on this PC's GPUs; run explicitly"]
    async fn live_download_detect_and_encode() {
        if find_ffmpeg().is_none() {
            download_ffmpeg(|_, _| {}).await.unwrap();
        }
        let ff = find_ffmpeg().expect("ffmpeg after download");
        let gpus = detect(&ff);
        println!("{gpus:?}");
        assert!(!gpus.is_empty());
        let dir = std::env::temp_dir().join("cedar-convert-test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("src.mp4");
        let _ = std::fs::remove_file(&src);
        assert!(hidden(Command::new(&ff).args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=1280x720:d=3", "-f", "lavfi", "-i", "sine=d=3"]).arg(&src)).status().unwrap().success());
        for g in &gpus {
            for codec in &g.codecs {
                let out = dir.join(format!("{}-{codec}.mp4", g.vendor));
                let _ = std::fs::remove_file(&out);
                let (pre, args) = encoder_args(g.vendor, codec, 1);
                let st = hidden(Command::new(&ff).args(["-v", "error", "-y"]).args(pre).arg("-i").arg(&src)
                    .args(["-map", "0:v:0", "-map", "0:a?"]).args(args).args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]).arg(&out)).status().unwrap();
                println!("{} {codec}: {} ({} bytes)", g.vendor, st.success(), std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0));
                assert!(st.success());
            }
        }
    }

    #[test]
    fn reads_ffmpeg_durations() {
        assert_eq!(parse_duration("  Duration: 01:02:03.50, start: 0.000000, bitrate: 5000 kb/s"), Some(3723.5));
        assert_eq!(parse_duration("  Duration: N/A, bitrate: N/A"), None);
        assert_eq!(parse_duration("Stream #0:0: Video"), None);
    }

    #[test]
    fn never_asks_for_a_cpu_encoder() {
        for vendor in VENDORS {
            for (codec, _) in CODECS {
                for q in 0..3 {
                    let (_, args) = encoder_args(vendor, codec, q);
                    let i = args.iter().position(|a| a == "-c:v").unwrap();
                    assert!(args[i + 1].ends_with(&format!("_{vendor}")), "{:?}", args);
                }
            }
        }
    }
}
