use crate::subs::{self, Line, Mute};
use crate::tools::{self, Tools};
use crate::util::{ass_time, cmd, hms, hms_short, run_out, tail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub const D_ORIG: &str = "原始影片";
pub const D_RAW: &str = "原始轉錄";
pub const D_MUTE: &str = "消音片段";
pub const D_FULL: &str = "完整版";
pub const F_MUTED: &str = "全片－消音.mp4";
pub const F_PREVIEW: &str = "全片－消音字幕試看.mp4";
pub const F_COMPARE: &str = "全部消音片段－原聲對照.mp4";
pub const F_LIST_JSON: &str = "消音清單.json";
pub const F_RAW_JSON: &str = "原始轉錄.json";
pub const F_FIXES: &str = "AI校稿.json";
pub const F_KB: &str = "課程知識庫.json";

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct KnowledgeBase {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub terms: Vec<String>,
    #[serde(default)]
    pub mishears: Vec<String>,
    #[serde(default)]
    pub sources: Vec<String>,
}

pub fn load_kb(work_dir: &Path) -> KnowledgeBase {
    let mut kb: KnowledgeBase = fs::read(work_dir.join(F_KB)).ok()
        .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if kb.version == 0 { kb.version = 2; }
    kb
}

pub fn save_kb(work_dir: &Path, kb: &KnowledgeBase) -> Result<(), String> {
    let mut out = kb.clone();
    if out.version < 2 { out.version = 2; }
    dedup_vec(&mut out.rules);
    dedup_vec(&mut out.terms);
    dedup_vec(&mut out.mishears);
    dedup_vec(&mut out.sources);
    fs::write(work_dir.join(F_KB), serde_json::to_string_pretty(&out).unwrap()).map_err(|e| e.to_string())
}

pub fn merge_kb(work_dir: &Path, rules: &[String], terms: &[String], mishears: &[String], source: Option<&str>) -> Result<(usize, usize, usize), String> {
    let mut kb = load_kb(work_dir);
    let (r0, t0, m0) = (kb.rules.len(), kb.terms.len(), kb.mishears.len());
    kb.rules.extend(rules.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    kb.terms.extend(terms.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    kb.mishears.extend(mishears.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    if let Some(src) = source {
        if !src.trim().is_empty() { kb.sources.push(src.trim().to_string()); }
    }
    dedup_vec(&mut kb.rules);
    dedup_vec(&mut kb.terms);
    dedup_vec(&mut kb.mishears);
    dedup_vec(&mut kb.sources);
    save_kb(work_dir, &kb)?;
    Ok((
        kb.rules.len().saturating_sub(r0),
        kb.terms.len().saturating_sub(t0),
        kb.mishears.len().saturating_sub(m0),
    ))
}

fn dedup_vec(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| {
        let k = s.trim().to_lowercase();
        !k.is_empty() && seen.insert(k)
    });
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct CodexQuota {
    pub ok: bool,
    pub plan: String,
    pub five_hr_left: Option<u32>,
    pub week_left: Option<u32>,
    pub five_hr_reset: Option<i64>,
    pub week_reset: Option<i64>,
    #[serde(default)]
    pub has_credits: bool,
    #[serde(default)]
    pub credits_balance: String,
    #[serde(default)]
    pub source: String,
    pub updated_at: i64,
}

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn parse_rate_limits(rl: &serde_json::Value, ts: i64) -> Option<CodexQuota> {
    if !rl.is_object() { return None; }
    let now = now_unix();
    let calc = |obj: &serde_json::Value| -> (Option<u32>, Option<i64>) {
        let Some(used) = obj["used_percent"].as_f64() else { return (None, None) };
        let reset = obj["resets_at"].as_i64();
        let left = if reset.map(|r| now >= r).unwrap_or(false) {
            100
        } else {
            ((100.0 - used).round() as i64).clamp(0, 100) as u32
        };
        (Some(left), reset)
    };
    let (p_left, p_res) = calc(&rl["primary"]);
    let (s_left, s_res) = calc(&rl["secondary"]);
    if p_left.is_none() && s_left.is_none() { return None; }
    Some(CodexQuota {
        ok: true,
        plan: rl["plan_type"].as_str().unwrap_or("").to_string(),
        five_hr_left: p_left,
        week_left: s_left,
        five_hr_reset: p_res,
        week_reset: s_res,
        has_credits: rl["credits"]["has_credits"].as_bool().unwrap_or(false),
        credits_balance: rl["credits"]["balance"].as_str().unwrap_or("").to_string(),
        source: "cached".into(),
        updated_at: ts,
    })
}

/// 即時向 ChatGPT Codex wham/usage 查詢最新剩餘額度與重置時間（失敗時退回本地快取）。
pub fn fetch_codex_quota_live(app_base: &Path) -> CodexQuota {
    if let Ok(q) = fetch_codex_wham_usage() {
        save_codex_quota(app_base, &q);
        return q;
    }
    read_codex_quota(app_base)
}

fn fetch_codex_wham_usage() -> Result<CodexQuota, String> {
    let auth_path = crate::util::home().join(".codex").join("auth.json");
    let auth_raw = fs::read(&auth_path).map_err(|_| "尚未登入 Codex".to_string())?;
    let auth: serde_json::Value = serde_json::from_slice(&auth_raw).map_err(|_| "無法讀取 auth.json".to_string())?;
    let token = auth["tokens"]["access_token"].as_str().filter(|s| !s.is_empty()).ok_or("尚未登入 Codex")?;
    let account_id = auth["tokens"]["account_id"].as_str().filter(|s| !s.is_empty());

    let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(10)).build();
    let mut req = agent
        .get("https://chatgpt.com/backend-api/wham/usage")
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "codex-cli");
    if let Some(acc) = account_id {
        req = req.set("ChatGPT-Account-Id", acc);
    }
    let resp = req.call().map_err(|e| e.to_string())?;
    let v: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
    let rl = v.get("rate_limit").ok_or("缺少 rate_limit")?;
    let now = now_unix();
    let calc = |obj: &serde_json::Value| -> (Option<u32>, Option<i64>) {
        let Some(used) = obj["used_percent"].as_f64() else { return (None, None) };
        let reset = obj["reset_at"].as_i64().or_else(|| obj["resets_at"].as_i64());
        let left = if reset.map(|r| now >= r).unwrap_or(false) {
            100
        } else {
            ((100.0 - used).round() as i64).clamp(0, 100) as u32
        };
        (Some(left), reset)
    };
    let (p_left, p_res) = calc(&rl["primary_window"]);
    let (s_left, s_res) = calc(&rl["secondary_window"]);
    if p_left.is_none() && s_left.is_none() { return Err("無額度視窗".into()); }
    let credits_bal = v["credits"]["balance"].as_str().map(String::from)
        .or_else(|| v["credits"]["balance"].as_f64().map(|n| format!("{n:.2}")))
        .unwrap_or_default();
    Ok(CodexQuota {
        ok: true,
        plan: v["plan_type"].as_str().unwrap_or("").to_string(),
        five_hr_left: p_left,
        week_left: s_left,
        five_hr_reset: p_res,
        week_reset: s_res,
        has_credits: v["credits"]["has_credits"].as_bool().unwrap_or(false),
        credits_balance: credits_bal,
        source: "live".into(),
        updated_at: now,
    })
}

fn find_rate_limits_in_val(v: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(rl) = v.get("rate_limits") { if rl.is_object() { return Some(rl); } }
    if let Some(rl) = v.get("payload").and_then(|p| p.get("rate_limits")) { if rl.is_object() { return Some(rl); } }
    if let Some(rl) = v.get("msg").and_then(|p| p.get("rate_limits")) { if rl.is_object() { return Some(rl); } }
    None
}

fn collect_jsonl(dir: &Path, depth: u8, out: &mut Vec<(i64, PathBuf)>) {
    if depth == 0 { return; }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { collect_jsonl(&p, depth - 1, out); }
        else if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            let mt = e.metadata().ok().and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
            out.push((mt, p));
        }
    }
}

/// 讀取最新 Codex 剩餘額度（比對本 App 快取與 ~/.codex/sessions/ 最新紀錄）。
pub fn read_codex_quota(app_base: &Path) -> CodexQuota {
    let mut best: Option<CodexQuota> = fs::read(app_base.join("codex_quota.json")).ok()
        .and_then(|b| serde_json::from_slice::<CodexQuota>(&b).ok())
        .map(|mut q| {
            let now = now_unix();
            if q.five_hr_reset.map(|r| now >= r).unwrap_or(false) { q.five_hr_left = Some(100); }
            if q.week_reset.map(|r| now >= r).unwrap_or(false) { q.week_left = Some(100); }
            q
        });
    let sess_dir = crate::util::home().join(".codex").join("sessions");
    let mut files = vec![];
    collect_jsonl(&sess_dir, 4, &mut files);
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (mt, fp) in files.into_iter().take(12) {
        if let Some(ref b) = best { if b.updated_at >= mt { break; } }
        let Ok(txt) = fs::read_to_string(&fp) else { continue };
        for line in txt.lines().rev() {
            if !line.contains("rate_limits") { continue; }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(rl) = find_rate_limits_in_val(&v) {
                    if let Some(q) = parse_rate_limits(rl, mt) {
                        best = Some(q);
                        break;
                    }
                }
            }
        }
        if best.as_ref().map(|b| b.updated_at >= mt).unwrap_or(false) { break; }
    }
    best.unwrap_or_default()
}

fn save_codex_quota(app_base: &Path, q: &CodexQuota) {
    let _ = fs::write(app_base.join("codex_quota.json"), serde_json::to_string_pretty(q).unwrap_or_default());
}

fn kb_prompt_block(work_dir: &Path) -> String {
    let kb = load_kb(work_dir);
    if kb.rules.is_empty() && kb.terms.is_empty() && kb.mishears.is_empty() { return String::new(); }
    let rules = if kb.rules.is_empty() { String::new() } else {
        format!("校稿規則（務必遵守）：\n{}\n", kb.rules.iter().take(60).map(|r| format!("- {r}")).collect::<Vec<_>>().join("\n"))
    };
    let terms = if kb.terms.is_empty() { String::new() } else {
        format!("常用專有名詞、化學式與公式：{}\n", kb.terms.iter().take(150).cloned().collect::<Vec<_>>().join("、"))
    };
    let mishears = if kb.mishears.is_empty() { String::new() } else {
        format!("已知常見語音誤辨對照：{}\n", kb.mishears.iter().take(100).cloned().collect::<Vec<_>>().join("；"))
    };
    format!("【老師共用知識庫】\n{rules}{terms}{mishears}")
}

#[derive(Serialize, Clone)]
pub struct JobEvent {
    pub id: String,
    pub stage: String,
    pub pct: f64,
    pub msg: String,
    pub state: String, // running / done / error
}

#[derive(Serialize, Clone)]
pub struct LyricEvent { pub id: String, pub s: f64, pub e: f64, pub t: String }

pub struct Job {
    pub app: AppHandle,
    pub tools: Tools,
    pub id: String,
    pub dir: PathBuf,
    pub whisper_model: String,
    pub ai_model: String,
    pub work_dir: PathBuf,
    /// 老師指定的上傳資料夾：每部影片一個子資料夾，只放要上傳的影片與字幕
    pub out_dir: PathBuf,
}

pub struct Probe { pub dur: f64, pub v_dur: f64, pub a_dur: f64, pub r_fps: f64, pub w: u32, pub h: u32 }

fn parse_fps(s: Option<&str>) -> f64 {
    let Some(s) = s else { return 30.0 };
    if let Some((a, b)) = s.split_once('/') {
        let num = a.trim().parse::<f64>().unwrap_or(0.0);
        let den = b.trim().parse::<f64>().unwrap_or(0.0);
        if num > 0.0 && den > 0.0 { return num / den; }
    }
    s.trim().parse::<f64>().ok().filter(|&v| v > 0.0).unwrap_or(30.0)
}

fn board_crop_prefix(w: u32, h: u32) -> &'static str {
    let aspect = w as f64 / h.max(1) as f64;
    if (aspect - 4.0 / 3.0).abs() < 0.04 {
        "crop=iw:trunc(ih*3/8)*2:0:trunc(ih/8),"
    } else {
        ""
    }
}

fn fps_normalize_prefix(r_fps: f64) -> &'static str {
    if r_fps > 60.0 || r_fps <= 0.0 { "fps=30," } else { "" }
}

fn video_layout_filter(w: u32, h: u32, r_fps: f64) -> String {
    let fps = fps_normalize_prefix(r_fps);
    let aspect = w as f64 / h.max(1) as f64;
    if (aspect - 4.0 / 3.0).abs() < 0.04 {
        format!("{fps}crop=iw:trunc(ih*3/8)*2:0:trunc(ih/8),scale=1920:1080,setsar=1")
    } else if (aspect - 16.0 / 9.0).abs() < 0.04 {
        format!("{fps}scale=1920:1080,setsar=1")
    } else if (1.50..=1.90).contains(&aspect) {
        format!("{fps}scale=1920:1080:force_original_aspect_ratio=increase,crop=1920:1080,setsar=1")
    } else {
        format!("{fps}scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1")
    }
}

