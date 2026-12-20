use crate::util::{ass_time, hms};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Line {
    pub i: usize,
    pub s: f64,
    pub e: f64,
    pub t: String,
    pub db: f32,
    /// Whisper 以「- 」標出的對話（多人輪流說話）
    #[serde(default)]
    pub dlg: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Mute {
    pub no: u32,
    pub start: f64,
    pub end: f64,
    pub reasons: Vec<String>,
    pub note: String,
    pub uncertain: bool,
    #[serde(default)]
    pub keep: bool,
}

pub fn to_tw(s: &str) -> String {
    let chars: Vec<char> = zhconv::zhconv(s, zhconv::Variant::ZhTW).chars().collect();
    let mut out = String::with_capacity(s.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let next = chars.get(i + 1).copied();
        let between_ascii_digits = prev.map(|x| x.is_ascii_digit()).unwrap_or(false)
            && next.map(|x| x.is_ascii_digit()).unwrap_or(false);
        let mapped = match c {
            ',' if between_ascii_digits => ',',
            ':' if between_ascii_digits => ':',
            ',' => '，',
            '?' => '？',
            '!' => '！',
            ';' => '；',
            ':' => '：',
            _ => c,
        };
        out.push(mapped);
    }
    out
}

/// 由 whisper.cpp 完整 JSON（-ojf）建出短句。用 Latin-1 解讀以保留被切開的 UTF-8 位元組。
pub fn lines_from_whisper(raw: &[u8], loud: &[f32]) -> Vec<Line> {
    let latin: String = raw.iter().map(|&b| b as char).collect();
    let v: serde_json::Value = match serde_json::from_str(&latin) { Ok(v) => v, Err(_) => return vec![] };
    let back = |s: &str| -> Vec<u8> { s.chars().map(|c| c as u32 as u8).collect() };
    let mut out: Vec<Line> = vec![];
    let push = |buf: &mut Vec<u8>, s: f64, e: f64, out: &mut Vec<Line>| {
        let raw = to_tw(String::from_utf8_lossy(buf).trim());
        buf.clear();
        let dlg = raw.starts_with('-') || raw.contains(" -");
        let t = raw.split(" -").map(|x| x.trim().trim_start_matches('-').trim()).filter(|x| !x.is_empty())
            .collect::<Vec<_>>().join(" ");
        if t.is_empty() || e <= s { return; }
        out.push(Line { i: out.len(), s, e, t, db: avg_db(loud, s, e), dlg });
    };
    let mut buf: Vec<u8> = vec![];
    let (mut s0, mut e0) = (-1.0f64, 0.0f64);
    for seg in v["transcription"].as_array().cloned().unwrap_or_default() {
        let toks: Vec<serde_json::Value> = seg["tokens"].as_array().cloned().unwrap_or_default().into_iter()
            .filter(|t| { let x = t["text"].as_str().unwrap_or(""); !x.starts_with("[_") && !x.starts_with("<|") }).collect();
        // 開啟 VAD 時，whisper.cpp 只把「段落」時間換回原片，字的時間仍是壓縮後的。
        // 字的時間落在段落外時，改在段落內依位元組數比例分配。
        let (ss, se) = (seg["offsets"]["from"].as_f64().unwrap_or(0.0) / 1000.0, seg["offsets"]["to"].as_f64().unwrap_or(0.0) / 1000.0);
        let off = |t: &serde_json::Value, k: &str| t["offsets"][k].as_f64().unwrap_or(0.0) / 1000.0;
        let consistent = toks.iter().all(|t| off(t, "from") >= ss - 0.5 && off(t, "to") <= se + 0.5);
        let total: usize = toks.iter().map(|t| t["text"].as_str().unwrap_or("").len().max(1)).sum::<usize>().max(1);
        let mut cum = 0usize;
        for tok in toks {
            let txt = tok["text"].as_str().unwrap_or("");
            let (from, to) = if consistent { (off(&tok, "from"), off(&tok, "to")) } else {
                let a = ss + (se - ss) * cum as f64 / total as f64;
                cum += txt.len().max(1);
                (a, ss + (se - ss) * cum as f64 / total as f64)
            };
            if !buf.is_empty() && from - e0 > 1.2 {
                if std::str::from_utf8(&buf).is_ok() { push(&mut buf, s0, e0, &mut out); }
            }
            if buf.is_empty() { s0 = from; }
            buf.extend(back(txt));
            e0 = to.max(e0);
            if let Ok(s) = std::str::from_utf8(&buf) {
                let n = s.chars().filter(|c| !c.is_whitespace()).count();
                let last = s.trim_end().chars().last().unwrap_or(' ');
                if n >= 16 || (n >= 6 && "。！？!?；".contains(last)) || (n >= 10 && "，,、".contains(last)) {
                    push(&mut buf, s0, e0, &mut out);
                }
            }
        }
        // 段落結束：字已完整才斷句；被切開的中文字留給下一段接上
        if !buf.is_empty() && std::str::from_utf8(&buf).is_ok() { push(&mut buf, s0, e0, &mut out); }
    }
    if !buf.is_empty() { push(&mut buf, s0, e0, &mut out); }
    dedup_loops(out)
}

/// 保險：同一句連續出現 3 次以上（Whisper 卡住），只留前兩次，第二次延長到最後一次結束。
fn dedup_loops(v: Vec<Line>) -> Vec<Line> {
    let mut out: Vec<Line> = vec![];
    let mut run = 0;
    for l in v {
        let same = out.last().map(|p: &Line| p.t == l.t).unwrap_or(false);
        run = if same { run + 1 } else { 0 };
        if same && run >= 2 { out.last_mut().unwrap().e = l.e; continue; }
        out.push(l);
    }
    for (i, l) in out.iter_mut().enumerate() { l.i = i; }
    out
}

/// AI 校稿結果：行號 → 修正後文字（空字串代表刪除 Whisper 幻覺／純雜訊行）。原始轉錄不動，輸出字幕時套用。
pub fn apply_fixes(lines: &mut Vec<Line>, fixes: &std::collections::HashMap<usize, String>) {
    for l in lines.iter_mut() {
        if let Some(t) = fixes.get(&l.i) {
            l.t = to_tw(t.trim());
        }
    }
    lines.retain(|l| !l.t.is_empty());
}

fn avg_db(loud: &[f32], s: f64, e: f64) -> f32 {
    let a = (s / 0.5) as usize;
    let b = ((e / 0.5).ceil() as usize).min(loud.len());
    if a >= b { return -60.0; }
    let v: Vec<f32> = loud[a..b].iter().cloned().filter(|x| x.is_finite()).collect();
    if v.is_empty() { -60.0 } else { v.iter().sum::<f32>() / v.len() as f32 }
}

pub fn merge(r: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut v = r.to_vec();
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<(f64, f64)> = vec![];
    for (s, e) in v {
        if let Some(l) = out.last_mut() {
            if s <= l.1 { l.1 = l.1.max(e); continue; }
        }
        out.push((s, e));
    }
    out
}

fn overlap(a: (f64, f64), b: (f64, f64)) -> f64 { (a.1.min(b.1) - a.0.max(b.0)).max(0.0) }

pub struct Ev { pub s: f64, pub e: f64, pub t: String }

/// 依消音範圍產生字幕事件，已切成單行 ≤18 字。
pub fn events(lines: &[Line], ranges: &[(f64, f64)]) -> Vec<Ev> {
    let mut ev: Vec<Ev> = vec![];
    for l in lines {
        if ranges.iter().any(|&r| overlap((l.s, l.e), r) > 0.15) { continue; }
        ev.push(Ev { s: l.s, e: l.e, t: l.t.clone() });
    }
    for &(s, e) in ranges { ev.push(Ev { s, e, t: "［消音］".into() }); }
    ev.sort_by(|a, b| a.s.partial_cmp(&b.s).unwrap_or(std::cmp::Ordering::Equal));
    for i in 0..ev.len().saturating_sub(1) {
        if ev[i].e > ev[i + 1].s { ev[i].e = ev[i + 1].s; }
    }
    let mut out = vec![];
    for x in ev.into_iter().filter(|x| x.e - x.s >= 0.1) {
        let parts = split18(&x.t);
        let total: usize = parts.iter().map(|p| p.chars().count().max(1)).sum();
        let mut t = x.s;
        for p in parts {
            let d = (x.e - x.s) * p.chars().count().max(1) as f64 / total as f64;
            out.push(Ev { s: t, e: t + d, t: p });
            t += d;
        }
    }
    out
}

const TRIM: &[char] = &['，', '、', '；', '：', ',', ';', ':'];

pub fn split18(t: &str) -> Vec<String> {
    let mut rest: Vec<char> = t.trim().chars().collect();
    let mut out = vec![];
    while rest.len() > 18 {
        let cut = (8..=18).rev()
            .find(|&k| "，、；：。！？,;:!? ".contains(rest[k - 1]))
            .unwrap_or_else(|| { let n = (rest.len() + 17) / 18; (rest.len() + n - 1) / n });
        out.push(rest[..cut].iter().collect::<String>());
        rest = rest[cut..].to_vec();
    }
    out.push(rest.iter().collect());
    out.into_iter()
        .map(|s| s.trim().trim_end_matches(TRIM).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn srt(ev: &[Ev]) -> String {
    let mut s = String::new();
    for (i, x) in ev.iter().enumerate() {
        s += &format!("{}\n{} --> {}\n{}\n\n", i + 1, hms(x.s), hms(x.e), x.t);
    }
    s
}

pub fn font() -> &'static str { if cfg!(windows) { "Microsoft JhengHei" } else { "PingFang TC" } }

pub fn ass_header(w: u32, h: u32, styles: &str) -> String {
    format!("[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 2\nScaledBorderAndShadow: yes\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n{styles}\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n")
}

/// 字幕試看版（1920×1080，底部置中、半透明黑底、單行）
pub fn ass_preview(ev: &[Ev]) -> String {
    let st = format!("Style: Sub,{},58,&H00FFFFFF,&H00FFFFFF,&H80000000,&H80000000,0,0,0,0,100,100,0,0,3,10,0,2,40,40,36,1\n", font());
    let mut s = ass_header(1920, 1080, &st);
    for x in ev {
        s += &format!("Dialogue: 0,{},{},Sub,,0,0,0,,{}\n", ass_time(x.s), ass_time(x.e), esc(&x.t));
    }
    s
}

pub fn esc(t: &str) -> String { t.replace('\\', "＼").replace('{', "｛").replace('}', "｝").replace('\n', " ") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_to_tw_preserves_ratios_and_times() {
        assert_eq!(to_tw("比例是1:2, 時間12:30, 數量1,000!"), "比例是1:2， 時間12:30， 數量1,000！");
        assert_eq!(to_tw("注意: 這裡很重要?"), "注意： 這裡很重要？");
    }

    #[test]
    fn test_split18_and_merge() {
        let parts = split18("這是一段超過十八個字的化學課堂說明，用來測試自動斷行是否正常。");
        assert!(parts.len() >= 2);
        assert!(parts.iter().all(|p| p.chars().count() <= 18));
        let merged = merge(&[(10.0, 15.0), (12.0, 18.0), (20.0, 22.0)]);
        assert_eq!(merged, vec![(10.0, 18.0), (20.0, 22.0)]);
    }
}
