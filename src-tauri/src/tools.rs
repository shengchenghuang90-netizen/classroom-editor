use crate::util::{cmd, exe, home, run_out};
use serde::Serialize;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub struct WModel {
    pub id: &'static str,
    pub label: &'static str,
    pub file: &'static str,
    pub mb: u32,
    pub note: &'static str,
}

pub const MODELS: &[WModel] = &[
    WModel { id: "small", label: "輕量版（small）", file: "ggml-small-q5_1.bin", mb: 190,
             note: "最快、最省資源；化學術語與人名錯字較多。" },
    WModel { id: "turbo-q5", label: "Turbo 壓縮版", file: "ggml-large-v3-turbo-q5_0.bin", mb: 574,
             note: "準確度接近原版，速度較快、佔用較少，舊筆電建議。" },
    WModel { id: "turbo", label: "Large v3 Turbo（原本使用）", file: "ggml-large-v3-turbo.bin", mb: 1624,
             note: "最準；舊筆電可能很慢。" },
];

const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";
const VAD_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";

pub fn model(id: &str) -> &'static WModel {
    MODELS.iter().find(|m| m.id == id).unwrap_or(&MODELS[2])
}

#[derive(Clone)]
pub struct Tools {
    pub base: PathBuf, // App 資料夾
}

#[derive(Serialize)]
pub struct ToolStatus {
    pub ffmpeg: bool,
    pub whisper: bool,
    pub model: bool,
    pub codex: bool,
}

#[derive(Serialize, Clone)]
pub struct UpdateItem {
    pub id: String,
    pub name: String,
    pub current: String,
    pub latest: String,
    pub has_update: bool,
    pub can_update: bool,
    pub notes: String,
    pub download_url: Option<String>,
}

impl Tools {
    pub fn dir(&self) -> PathBuf { self.base.join("tools") }
    pub fn models_dir(&self) -> PathBuf { self.base.join("models") }

    fn find(&self, name: &str, extra: &[PathBuf]) -> Option<PathBuf> {
        let n = exe(name);
        let own = self.dir().join(&n);
        if own.is_file() { return Some(own); }
        if let Some(p) = find_rec(&self.dir().join(name), &n, 3) { return Some(p); }
        for e in extra { if e.is_file() { return Some(e.clone()); } }
        let path = std::env::var_os("PATH").unwrap_or_default();
        for d in std::env::split_paths(&path) {
            let p = d.join(&n);
            if p.is_file() { return Some(p); }
        }
        None
    }