impl Job {
    fn ev(&self, stage: &str, pct: f64, msg: &str) {
        let _ = self.app.emit("job", JobEvent {
            id: self.id.clone(), stage: stage.into(), pct, msg: msg.into(), state: "running".into() });
    }
    pub fn finish(&self, r: &Result<String, String>) {
        let (state, msg) = match r { Ok(m) => ("done", m.clone()), Err(e) => ("error", e.clone()) };
        let _ = self.app.emit("job", JobEvent {
            id: self.id.clone(), stage: if state == "done" { "完成".into() } else { "發生問題".into() },
            pct: 100.0, msg, state: state.into() });
    }

    pub fn orig(&self) -> Option<PathBuf> {
        fs::read_dir(self.dir.join(D_ORIG)).ok()?.flatten().map(|e| e.path())
            .find(|p| p.is_file() && is_video(p))
    }

    /// 準備流程（已完成的步驟會略過，可接續）：複製原片 → 轉錄 → AI 校稿與消音。
    /// 停在「待確認」狀態，等老師檢查並手動按「輸出影片」再轉檔，避免重複耗時輸出。
    pub fn run(&self, src: Option<PathBuf>) -> Result<String, String> {
        for d in [D_ORIG, D_RAW, D_MUTE, D_FULL] {
            fs::create_dir_all(self.dir.join(d)).map_err(|e| e.to_string())?;
        }
        if let Some(src) = src {
            let dst = self.dir.join(D_ORIG).join(src.file_name().unwrap());
            let same_size = dst.exists()
                && fs::metadata(&src).map(|m| m.len()).ok() == fs::metadata(&dst).map(|m| m.len()).ok();
            if src != dst && !same_size {
                self.ev("準備", 0.0, "複製原始影片…");
                fs::copy(&src, &dst).map_err(|e| format!("複製影片失敗：{e}"))?;
                let (a, b) = (fs::metadata(&src).map(|m| m.len()).unwrap_or(0), fs::metadata(&dst).map(|m| m.len()).unwrap_or(1));
                if a != b { return Err("複製後檔案大小不符".into()); }
            }
        }
        let orig = self.orig().ok_or("找不到原始影片")?;
        let p = self.probe(&orig)?;
        if !self.dir.join(D_RAW).join(F_RAW_JSON).exists() {
            self.transcribe(&orig, &p)?;
        }
        let has_list = self.dir.join(D_MUTE).join(F_LIST_JSON).exists();
        if !has_list || !self.dir.join(D_RAW).join(F_FIXES).exists() {
            self.review(&p, !has_list)?;
        }
        Ok("轉錄與 AI 審稿完成！請檢查逐字稿與消音清單，確認後再按「輸出影片」。".into())
    }

    pub fn probe(&self, orig: &Path) -> Result<Probe, String> {
        let out = run_out(cmd(self.tools.ffprobe_or_err()?).args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"]).arg(orig))?;
        let v: serde_json::Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        let dur = v["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let streams = v["streams"].as_array().ok_or("無法讀取串流資訊")?;
        let vs = streams.iter()
            .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1))
            .or_else(|| streams.iter().find(|s| s["codec_type"] == "video"))
            .cloned()
            .ok_or("影片沒有畫面軌")?;
        let a_stream = streams.iter().find(|s| s["codec_type"] == "audio")
            .ok_or("影片沒有聲音軌")?;
        let v_dur = vs["duration"].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(dur);
        let a_dur = a_stream["duration"].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(dur);
        let r_fps = parse_fps(vs["r_frame_rate"].as_str());
        let (mut w, mut h) = (vs["width"].as_u64().unwrap_or(0) as u32, vs["height"].as_u64().unwrap_or(0) as u32);
        let mut rot = vs["tags"]["rotate"].as_str().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        for sd in vs["side_data_list"].as_array().cloned().unwrap_or_default() {
            if let Some(r) = sd["rotation"].as_i64() { rot = r; }
        }
        if rot.rem_euclid(180) == 90 { std::mem::swap(&mut w, &mut h); }
        Ok(Probe { dur, v_dur, a_dur, r_fps, w, h })
    }

    fn ffmpeg(&self) -> Result<PathBuf, String> { self.tools.ffmpeg_or_err() }

