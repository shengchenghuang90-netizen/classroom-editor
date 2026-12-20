#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod pipeline;
mod subs;
mod sys;
mod tools;
mod util;

use pipeline::{Job, D_FULL, D_MUTE, D_ORIG, D_RAW, F_COMPARE, F_FIXES, F_LIST_JSON, F_MUTED, F_PREVIEW, F_RAW_JSON};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tools::Tools;
use util::cmd;

const AGENTS_MD: &str = include_str!("../../AGENTS.md");
const DEFAULT_UPDATE_REPO: &str = "shengchenghuang90-netizen/classroom-editor";

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
    has_update: bool,
    notes: String,
    download_url: Option<String>,
    page_url: String,
}

fn parse_ver(s: &str) -> (u32, u32, u32) {
    let mut it = s.trim().trim_start_matches('v').split('.').map(|x| x.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

#[tauri::command]
async fn check_all_updates(app: AppHandle) -> Result<Vec<tools::UpdateItem>, String> {
    let st = app.state::<AppState>();
    let tools = st.tools.clone();
    let wm = st.cfg.lock().unwrap().whisper_model.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<tools::UpdateItem>, String> {
        let mut items = vec![];
        let cur = env!("CARGO_PKG_VERSION").to_string();
        let url = format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/latest");
        let app_item = match ureq::get(&url)
            .set("User-Agent", "classroom-editor")
            .set("Accept", "application/vnd.github+json")
            .call()
        {
            Ok(resp) => {
                let v: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
                let latest = v["tag_name"].as_str().unwrap_or("").trim().trim_start_matches('v').to_string();
                let has_update = !latest.is_empty() && parse_ver(&latest) > parse_ver(&cur);
                let notes = v["body"].as_str().unwrap_or("").trim().to_string();
                let assets = v["assets"].as_array().cloned().unwrap_or_default();
                let dl = assets.iter().find_map(|a| {
                    let name = a["name"].as_str()?.to_lowercase();
                    let u = a["browser_download_url"].as_str()?.to_string();
                    if cfg!(target_os = "macos") && name.ends_with(".zip") { return Some(u); }
                    if cfg!(windows) && (name.ends_with(".exe") || name.ends_with(".msi")) { return Some(u); }
                    None
                });
                tools::UpdateItem {
                    id: "app".into(),
                    name: "課堂剪輯 App 本體".into(),
                    current: format!("v{cur}"),
                    latest: if latest.is_empty() { format!("v{cur}") } else { format!("v{latest}") },
                    has_update,
                    can_update: has_update && dl.is_some(),
                    notes: if notes.is_empty() { "主程式介面與校稿／剪輯流程更新。".into() } else { notes },
                    download_url: dl,
                }
            }
            Err(e) => tools::UpdateItem {
                id: "app".into(),
                name: "課堂剪輯 App 本體".into(),
                current: format!("v{cur}"),
                latest: "無法查詢".into(),
                has_update: false,
                can_update: false,
                notes: format!("連線 GitHub 失敗：{e}"),
                download_url: None,
            },
        };
        items.push(app_item);
        items.extend(tools.check_tool_updates(&wm));
        Ok(items)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn update_tool(app: AppHandle, what: String, latest: Option<String>) -> Result<String, String> {
    let st = app.state::<AppState>();
    {
        let mut u = st.updating.lock().unwrap();
        if !u.insert(what.clone()) {
            return Err("此項目正在下載更新中，請稍候完成。".into());
        }
    }
    let model = st.cfg.lock().unwrap().whisper_model.clone();
    let tools = st.tools.clone();
    let w = what.clone();
    let a = app.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let r = tools.install(&w, &model, &|pct, msg| {
            let _ = a.emit("tool_update", SetupEvent { what: w.clone(), pct, msg: msg.into() });
        });
        if r.is_ok() {
            if let Some(ver) = latest { tools.save_tool_ver(&w, &ver); }
        }
        r.map(|_| "更新完成".to_string())
    }).await.map_err(|e| e.to_string()).and_then(|r| r);
    app.state::<AppState>().updating.lock().unwrap().remove(&what);
    res
}

#[tauri::command]
async fn check_update() -> Result<UpdateInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let cur = env!("CARGO_PKG_VERSION").to_string();
        let url = format!("https://api.github.com/repos/{DEFAULT_UPDATE_REPO}/releases/latest");
        let resp = match ureq::get(&url)
            .set("User-Agent", "classroom-editor")
            .set("Accept", "application/vnd.github+json")
            .call()
        {
            Ok(r) => r,
            Err(ureq::Error::Status(404, _)) => {
                return Ok(UpdateInfo {
                    current: cur.clone(), latest: cur, has_update: false,
                    notes: "目前尚未發布任何 GitHub 版本。".into(), download_url: None,
                    page_url: format!("https://github.com/{DEFAULT_UPDATE_REPO}/releases"),
                });
            }
            Err(e) => return Err(format!("無法連線 GitHub 檢查更新：{e}")),
        };
        let v: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
        let tag = v["tag_name"].as_str().unwrap_or("").trim().to_string();
        let latest = tag.trim_start_matches('v').to_string();
        let has_update = !latest.is_empty() && parse_ver(&latest) > parse_ver(&cur);
        let notes = v["body"].as_str().unwrap_or("").trim().to_string();
        let page_url = v["html_url"].as_str().unwrap_or("").to_string();
        let assets = v["assets"].as_array().cloned().unwrap_or_default();
        let download_url = assets.iter().find_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            let dl = a["browser_download_url"].as_str()?.to_string();
            if cfg!(target_os = "macos") {
                if name.ends_with(".zip") && (name.contains("mac") || name.contains("darwin") || name.contains("app")) { return Some(dl); }
            } else if cfg!(windows) {
                if name.ends_with(".exe") || name.ends_with(".msi") { return Some(dl); }
            }
            None
        }).or_else(|| assets.iter().find_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            if cfg!(target_os = "macos") && name.ends_with(".zip") { a["browser_download_url"].as_str().map(String::from) } else { None }
        }));
        Ok(UpdateInfo { current: cur, latest, has_update, notes, download_url, page_url })
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn install_update(app: AppHandle, download_url: String) -> Result<String, String> {
    {
        let st = app.state::<AppState>();
        let mut u = st.updating.lock().unwrap();
        if !u.insert("app".into()) {
            return Err("App 正在下載更新中，請稍候完成。".into());
        }
    }
    let base = app.state::<AppState>().tools.base.clone();
    let app_handle = app.clone();
    let res = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let emit_p = |pct: f64, msg: &str| {
            let _ = app_handle.emit("tool_update", SetupEvent { what: "app".into(), pct, msg: msg.into() });
        };
        let tmp = base.join("_update_tmp");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let zip_path = tmp.join(if cfg!(windows) { "update_installer.exe" } else { "update.zip" });
        emit_p(0.0, "連線下載新版中…");
        let resp = ureq::get(&download_url)
            .set("User-Agent", "classroom-editor")
            .call().map_err(|e| format!("下載更新檔失敗：{e}"))?;
        let total: f64 = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let mut rd = resp.into_reader();
        let mut f = fs::File::create(&zip_path).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1 << 16];
        let mut got = 0f64;
        let mut last = std::time::Instant::now();
        loop {
            let n = rd.read(&mut buf).map_err(|e| format!("下載中斷：{e}"))?;
            if n == 0 { break; }
            f.write_all(&buf[..n]).map_err(|e| format!("寫入更新檔失敗：{e}"))?;
            got += n as f64;
            if last.elapsed().as_millis() > 200 {
                last = std::time::Instant::now();
                let pct = if total > 0.0 { (got / total * 95.0).min(95.0) } else { 50.0 };
                emit_p(pct, &format!("已下載 {:.1} / {:.1} MB", got / 1048576.0, total / 1048576.0));
            }
        }
        drop(f);
        emit_p(98.0, "正在安裝新版並重新啟動…");

        #[cfg(target_os = "macos")]
        {
            let ext_dir = tmp.join("ext");
            fs::create_dir_all(&ext_dir).map_err(|e| e.to_string())?;
            util::run_out(cmd("ditto").args(["-x", "-k"]).arg(&zip_path).arg(&ext_dir))
                .map_err(|e| format!("解壓縮更新失敗：{e}"))?;
            let new_app = fs::read_dir(&ext_dir).ok().into_iter().flatten().flatten()
                .map(|e| e.path()).find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
                .ok_or("更新檔內找不到 .app 應用程式")?;
            let _ = cmd("xattr").args(["-dr", "com.apple.quarantine"]).arg(&new_app).output();
            let target = PathBuf::from("/Applications/課堂剪輯.app");
            let _ = fs::remove_dir_all(&target);
            util::run_out(cmd("ditto").arg(&new_app).arg(&target))
                .map_err(|e| format!("覆蓋 /Applications/課堂剪輯.app 失敗：{e}"))?;
            let _ = fs::remove_dir_all(&tmp);
            emit_p(100.0, "更新完成，正在重新啟動…");
            let _ = cmd("sh").args(["-c", "sleep 0.6 && open -n \"/Applications/課堂剪輯.app\""]).spawn();
            app_handle.exit(0);
            return Ok("已更新完成，正在重新啟動…".into());
        }
        #[cfg(windows)]
        {
            emit_p(100.0, "正在啟動新版安裝程式…");
            let _ = cmd("cmd").args(["/C", "start", ""]).arg(&zip_path).spawn();
            app_handle.exit(0);
            return Ok("已啟動新版安裝程式…".into());
        }
        #[allow(unreachable_code)]
        Ok("更新完成".into())
    }).await.map_err(|e| e.to_string()).and_then(|r| r);
    app.state::<AppState>().updating.lock().unwrap().remove("app");
    res
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Config {
    setup_done: bool,
    whisper_model: String,
    ai_model: String,
    work_dir: String,
    #[serde(default)]
    out_dir: String,
}