    fn mac_extra(name: &str) -> Vec<PathBuf> {
        let h = home();
        let mut v = vec![];
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                v.push(dir.join(name));
                if let Some(res) = dir.parent().map(|p| p.join("Resources")) {
                    v.push(res.join(name));
                }
            }
        }
        v.push(h.join(".local/bin").join(name));
        v.push(PathBuf::from("/opt/homebrew/bin").join(name));
        v.push(PathBuf::from("/usr/local/bin").join(name));
        v
    }

    pub fn ffmpeg(&self) -> Option<PathBuf> { self.find("ffmpeg", &Self::mac_extra("ffmpeg")) }
    pub fn ffprobe(&self) -> Option<PathBuf> { self.find("ffprobe", &Self::mac_extra("ffprobe")) }
    pub fn whisper(&self) -> Option<PathBuf> { self.find("whisper-cli", &Self::mac_extra("whisper-cli")) }
    pub fn codex(&self) -> Option<PathBuf> {
        let mut extra = Self::mac_extra("codex");
        extra.push("/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex".into());
        extra.push("/Applications/Codex.app/Contents/Resources/codex".into());
        if let Some(a) = std::env::var_os("APPDATA") {
            extra.push(PathBuf::from(a).join("npm").join("codex.cmd"));
        }
        self.find("codex", &extra)
    }
    pub fn model_path(&self, id: &str) -> Option<PathBuf> {
        let f = model(id).file;
        [self.models_dir().join(f), home().join("whisper-tools/models").join(f)]
            .into_iter().find(|p| p.is_file())
    }
    /// 人聲偵測（VAD）模型：避免 Whisper 在無聲或雜音處重複同一句。很小（< 1 MB），缺少時自動下載。
    pub fn vad_path(&self) -> Option<PathBuf> {
        let p = self.models_dir().join(VAD_FILE);
        if p.is_file() { return Some(p); }
        let _ = fs::create_dir_all(self.models_dir());
        download(VAD_URL, &p, &|_, _| {}).ok().filter(|_| p.is_file()).map(|_| p)
    }
    pub fn status(&self, model_id: &str) -> ToolStatus {
        ToolStatus {
            ffmpeg: self.ffmpeg().is_some() && self.ffprobe().is_some(),
            whisper: self.whisper().is_some(),
            model: self.model_path(model_id).is_some(),
            codex: self.codex().is_some(),
        }
    }

    pub fn ffmpeg_or_err(&self) -> Result<PathBuf, String> { self.ffmpeg().ok_or("找不到 FFmpeg".into()) }
    pub fn ffprobe_or_err(&self) -> Result<PathBuf, String> { self.ffprobe().ok_or("找不到 ffprobe".into()) }

    /// 安裝元件。progress(百分比, 說明)
    pub fn install(&self, what: &str, model_id: &str, progress: &dyn Fn(f64, &str)) -> Result<(), String> {
        fs::create_dir_all(self.dir()).map_err(|e| e.to_string())?;
        fs::create_dir_all(self.models_dir()).map_err(|e| e.to_string())?;
        let tmp = self.base.join(format!("download_{what}"));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let r = match what {
            "model" => {
                let m = model(model_id);
                let url = format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}", m.file);
                download(&url, &self.models_dir().join(m.file), progress)?;
                let _ = self.vad_path();
                Ok(())
            }
            "ffmpeg" => self.install_ffmpeg(&tmp, progress),
            "whisper" => self.install_whisper(&tmp, progress),
            "codex" => self.install_codex(&tmp, progress),
            _ => Err("未知元件".into()),
        };
        let _ = fs::remove_dir_all(&tmp);
        r
    }

    pub fn save_tool_ver(&self, key: &str, ver: &str) {
        if ver.trim().is_empty() { return; }
        let p = self.base.join("tool_versions.json");
        let mut v: serde_json::Value = fs::read(&p).ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        v[key] = serde_json::json!(ver.trim());
        let _ = fs::write(&p, serde_json::to_string_pretty(&v).unwrap_or_default());
    }

    fn saved_tool_ver(&self, key: &str) -> Option<String> {
        let v: serde_json::Value = fs::read(self.base.join("tool_versions.json")).ok()
            .and_then(|b| serde_json::from_slice(&b).ok())?;
        v[key].as_str().map(String::from).filter(|s| !s.is_empty())
    }

    fn cmd_ver(&self, bin: Option<PathBuf>, arg: &str) -> Option<String> {
        let p = bin?;
        let o = cmd(p).arg(arg).stdin(std::process::Stdio::null()).output().ok()?;
        let s = String::from_utf8_lossy(&o.stdout);
        let first = s.lines().next().unwrap_or("").trim();
        if first.is_empty() { None } else { Some(first.to_string()) }
    }

    /// 檢查四個工具（Codex / Whisper / FFmpeg / 轉錄模型）的目前版本與官方最新版。
    pub fn check_tool_updates(&self, model_id: &str) -> Vec<UpdateItem> {
        let mut out = vec![];

        // 1. Codex (openai/codex)
        let cur_codex = self.cmd_ver(self.codex(), "--version")
            .and_then(|s| extract_semver(&s))
            .or_else(|| self.saved_tool_ver("codex"))
            .unwrap_or_else(|| if self.codex().is_some() { "已安裝".into() } else { "未安裝".into() });
        let (lat_codex, note_codex) = github_release_info("openai/codex", None)
            .map(|(t, b)| (clean_tag(&t), summarize_notes(&b)))
            .unwrap_or_else(|e| ("無法查詢".into(), e));
        let codex_upd = is_newer(&lat_codex, &cur_codex) || cur_codex == "未安裝";
        out.push(UpdateItem {
            id: "codex".into(),
            name: "Codex（AI 審稿與校稿）".into(),
            current: cur_codex,
            latest: lat_codex,
            has_update: codex_upd,
            can_update: true,
            notes: if note_codex.is_empty() { "來自 GitHub openai/codex 最新發行版。".into() } else { note_codex },
            download_url: None,
        });

        // 2. Whisper (ggml-org/whisper.cpp)
        let cur_w = self.saved_tool_ver("whisper")
            .unwrap_or_else(|| if self.whisper().is_some() { "已安裝".into() } else { "未安裝".into() });
        let (lat_w, note_w) = github_release_info("ggml-org/whisper.cpp", Some("whisper-blas-bin-x64.zip"))
            .map(|(t, b)| (clean_tag(&t), summarize_notes(&b)))
            .unwrap_or_else(|e| ("無法查詢".into(), e));
        let w_upd = is_newer(&lat_w, &cur_w) || cur_w == "未安裝";
        out.push(UpdateItem {
            id: "whisper".into(),
            name: "Whisper（本地語音轉文字）".into(),
            current: cur_w,
            latest: lat_w,
            has_update: w_upd && cfg!(windows),
            can_update: cfg!(windows),
            notes: if !cfg!(windows) {
                format!("Mac 版由本機環境管理。{}", if note_w.is_empty() { String::new() } else { format!("最新版摘要：{note_w}") })
            } else if note_w.is_empty() {
                "來自 GitHub ggml-org/whisper.cpp 最新 Windows 發行版。".into()
            } else { note_w },
            download_url: None,
        });

        // 3. FFmpeg
        let cur_ff = self.cmd_ver(self.ffmpeg(), "-version")
            .and_then(|s| s.split_whitespace().nth(2).map(String::from))
            .unwrap_or_else(|| if self.ffmpeg().is_some() { "已安裝".into() } else { "未安裝".into() });
        out.push(UpdateItem {
            id: "ffmpeg".into(),
            name: "FFmpeg（剪輯、消音與燒字幕）".into(),
            current: cur_ff.clone(),
            latest: "官方最新正式版".into(),
            has_update: cur_ff == "未安裝",
            can_update: true,
            notes: "來源為官方編譯站（Windows: gyan.dev／macOS: martin-riedl.de），可隨時點擊重新下載官方最新正式版。".into(),
            download_url: None,
        });

        // 4. 轉錄模型
        let m = model(model_id);
        let has_m = self.model_path(model_id).is_some();
        out.push(UpdateItem {
            id: "model".into(),
            name: format!("轉錄模型（{}）", m.label),
            current: if has_m { "已安裝".into() } else { "未安裝".into() },
            latest: "固定權重".into(),
            has_update: !has_m,
            can_update: !has_m,
            notes: "來源為 Hugging Face（ggerganov/whisper.cpp），模型為固定權重檔平時不需更新；若要改選其他模型請點右上角「設定」。".into(),
            download_url: None,
        });

        out
    }

    fn install_ffmpeg(&self, tmp: &Path, progress: &dyn Fn(f64, &str)) -> Result<(), String> {
        if cfg!(windows) {
            let z = tmp.join("ffmpeg.zip");
            download("https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip", &z, progress)?;
            progress(100.0, "解壓縮中…");
            untar(&z, tmp)?;
            for n in ["ffmpeg.exe", "ffprobe.exe"] {
                let p = find_rec(tmp, n, 4).ok_or(format!("壓縮檔裡找不到 {n}"))?;
                fs::copy(&p, self.dir().join(n)).map_err(|e| e.to_string())?;
            }
            Ok(())
        } else {
            let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
            for n in ["ffmpeg", "ffprobe"] {
                let z = tmp.join(format!("{n}.zip"));
                let url = format!("https://ffmpeg.martin-riedl.de/redirect/latest/macos/{arch}/release/{n}.zip");
                download(&url, &z, progress)?;
                untar(&z, tmp)?;
                let p = find_rec(tmp, n, 3).ok_or(format!("壓縮檔裡找不到 {n}"))?;
                let dst = self.dir().join(n);
                fs::copy(&p, &dst).map_err(|e| e.to_string())?;
                set_exec(&dst);
            }
            Ok(())
        }
    }

    fn install_whisper(&self, tmp: &Path, progress: &dyn Fn(f64, &str)) -> Result<(), String> {
        if !cfg!(windows) {
            if self.whisper().is_some() {
                progress(100.0, "已就緒");
                return Ok(());
            }
            let url = github_asset("shengchenghuang90-netizen/classroom-editor", "whisper-cli-macos.tar.gz", false)?;
            let z = tmp.join("whisper-cli-macos.tar.gz");
            download(&url, &z, progress)?;
            progress(100.0, "解壓縮中…");
            let dst = self.dir().join("whisper-cli");
            let _ = fs::remove_dir_all(&dst);
            fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
            untar(&z, &dst)?;
            let bin = find_rec(&dst, "whisper-cli", 3).ok_or("壓縮檔裡找不到 whisper-cli")?;
            set_exec(&bin);
            return Ok(());
        }
        let url = github_asset("ggml-org/whisper.cpp", "whisper-blas-bin-x64.zip", true)?;
        let z = tmp.join("whisper.zip");
        download(&url, &z, progress)?;
        progress(100.0, "解壓縮中…");
        let dst = self.dir().join("whisper-cli");
        let _ = fs::remove_dir_all(&dst);
        fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
        untar(&z, &dst)?;
        find_rec(&dst, &exe("whisper-cli"), 3).map(|_| ()).ok_or("壓縮檔裡找不到 whisper-cli".into())
    }

    fn install_codex(&self, tmp: &Path, progress: &dyn Fn(f64, &str)) -> Result<(), String> {
        let (asset, inner) = if cfg!(windows) {
            ("codex-x86_64-pc-windows-msvc.exe.zip", "codex-x86_64-pc-windows-msvc.exe")
        } else if cfg!(target_arch = "aarch64") {
            ("codex-aarch64-apple-darwin.tar.gz", "codex-aarch64-apple-darwin")
        } else {
            ("codex-x86_64-apple-darwin.tar.gz", "codex-x86_64-apple-darwin")
        };
        let url = github_asset("openai/codex", asset, false)?;
        let z = tmp.join(asset);
        download(&url, &z, progress)?;
        untar(&z, tmp)?;
        let p = find_rec(tmp, inner, 3).ok_or("壓縮檔裡找不到 Codex")?;
        let dst = self.dir().join(exe("codex"));
        fs::copy(&p, &dst).map_err(|e| e.to_string())?;
        set_exec(&dst);
        Ok(())
    }
}