    fn transcribe(&self, orig: &Path, p: &Probe) -> Result<(), String> {
        let raw = self.dir.join(D_RAW);
        let wav = raw.join("_audio.wav");
        self.ev("轉錄", 0.0, "取出聲音…");
        run_out(cmd(self.ffmpeg()?).args(["-y", "-v", "error", "-i"]).arg(orig)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le"]).arg(&wav))?;
        let loud = self.loudness(&wav).unwrap_or_default();
        fs::write(raw.join("_loudness.json"), serde_json::to_string(&loud).unwrap()).ok();

        let wm = self.tools.model_path(&self.whisper_model).ok_or("找不到轉錄模型，請到設定重新安裝")?;
        let whisper = self.tools.whisper().ok_or("找不到 whisper-cli")?;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
        let base = raw.join("_whisper");
        self.ev("轉錄", 0.0, &format!("語音轉文字中（{}）…", tools::model(&self.whisper_model).label));
        // 防止「同一句重複幾十次」：不沿用前文（-mc 0）、略過非語音記號，並用 VAD 只送有人聲的片段。
        // VAD 門檻放低，盡量保留小聲的學生發言，審稿才找得到。
        let mut c = cmd(&whisper);
        c.args(["-l", "zh", "-pp", "-ojf", "-mc", "0", "-sns", "-t", &threads.to_string(), "-m"]).arg(&wm);
        if let Some(vad) = self.tools.vad_path() {
            c.args(["--vad", "-vt", "0.2", "-vp", "200", "-vmsd", "30", "-vm"]).arg(vad);
        }
        let mut child = c
            .arg("-f").arg(&wav).arg("-of").arg(&base)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("無法啟動轉錄：{e}"))?;
        let err_tail = Arc::new(Mutex::new(String::new()));
        let pct = Arc::new(Mutex::new(0f64));
        let stderr = child.stderr.take().unwrap();
        let (et, pc) = (err_tail.clone(), pct.clone());
        let h = std::thread::spawn(move || {
            for l in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(i) = l.find("progress =") {
                    if let Ok(v) = l[i + 10..].trim().trim_end_matches('%').trim().parse::<f64>() {
                        let mut g = pc.lock().unwrap(); if v > *g { *g = v; }
                    }
                }
                let mut t = et.lock().unwrap(); t.push_str(&l); t.push('\n');
                if t.len() > 8000 {
                    let mut k = t.len() - 4000;
                    while k < t.len() && !t.is_char_boundary(k) { k += 1; }
                    *t = t[k..].to_string();
                }
            }
        });
        let start = Instant::now();
        let stdout = child.stdout.take().unwrap();
        let mut rd = BufReader::new(stdout);
        let mut bytes = vec![];
        while rd.read_until(b'\n', &mut bytes).map_err(|e| e.to_string())? > 0 {
            let l = String::from_utf8_lossy(&bytes).to_string();
            bytes.clear();
            if let (Some(a), Some(b)) = (l.find('['), l.find(']')) {
                if b > a {
                    let ts: Vec<&str> = l[a + 1..b].split("-->").map(|x| x.trim()).collect();
                    if ts.len() == 2 {
                        let (s, e) = (parse_ts(ts[0]), parse_ts(ts[1]));
                        let t = subs::to_tw(l[b + 1..].trim());
                        if !t.is_empty() {
                            let _ = self.app.emit("lyric", LyricEvent { id: self.id.clone(), s, e, t });
                        }
                        let by_time = if p.dur > 0.0 { e / p.dur * 100.0 } else { 0.0 };
                        let mut g = pct.lock().unwrap(); if by_time > *g { *g = by_time.min(99.0); }
                    }
                }
            }
            let g = *pct.lock().unwrap();
            let el = start.elapsed().as_secs_f64();
            let eta = if g > 2.0 { format!("，約剩 {} 分鐘", ((el / g * (100.0 - g)) / 60.0).ceil()) } else { String::new() };
            self.ev("轉錄", g, &format!("語音轉文字中 {:.0}%{eta}", g));
        }
        let st = child.wait().map_err(|e| e.to_string())?;
        let _ = h.join();
        if !st.success() {
            return Err(format!("轉錄失敗：\n{}", tail(&err_tail.lock().unwrap(), 6)));
        }
        let j = raw.join("_whisper.json");
        let rawb = fs::read(&j).map_err(|_| "找不到轉錄結果")?;
        let lines = subs::lines_from_whisper(&rawb, &loud);
        if lines.is_empty() { return Err("轉錄結果是空的".into()); }
        fs::rename(&j, raw.join(F_RAW_JSON)).map_err(|e| e.to_string())?;
        let txt: String = lines.iter().map(|l| format!("[{} → {}] {}\n", hms(l.s), hms(l.e), l.t)).collect();
        fs::write(raw.join("原始逐字稿.txt"), txt).ok();
        let _ = fs::remove_file(&wav);
        Ok(())
    }

    /// 每 0.5 秒的音量（dB），給 AI 參考誰在說話。
    fn loudness(&self, wav: &Path) -> Result<Vec<f32>, String> {
        let o = cmd(self.ffmpeg()?).args(["-hide_banner", "-nostats", "-i"]).arg(wav)
            .args(["-af", "asetnsamples=n=8000:p=0,astats=metadata=1:reset=1,ametadata=mode=print:key=lavfi.astats.Overall.RMS_level", "-f", "null", "-"])
            .stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
        let mut v = vec![];
        for l in String::from_utf8_lossy(&o.stderr).lines() {
            if let Some(i) = l.find("RMS_level=") {
                v.push(l[i + 10..].trim().parse::<f32>().unwrap_or(-90.0).max(-90.0));
            }
        }
        Ok(v)
    }

    /// 轉錄短句（已套用 AI 校稿；原始轉錄檔不修改）。
    pub fn lines(&self) -> Vec<Line> {
        let mut l = self.raw_lines();
        subs::apply_fixes(&mut l, &self.fixes());
        l
    }

    fn raw_lines(&self) -> Vec<Line> {
        let raw = self.dir.join(D_RAW);
        let loud = self.loud();
        fs::read(raw.join(F_RAW_JSON)).map(|b| subs::lines_from_whisper(&b, &loud)).unwrap_or_default()
    }

    fn loud(&self) -> Vec<f32> {
        fs::read(self.dir.join(D_RAW).join("_loudness.json")).ok()
            .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn fixes(&self) -> std::collections::HashMap<usize, String> {
        fs::read(self.dir.join(D_RAW).join(F_FIXES)).ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["fixes"].as_array().cloned()).unwrap_or_default().iter()
            .filter_map(|f| Some((f["line"].as_u64()? as usize, f["text"].as_str()?.to_string()))).collect()
    }

    fn load_fixes_doc(&self) -> serde_json::Value {
        fs::read(self.dir.join(D_RAW).join(F_FIXES)).ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .unwrap_or_else(|| serde_json::json!({ "version": 2, "fixes": [] }))
    }

    /// 老師手動編輯單句逐字稿：寫入 AI校稿.json（不動原始轉錄）。
    pub fn edit_line(&self, line_i: usize, new_text: &str) -> Result<(), String> {
        let raw = self.raw_lines();
        let orig = raw.get(line_i).ok_or("找不到該句逐字稿")?;
        let t = subs::to_tw(new_text.trim());
        let mut doc = self.load_fixes_doc();
        let mut arr = doc["fixes"].as_array().cloned().unwrap_or_default();
        arr.retain(|f| f["line"].as_u64() != Some(line_i as u64));
        if t != orig.t {
            arr.push(serde_json::json!({
                "line": line_i,
                "from": orig.t,
                "text": t,
                "delete": t.is_empty(),
                "manual": true
            }));
        }
        arr.sort_by_key(|f| f["line"].as_u64().unwrap_or(0));
        doc["version"] = serde_json::json!(2);
        doc["fixes"] = serde_json::Value::Array(arr);
        fs::write(self.dir.join(D_RAW).join(F_FIXES), serde_json::to_string_pretty(&doc).unwrap())
            .map_err(|e| e.to_string())
    }

    /// 對老師框選的指定行號範圍 [start_i..=end_i] 重新跑 AI 校正，並合併寫回 AI校稿.json。
    pub fn reproofread_range(&self, start_i: usize, end_i: usize) -> Result<String, String> {
        let lines = self.raw_lines();
        if lines.is_empty() { return Err("尚未有轉錄內容".into()); }
        let s = start_i.min(lines.len() - 1);
        let e = end_i.min(lines.len() - 1);
        let (s, e) = if s <= e { (s, e) } else { (e, s) };
        let end = e + 1;
        let ctx_start = s.saturating_sub(8);
        let ctx_end = (end + 8).min(lines.len());

        let mut doc = self.load_fixes_doc();
        let ctx_val = doc.get("context").cloned().unwrap_or_else(|| serde_json::json!({ "subject": self.id, "glossary": [], "mishears": [] }));
        let subject = ctx_val["subject"].as_str().unwrap_or(&self.id);
        let glossary: Vec<String> = ctx_val["glossary"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let mishears: Vec<String> = ctx_val["mishears"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let ctx_block = format!(
            "{}【本堂課脈絡】\n主題：{subject}\n專有名詞與符號：{}\n已知常見誤辨：{}",
            kb_prompt_block(&self.work_dir),
            if glossary.is_empty() { "（依前後文判斷）".into() } else { glossary.join("、") },
            if mishears.is_empty() { "（依前後文判斷）".into() } else { mishears.join("；") }
        );

        let chunk_rel = format!("{}/{}/_reproof.txt", self.id, D_RAW);
        let chunk_path = self.work_dir.join(&chunk_rel);
        let mut ctxt = String::new();
        if ctx_start < s {
            ctxt += "# [前文參考，不要修改]\n";
            for l in &lines[ctx_start..s] { ctxt += &format!("(參考) L{:04} {}\n", l.i, l.t); }
        }
        ctxt += "# [老師指定重校區間，請仔細檢查每一行並輸出有修改或需刪除的行]\n";
        for l in &lines[s..end] { ctxt += &format!("L{:04} {}\n", l.i, l.t); }
        if end < ctx_end {
            ctxt += "# [後文參考，不要修改]\n";
            for l in &lines[end..ctx_end] { ctxt += &format!("(參考) L{:04} {}\n", l.i, l.t); }
        }
        fs::write(&chunk_path, ctxt).map_err(|e| e.to_string())?;

        self.ev("AI 局部重校", 0.0, &format!("AI 正在重新校正第 {}–{} 句…", s + 1, end));
        let prompt = format!(
"你在 App 裡只負責「重新校正指定區間的語音辨識錯字」。略過 AGENTS.md 其他部分，不要與老師對話，不要修改任何檔案。\n\
老師認為區間 L{:04}–L{:04} 的辨識仍有錯字，請只讀 `{chunk_rel}` 並特別仔細檢查 `[老師指定重校區間]` 的每一行。\n\n\
{ctx_block}\n\n\
【校稿原則】\n\
1. 只修復語音辨識錯誤：同音/近音錯字、專有名詞、符號與化學式/公式、數字與單位、英文字母/選項、題號。\n\
2. 保留老師原本的口語、語氣詞與說話節奏，不要潤飾或改寫句意。\n\
3. 若一個專有名詞被跨行切錯或漏字/多辨識，可依前後文自然微調；若是 Whisper 幻覺雜訊則 delete 設 true。\n\
4. 使用繁體中文與全形中文標點；英文/符號/化學式用半形。\n\
5. fixes 只列有修改或要刪除的行；line 填行號數字（L0123 填 123），未刪除時 delete 設 false。\n\
最後只回覆符合 schema 的 JSON。", lines[s].i, lines[end - 1].i);
        let res = self.run_codex(&prompt, FIXES_SCHEMA, "AI 局部重校", 90.0);
        let _ = fs::remove_file(&chunk_path);
        let body = res?;
        let v = extract_json(&body)?;

        let mut arr = doc["fixes"].as_array().cloned().unwrap_or_default();
        arr.retain(|f| {
            let i = f["line"].as_u64().map(|n| n as usize).unwrap_or(usize::MAX);
            i < s || i >= end
        });
        let mut changed = 0usize;
        let mut seen = std::collections::HashSet::new();
        for f in v["fixes"].as_array().cloned().unwrap_or_default() {
            let Some(i) = f["line"].as_u64().map(|n| n as usize) else { continue };
            if i < s || i >= end || !seen.insert(i) { continue; }
            let Some(l) = lines.get(i) else { continue };
            let del = f["delete"].as_bool().unwrap_or(false);
            let t = f["text"].as_str().unwrap_or("").trim();
            if del || t.is_empty() {
                arr.push(serde_json::json!({ "line": i, "from": l.t, "text": "", "delete": true }));
                changed += 1;
                continue;
            }
            if t == l.t { continue; }
            let (n0, n1) = (l.t.chars().count() as f64, t.chars().count() as f64);
            if n1 <= (n0 * 2.5).max(n0 + 16.0) {
                arr.push(serde_json::json!({ "line": i, "from": l.t, "text": t }));
                changed += 1;
            }
        }
        arr.sort_by_key(|f| f["line"].as_u64().unwrap_or(0));
        doc["version"] = serde_json::json!(2);
        doc["fixes"] = serde_json::Value::Array(arr);
        fs::write(self.dir.join(D_RAW).join(F_FIXES), serde_json::to_string_pretty(&doc).unwrap())
            .map_err(|e| e.to_string())?;
        Ok(format!("已完成區間重校（共修正 {changed} 句）。"))
    }

    /// 對老師框選的時間範圍 [start_s..=end_s] 從原片重切音訊、重跑 Whisper（不開 VAD 防漏字），
    /// 替換原始轉錄.json 中該時段的段落，平移後續既有校稿行號，並自動重校新轉錄區間。
    pub fn retranscribe_range(&self, start_s: f64, end_s: f64) -> Result<String, String> {
        let orig = self.orig().ok_or("找不到原始影片")?;
        let p = self.probe(&orig)?;
        let (s0, e0) = if start_s <= end_s { (start_s, end_s) } else { (end_s, start_s) };
        let clip_s = (s0 - 0.3).max(0.0);
        let clip_e = (e0 + 0.3).min(p.dur);
        if clip_e - clip_s < 0.2 { return Err("選取的時間範圍太短".into()); }

        let raw_dir = self.dir.join(D_RAW);
        let raw_path = raw_dir.join(F_RAW_JSON);
        let raw_bytes = fs::read(&raw_path).map_err(|_| "找不到原始轉錄檔")?;
        let old_lines = self.raw_lines();

        // 切出這段音訊（16kHz 單聲道 wav）
        let wav = raw_dir.join("_reseg.wav");
        self.ev("局部重轉錄", 10.0, &format!("擷取 {}–{} 音訊…", hms_short(clip_s), hms_short(clip_e)));
        run_out(cmd(self.ffmpeg()?)
            .args(["-y", "-v", "error", "-ss", &format!("{clip_s:.3}"), "-to", &format!("{clip_e:.3}"), "-i"]).arg(&orig)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le"]).arg(&wav))?;

        let wm = self.tools.model_path(&self.whisper_model).ok_or("找不到轉錄模型，請到設定重新安裝")?;
        let whisper = self.tools.whisper().ok_or("找不到 whisper-cli")?;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
        let base = raw_dir.join("_reseg_w");
        self.ev("局部重轉錄", 35.0, "正在重新語音轉文字（完整保留小聲片段）…");
        // 局部重轉錄不開 VAD，避免小聲字或起尾被濾掉，並保持 -mc 0 防鬼打牆
        let out = cmd(&whisper)
            .args(["-l", "zh", "-ojf", "-mc", "0", "-sns", "-t", &threads.to_string(), "-m"]).arg(&wm)
            .arg("-f").arg(&wav).arg("-of").arg(&base)
            .stdin(Stdio::null()).output().map_err(|e| format!("無法啟動轉錄：{e}"))?;
        let _ = fs::remove_file(&wav);
        if !out.status.success() {
            let _ = fs::remove_file(raw_dir.join("_reseg_w.json"));
            return Err(format!("局部重轉錄失敗：\n{}", tail(&String::from_utf8_lossy(&out.stderr), 5)));
        }

        let new_path = raw_dir.join("_reseg_w.json");
        let new_bytes = fs::read(&new_path).map_err(|_| "找不到局部重轉錄結果")?;
        let _ = fs::remove_file(&new_path);

        // 用 Latin-1 讀寫以保留 whisper.cpp JSON 內可能被切開的 UTF-8 位元組
        let old_latin: String = raw_bytes.iter().map(|&b| b as char).collect();
        let new_latin: String = new_bytes.iter().map(|&b| b as char).collect();
        let mut old_v: serde_json::Value = serde_json::from_str(&old_latin).map_err(|e| format!("讀取原轉錄失敗：{e}"))?;
        let new_v: serde_json::Value = serde_json::from_str(&new_latin).map_err(|e| format!("讀取新轉錄失敗：{e}"))?;

        let shift_ms = (clip_s * 1000.0).round() as i64;
        let mut new_segs: Vec<serde_json::Value> = vec![];
        for mut seg in new_v["transcription"].as_array().cloned().unwrap_or_default() {
            shift_offsets(&mut seg, shift_ms);
            new_segs.push(seg);
        }

        // 備份一次最原始轉錄
        let bak = raw_dir.join("原始轉錄.bak.json");
        if !bak.exists() { let _ = fs::copy(&raw_path, &bak); }

        let old_segs = old_v["transcription"].as_array().cloned().unwrap_or_default();
        let mut merged_segs: Vec<serde_json::Value> = vec![];
        let mut inserted = false;
        for seg in old_segs {
            let ss = seg["offsets"]["from"].as_f64().unwrap_or(0.0) / 1000.0;
            let se = seg["offsets"]["to"].as_f64().unwrap_or(0.0) / 1000.0;
            let mid = (ss + se) / 2.0;
            if mid >= s0 - 0.05 && mid <= e0 + 0.05 {
                if !inserted {
                    merged_segs.extend(new_segs.clone());
                    inserted = true;
                }
                continue;
            }
            if !inserted && ss > e0 {
                merged_segs.extend(new_segs.clone());
                inserted = true;
            }
            merged_segs.push(seg);
        }
        if !inserted { merged_segs.extend(new_segs); }
        old_v["transcription"] = serde_json::Value::Array(merged_segs);

        let merged_latin = serde_json::to_string(&old_v).map_err(|e| e.to_string())?;
        let merged_bytes: Vec<u8> = merged_latin.chars().map(|c| c as u32 as u8).collect();
        fs::write(&raw_path, &merged_bytes).map_err(|e| e.to_string())?;

        // 更新原始逐字稿.txt 並平移後續 AI校稿.json 行號
        let new_lines = self.raw_lines();
        let txt: String = new_lines.iter().map(|l| format!("[{} → {}] {}\n", hms(l.s), hms(l.e), l.t)).collect();
        fs::write(raw_dir.join("原始逐字稿.txt"), txt).ok();

        let old_before = old_lines.iter().take_while(|l| (l.s + l.e) / 2.0 < s0 - 0.05).count();
        let old_after_start = old_lines.iter().position(|l| (l.s + l.e) / 2.0 > e0 + 0.05).unwrap_or(old_lines.len());
        let new_before = new_lines.iter().take_while(|l| (l.s + l.e) / 2.0 < s0 - 0.05).count();
        let new_after_start = new_lines.iter().position(|l| (l.s + l.e) / 2.0 > e0 + 0.05).unwrap_or(new_lines.len());
        let delta = new_after_start as isize - old_after_start as isize;

        let mut doc = self.load_fixes_doc();
        let mut shifted: Vec<serde_json::Value> = vec![];
        for mut f in doc["fixes"].as_array().cloned().unwrap_or_default() {
            let Some(i) = f["line"].as_u64().map(|n| n as usize) else { continue };
            if i < old_before {
                shifted.push(f);
            } else if i >= old_after_start {
                let ni = (i as isize + delta).max(0) as usize;
                if ni < new_lines.len() {
                    f["line"] = serde_json::json!(ni);
                    shifted.push(f);
                }
            }
        }
        doc["fixes"] = serde_json::Value::Array(shifted);
        fs::write(raw_dir.join(F_FIXES), serde_json::to_string_pretty(&doc).unwrap()).ok();

        // 順手對剛重轉錄出來的新句跑一次 AI 局部重校
        if new_before < new_after_start && new_after_start <= new_lines.len() {
            self.ev("局部重轉錄", 70.0, "正在用 AI 校正剛重轉錄的片段…");
            let _ = self.reproofread_range(new_before, new_after_start - 1);
        }
        Ok(format!("已重新轉錄 {}–{} 並更新逐字稿。", hms_short(s0), hms_short(e0)))
    }

    pub fn mutes(&self) -> Vec<Mute> {
        fs::read(self.dir.join(D_MUTE).join(F_LIST_JSON)).ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| serde_json::from_value(v["mutes"].clone()).ok()).unwrap_or_default()
    }

    pub fn save_mutes(&self, m: &[Mute]) -> Result<(), String> {
        let v = serde_json::json!({ "version": 1, "mutes": m });
        fs::write(self.dir.join(D_MUTE).join(F_LIST_JSON), serde_json::to_string_pretty(&v).unwrap())
            .map_err(|e| e.to_string())
    }

    /// AI 審稿：拆成「兩階段分段智慧校稿」與「消音審稿」，互不干擾。
    /// 只讀文字、不重聽聲音，所以不會多花轉錄時間。want_mutes=false 時只校稿（舊案件補做）。
    fn review(&self, p: &Probe, want_mutes: bool) -> Result<(), String> {
        let lines = self.raw_lines();
        let loud = self.loud();
        let rel = format!("{}/{}/審稿用逐字稿.txt", self.id, D_RAW);
        let mut txt = String::from("# 每行：編號 起秒-迄秒 平均音量 內容。老師戴麥克風，音量明顯較小的多半是學生或遠處人聲。\
標【對話】的是語音辨識判斷有多人輪流說話。標【未辨識】的是有聲音但沒轉出文字的時段（可能是學生小聲說話）。\n");
        let mut dbs: Vec<f32> = lines.iter().map(|l| l.db).filter(|d| d.is_finite()).collect();
        dbs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_db = dbs.get(dbs.len() / 2).copied().unwrap_or(-20.0);
        let gap_db = (median_db - 18.0).clamp(-45.0, -28.0);
        let mut prev_e = 0.0;
        for l in &lines {
            if let Some(g) = voiced_gap(&loud, prev_e, l.s, gap_db) { txt += &g; }
            txt += &format!("L{:04} {:.1}-{:.1} {:.0}dB {}{}\n", l.i, l.s, l.e, l.db, if l.dlg { "【對話】" } else { "" }, l.t);
            prev_e = l.e;
        }
        if let Some(g) = voiced_gap(&loud, prev_e, p.dur, gap_db) { txt += &g; }
        fs::write(self.work_dir.join(&rel), txt).map_err(|e| e.to_string())?;

        if !self.dir.join(D_RAW).join(F_FIXES).exists() {
            self.proofread(p, &lines, &rel)?;
        }
        if want_mutes {
            self.find_mutes(p)?;
        }
        let _ = self.app.emit("quota", fetch_codex_quota_live(&self.tools.base));
        Ok(())
    }

    /// 獨立重跑 AI 消音審稿（供老師更新 App 或補充規則後一鍵重抓消音）。
    pub fn remute(&self) -> Result<String, String> {
        let orig = self.orig().ok_or("找不到原始影片")?;
        let p = self.probe(&orig)?;
        if self.raw_lines().is_empty() {
            return Err("尚未有轉錄逐字稿，請先完成轉錄。".into());
        }
        self.find_mutes(&p)?;
        let _ = self.app.emit("quota", fetch_codex_quota_live(&self.tools.base));
        let n = self.mutes().len();
        Ok(format!("已重新完成 AI 消音審稿（共找出 {n} 處候選消音，請複核後再輸出影片）。"))
    }

    /// 均勻抽樣板書截圖（最多 10 張，裁出板書區縮至 960px 寬），供階段 1 建詞庫對照板書。
    fn sample_boards(&self, p: &Probe) -> Vec<PathBuf> {
        let Some(orig) = self.orig() else { return vec![] };
        let Ok(ff) = self.ffmpeg() else { return vec![] };
        if p.dur < 10.0 { return vec![]; }
        let bdir = self.dir.join(D_RAW).join("_boards");
        let _ = fs::remove_dir_all(&bdir);
        if fs::create_dir_all(&bdir).is_err() { return vec![]; }
        let count = ((p.dur / 180.0).ceil() as usize).clamp(4, 10);
        let crop = board_crop_prefix(p.w, p.h);
        let vf = format!("{crop}scale=960:-2");
        let mut imgs = vec![];
        for k in 0..count {
            let t = p.dur * (0.06 + 0.88 * (k as f64 / (count.saturating_sub(1).max(1)) as f64));
            let out = bdir.join(format!("b_{:02}.jpg", k + 1));
            let ok = cmd(&ff)
                .args(["-y", "-v", "error", "-ss", &format!("{t:.2}"), "-i"]).arg(&orig)
                .args(["-frames:v", "1", "-vf", &vf, "-q:v", "5"]).arg(&out)
                .stdin(Stdio::null()).output().map(|o| o.status.success()).unwrap_or(false);
            if ok && out.exists() { imgs.push(out); }
        }
        imgs
    }

    /// 兩階段分段智慧校稿：
    /// 階段 1：通讀全篇＋對照抽樣板書截圖＋共用知識庫，建立本堂課主題、專有名詞與誤辨對照表，並自動回寫知識庫。
    /// 階段 2：每 150 行一段（附前後 5 行唯讀上下文）細校，只修辨識錯誤，放寬長度限制並允許刪除幻覺雜訊。
    fn proofread(&self, p: &Probe, lines: &[Line], full_rel: &str) -> Result<(), String> {
        if lines.is_empty() {
            fs::write(self.dir.join(D_RAW).join(F_FIXES), r#"{"version":1,"fixes":[]}"#).map_err(|e| e.to_string())?;
            return Ok(());
        }
        // 階段 1：抽樣板書截圖＋建立本堂課詞彙與誤辨脈絡
        self.ev("AI 校稿", 0.0, "正在抽樣板書畫面、建立本堂課專有名詞表…");
        let boards = self.sample_boards(p);
        let board_hint = if boards.is_empty() {
            String::new()
        } else {
            format!("另外附上了 {} 張本堂課均勻抽樣的板書截圖，請一併辨識板書上的專有名詞、化學式／公式、符號、單位與題號。\n", boards.len())
        };
        let kb_block = kb_prompt_block(&self.work_dir);
        let p1 = format!(
"你在 App 裡負責「校稿準備」。略過 AGENTS.md 的其他流程，不要與老師對話，不要修改任何檔案。\n\
請讀逐字稿檔案 `{full_rel}`（課堂資料夾名稱：「{}」）。\n{board_hint}{kb_block}\n\
請歸納這堂課的教學脈絡，供下一步逐句校正語音辨識錯字：\n\
1. subject：一句話說明這堂課的科目與單元主題（依實際內容判斷，不要硬套其他科目）。\n\
2. glossary：列出本堂課（含板書與逐字稿）出現或容易辨識錯的專有名詞、符號、化學式/公式、數字單位（如 nm、eV、kJ/mol）、英文代號、人名、題號慣例（最多 80 項）。\n\
3. mishears：從逐字稿中挑出明顯的語音同音/近音誤辨對照，格式如「誤辨 -> 正確」（最多 50 項）。\n\
最後只回覆符合 schema 的 JSON。", self.id);
        let body1 = self.run_codex_images(&p1, &boards, GLOSSARY_SCHEMA, "AI 校稿（看板書建詞庫）", 120.0)?;
        let _ = fs::remove_dir_all(self.dir.join(D_RAW).join("_boards"));
        let ctx_val = extract_json(&body1).unwrap_or_else(|_| serde_json::json!({ "subject": self.id, "glossary": [], "mishears": [] }));
        let subject = ctx_val["subject"].as_str().unwrap_or(&self.id);
        let glossary: Vec<String> = ctx_val["glossary"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let mishears: Vec<String> = ctx_val["mishears"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        // 自動將新學到的術語與常見誤辨持續合併進共用知識庫
        let _ = merge_kb(&self.work_dir, &[], &glossary, &mishears, Some(&format!("課堂：{}", self.id)));
        let ctx_block = format!(
            "{}【本堂課脈絡】\n主題：{subject}\n專有名詞與符號：{}\n已知常見誤辨：{}",
            kb_prompt_block(&self.work_dir),
            if glossary.is_empty() { "（依前後文判斷）".into() } else { glossary.join("、") },
            if mishears.is_empty() { "（依前後文判斷）".into() } else { mishears.join("；") }
        );

        // 階段 2：每 150 行一段，直接內嵌文字免去 Codex 開檔往返，並以最多 3 路並行加速細校
        const CHUNK: usize = 150;
        const CTX: usize = 5;
        const CONCURRENCY: usize = 3;
        let total_chunks = (lines.len() + CHUNK - 1) / CHUNK;
        let chunk_results: Mutex<Vec<Result<Vec<serde_json::Value>, String>>> = Mutex::new(Vec::with_capacity(total_chunks));
        let done_cnt = AtomicUsize::new(0);
        let next_idx = AtomicUsize::new(0);

        self.ev("AI 校稿", 0.0, &format!("AI 並行細校中（0/{total_chunks} 段）…"));
        std::thread::scope(|sc| {
            let workers = CONCURRENCY.min(total_chunks).max(1);
            for _ in 0..workers {
                sc.spawn(|| {
                    loop {
                        let ci = next_idx.fetch_add(1, Ordering::Relaxed);
                        if ci >= total_chunks { break; }
                        let start = ci * CHUNK;
                        let end = (start + CHUNK).min(lines.len());
                        let ctx_start = start.saturating_sub(CTX);
                        let ctx_end = (end + CTX).min(lines.len());

                        let mut ctxt = String::new();
                        if ctx_start < start {
                            ctxt += "# [前文參考，不要修改]\n";
                            for l in &lines[ctx_start..start] { ctxt += &format!("(參考) L{:04} {}\n", l.i, l.t); }
                        }
                        ctxt += "# [本段待校對，僅輸出有修改或需刪除的行]\n";
                        for l in &lines[start..end] { ctxt += &format!("L{:04} {}\n", l.i, l.t); }
                        if end < ctx_end {
                            ctxt += "# [後文參考，不要修改]\n";
                            for l in &lines[end..ctx_end] { ctxt += &format!("(參考) L{:04} {}\n", l.i, l.t); }
                        }

                        let stage = format!("AI 校稿（第 {}/{total_chunks} 段）", ci + 1);
                        let p2 = format!(
"你在 App 裡只負責「逐句校正語音辨識錯字」。不要執行任何命令或讀寫檔案，直接根據下方提供的分段逐字稿回覆 JSON。\n\
只校對 `[本段待校對]` 區間（行號 L{:04}–L{:04}），參考行僅供理解前後文。\n\n\
{ctx_block}\n\n\
【校稿原則】\n\
1. 只修復語音辨識錯誤：同音/近音錯字、專有名詞、符號與化學式/公式、數字與單位、英文字母/選項、題號。\n\
2. 保留老師原本的口語、語氣詞與說話節奏，不要潤飾文句、不要替老師改寫或補充解釋。\n\
3. 若一個專有名詞被 Whisper 跨行切錯，或明顯漏掉/多辨識出單字，可依前後文自然微調；聽不出來保持原樣。\n\
4. 若某行明顯是 Whisper 幻覺（例如純雜訊誤轉的亂碼、無意義外語片語、異常鬼打牆），將 delete 設為 true（text 留空）。\n\
5. 統一使用繁體中文（台灣用語）與全形中文標點；英文/符號/化學式/比例（如 1:2）用半形。\n\
6. fixes 只列有修改或要刪除的行；line 填行號數字（L0123 填 123），未刪除時 delete 設 false。\n\n\
【分段逐字稿】\n{ctxt}\n\
最後只回覆符合 schema 的 JSON。", lines[start].i, lines[end - 1].i);

                        let res = self.run_codex(&p2, FIXES_SCHEMA, &stage, 90.0)
                            .and_then(|body| extract_json(&body))
                            .map(|v| {
                                let mut out = vec![];
                                for f in v["fixes"].as_array().cloned().unwrap_or_default() {
                                    let Some(i) = f["line"].as_u64().map(|n| n as usize) else { continue };
                                    if i < start || i >= end { continue; }
                                    out.push(f);
                                }
                                out
                            });
                        let finished = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                        self.ev("AI 校稿", (finished as f64 / total_chunks as f64) * 100.0,
                            &format!("AI 並行細校中（{finished}/{total_chunks} 段完成）…"));
                        chunk_results.lock().unwrap().push(res);
                    }
                });
            }
        });

        let mut all_fixes: Vec<serde_json::Value> = vec![];
        let mut seen = std::collections::HashSet::new();
        for res in chunk_results.into_inner().unwrap() {
            for f in res? {
                let Some(i) = f["line"].as_u64().map(|n| n as usize) else { continue };
                if !seen.insert(i) { continue; }
                let Some(l) = lines.get(i) else { continue };
                let del = f["delete"].as_bool().unwrap_or(false);
                let t = f["text"].as_str().unwrap_or("").trim();
                if del || t.is_empty() {
                    all_fixes.push(serde_json::json!({ "line": i, "from": l.t, "text": "", "delete": true }));
                    continue;
                }
                if t == l.t { continue; }
                let (n0, n1) = (l.t.chars().count() as f64, t.chars().count() as f64);
                if n1 <= (n0 * 2.5).max(n0 + 16.0) {
                    all_fixes.push(serde_json::json!({ "line": i, "from": l.t, "text": t }));
                }
            }
        }
        all_fixes.sort_by_key(|f| f["line"].as_u64().unwrap_or(0));
        fs::write(
            self.dir.join(D_RAW).join(F_FIXES),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 2,
                "context": ctx_val,
                "fixes": all_fixes
            })).unwrap(),
        ).map_err(|e| e.to_string())
    }

    /// 消音審稿：獨立執行，使用已校稿逐字稿＋音量/對話/未辨識標記，分段掃描並內嵌完整消音規則（不依賴外部 AGENTS.md）。
    fn find_mutes(&self, p: &Probe) -> Result<(), String> {
        let lines = self.lines();
        if lines.is_empty() {
            return self.save_mutes(&[]);
        }
        let loud = self.loud();
        let kb_block = kb_prompt_block(&self.work_dir);

        // 計算老師基準音量（取所有句子 dB 的中位數），協助 AI 辨識明顯偏小聲的學生發言
        let mut dbs: Vec<f32> = lines.iter().map(|l| l.db).filter(|d| d.is_finite()).collect();
        dbs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_db = dbs.get(dbs.len() / 2).copied().unwrap_or(-20.0);

        let gap_db = (median_db - 18.0).clamp(-45.0, -28.0);
        const CHUNK: usize = 200;
        const CTX: usize = 10;
        const CONCURRENCY: usize = 3;
        let total_chunks = (lines.len() + CHUNK - 1) / CHUNK;
        let chunk_results: Mutex<Vec<Result<Vec<Mute>, String>>> = Mutex::new(Vec::with_capacity(total_chunks));
        let done_cnt = AtomicUsize::new(0);
        let next_idx = AtomicUsize::new(0);

        self.ev("AI 審稿", 0.0, &format!("AI 並行消音審稿中（0/{total_chunks} 段）…"));
        std::thread::scope(|sc| {
            let workers = CONCURRENCY.min(total_chunks).max(1);
            for _ in 0..workers {
                sc.spawn(|| {
                    loop {
                        let ci = next_idx.fetch_add(1, Ordering::Relaxed);
                        if ci >= total_chunks { break; }
                        let start = ci * CHUNK;
                        let end = (start + CHUNK).min(lines.len());
                        let ctx_start = start.saturating_sub(CTX);
                        let ctx_end = (end + CTX).min(lines.len());

                        let mut ctxt = format!(
                            "# 每行：編號 起秒-迄秒 平均音量 內容（老師基準音量約 {:.0}dB，低於 {:.0}dB 多半為學生或遠處人聲）。\n\
# 標【對話】＝多人輪流說話；標【未辨識】＝有聲音但沒轉出文字（常為學生小聲說話）。\n",
                            median_db, median_db - 8.0
                        );
                        if ctx_start < start {
                            ctxt += "# [前文參考，不要輸出這區的消音]\n";
                            for l in &lines[ctx_start..start] {
                                ctxt += &format!("(參考) L{:04} {:.1}-{:.1} {:.0}dB {}{}\n", l.i, l.s, l.e, l.db, if l.dlg { "【對話】" } else { "" }, l.t);
                            }
                        }
                        ctxt += "# [本段待審，請逐行檢查並找出所有應消音區段]\n";
                        let mut prev_e = if start > 0 { lines[start - 1].e } else { 0.0 };
                        for l in &lines[start..end] {
                            if let Some(g) = voiced_gap(&loud, prev_e, l.s, gap_db) { ctxt += &g; }
                            ctxt += &format!("L{:04} {:.1}-{:.1} {:.0}dB {}{}\n", l.i, l.s, l.e, l.db, if l.dlg { "【對話】" } else { "" }, l.t);
                            prev_e = l.e;
                        }
                        if end == lines.len() {
                            if let Some(g) = voiced_gap(&loud, prev_e, p.dur, gap_db) { ctxt += &g; }
                        }
                        if end < ctx_end {
                            ctxt += "# [後文參考，不要輸出這區的消音]\n";
                            for l in &lines[end..ctx_end] {
                                ctxt += &format!("(參考) L{:04} {:.1}-{:.1} {:.0}dB {}{}\n", l.i, l.s, l.e, l.db, if l.dlg { "【對話】" } else { "" }, l.t);
                            }
                        }

                        let win_s = if start == 0 { 0.0 } else { lines[start - 1].e };
                        let win_e = if end == lines.len() { p.dur } else { lines[end - 1].e };
                        let stage = format!("AI 審稿（消音 第 {}/{total_chunks} 段）", ci + 1);
                        let prompt = format!(
"你在 App 裡只負責「消音審稿」。不要執行任何命令或讀寫檔案，直接根據下方分段逐字稿回覆 JSON。\n\
請完整逐行檢查 `[本段待審]` 區間（約 {:.1}–{:.1} 秒，影片總長 {:.1} 秒），參考區間僅供理解前後文。\n\n\
{kb_block}\
【消音規則（務必嚴格遵守）】\n\
1. 必須消音：\n\
   - 一對一對話：老師點名後對特定學生說的話，以及該學生的回答／提問。\n\
   - 學生發言與背景人聲：音量明顯低於老師基準（約 {:.0}dB）、標【對話】或【未辨識】的學生說話段。\n\
   - 可辨識的學生姓名、綽號、座號、學號、電話等個人資料（含老師口誤唸出人名）。\n\
   - 與課程無關的內容：比較成績或與其他班級比較、講義版權／出版社／廠商相關言論、考試出題內幕或洩題玩笑、上課前後或中途閒聊（談錄影、剪輯、雜事、管秩序點名罵人等）。\n\
2. 保留：\n\
   - 老師面向全班的講解、向全班提問、作業與考試範圍交代、講義頁碼與使用說明。\n\
   - 同一段先問全班、接著轉為一對一時，按句子或字數比例精準切分，保留全班提問、只消一對一部分。\n\
3. 寧可多標、不可漏抓：\n\
   - 凡是不確定是否為一對一對話、人名或閒聊，一律先列入並設 `uncertain: true`，讓老師透過原聲對照片一鍵保留；絕不要因為不確定就略過。\n\n\
【輸出格式】\n\
- start / end 單位為秒（可到 0.1 秒）；同一行只需消一部分時按字數比例估算。\n\
- reasons 從以下詞彙挑選：一對一對話、學生發言、姓名、個資、無關課程、比較成績、比較班級、講義來源、考試內幕、閒聊、多人交談、背景人聲。\n\
- note 用一句話說明內容與判斷依據（禁止寫出學生真實姓名，改以「某生／剪輯者」等描述），並簡述前後保留了什麼。\n\n\
【分段逐字稿】\n{ctxt}\n\
最後只回覆符合 schema 的 JSON。",
                            win_s, win_e, p.dur, median_db - 8.0
                        );

                        let res = self.run_codex(&prompt, MUTES_SCHEMA, &stage, 90.0)
                            .and_then(|body| extract_json(&body))
                            .map(|v| {
                                let mut out = vec![];
                                for x in v["mutes"].as_array().cloned().unwrap_or_default() {
                                    let s = x["start"].as_f64().unwrap_or(0.0).clamp(0.0, p.dur);
                                    let e = x["end"].as_f64().unwrap_or(0.0).clamp(0.0, p.dur);
                                    if e - s < 0.2 { continue; }
                                    out.push(Mute {
                                        no: 0,
                                        start: s,
                                        end: e,
                                        reasons: x["reasons"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default(),
                                        note: x["note"].as_str().unwrap_or("").to_string(),
                                        uncertain: x["uncertain"].as_bool().unwrap_or(false),
                                        keep: false,
                                    });
                                }
                                out
                            });
                        let finished = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                        self.ev("AI 審稿", (finished as f64 / total_chunks as f64) * 100.0,
                            &format!("AI 並行消音審稿中（{finished}/{total_chunks} 段完成）…"));
                        chunk_results.lock().unwrap().push(res);
                    }
                });
            }
        });

        let mut collected: Vec<Mute> = vec![];
        for res in chunk_results.into_inner().unwrap() {
            collected.extend(res?);
        }

        // 依時間排序並合併重疊或極近（<=0.3 秒）的跨段重複區間
        collected.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
        let mut merged: Vec<Mute> = vec![];
        for m in collected {
            if let Some(last) = merged.last_mut() {
                if m.start <= last.end + 0.3 {
                    last.end = last.end.max(m.end);
                    for r in m.reasons {
                        if !last.reasons.contains(&r) { last.reasons.push(r); }
                    }
                    if !m.note.is_empty() && !last.note.contains(&m.note) {
                        if !last.note.is_empty() { last.note.push_str("；"); }
                        last.note.push_str(&m.note);
                    }
                    last.uncertain = last.uncertain && m.uncertain;
                    continue;
                }
            }
            merged.push(m);
        }
        for (i, x) in merged.iter_mut().enumerate() { x.no = i as u32 + 1; }
        self.save_mutes(&merged)
    }

    /// 用 Codex（唯讀）跑一次，回傳符合 schema 的 JSON 文字。
    fn run_codex(&self, prompt: &str, schema_json: &str, stage: &str, expect_secs: f64) -> Result<String, String> {
        self.run_codex_images(prompt, &[], schema_json, stage, expect_secs)
    }

    /// 用 Codex（唯讀）跑一次，支援附帶圖片（-i），回傳符合 schema 的 JSON 文字。
    fn run_codex_images(&self, prompt: &str, images: &[PathBuf], schema_json: &str, stage: &str, expect_secs: f64) -> Result<String, String> {
        let codex = self.tools.codex().ok_or("找不到 Codex")?;
        let tmp = self.dir.join(D_RAW);
        fs::create_dir_all(&tmp).ok();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let schema = tmp.join(format!("_schema_{seq}.json"));
        let out = tmp.join(format!("_codex_out_{seq}.json"));
        let _ = fs::remove_file(&out);
        fs::write(&schema, schema_json).map_err(|e| e.to_string())?;
        let mut c = cmd(&codex);
        c.args(["exec", "--skip-git-repo-check", "--ephemeral", "--json", "-s", "read-only",
                "-c", "approval_policy=\"never\"", "-c", "model_reasoning_effort=\"medium\""]);
        if !self.ai_model.is_empty() { c.args(["-m", &self.ai_model]); }
        for img in images { c.arg("-i").arg(img); }
        c.arg("--output-schema").arg(&schema).arg("-o").arg(&out).arg("-C").arg(&self.work_dir).arg(prompt);
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("無法啟動 Codex：{e}"))?;
        let stderr = child.stderr.take().unwrap();
        let et = Arc::new(Mutex::new(String::new()));
        let et2 = et.clone();
        let h = std::thread::spawn(move || {
            for l in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut t = et2.lock().unwrap(); t.push_str(&l); t.push('\n');
            }
        });
        let start = Instant::now();
        let mut last_msg = String::new();
        for l in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) {
                if let Some(rl) = find_rate_limits_in_val(&v) {
                    if let Some(q) = parse_rate_limits(rl, now_unix()) {
                        save_codex_quota(&self.tools.base, &q);
                        let _ = self.app.emit("quota", q);
                    }
                }
                if v["item"]["type"] == "reasoning" || v["item"]["type"] == "agent_message" {
                    if let Some(t) = v["item"]["text"].as_str() {
                        last_msg = t.trim().trim_start_matches('*').lines().next().unwrap_or("").chars().take(30).collect();
                    }
                }
                if v["type"] == "error" || v["type"] == "turn.failed" {
                    let m = v["message"].as_str().or(v["error"]["message"].as_str()).unwrap_or("");
                    et.lock().unwrap().push_str(m);
                }
            }
            let secs = start.elapsed().as_secs();
            let pct = (secs as f64 / expect_secs * 100.0).min(95.0);
            self.ev(stage, pct, &format!("{stage}中（{} 分 {} 秒）{}", secs / 60, secs % 60,
                if last_msg.is_empty() { String::new() } else { format!("：{last_msg}") }));
        }
        let st = child.wait().map_err(|e| e.to_string())?;
        let _ = h.join();
        let body = fs::read_to_string(&out).unwrap_or_default();
        let _ = fs::remove_file(&schema);
        let _ = fs::remove_file(&out);
        if !st.success() || body.trim().is_empty() {
            let e = et.lock().unwrap().clone();
            let hint = if e.contains("login") || e.contains("401") || e.contains("auth") { "Codex 尚未登入，請到設定按「登入 Codex」。\n" } else { "" };
            return Err(format!("{stage}失敗。{hint}{}", tail(&e, 5)));
        }
        Ok(body)
    }

    /// 依消音清單輸出字幕、逐字稿、兩支完整版與原聲對照片，最後驗證。
    pub fn render(&self, orig: &Path, p: &Probe) -> Result<String, String> {
        let lines = self.lines();
        let mutes = self.mutes();
        let ranges = subs::merge(&mutes.iter().filter(|m| !m.keep).map(|m| (m.start, m.end)).collect::<Vec<_>>());
        let full = self.dir.join(D_FULL);
        let mdir = self.dir.join(D_MUTE);
        self.ev("輸出", 0.0, "產生消音清單與字幕…");
        fs::write(mdir.join("消音清單.txt"), list_txt(&mutes)).map_err(|e| e.to_string())?;
        let ev = subs::events(&lines, &ranges);
        fs::write(full.join(format!("{}－消音.srt", self.id)), subs::srt(&ev)).map_err(|e| e.to_string())?;
        fs::write(full.join(format!("{}－消音逐字稿.txt", self.id)), transcript_txt(&lines, &ranges)).map_err(|e| e.to_string())?;
        fs::write(full.join("_sub.ass"), subs::ass_preview(&ev)).map_err(|e| e.to_string())?;

        // 兩支完整版：短濾鏡直接傳 -filter_complex；長濾鏡寫檔並優先使用 FFmpeg 7/8/9 的 -/filter_complex（舊版自動退回 -filter_complex_script）
        let expr = if ranges.is_empty() { "0".to_string() } else {
            ranges.iter().map(|(s, e)| format!("between(t,{s:.3},{e:.3})")).collect::<Vec<_>>().join("+") };
        let v_filter = video_layout_filter(p.w, p.h, p.r_fps);
        let fc = format!("[0:v]{v_filter},split=2[va][vb];[vb]subtitles=_sub.ass[vs];[0:a]volume=volume=0:enable='{expr}',asplit=2[aa][ab]");
        let fc_path = full.join("_fc.txt");
        let use_file = fc.len() > 4000;
        if use_file {
            fs::write(&fc_path, &fc).map_err(|e| e.to_string())?;
        }

        let sw_enc: &[&str] = &["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart"];
        let hw_enc: Option<&[&str]> = if cfg!(target_os = "macos") {
            Some(&["-c:v", "h264_videotoolbox", "-b:v", "4500k", "-allow_sw", "1", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart"])
        } else {
            None
        };

        let run_enc = |flag: &str, val: &str, enc: &[&str]| -> Result<(), String> {
            let mut c = cmd(self.ffmpeg()?);
            c.current_dir(&full).args(["-y", "-v", "error", "-nostats", "-progress", "pipe:1", "-i"]).arg(orig)
                .args([flag, val, "-map", "[va]", "-map", "[aa]"]).args(enc).arg("_tmp1.mp4")
                .args(["-map", "[vs]", "-map", "[ab]"]).args(enc).arg("_tmp2.mp4");
            self.ffmpeg_progress(c, p.dur, "輸出", "輸出完整版影片", 0.0, 80.0)
        };
        let run_with_enc = |enc: &[&str]| -> Result<(), String> {
            if !use_file {
                run_enc("-filter_complex", &fc, enc)
            } else {
                match run_enc("-/filter_complex", "_fc.txt", enc) {
                    Ok(()) => Ok(()),
                    Err(e) if e.contains("Unrecognized option") || e.contains("Option not found") => {
                        run_enc("-filter_complex_script", "_fc.txt", enc)
                    }
                    Err(e) => Err(e),
                }
            }
        };
        if let Some(hw) = hw_enc {
            if run_with_enc(hw).is_err() {
                run_with_enc(sw_enc)?;
            }
        } else {
            run_with_enc(sw_enc)?;
        }
        if use_file {
            let _ = fs::remove_file(&fc_path);
        }
        replace(&full.join("_tmp1.mp4"), &full.join(F_MUTED))?;
        replace(&full.join("_tmp2.mp4"), &full.join(F_PREVIEW))?;
        let _ = fs::remove_file(full.join("_sub.ass"));

        // 原聲對照片
        self.compare(orig, p, &lines, &mutes)?;

        self.ev("驗證", 99.0, "檢查成品…");
        let msg = self.verify(p, &ranges)?;
        self.ev("驗證", 99.5, "放到上傳資料夾…");
        let dst = self.deliver()?;
        let av_warn = if (p.v_dur - p.a_dur).abs() > 3.0 {
            format!("\n⚠ 注意：原片畫面與聲音長度相差 {:.1} 秒，建議確認影音是否同步。", (p.v_dur - p.a_dur).abs())
        } else {
            String::new()
        };
        Ok(format!("{msg}\n要上傳的影片與字幕：{}{av_warn}", dst.display()))
    }

    /// 上傳資料夾/〈檔名〉/〈檔名〉.mp4 與 .srt。先寫暫存檔再改名，避免雲端同步到一半的檔案。
    pub fn deliver(&self) -> Result<PathBuf, String> {
        let dst = self.out_dir.join(&self.id);
        fs::create_dir_all(&dst).map_err(|e| format!("無法建立上傳資料夾：{e}"))?;
        let full = self.dir.join(D_FULL);
        for (from, to) in [(full.join(F_MUTED), format!("{}.mp4", self.id)),
                           (full.join(format!("{}－消音.srt", self.id)), format!("{}.srt", self.id))] {
            let tmp = dst.join(format!(".{to}.part"));
            fs::copy(&from, &tmp).map_err(|e| format!("複製到上傳資料夾失敗：{e}"))?;
            replace(&tmp, &dst.join(&to))?;
        }
        Ok(dst)
    }

    fn ffmpeg_progress(&self, mut c: std::process::Command, dur: f64, stage: &str, label: &str, from: f64, to: f64) -> Result<(), String> {
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("無法啟動 FFmpeg：{e}"))?;
        let stderr = child.stderr.take().unwrap();
        let h = std::thread::spawn(move || {
            let mut s = String::new();
            for l in BufReader::new(stderr).lines().map_while(Result::ok) { s.push_str(&l); s.push('\n'); }
            s
        });
        let start = Instant::now();
        for l in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            if let Some(v) = l.strip_prefix("out_time_us=") {
                let t = v.trim().parse::<f64>().unwrap_or(0.0) / 1e6;
                let f = if dur > 0.0 { (t / dur).clamp(0.0, 1.0) } else { 0.0 };
                let el = start.elapsed().as_secs_f64();
                let eta = if f > 0.03 { format!("，約剩 {} 分鐘", ((el / f) * (1.0 - f) / 60.0).ceil()) } else { String::new() };
                self.ev(stage, from + (to - from) * f, &format!("{label} {:.0}%{eta}", f * 100.0));
            }
        }
        let st = child.wait().map_err(|e| e.to_string())?;
        let err = h.join().unwrap_or_default();
        if !st.success() { return Err(format!("{label}失敗：\n{}", tail(&err, 6))); }
        Ok(())
    }

    fn compare(&self, orig: &Path, p: &Probe, lines: &[Line], mutes: &[Mute]) -> Result<(), String> {
        let mdir = self.dir.join(D_MUTE);
        let active: Vec<&Mute> = mutes.iter().filter(|m| !m.keep).collect();
        let out = mdir.join(F_COMPARE);
        if active.is_empty() { let _ = fs::remove_file(&out); return Ok(()); }
        let segs = subs::merge(&active.iter().map(|m| ((m.start - 5.0).max(0.0), (m.end + 5.0).min(p.dur))).collect::<Vec<_>>());
        let tmp = mdir.join("_tmp");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let (w, h) = (p.w / 2 * 2, p.h / 2 * 2);
        let fs_ = (h as f64 / 32.0).round() as u32;
        let st = format!(
            "Style: Label,{f},{fs_},&H0000E5FF,&H0000E5FF,&HA0000000,&HA0000000,1,0,0,0,100,100,0,0,3,6,0,2,20,20,{m1},1\n\
Style: Sub,{f},{fs_},&H00FFFFFF,&H00FFFFFF,&HA0000000,&HA0000000,0,0,0,0,100,100,0,0,3,6,0,2,20,20,{m2},1\n\
Style: Muted,{f},{fs_},&H006060FF,&H006060FF,&HA0000000,&HA0000000,1,0,0,0,100,100,0,0,3,6,0,2,20,20,{m2},1\n",
            f = subs::font(), m1 = h / 80, m2 = h / 80 + fs_ * 2);
        let mut list = String::new();
        let n = segs.len();
        for (i, &(s, e)) in segs.iter().enumerate() {
            let inside: Vec<&&Mute> = active.iter().filter(|m| m.start < e && m.end > s).collect();
            let mut a = subs::ass_header(w, h, &st);
            // 標籤依時間切段：平常只顯示片段資訊，播到消音處再加上該處編號與範圍
            let head = format!("對照 {}/{}｜原片 {}–{}", i + 1, n, hms_short(s), hms_short(e));
            let mut cuts: Vec<f64> = vec![s, e];
            for m in &inside { cuts.push(m.start.max(s)); cuts.push(m.end.min(e)); }
            cuts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            cuts.dedup_by(|b, a| (*b - *a).abs() < 0.01);
            for w in cuts.windows(2) {
                let mid = (w[0] + w[1]) / 2.0;
                let now: Vec<String> = inside.iter().filter(|m| m.start <= mid && m.end >= mid)
                    .map(|m| format!("#{:02} {}–{}", m.no, hms_short(m.start), hms_short(m.end))).collect();
                let label = if now.is_empty() { head.clone() } else { format!("{head}｜▶ 消音 {}", now.join("、")) };
                a += &format!("Dialogue: 0,{},{},Label,,0,0,0,,{}\n", ass_time(w[0] - s), ass_time(w[1] - s), subs::esc(&label));
            }
            for l in lines.iter().filter(|l| l.s < e && l.e > s) {
                let muted = inside.iter().any(|m| l.s < m.end && l.e > m.start);
                let (ls, le) = ((l.s.max(s) - s), (l.e.min(e) - s));
                let parts_vec = subs::split18(&l.t);
                if parts_vec.is_empty() { continue; }
                let d = (le - ls) / parts_vec.len() as f64;
                for (k, part) in parts_vec.iter().enumerate() {
                    let t0 = ls + d * k as f64;
                    let txt = if muted { format!("【原本消音】{part}") } else { part.clone() };
                    a += &format!("Dialogue: 0,{},{},{},,0,0,0,,{}\n", ass_time(t0), ass_time(t0 + d),
                        if muted { "Muted" } else { "Sub" }, subs::esc(&txt));
                }
            }
            fs::write(tmp.join("_c.ass"), a).map_err(|e| e.to_string())?;
            let name = format!("seg_{i:03}.mp4");
            let cmp_fps = fps_normalize_prefix(p.r_fps);
            run_out(cmd(self.ffmpeg()?).current_dir(&tmp)
                .args(["-y", "-v", "error", "-ss", &format!("{s:.3}"), "-to", &format!("{e:.3}"), "-i"]).arg(orig)
                .args(["-vf", &format!("{cmp_fps}scale={w}:{h},setsar=1,subtitles=_c.ass"),
                       "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p",
                       "-c:a", "aac", "-b:a", "128k", "-ar", "44100", "-ac", "2", &name]))
                .map_err(|e| format!("輸出原聲對照片失敗：{e}"))?;
            list += &format!("file '{name}'\n");
            self.ev("輸出", 80.0 + 18.0 * (i + 1) as f64 / n as f64, &format!("輸出原聲對照片 {}/{}", i + 1, n));
        }
        fs::write(tmp.join("list.txt"), list).map_err(|e| e.to_string())?;
        run_out(cmd(self.ffmpeg()?).current_dir(&tmp)
            .args(["-y", "-v", "error", "-f", "concat", "-safe", "0", "-i", "list.txt", "-c", "copy", "-movflags", "+faststart", "out.mp4"]))?;
        replace(&tmp.join("out.mp4"), &out)?;
        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }

    fn verify(&self, p: &Probe, ranges: &[(f64, f64)]) -> Result<String, String> {
        let full = self.dir.join(D_FULL);
        let mut problems = vec![];
        for f in [F_MUTED, F_PREVIEW] {
            match self.probe(&full.join(f)) {
                Ok(q) => {
                    let min_dur = p.v_dur.min(p.a_dur);
                    if (q.dur - p.dur).abs() > 1.5 && (q.dur - min_dur).abs() > 1.5 { problems.push(format!("{f} 片長不符")); }
                    if (q.w, q.h) != (1920, 1080) { problems.push(format!("{f} 解析度不是 1920×1080")); }
                }
                Err(e) => problems.push(format!("{f} 無法讀取：{e}")),
            }
        }
        let mut longest: Vec<&(f64, f64)> = ranges.iter().filter(|r| r.1 - r.0 >= 0.4).collect();
        longest.sort_by(|a, b| (b.1 - b.0).partial_cmp(&(a.1 - a.0)).unwrap_or(std::cmp::Ordering::Equal));
        for r in longest.iter().take(3) {
            let mv = self.max_volume(&full.join(F_MUTED), r.0 + 0.05, r.1 - r.0 - 0.1);
            if mv > -50.0 { problems.push(format!("{} 附近沒有完全靜音", hms_short(r.0))); }
        }
        if !ranges.is_empty() {
            let c = self.dir.join(D_MUTE).join(F_COMPARE);
            let r = ranges[0];
            if self.max_volume(&c, 0.0, (r.1 - r.0 + 10.0).min(20.0)) < -60.0 {
                problems.push("原聲對照片聽不到聲音".into());
            }
        }
        let srt = fs::read_to_string(full.join(format!("{}－消音.srt", self.id))).unwrap_or_default();
        if srt.lines().any(|l| !l.contains("-->") && l.chars().count() > 18) { problems.push("字幕有超過 18 字的行".into()); }
        if problems.is_empty() {
            Ok(format!("完成並已檢查：片長、1920×1080、消音處靜音、對照片有原聲、字幕單行 ≤18 字。共 {} 處消音。", self.mutes().iter().filter(|m| !m.keep).count()))
        } else {
            Err(format!("輸出完成，但檢查發現問題：{}", problems.join("；")))
        }
    }

    fn max_volume(&self, f: &Path, ss: f64, t: f64) -> f64 {
        let Ok(ff) = self.ffmpeg() else { return 0.0 };
        let o = cmd(ff).args(["-hide_banner", "-nostats", "-ss", &format!("{ss:.3}"), "-t", &format!("{:.3}", t.max(0.2)), "-i"]).arg(f)
            .args(["-vn", "-af", "volumedetect", "-f", "null", "-"]).stdin(Stdio::null()).output();
        let s = o.map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
        s.lines().find_map(|l| l.find("max_volume:").map(|i| l[i + 11..].trim().trim_end_matches("dB").trim().parse::<f64>().unwrap_or(-91.0)))
            .unwrap_or(-91.0)
    }

    /// 老師直接用自然語言跟 Codex 說話：改指定時間／關鍵字的逐字稿、增刪消音、或記住新專有名詞。
    pub fn chat_codex(&self, message: &str) -> Result<String, String> {
        let lines = self.lines();
        let raw_lines = self.raw_lines();
        if raw_lines.is_empty() { return Err("這部影片還沒有逐字稿，請先完成轉錄".into()); }
        let mutes = self.mutes();
        let rel = format!("{}/{}/_chat_ctx.txt", self.id, D_RAW);
        let ctx_path = self.work_dir.join(&rel);
        let mut ctx = String::from("# 目前逐字稿（格式：行號 時間 起秒-迄秒 文字）\n");
        for l in &lines {
            ctx += &format!("L{:04} {} {:.1}-{:.1} {}\n", l.i, hms_short(l.s), l.s, l.e, l.t);
        }
        ctx += "\n# 目前消音清單\n";
        for m in &mutes {
            ctx += &format!("#{:02} {:.1}-{:.1} [{}] {}\n", m.no, m.start, m.end, if m.keep { "已保留" } else { "消音中" }, m.note);
        }
        fs::write(&ctx_path, ctx).map_err(|e| e.to_string())?;

        let kb_block = kb_prompt_block(&self.work_dir);
        let prompt = format!(
"你是老師的剪輯助手 Codex。請讀 `{rel}` 的逐字稿與消音清單，依老師的指示執行修改，不要直接改檔案。\n\
{kb_block}\n\
【老師的指示】\n{message}\n\n\
請回傳符合 schema 的 JSON：\n\
- reply：用簡短白話繁體中文告訴老師你改了哪些地方（1–2 句）。\n\
- fixes：要修改或刪除的逐字稿行（line 填行號數字如 L0123 填 123；要刪除該行則 delete=true 且 text=\"\"；否則 delete=false）。\n\
- add_mutes：老師要求新增的消音區段（start/end 單位為秒）。\n\
- keep_mutes：老師要求取消消音／保留的既有消音編號陣列（例如 [3, 5]）。\n\
- kb_terms：如果老師提到某個以後都要記住的專有名詞／公式／正確寫法，列在這裡自動加入知識庫；沒有就回傳空陣列。",
        );
        self.ev("Codex 對話", 0.0, "Codex 正在依你的指示處理中…");
        let res = self.run_codex(&prompt, CHAT_SCHEMA, "Codex 對話", 90.0);
        let _ = fs::remove_file(&ctx_path);
        let body = res?;
        let v = extract_json(&body)?;

        // 1. 套用逐字稿修改
        let mut doc = self.load_fixes_doc();
        let mut arr = doc["fixes"].as_array().cloned().unwrap_or_default();
        let mut fix_cnt = 0usize;
        for f in v["fixes"].as_array().cloned().unwrap_or_default() {
            let Some(i) = f["line"].as_u64().map(|n| n as usize) else { continue };
            let Some(orig) = raw_lines.get(i) else { continue };
            let del = f["delete"].as_bool().unwrap_or(false);
            let t = if del { String::new() } else { subs::to_tw(f["text"].as_str().unwrap_or("").trim()) };
            arr.retain(|x| x["line"].as_u64() != Some(i as u64));
            if t != orig.t {
                arr.push(serde_json::json!({ "line": i, "from": orig.t, "text": t, "delete": t.is_empty(), "manual": true }));
                fix_cnt += 1;
            }
        }
        if fix_cnt > 0 {
            arr.sort_by_key(|f| f["line"].as_u64().unwrap_or(0));
            doc["version"] = serde_json::json!(2);
            doc["fixes"] = serde_json::Value::Array(arr);
            fs::write(self.dir.join(D_RAW).join(F_FIXES), serde_json::to_string_pretty(&doc).unwrap())
                .map_err(|e| e.to_string())?;
        }

        // 2. 套用消音增減
        let mut cur_mutes = mutes;
        let mut m_changed = false;
        for no in v["keep_mutes"].as_array().cloned().unwrap_or_default() {
            if let Some(n) = no.as_u64() {
                for m in cur_mutes.iter_mut() {
                    if m.no == n as u32 && !m.keep { m.keep = true; m_changed = true; }
                }
            }
        }
        for am in v["add_mutes"].as_array().cloned().unwrap_or_default() {
            let s = am["start"].as_f64().unwrap_or(0.0).max(0.0);
            let e = am["end"].as_f64().unwrap_or(0.0).max(0.0);
            if e - s < 0.1 { continue; }
            let reason = am["reason"].as_str().unwrap_or("老師指示").to_string();
            let note = am["note"].as_str().unwrap_or("依老師對話指示消音").to_string();
            cur_mutes.push(Mute { no: 0, start: s, end: e, reasons: vec![reason], note, uncertain: false, keep: false });
            m_changed = true;
        }
        if m_changed {
            cur_mutes.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
            for (i, x) in cur_mutes.iter_mut().enumerate() { x.no = i as u32 + 1; }
            self.save_mutes(&cur_mutes)?;
        }

        // 3. 順便更新知識庫
        let kb_terms: Vec<String> = v["kb_terms"].as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        if !kb_terms.is_empty() {
            let _ = merge_kb(&self.work_dir, &[], &kb_terms, &[], None);
        }

        let reply = v["reply"].as_str().unwrap_or("已依指示更新完成。").trim().to_string();
        let _ = self.app.emit("quota", fetch_codex_quota_live(&self.tools.base));
        Ok(reply)
    }

    /// 匯入講義 PDF → 跨平台（Windows/macOS）純 Rust 抽文字（macOS 遇掃描檔自動補轉前 8 頁圖片）→ Codex 整理名詞／公式寫入共用知識庫。
    pub fn import_pdf_kb(tools: &Tools, work_dir: &Path, ai_model: &str, pdf_path: &Path) -> Result<String, String> {
        let codex = tools.codex().ok_or("找不到 Codex，請先確認已安裝")?;
        let fname = pdf_path.file_name().and_then(|s| s.to_str()).unwrap_or("講義.pdf").to_string();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_dir = work_dir.join(format!("_kb_import_tmp_{seq}"));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
        let txt_path = tmp_dir.join("pdf_text.txt");

        let mut extracted = pdf_extract::extract_text(pdf_path).unwrap_or_default();
        if extracted.chars().count() > 45000 {
            extracted = extracted.chars().take(45000).collect();
        }
        let non_ws_len = extracted.chars().filter(|c| !c.is_whitespace()).count();
        if non_ws_len >= 20 {
            let _ = fs::write(&txt_path, &extracted);
        }

        // 若文字極少（掃描版 PDF），macOS 用內建 PDFKit 渲染前 8 頁 JPG 給 Codex 看
        #[cfg(target_os = "macos")]
        if non_ws_len < 200 {
            let swift_code = r#"
import Foundation
import PDFKit
import AppKit

let args = CommandLine.arguments
guard args.count >= 3, let doc = PDFDocument(url: URL(fileURLWithPath: args[1])) else { exit(1) }
let outDir = URL(fileURLWithPath: args[2])
var all = ""
for i in 0..<doc.pageCount {
    if let s = doc.page(at: i)?.string { all += "\n--- P\(i+1) ---\n" + s }
    if all.count > 45000 { break }
}
if all.replacingOccurrences(of: "\\s+", with: "", options: .regularExpression).count >= 200 {
    try? all.write(to: outDir.appendingPathComponent("pdf_text.txt"), atomically: true, encoding: .utf8)
} else {
    let limit = min(doc.pageCount, 8)
    for i in 0..<limit {
        guard let page = doc.page(at: i) else { continue }
        let img = page.thumbnail(of: NSSize(width: 1200, height: 1600), for: .mediaBox)
        if let tiff = img.tiffRepresentation, let rep = NSBitmapImageRep(data: tiff),
           let jpg = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.78]) {
            try? jpg.write(to: outDir.appendingPathComponent(String(format: "page_%02d.jpg", i+1)))
        }
    }
}
"#;
            let _ = cmd("swift").args(["-e", swift_code]).arg(pdf_path).arg(&tmp_dir)
                .stdin(Stdio::null()).output();
        }

        let mut imgs: Vec<PathBuf> = fs::read_dir(&tmp_dir).ok().into_iter().flatten().flatten()
            .map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jpg")).collect();
        imgs.sort();
        let has_txt = fs::read_to_string(&txt_path).map(|s| s.trim().len() >= 20).unwrap_or(false);
        if !has_txt && imgs.is_empty() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err("此 PDF 無法抽出文字（可能是純掃描圖片檔），建議直接用麥克風口述匯入重點名詞。".into());
        }

        let schema = tmp_dir.join("_schema.json");
        let out = tmp_dir.join("_out.json");
        fs::write(&schema, GLOSSARY_SCHEMA).map_err(|e| e.to_string())?;
        let prompt = format!(
"你負責把老師的講義「{fname}」整理成語音辨識校正用的名詞與公式知識庫。不要修改任何檔案。\n\
{}{}\n\
請整理出：\n\
1. subject：這份講義的科目與單元名稱。\n\
2. glossary：這份講義中所有重要的專有名詞、化學式／數學式／物理公式、英文符號、單位、人名、題號慣例（最多 120 項）。\n\
3. mishears：預測語音轉文字時最容易同音誤辨的詞對照，格式如「誤辨 -> 正確」（最多 40 項）。\n\
最後只回覆符合 schema 的 JSON。",
            if has_txt { format!("請讀取 `_kb_import_tmp_{seq}/pdf_text.txt` 的講義文字內容。") } else { String::new() },
            if !imgs.is_empty() { "請一併閱讀附上的講義頁面截圖。" } else { "" }
        );
        let mut c = cmd(&codex);
        c.args(["exec", "--skip-git-repo-check", "--ephemeral", "-s", "read-only",
                "-c", "approval_policy=\"never\"", "-c", "model_reasoning_effort=\"medium\""]);
        if !ai_model.is_empty() { c.args(["-m", ai_model]); }
        for img in &imgs { c.arg("-i").arg(img); }
        c.arg("--output-schema").arg(&schema).arg("-o").arg(&out).arg("-C").arg(work_dir).arg(&prompt);
        let o = c.stdin(Stdio::null()).output().map_err(|e| format!("啟動 Codex 失敗：{e}"))?;
        let body = fs::read_to_string(&out).unwrap_or_default();
        let _ = fs::remove_dir_all(&tmp_dir);
        if !o.status.success() || body.trim().is_empty() {
            return Err(format!("Codex 讀取講義失敗：{}", tail(&String::from_utf8_lossy(&o.stderr), 4)));
        }
        let v = extract_json(&body)?;
        let terms: Vec<String> = v["glossary"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let mishears: Vec<String> = v["mishears"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let (_, nt, nm) = merge_kb(work_dir, &[], &terms, &mishears, Some(&fname))?;
        Ok(format!("已匯入「{fname}」：新增 {nt} 個名詞／公式、{nm} 條誤辨對照。"))
    }

    /// 語音轉文字（老師點麥克風說的指令或知識庫口述）：
    /// 優先使用 Codex 同款語音轉錄（讀 ~/.codex/auth.json 呼叫 chatgpt.com/backend-api/transcribe，不扣 Codex 額度）；
    /// 若離線或尚未登入 Codex，則自動退回本地 Whisper 保底。
    pub fn transcribe_voice(tools: &Tools, whisper_model: &str, wav_bytes: &[u8]) -> Result<String, String> {
        if wav_bytes.len() <= 44 + 8000 {
            return Err("錄音太短，請說完再結束錄音。".into());
        }
        if wav_bytes.len() > 25 * 1024 * 1024 {
            return Err("錄音超過 25 MB，請分成較短的段落。".into());
        }
        // 1. 優先走 Codex 語音轉錄（與 Agent Dock / codex-rs voice.rs 相同，不扣 Codex 額度）
        match Self::transcribe_voice_codex(wav_bytes) {
            Ok(txt) if !txt.is_empty() => return Ok(txt),
            Ok(_) => {}
            Err(_) => {} // 離線或未登入時自動退回本地 Whisper
        }
        // 2. 保底：本地 Whisper
        let wm = tools.model_path(whisper_model).ok_or("找不到轉錄模型，且無法連線 Codex 語音服務")?;
        let whisper = tools.whisper().ok_or("找不到 whisper-cli")?;
        let tmp = tools.base.join("_voice_tmp.wav");
        fs::write(&tmp, wav_bytes).map_err(|e| e.to_string())?;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 6);
        let out = cmd(&whisper)
            .args(["-l", "zh", "-nt", "-np", "-mc", "0", "-sns", "-t", &threads.to_string(), "-m"]).arg(&wm)
            .arg("-f").arg(&tmp)
            .stdin(Stdio::null()).output().map_err(|e| format!("語音辨識失敗：{e}"))?;
        let _ = fs::remove_file(&tmp);
        if !out.status.success() {
            return Err(format!("語音辨識失敗：{}", tail(&String::from_utf8_lossy(&out.stderr), 3)));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let cleaned: String = raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        Ok(subs::to_tw(&cleaned))
    }

    fn transcribe_voice_codex(wav_bytes: &[u8]) -> Result<String, String> {
        let auth_path = crate::util::home().join(".codex").join("auth.json");
        let auth_raw = fs::read(&auth_path).map_err(|_| "尚未登入 Codex".to_string())?;
        let auth: serde_json::Value = serde_json::from_slice(&auth_raw).map_err(|_| "無法讀取 Codex 登入資訊".to_string())?;
        let token = auth["tokens"]["access_token"].as_str().filter(|s| !s.is_empty()).ok_or("尚未登入 Codex")?;
        let account_id = auth["tokens"]["account_id"].as_str().filter(|s| !s.is_empty());

        let boundary = format!("----ClassroomEditor{}", now_unix());
        let mut body = Vec::with_capacity(wav_bytes.len() + 256);
        body.extend_from_slice(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        ).as_bytes());
        body.extend_from_slice(wav_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(std::time::Duration::from_secs(60))
            .build();
        let mut req = agent
            .post("https://chatgpt.com/backend-api/transcribe")
            .set("Authorization", &format!("Bearer {token}"))
            .set("User-Agent", "codex-cli")
            .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"));
        if let Some(acc) = account_id {
            req = req.set("ChatGPT-Account-Id", acc);
        }
        let resp = req.send_bytes(&body).map_err(|e| format!("Codex 語音服務失敗：{e}"))?;
        let v: serde_json::Value = resp.into_json().map_err(|e| format!("Codex 語音回傳格式錯誤：{e}"))?;
        let txt = v["text"].as_str().unwrap_or("").trim();
        if txt.is_empty() { return Err("沒有辨識到文字".into()); }
        Ok(subs::to_tw(txt))
    }

    /// 老師用語音或文字口述要加入知識庫的內容 → Codex 理解意思後自動分類寫入「校稿規則」「專有名詞／公式」「常見誤辨對照」。
    pub fn import_text_kb(tools: &Tools, work_dir: &Path, ai_model: &str, text: &str) -> Result<String, String> {
        let codex = tools.codex().ok_or("找不到 Codex，請先確認已安裝")?;
        let tmp_dir = work_dir.join("_kb_voice_tmp");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
        let schema = tmp_dir.join("_schema.json");
        let out = tmp_dir.join("_out.json");
        fs::write(&schema, KB_VOICE_SCHEMA).map_err(|e| e.to_string())?;
        let kb_block = kb_prompt_block(work_dir);
        let prompt = format!(
"老師口述了一段要加入課程知識庫的內容（可能帶有語音辨識錯字或口語如「幫我匯入…」）。不要修改任何檔案。\n\
{kb_block}\n\
【老師說的話】\n{text}\n\n\
請仔細理解老師說的話，分類整理成要寫入知識庫的三類項目：\n\
1. rules：長期校稿規則與習慣說明（例如「老師有時會講台語，要分辨台語口語並正確保留或轉寫，不要亂改成奇怪國字」、「老師念『巴爾麥系』其實是在說『巴耳末系』」等完整清楚的一句話規則）。\n\
2. terms：正確的專有名詞、化學式／數學式／物理公式、符號、單位或題號慣例（若老師口述本身有同音錯字請還原成正確寫法）。\n\
3. mishears：常見語音辨識誤辨對照，格式統一為「誤辨 -> 正確」（例如「巴爾麥系 -> 巴耳末系」、「內題 -> 類題」）。\n\
4. summary：一句話告訴老師你整理並加入了什麼。\n\
最後只回覆符合 schema 的 JSON。"
        );
        let mut c = cmd(&codex);
        c.args(["exec", "--skip-git-repo-check", "--ephemeral", "-s", "read-only",
                "-c", "approval_policy=\"never\"", "-c", "model_reasoning_effort=\"medium\""]);
        if !ai_model.is_empty() { c.args(["-m", ai_model]); }
        c.arg("--output-schema").arg(&schema).arg("-o").arg(&out).arg("-C").arg(work_dir).arg(&prompt);
        let o = c.stdin(Stdio::null()).output().map_err(|e| format!("啟動 Codex 失敗：{e}"))?;
        let body = fs::read_to_string(&out).unwrap_or_default();
        let _ = fs::remove_dir_all(&tmp_dir);
        if !o.status.success() || body.trim().is_empty() {
            return Err(format!("Codex 整理失敗：{}", tail(&String::from_utf8_lossy(&o.stderr), 4)));
        }
        let v = extract_json(&body)?;
        let arr = |k: &str| -> Vec<String> {
            v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
        };
        let (nr, nt, nm) = merge_kb(work_dir, &arr("rules"), &arr("terms"), &arr("mishears"), Some("老師語音／口述匯入"))?;
        let sum = v["summary"].as_str().unwrap_or("").trim();
        let detail = format!("新增 {nr} 條規則、{nt} 個名詞／公式、{nm} 條誤辨對照");
        Ok(if sum.is_empty() { format!("已整理匯入知識庫（{detail}）。") } else { format!("{sum}（{detail}）") })
    }
}