enum TaskKind {
    Process(Option<PathBuf>),
    Render,
    Remute,
    Reproofread(usize, usize),
    Retranscribe(f64, f64),
}

struct AppState {
    tools: Tools,
    cfg: Mutex<Config>,
    queue: Mutex<VecDeque<(String, TaskKind)>>,
    running: Mutex<bool>,
    updating: Mutex<HashSet<String>>,
}

impl AppState {
    fn cfg_path(&self) -> PathBuf { self.tools.base.join("設定.json") }
    fn save(&self) -> Result<(), String> {
        let c = self.cfg.lock().unwrap().clone();
        fs::write(self.cfg_path(), serde_json::to_string_pretty(&c).unwrap()).map_err(|e| e.to_string())
    }
    fn work_dir(&self) -> PathBuf { PathBuf::from(&self.cfg.lock().unwrap().work_dir) }
    fn job(&self, app: &AppHandle, id: &str) -> Job {
        let c = self.cfg.lock().unwrap().clone();
        Job { app: app.clone(), tools: self.tools.clone(), id: id.to_string(),
              dir: PathBuf::from(&c.work_dir).join(id), whisper_model: c.whisper_model,
              ai_model: c.ai_model, work_dir: PathBuf::from(&c.work_dir), out_dir: PathBuf::from(&c.out_dir) }
    }
}