fn set_exec(_p: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(_p, fs::Permissions::from_mode(0o755));
    }
}

pub fn find_rec(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let rd = fs::read_dir(dir).ok()?;
    let mut subs = vec![];
    for e in rd.flatten() {
        let p = e.path();
        if p.is_file() && p.file_name().map(|f| f.eq_ignore_ascii_case(name)).unwrap_or(false) {
            return Some(p);
        }
        if p.is_dir() { subs.push(p); }
    }
    if depth == 0 { return None; }
    subs.iter().find_map(|s| find_rec(s, name, depth - 1))
}

/// 用系統內建 tar 解壓（Windows 10 以上與 macOS 都有，可解 zip）。
fn untar(archive: &Path, dest: &Path) -> Result<(), String> {
    run_out(cmd("tar").arg("-xf").arg(archive).arg("-C").arg(dest)).map(|_| ())
}

/// 取得 GitHub 最新（或含指定 asset）Release 的 (tag_name, body)。
fn github_release_info(repo: &str, asset: Option<&str>) -> Result<(String, String), String> {
    let url = if asset.is_some() {
        format!("https://api.github.com/repos/{repo}/releases?per_page=10")
    } else {
        format!("https://api.github.com/repos/{repo}/releases/latest")
    };
    let v: serde_json::Value = ureq::get(&url)
        .set("User-Agent", "classroom-editor")
        .set("Accept", "application/vnd.github+json")
        .call().map_err(|e| format!("連不上 GitHub：{e}"))?
        .into_json().map_err(|e| e.to_string())?;
    let rels = if v.is_array() { v.as_array().cloned().unwrap_or_default() } else { vec![v] };
    for r in rels {
        if let Some(a_name) = asset {
            let hit = r["assets"].as_array().map(|a| a.iter().any(|x| x["name"] == a_name)).unwrap_or(false);
            if !hit { continue; }
        }
        let tag = r["tag_name"].as_str().unwrap_or("").to_string();
        let body = r["body"].as_str().unwrap_or("").to_string();
        if !tag.is_empty() { return Ok((tag, body)); }
    }
    Err("找不到可查詢的發行版本".into())
}