/// 兩行之間若有 1.5 秒以上「有聲音但沒轉出文字」，回傳一行【未辨識】提示給 AI。
fn voiced_gap(loud: &[f32], s: f64, e: f64, threshold_db: f32) -> Option<String> {
    if e - s < 1.5 || loud.is_empty() { return None; }
    let (a, b) = ((s / 0.5).ceil() as usize, ((e / 0.5) as usize).min(loud.len()));
    if a >= b { return None; }
    let voiced = loud[a..b].iter().filter(|&&d| d > threshold_db).count();
    if (voiced as f64) * 0.5 < 1.0 { return None; }
    let avg = loud[a..b].iter().sum::<f32>() / (b - a) as f32;
    Some(format!("---- {s:.1}-{e:.1} {avg:.0}dB 【未辨識】有聲音約 {:.0} 秒\n", voiced as f64 * 0.5))
}

fn replace(from: &Path, to: &Path) -> Result<(), String> {
    let _ = fs::remove_file(to);
    fs::rename(from, to).map_err(|e| e.to_string())
}

pub fn is_video(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).map(|e| ["mp4", "mov", "m4v"].contains(&e.to_lowercase().as_str())).unwrap_or(false)
}

fn parse_ts(s: &str) -> f64 {
    let p: Vec<f64> = s.split(':').map(|x| x.trim().parse::<f64>().unwrap_or(0.0)).collect();
    p.iter().fold(0.0, |a, x| a * 60.0 + x)
}