#[derive(Serialize)]
struct Info {
    cfg: Config,
    tools: tools::ToolStatus,
    models: Vec<serde_json::Value>,
    running: bool,
}

#[tauri::command]
fn get_info(st: State<AppState>) -> Info {
    let cfg = st.cfg.lock().unwrap().clone();
    Info {
        tools: st.tools.status(&cfg.whisper_model),
        models: tools::MODELS.iter().map(|m| serde_json::json!({"id": m.id, "label": m.label, "mb": m.mb, "note": m.note})).collect(),
        running: *st.running.lock().unwrap(),
        cfg,
    }
}

#[tauri::command]
async fn system_check() -> sys::SysInfo { sys::check() }

#[tauri::command]
fn set_config(st: State<AppState>, whisper_model: Option<String>, ai_model: Option<String>) -> Result<(), String> {
    {
        let mut c = st.cfg.lock().unwrap();
        if let Some(w) = whisper_model { c.whisper_model = w; }
        if let Some(a) = ai_model { c.ai_model = a; }
    }
    st.save()
}

#[derive(Serialize, Clone)]
struct SetupEvent { what: String, pct: f64, msg: String }

#[tauri::command]
async fn install(app: AppHandle, what: String) -> Result<(), String> {
    let st = app.state::<AppState>();
    let model = st.cfg.lock().unwrap().whisper_model.clone();
    let tools = st.tools.clone();
    let w = what.clone();
    let a = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        tools.install(&w, &model, &|pct, msg| {
            let _ = a.emit("setup", SetupEvent { what: w.clone(), pct, msg: msg.into() });
        })
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn codex_status(app: AppHandle) -> bool {
    let Some(c) = app.state::<AppState>().tools.codex() else { return false };
    tauri::async_runtime::spawn_blocking(move || {
        cmd(c).args(["login", "status"]).stdin(std::process::Stdio::null()).output()
            .map(|o| o.status.success()).unwrap_or(false)
    }).await.unwrap_or(false)
}

#[tauri::command]
fn codex_login(st: State<AppState>) -> Result<(), String> {
    let c = st.tools.codex().ok_or("找不到 Codex")?;
    cmd(c).arg("login").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn codex_models(app: AppHandle) -> Vec<serde_json::Value> {
    let Some(c) = app.state::<AppState>().tools.codex() else { return vec![] };
    tauri::async_runtime::spawn_blocking(move || {
        let out = util::run_out(cmd(c).args(["debug", "models"])).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        v["models"].as_array().cloned().unwrap_or_default().into_iter()
            .filter(|m| m["visibility"] == "list")
            .map(|m| serde_json::json!({"slug": m["slug"], "name": m["display_name"], "desc": m["description"]}))
            .collect()
    }).await.unwrap_or_default()
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog().file().blocking_pick_folder()
        .and_then(|p| p.into_path().ok()).map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
async fn pick_videos(app: AppHandle) -> Vec<String> {
    app.dialog().file().add_filter("上課影片", &["mp4", "MP4", "mov", "MOV", "m4v"]).blocking_pick_files()
        .unwrap_or_default().into_iter().filter_map(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().into_owned()).collect()
}

#[tauri::command]
async fn pick_pdf(app: AppHandle) -> Option<String> {
    app.dialog().file().add_filter("講義 PDF", &["pdf", "PDF"]).blocking_pick_file()
        .and_then(|p| p.into_path().ok()).map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
fn get_kb(st: State<AppState>) -> pipeline::KnowledgeBase {
    pipeline::load_kb(&st.work_dir())
}

#[tauri::command]
fn save_kb(st: State<AppState>, kb: pipeline::KnowledgeBase) -> Result<(), String> {
    pipeline::save_kb(&st.work_dir(), &kb)
}

#[tauri::command]
async fn import_pdf_kb(app: AppHandle, path: String) -> Result<String, String> {
    let st = app.state::<AppState>();
    let tools = st.tools.clone();
    let work_dir = st.work_dir();
    let ai_model = st.cfg.lock().unwrap().ai_model.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Job::import_pdf_kb(&tools, &work_dir, &ai_model, std::path::Path::new(&path))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_codex_quota(app: AppHandle) -> pipeline::CodexQuota {
    let base = app.state::<AppState>().tools.base.clone();
    tauri::async_runtime::spawn_blocking(move || pipeline::fetch_codex_quota_live(&base))
        .await.unwrap_or_default()
}

#[tauri::command]
fn open_url(url: String) {
    if !url.starts_with("https://") { return; }
    #[cfg(windows)]
    let _ = cmd("cmd").args(["/C", "start", "", &url]).spawn();
    #[cfg(not(windows))]
    let _ = cmd("open").arg(&url).spawn();
}

#[tauri::command]
async fn transcribe_voice(app: AppHandle, wav: Vec<u8>) -> Result<String, String> {
    let st = app.state::<AppState>();
    let tools = st.tools.clone();
    let wm = st.cfg.lock().unwrap().whisper_model.clone();
    tauri::async_runtime::spawn_blocking(move || Job::transcribe_voice(&tools, &wm, &wav))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn import_text_kb(app: AppHandle, text: String) -> Result<String, String> {
    let st = app.state::<AppState>();
    let tools = st.tools.clone();
    let work_dir = st.work_dir();
    let ai_model = st.cfg.lock().unwrap().ai_model.clone();
    tauri::async_runtime::spawn_blocking(move || Job::import_text_kb(&tools, &work_dir, &ai_model, &text))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn chat_codex(app: AppHandle, id: String, message: String) -> Result<String, String> {
    let j = app.state::<AppState>().job(&app, &id);
    tauri::async_runtime::spawn_blocking(move || j.chat_codex(&message))
        .await.map_err(|e| e.to_string())?
}

/// 第一次設定完成：記錄設定，並在工作資料夾放入（已移除第一次段落的）AGENTS.md 與設定紀錄。
#[tauri::command]
fn finish_setup(st: State<AppState>, work_dir: String, out_dir: String, sysinfo: serde_json::Value) -> Result<(), String> {
    let wd = PathBuf::from(&work_dir);
    fs::create_dir_all(&wd).map_err(|e| e.to_string())?;
    {
        let mut c = st.cfg.lock().unwrap();
        c.work_dir = work_dir;
        if !out_dir.is_empty() { let _ = fs::create_dir_all(&out_dir); c.out_dir = out_dir; }
        c.setup_done = true;
    }
    st.save()?;
    let c = st.cfg.lock().unwrap().clone();
    fs::write(wd.join("AGENTS.md"), strip_first_run(AGENTS_MD)).map_err(|e| e.to_string())?;
    let rec = serde_json::json!({
        "第一次設定完成": true,
        "由": "課堂剪輯 App",
        "電腦": sysinfo,
        "轉錄引擎": "whisper.cpp",
        "轉錄模型": tools::model(&c.whisper_model).file,
        "AI 模型": c.ai_model,
    });
    fs::write(wd.join("設定紀錄.json"), serde_json::to_string_pretty(&rec).unwrap()).map_err(|e| e.to_string())
}

fn ensure_agents_md(wd: &std::path::Path) {
    if wd.is_dir() && !wd.join("AGENTS.md").exists() {
        let _ = fs::write(wd.join("AGENTS.md"), strip_first_run(AGENTS_MD));
    }
}

fn strip_first_run(s: &str) -> String {
    match (s.find("<!-- 第一次使用：開始 -->"), s.find("<!-- 第一次使用：結束 -->")) {
        (Some(a), Some(b)) if b > a => {
            let end = b + "<!-- 第一次使用：結束 -->".len();
            format!("{}{}", &s[..a], s[end..].trim_start_matches('\n'))
        }
        _ => s.to_string(),
    }
}

#[tauri::command]
fn reset_setup(st: State<AppState>) -> Result<(), String> {
    st.cfg.lock().unwrap().setup_done = false;
    st.save()
}

#[derive(Serialize)]
struct JobSummary { id: String, done: bool, ready: bool, has_list: bool }

#[tauri::command]
fn list_jobs(st: State<AppState>) -> Vec<JobSummary> {
    let wd = st.work_dir();
    let mut v: Vec<JobSummary> = fs::read_dir(&wd).map(|rd| rd.flatten().filter_map(|e| {
        let p = e.path();
        if !p.join(D_ORIG).is_dir() { return None; }
        let id = p.file_name()?.to_string_lossy().into_owned();
        if id.starts_with('.') || id.starts_with('_') { return None; }
        let has_list = p.join(D_MUTE).join(F_LIST_JSON).exists();
        let ready = has_list && p.join(D_RAW).join(F_RAW_JSON).exists() && p.join(D_RAW).join(F_FIXES).exists();
        let done = p.join(D_FULL).join(F_PREVIEW).exists() && has_list;
        Some(JobSummary { done, ready, has_list, id })
    }).collect()).unwrap_or_default();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v
}

#[derive(Serialize)]
struct JobDetail {
    id: String,
    original: Option<String>,
    muted: Option<String>,
    preview: Option<String>,
    compare: Option<String>,
    lines: Vec<subs::Line>,
    mutes: Vec<subs::Mute>,
}

#[tauri::command]
fn get_job(app: AppHandle, st: State<AppState>, id: String) -> JobDetail {
    let j = st.job(&app, &id);
    let ex = |p: PathBuf| if p.exists() { Some(p.to_string_lossy().into_owned()) } else { None };
    JobDetail {
        original: j.orig().map(|p| p.to_string_lossy().into_owned()),
        muted: ex(j.dir.join(D_FULL).join(F_MUTED)),
        preview: ex(j.dir.join(D_FULL).join(F_PREVIEW)),
        compare: ex(j.dir.join(D_MUTE).join(F_COMPARE)),
        lines: j.lines(),
        mutes: j.mutes(),
        id,
    }
}

#[tauri::command]
fn start_jobs(app: AppHandle, st: State<AppState>, paths: Vec<String>) -> Vec<String> {
    let mut ids = vec![];
    {
        let mut q = st.queue.lock().unwrap();
        for p in paths {
            let pb = PathBuf::from(&p);
            if !pipeline::is_video(&pb) { continue; }
            let id = pb.file_stem().unwrap().to_string_lossy().into_owned();
            if q.iter().any(|x| x.0 == id) { continue; }
            q.push_back((id.clone(), TaskKind::Process(Some(pb))));
            ids.push(id);
        }
    }
    kick(app);
    ids
}

/// 老師勾選「保留」後，更新清單並重新輸出。
#[tauri::command]
fn apply_keeps(app: AppHandle, st: State<AppState>, id: String, keep: Vec<u32>) -> Result<(), String> {
    let j = st.job(&app, &id);
    let mut m = j.mutes();
    for x in m.iter_mut() { x.keep = keep.contains(&x.no); }
    j.save_mutes(&m)?;
    st.queue.lock().unwrap().push_back((id, TaskKind::Render));
    kick(app);
    Ok(())
}

/// 老師在逐字稿或消音清單增刪／切換消音後，儲存整份清單並輸出影片。
#[tauri::command]
fn update_mutes(app: AppHandle, st: State<AppState>, id: String, mut mutes: Vec<subs::Mute>) -> Result<(), String> {
    let j = st.job(&app, &id);
    mutes.retain(|x| x.end - x.start >= 0.1);
    mutes.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    for (i, x) in mutes.iter_mut().enumerate() { x.no = i as u32 + 1; }
    j.save_mutes(&mutes)?;
    st.queue.lock().unwrap().push_back((id, TaskKind::Render));
    kick(app);
    Ok(())
}

/// 只儲存消音清單（不立即輸出影片）。
#[tauri::command]
fn save_mutes(app: AppHandle, st: State<AppState>, id: String, mut mutes: Vec<subs::Mute>) -> Result<(), String> {
    let j = st.job(&app, &id);
    mutes.retain(|x| x.end - x.start >= 0.1);
    mutes.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    for (i, x) in mutes.iter_mut().enumerate() { x.no = i as u32 + 1; }
    j.save_mutes(&mutes)
}

/// 老師確認無誤後，手動觸發輸出影片、字幕與上傳檔。
#[tauri::command]
fn render_job(app: AppHandle, st: State<AppState>, id: String) {
    let mut q = st.queue.lock().unwrap();
    if !q.iter().any(|(x, k)| x == &id && matches!(k, TaskKind::Render)) {
        q.push_back((id, TaskKind::Render));
    }
    drop(q);
    kick(app);
}

/// 老師手動觸發重跑新版 AI 消音審稿（保留既有逐字稿校對）。
#[tauri::command]
fn remute_job(app: AppHandle, st: State<AppState>, id: String) {
    let mut q = st.queue.lock().unwrap();
    if !q.iter().any(|(x, k)| x == &id && matches!(k, TaskKind::Remute)) {
        q.push_back((id, TaskKind::Remute));
    }
    drop(q);
    kick(app);
}

/// 老師手動編輯單句逐字稿。
#[tauri::command]
fn edit_line(app: AppHandle, st: State<AppState>, id: String, line_i: usize, text: String) -> Result<(), String> {
    st.job(&app, &id).edit_line(line_i, &text)
}

/// 老師滑選範圍後，讓 AI 重新校正該區間。
#[tauri::command]
fn reproofread_range(app: AppHandle, st: State<AppState>, id: String, start_i: usize, end_i: usize) {
    st.queue.lock().unwrap().push_back((id, TaskKind::Reproofread(start_i, end_i)));
    kick(app);
}

/// 老師滑選範圍後，重新轉錄該時段並自動重校。
#[tauri::command]
fn retranscribe_range(app: AppHandle, st: State<AppState>, id: String, start_s: f64, end_s: f64) {
    st.queue.lock().unwrap().push_back((id, TaskKind::Retranscribe(start_s, end_s)));
    kick(app);
}

#[tauri::command]
fn retry_job(app: AppHandle, st: State<AppState>, id: String) {
    st.queue.lock().unwrap().push_back((id, TaskKind::Process(None)));
    kick(app);
}

fn kick(app: AppHandle) {
    let st = app.state::<AppState>();
    {
        let mut r = st.running.lock().unwrap();
        if *r { return; }
        *r = true;
    }
    std::thread::spawn(move || loop {
        let st = app.state::<AppState>();
        let next = st.queue.lock().unwrap().pop_front();
        let Some((id, kind)) = next else {
            *st.running.lock().unwrap() = false;
            let _ = app.emit("idle", ());
            break;
        };
        let j = st.job(&app, &id);
        let r = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match kind {
            TaskKind::Process(src) => j.run(src),
            TaskKind::Render => j.orig().ok_or("找不到原始影片".to_string())
                .and_then(|o| j.probe(&o).and_then(|p| j.render(&o, &p))),
            TaskKind::Remute => j.remute(),
            TaskKind::Reproofread(s, e) => j.reproofread_range(s, e),
            TaskKind::Retranscribe(s, e) => j.retranscribe_range(s, e),
        })) {
            Ok(res) => res,
            Err(_) => Err("背景處理發生未預期錯誤，已安全攔截（不會閃退），請重試。".into()),
        };
        j.finish(&r);
    });
}

#[tauri::command]
fn set_out_dir(st: State<AppState>, dir: String) -> Result<(), String> {
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    st.cfg.lock().unwrap().out_dir = dir;
    st.save()
}

#[tauri::command]
fn open_out(st: State<AppState>, id: Option<String>) {
    let mut p = PathBuf::from(&st.cfg.lock().unwrap().out_dir);
    if let Some(id) = id { if p.join(&id).is_dir() { p = p.join(id); } }
    let _ = fs::create_dir_all(&p);
    let prog = if cfg!(windows) { "explorer" } else { "open" };
    let _ = cmd(prog).arg(p).spawn();
}

#[tauri::command]
fn open_folder(st: State<AppState>, id: String) {
    let p = st.work_dir().join(id);
    let prog = if cfg!(windows) { "explorer" } else { "open" };
    let _ = cmd(prog).arg(p).spawn();
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let base = app.path().app_data_dir()?;
            fs::create_dir_all(&base)?;
            let tools = Tools { base: base.clone() };
            let mut cfg: Config = fs::read(base.join("設定.json")).ok()
                .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if cfg.whisper_model.is_empty() { cfg.whisper_model = "turbo".into(); }
            if cfg.work_dir.is_empty() {
                cfg.work_dir = util::home().join("Documents").join("課堂影片").to_string_lossy().into_owned();
            }
            if cfg.out_dir.is_empty() {
                cfg.out_dir = util::home().join("Documents").join("課堂影片－上傳").to_string_lossy().into_owned();
            }
            if cfg.setup_done {
                ensure_agents_md(std::path::Path::new(&cfg.work_dir));
            }
            app.manage(AppState { tools, cfg: Mutex::new(cfg), queue: Mutex::new(VecDeque::new()), running: Mutex::new(false), updating: Mutex::new(HashSet::new()) });
            #[cfg(debug_assertions)]
            if let Ok(p) = std::env::var("CE_AUTORUN") {
                let h = app.handle().clone();
                let pb = PathBuf::from(&p);
                let id = pb.file_stem().unwrap().to_string_lossy().into_owned();
                h.state::<AppState>().queue.lock().unwrap().push_back((id, TaskKind::Process(Some(pb))));
                kick(h);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_info, system_check, set_config, install, codex_status, codex_login, codex_models,
            pick_folder, pick_videos, pick_pdf, get_kb, save_kb, import_pdf_kb, import_text_kb, get_codex_quota, open_url, transcribe_voice, chat_codex, check_update, check_all_updates, update_tool, install_update, finish_setup, reset_setup, list_jobs, get_job, start_jobs,
            apply_keeps, update_mutes, save_mutes, render_job, remute_job, edit_line, reproofread_range, retranscribe_range, retry_job, open_folder, set_out_dir, open_out
        ])
        .run(tauri::generate_context!())
        .expect("無法啟動課堂剪輯");
}