fn clean_tag(tag: &str) -> String {
    let s = tag.trim();
    extract_semver(s).unwrap_or_else(|| s.trim_start_matches('v').to_string())
}

fn extract_semver(s: &str) -> Option<String> {
    for tok in s.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-') {
        let t = tok.trim_start_matches("rust-v").trim_start_matches('v');
        let parts: Vec<&str> = t.split('.').collect();
        if parts.len() >= 2 && parts.iter().take(2).all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            let p3 = parts.get(2).map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>()).unwrap_or_default();
            return Some(if p3.is_empty() { format!("{}.{}", parts[0], parts[1]) } else { format!("{}.{}.{}", parts[0], parts[1], p3) });
        }
    }
    None
}

fn parse_ver_tuple(s: &str) -> Option<(u32, u32, u32)> {
    let sem = extract_semver(s)?;
    let mut it = sem.split('.').map(|x| x.parse::<u32>().unwrap_or(0));
    Some((it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0)))
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_ver_tuple(latest), parse_ver_tuple(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn summarize_notes(body: &str) -> String {
    let mut lines = vec![];
    for l in body.lines() {
        let t = l.trim().trim_start_matches('#').trim();
        if t.is_empty() || t.starts_with("![") || t.starts_with("<img") || t.starts_with("---") { continue; }
        lines.push(t.to_string());
        if lines.len() >= 4 { break; }
    }
    let joined = lines.join(" / ");
    if joined.chars().count() > 220 {
        format!("{}…", joined.chars().take(220).collect::<String>())
    } else {
        joined
    }
}

/// 從 GitHub 發行版找下載網址。any_release=true 時找最近一個含該檔的版本。
fn github_asset(repo: &str, asset: &str, any_release: bool) -> Result<String, String> {
    let url = if any_release {
        format!("https://api.github.com/repos/{repo}/releases?per_page=10")
    } else {
        format!("https://api.github.com/repos/{repo}/releases/latest")
    };
    let v: serde_json::Value = ureq::get(&url)
        .set("User-Agent", "classroom-editor")
        .call().map_err(|e| format!("連不上 GitHub：{e}"))?
        .into_json().map_err(|e| e.to_string())?;
    let rels = if v.is_array() { v.as_array().cloned().unwrap_or_default() } else { vec![v] };
    for r in rels {
        for a in r["assets"].as_array().cloned().unwrap_or_default() {
            if a["name"] == asset {
                return Ok(a["browser_download_url"].as_str().unwrap_or_default().to_string());
            }
        }
    }
    Err(format!("找不到可下載的 {asset}"))
}

pub fn download(url: &str, dest: &Path, progress: &dyn Fn(f64, &str)) -> Result<(), String> {
    let resp = ureq::get(url).set("User-Agent", "classroom-editor").call()
        .map_err(|e| format!("下載失敗：{e}"))?;
    let total: f64 = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let part = dest.with_extension("part");
    let mut f = fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut r = resp.into_reader();
    let mut buf = vec![0u8; 1 << 16];
    let mut got = 0f64;
    let mut last = std::time::Instant::now();
    loop {
        let n = r.read(&mut buf).map_err(|e| format!("下載中斷：{e}"))?;
        if n == 0 { break; }
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        got += n as f64;
        if last.elapsed().as_millis() > 300 {
            last = std::time::Instant::now();
            let pct = if total > 0.0 { got / total * 100.0 } else { 0.0 };
            progress(pct, &format!("已下載 {:.0} / {:.0} MB", got / 1048576.0, total / 1048576.0));
        }
    }
    drop(f);
    if total > 0.0 && (got - total).abs() > 1.0 {
        return Err("下載不完整，請重試".into());
    }
    let _ = fs::remove_file(dest);
    fs::rename(&part, dest).map_err(|e| e.to_string())?;
    progress(100.0, "下載完成");
    Ok(())
}