fn list_txt(m: &[Mute]) -> String {
    let mut s = String::from("課堂錄影消音清單\n時間以原影片為基準，時:分:秒,毫秒。全部區段均為靜音。\n\
內容依語音轉錄、音量與前後文判斷，姓名以描述代替。\n\
老師面向全班的提問保留；個別對話、學生發言、姓名與個資，以及與課程無關的內容（成績或班級比較、講義來源或廠商、考試出題內幕、閒聊）消音。\n\
標「疑似」者請用原聲對照片複核；要保留的句子請回覆原片時間或消音編號。\n\n");
    for x in m {
        let r = x.reasons.iter().map(|r| if x.uncertain { format!("疑似{r}") } else { r.clone() }).collect::<Vec<_>>().join("、");
        s += &format!("{:02}. {} – {}｜{}\n{}{}\n\n", x.no, hms(x.start), hms(x.end), r, x.note,
            if x.keep { "\n（老師決定保留，這段沒有消音）" } else { "" });
    }
    s
}

fn transcript_txt(lines: &[Line], ranges: &[(f64, f64)]) -> String {
    let mut s = String::new();
    let mut prev_muted = false;
    let mut prev_e = 0.0;
    for l in lines {
        let muted = ranges.iter().any(|&(a, b)| (l.e.min(b) - l.s.max(a)) > 0.15);
        if muted {
            if !prev_muted { s += "［消音］"; }
        } else {
            if l.s - prev_e > 2.0 && !s.is_empty() && !s.ends_with('\n') { s.push('\n'); }
            s += &l.t;
            if l.t.ends_with(['。', '？', '！', '?', '!']) { s.push('\n'); }
        }
        prev_muted = muted;
        prev_e = l.e;
    }
    s.push('\n');
    s
}

fn shift_offsets(seg: &mut serde_json::Value, shift_ms: i64) {
    if let Some(o) = seg.get_mut("offsets") {
        if let Some(a) = o["from"].as_i64() { o["from"] = serde_json::json!(a + shift_ms); }
        if let Some(b) = o["to"].as_i64() { o["to"] = serde_json::json!(b + shift_ms); }
    }
    if let Some(arr) = seg.get_mut("tokens").and_then(|t| t.as_array_mut()) {
        for tok in arr {
            if let Some(o) = tok.get_mut("offsets") {
                if let Some(a) = o["from"].as_i64() { o["from"] = serde_json::json!(a + shift_ms); }
                if let Some(b) = o["to"].as_i64() { o["to"] = serde_json::json!(b + shift_ms); }
            }
        }
    }
}

fn extract_json(body: &str) -> Result<serde_json::Value, String> {
    let a = body.find('{').ok_or("AI 回覆格式不對")?;
    let b = body.rfind('}').ok_or("AI 回覆格式不對")?;
    serde_json::from_str(&body[a..=b]).map_err(|e| format!("AI 回覆格式不對：{e}"))
}

const GLOSSARY_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["subject","glossary","mishears"],"properties":{"subject":{"type":"string"},"glossary":{"type":"array","items":{"type":"string"}},"mishears":{"type":"array","items":{"type":"string"}}}}"#;
const FIXES_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["fixes"],"properties":{"fixes":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["line","text","delete"],"properties":{"line":{"type":"integer"},"text":{"type":"string"},"delete":{"type":"boolean"}}}}}}"#;
const MUTES_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["mutes"],"properties":{"mutes":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["start","end","reasons","note","uncertain"],"properties":{"start":{"type":"number"},"end":{"type":"number"},"reasons":{"type":"array","items":{"type":"string"}},"note":{"type":"string"},"uncertain":{"type":"boolean"}}}}}}"#;
const CHAT_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["reply","fixes","add_mutes","keep_mutes","kb_terms"],"properties":{"reply":{"type":"string"},"fixes":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["line","text","delete"],"properties":{"line":{"type":"integer"},"text":{"type":"string"},"delete":{"type":"boolean"}}}},"add_mutes":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["start","end","reason","note"],"properties":{"start":{"type":"number"},"end":{"type":"number"},"reason":{"type":"string"},"note":{"type":"string"}}}},"keep_mutes":{"type":"array","items":{"type":"integer"}},"kb_terms":{"type":"array","items":{"type":"string"}}}}"#;
const KB_VOICE_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["summary","rules","terms","mishears"],"properties":{"summary":{"type":"string"},"rules":{"type":"array","items":{"type":"string"}},"terms":{"type":"array","items":{"type":"string"}},"mishears":{"type":"array","items":{"type":"string"}}}}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_video_layout_filter_cases() {
        let f_43 = video_layout_filter(1280, 960, 30.0);
        assert_eq!(f_43, "crop=iw:trunc(ih*3/8)*2:0:trunc(ih/8),scale=1920:1080,setsar=1");
        assert!(!f_43.contains("force_original_aspect_ratio=increase"));

        let f_vfr = video_layout_filter(1920, 1224, 600.0);
        assert!(f_vfr.starts_with("fps=30,"));
        assert!(f_vfr.contains("force_original_aspect_ratio=increase"));

        let f_169 = video_layout_filter(1920, 1080, 30.0);
        assert_eq!(f_169, "scale=1920:1080,setsar=1");

        let f_portrait = video_layout_filter(1080, 1920, 30.0);
        assert!(f_portrait.contains("force_original_aspect_ratio=decrease"));
        assert!(f_portrait.contains("pad=1920:1080"));
    }

    #[test]
    fn test_parse_fps_values() {
        assert_eq!(parse_fps(Some("600/1")), 600.0);
        assert_eq!(parse_fps(Some("30/1")), 30.0);
        assert_eq!(parse_fps(Some("0/0")), 30.0);
        assert_eq!(parse_fps(None), 30.0);
    }
}

