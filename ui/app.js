const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;
const fileSrc = p => T.core.convertFileSrc(p);
const $ = s => document.querySelector(s);
const $$ = s => [...document.querySelectorAll(s)];
const esc = s => String(s).replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
const hms = t => { t = Math.max(0, t); const h = Math.floor(t/3600), m = Math.floor(t/60)%60, s = Math.floor(t%60);
  return `${String(h).padStart(2,'0')}:${String(m).padStart(2,'0')}:${String(s).padStart(2,'0')}`; };

let info = null;
const jobs = new Map();          // id -> {id, path?, state, stage, pct, msg}
let pending = [];                // 尚未開始的影片路徑
let sel = null;                  // 目前選取的 job id
let detail = null;               // 目前 job 的內容
let src = 'original';
let keepEdits = new Set();
let addedMutes = [];             // 老師從逐字稿按「×」新加入的手動消音
let tmpMuteSeq = 0;
let dirtyText = false;           // 老師是否剛編輯／重校／重轉錄了文字（尚未重新輸出）
let selRange = null;             // [startIdx, endIdx] 滑鼠框選的逐字稿索引範圍
let dragAnchor = -1;
let isDragging = false;
let lastClickIdx = -1;
let editingIdx = -1;
let userScrollUntil = 0;
let detailReqSeq = 0;            // 防快速切換影片時 loadDetail 競態覆蓋
let detailRev = 1;               // 破除重新輸出後 <video> 舊快取
let onlyUncertain = false;       // 只看疑似消音篩選

/* ---------- 啟動 ---------- */
async function boot() {
  info = await invoke('get_info');
  if (!info.cfg.setup_done) return showSetup();
  showMain();
}

/* ---------- 第一次設定 ---------- */
let sysinfo = null;
function step(n) {
  $$('.steps li').forEach(li => { const s = +li.dataset.s; li.className = s === n ? 'on' : s < n ? 'ok' : ''; });
  $$('.pane').forEach(p => p.classList.toggle('on', +p.dataset.p === n));
  if (n === 2) renderInstall();
  if (n === 3) checkLogin();
  if (n === 4) { $('#workDir').textContent = info.cfg.work_dir; $('#outDir').textContent = info.cfg.out_dir; }
}
async function showSetup() {
  $('#main').classList.add('hidden'); $('#setup').classList.remove('hidden');
  step(1);
  sysinfo = await invoke('system_check');
  const s = sysinfo;
  $('#sysTable').innerHTML = [
    ['作業系統', s.os], ['處理器', `${s.cpu || '—'}（${s.cores} 執行緒）`], ['記憶體', `${s.ram_gb.toFixed(0)} GB`],
    ['顯示卡', s.gpu || '—'], ['硬碟剩餘', `${s.disk_free_gb.toFixed(0)} GB`]
  ].map(([k, v]) => `<tr><td>${k}</td><td>${esc(v)}</td></tr>`).join('');
  const v = $('#sysVerdict');
  if (s.suitable) {
    v.className = 'verdict good';
    v.textContent = '這台電腦可以直接使用 Large v3 Turbo（和原本相同的模型）。';
  } else {
    v.className = 'verdict warn';
    v.innerHTML = `這台電腦跑大模型可能很慢：${esc(s.reason)}。<br><b>請老師選一個版本後再繼續</b>（還沒有下載任何東西）。`;
  }
  $('#modelChoices').innerHTML = info.models.map(m => `
    <label><input type="radio" name="wm" value="${m.id}" ${s.suitable && m.id === 'turbo' ? 'checked' : ''}>
    <span><b>${esc(m.label)}</b>（約 ${m.mb} MB）<small>${esc(m.note)}</small></span></label>`).join('');
  const upd = () => $('#toStep2').disabled = !$('input[name=wm]:checked');
  $$('input[name=wm]').forEach(r => r.onchange = upd); upd();
}
$('#toStep2').onclick = async () => {
  await invoke('set_config', { whisperModel: $('input[name=wm]:checked').value, aiModel: null });
  info = await invoke('get_info'); step(2);
};
$('#back1').onclick = () => step(1);
const NAMES = { ffmpeg: 'FFmpeg（剪輯影片）', whisper: 'Whisper（語音轉文字程式）', model: '轉錄模型', codex: 'Codex（AI 審稿）' };
function renderInstall() {
  const t = info.tools;
  $('#installList').innerHTML = Object.keys(NAMES).map(k => `
    <li id="in-${k}"><div class="row"><span>${NAMES[k]}${k === 'model' ? '：' + esc(info.models.find(m => m.id === info.cfg.whisper_model).label) : ''}</span>
    <span class="st">${t[k] ? '✓ 已安裝' : '需要下載'}</span></div><div class="bar"><i style="width:${t[k] ? 100 : 0}%"></i></div></li>`).join('');
  $('#doInstall').textContent = Object.values(t).every(Boolean) ? '下一步' : '開始下載';
}
$('#doInstall').onclick = async () => {
  const btn = $('#doInstall'); btn.disabled = true;
  for (const k of Object.keys(NAMES)) {
    if (info.tools[k]) continue;
    const li = $(`#in-${k}`);
    li.querySelector('.st').textContent = '下載中…';
    try { await invoke('install', { what: k }); li.querySelector('.st').textContent = '✓ 已安裝'; li.querySelector('i').style.width = '100%'; }
    catch (e) { li.querySelector('.st').textContent = '失敗：' + e; btn.disabled = false; btn.textContent = '重試'; return; }
  }
  info = await invoke('get_info'); btn.disabled = false; step(3);
};
listen('setup', e => {
  const li = $(`#in-${e.payload.what}`); if (!li) return;
  li.querySelector('i').style.width = e.payload.pct + '%';
  li.querySelector('.st').textContent = e.payload.msg;
});
let loginTimer = null;
async function checkLogin() {
  const ok = await invoke('codex_status');
  const el = $('#loginState');
  el.className = 'verdict ' + (ok ? 'good' : 'warn');
  el.textContent = ok ? '✓ 已登入 Codex' : '尚未登入。按「登入 Codex」會打開瀏覽器，登入 ChatGPT 帳號後回到這裡。';
  $('#toStep4').disabled = !ok;
  if (ok && loginTimer) { clearInterval(loginTimer); loginTimer = null; }
  return ok;
}
$('#doLogin').onclick = async () => {
  try { await invoke('codex_login'); } catch (e) { alert(e); return; }
  if (!loginTimer) loginTimer = setInterval(checkLogin, 3000);
};
$('#toStep4').onclick = () => step(4);
$('#pickDir').onclick = async () => { const d = await invoke('pick_folder'); if (d) { info.cfg.work_dir = d; $('#workDir').textContent = d; } };
$('#pickOut').onclick = async () => { const d = await invoke('pick_folder'); if (d) { info.cfg.out_dir = d; $('#outDir').textContent = d; } };
$('#finish').onclick = async () => {
  await invoke('finish_setup', { workDir: info.cfg.work_dir, outDir: info.cfg.out_dir, sysinfo });
  info = await invoke('get_info'); showMain();
};

/* ---------- 主畫面 ---------- */
async function showMain() {
  $('#setup').classList.add('hidden'); $('#main').classList.remove('hidden');
  const list = await invoke('list_jobs');
  for (const j of list) if (!jobs.has(j.id)) {
    const state = j.done ? 'done' : j.ready ? 'ready' : 'idle';
    const stage = j.done ? '已輸出' : j.ready ? '待確認輸出' : '未完成';
    jobs.set(j.id, { id: j.id, state, stage, pct: j.done || j.ready ? 100 : 0, msg: '' });
  }
  renderJobs();
  const models = await invoke('codex_models');
  $('#aiModel').innerHTML = `<option value="">Codex 預設</option>` +
    models.map(m => `<option value="${esc(m.slug)}" title="${esc(m.desc || '')}">${esc(m.name)}</option>`).join('');
  $('#aiModel').value = info.cfg.ai_model || '';
  refreshQuota();
  setInterval(refreshQuota, 60000);
  checkUpdate(true);
}
$('#aiModel').onchange = e => invoke('set_config', { whisperModel: null, aiModel: e.target.value });
$('#openSetup').onclick = async () => { if (confirm('要重新進行設定（例如更換轉錄模型）嗎？')) { await invoke('reset_setup'); info = await invoke('get_info'); showSetup(); } };

function addPaths(paths) {
  for (const p of paths) {
    if (!/\.(mp4|mov|m4v)$/i.test(p)) continue;
    const id = p.split(/[\\/]/).pop().replace(/\.[^.]+$/, '');
    if (jobs.has(id) && jobs.get(id).state !== 'idle') continue;
    jobs.set(id, { id, path: p, state: 'pending', stage: '等待開始', pct: 0, msg: '' });
    if (!pending.includes(p)) pending.push(p);
  }
  renderJobs();
}
$('#drop').onclick = async () => addPaths(await invoke('pick_videos'));
T.webview.getCurrentWebview().onDragDropEvent(e => {
  const d = $('#drop');
  if (e.payload.type === 'over' || e.payload.type === 'enter') d.classList.add('over');
  else if (e.payload.type === 'drop') { d.classList.remove('over'); addPaths(e.payload.paths); }
  else d.classList.remove('over');
});
$('#startBtn').onclick = async () => {
  const ids = await invoke('start_jobs', { paths: pending });
  pending = [];
  for (const id of ids) Object.assign(jobs.get(id), { state: 'queued', stage: '排隊中' });
  if (!sel && ids.length) select(ids[0]);
  renderJobs();
};

function renderJobs() {
  const ul = $('#jobs');
  ul.innerHTML = [...jobs.values()].map(j => `
    <li data-id="${esc(j.id)}" class="${j.id === sel ? 'sel' : ''} ${j.state}">
      <div class="name">${esc(j.id)}</div>
      <div class="st">${esc(j.state === 'running' ? j.msg || j.stage : j.state === 'error' ? '⚠ ' + (j.msg || '').split('\n')[0] : j.state === 'done' ? '✓ ' + j.stage : j.state === 'ready' ? '● ' + j.stage : j.stage)}</div>
      ${j.state === 'running' ? `<div class="bar"><i style="width:${j.pct}%"></i></div>` : ''}
      ${j.state === 'error' || j.state === 'idle' ? `<button class="small retry" data-retry="${esc(j.id)}">${j.state === 'idle' ? '繼續處理' : '重試'}</button>` : ''}
    </li>`).join('') || '<li class="empty" style="cursor:default">還沒有影片</li>';
  $('#startBtn').disabled = pending.length === 0;
  $('#startBtn').textContent = pending.length ? `開始處理（${pending.length} 部）` : '開始處理';
  ul.querySelectorAll('li[data-id]').forEach(li => li.onclick = ev => {
    if (ev.target.dataset.retry) { ev.stopPropagation(); invoke('retry_job', { id: ev.target.dataset.retry }); Object.assign(jobs.get(ev.target.dataset.retry), { state: 'queued', stage: '排隊中' }); renderJobs(); return; }
    select(li.dataset.id);
  });
}

listen('job', async e => {
  const p = e.payload;
  const j = jobs.get(p.id) || { id: p.id }; jobs.set(p.id, j);
  if (!sel) { sel = p.id; loadDetail(p.id, false); }
  const prevStage = j.stage;
  let state = p.state, stage = p.stage;
  if (p.state === 'done') {
    liveLines.delete(p.id);
    const list = await invoke('list_jobs');
    const cur = list.find(x => x.id === p.id);
    if (cur && !cur.done && cur.ready) { state = 'ready'; stage = '待確認輸出'; }
    else if (cur && cur.done) { state = 'done'; stage = '已輸出'; }
  }
  Object.assign(j, { state, stage, pct: p.pct, msg: p.msg });
  if (p.id === sel) {
    $('#jobStage').textContent = p.state === 'running' ? p.msg : '';
    if (p.state !== 'running' || (prevStage === '轉錄' && p.stage !== '轉錄')) {
      if (p.state === 'done' && (p.msg || '').includes('要上傳的影片與字幕')) dirtyText = false;
      if (hasMuteChanges()) await persistMutesIfNeeded().catch(() => {});
      loadDetail(p.id, true);
    }
    if (p.state === 'error') alert(`「${p.id}」處理時發生問題：\n${p.msg}`);
  }
  renderJobsThrottled();
});
let rjT = 0;
function renderJobsThrottled() { if (rjT) return; rjT = setTimeout(() => { rjT = 0; renderJobs(); }, 250); }

const liveLines = new Map();     // id -> 轉錄中的即時逐字
function addLive(box, p) {
  const d = document.createElement('div');
  d.className = 'l live'; d.dataset.s = p.s;
  d.innerHTML = `<span class="t">${hms(p.s)}</span>${esc(p.t)}`;
  d.onclick = () => seek(p.s);
  box.appendChild(d);
}
listen('lyric', e => {
  if (!liveLines.has(e.payload.id)) liveLines.set(e.payload.id, []);
  liveLines.get(e.payload.id).push(e.payload);
  if (!sel) select(e.payload.id);
  if (e.payload.id !== sel) return;
  const box = $('#lyrics');
  if (box.querySelector('.empty')) box.innerHTML = '';
  addLive(box, e.payload);
  if (Date.now() > userScrollUntil) box.scrollTop = box.scrollHeight;
});

async function select(id) {
  if (sel && sel !== id && hasMuteChanges()) {
    await persistMutesIfNeeded().catch(() => {});
  }
  sel = id; keepEdits = new Set(); addedMutes = []; dirtyText = false; selRange = null; editingIdx = -1; renderJobs();
  $('#lyrics').innerHTML = '<div class="empty">載入中…</div>';
  await loadDetail(id, false);
}

async function loadDetail(id, keepTime) {
  const reqId = ++detailReqSeq;
  const t = $('#video').currentTime;
  const res = await invoke('get_job', { id });
  if (reqId !== detailReqSeq || id !== sel) return;
  detail = res;
  detailRev++;
  keepEdits = new Set(detail.mutes.filter(m => m.keep).map(m => m.no));
  addedMutes = [];
  selRange = null; editingIdx = -1;
  const j = jobs.get(id);
  $('#jobStage').textContent = j && j.state === 'running' ? j.msg : '';
  // 預設播放：有成品看成品，否則原聲
  if (!keepTime || !detail[src]) src = detail.muted ? 'muted' : 'original';
  setSource(src, keepTime ? t : 0, false);
  renderLyrics(); renderMutes();
}

function setSource(s, t, play) {
  const v = $('#video');
  $$('.src-tabs button[data-src]').forEach(b => { b.classList.toggle('on', b.dataset.src === s); b.disabled = !detail || !detail[b.dataset.src]; });
  if (!detail || !detail[s]) { v.removeAttribute('src'); v.load(); $('#srcHint').textContent = ''; return; }
  const url = fileSrc(detail[s]);
  const go = () => { v.currentTime = t || 0; if (play) v.play().catch(() => {}); };
  if (src !== s || v.dataset.url !== url || v.dataset.rev !== String(detailRev)) {
    src = s; v.dataset.url = url; v.dataset.rev = String(detailRev);
    v.src = url; v.load(); v.addEventListener('loadedmetadata', go, { once: true });
  } else go();
  $('#srcHint').textContent = { muted: '成品：消音後的完整版（尚無字幕）', preview: '字幕版：給老師試看的內嵌字幕版', original: '原聲：原始影片，沒有消音' }[s];
}
$$('.src-tabs button[data-src]').forEach(b => b.onclick = () => setSource(b.dataset.src, $('#video').currentTime, !$('#video').paused));
$('#openFolder').onclick = () => sel && invoke('open_folder', { id: sel });
$('#openOutJob').onclick = () => sel && invoke('open_out', { id: sel });
$('#openOut').onclick = () => invoke('open_out', { id: null });
$('#changeOut').onclick = async () => {
  const d = await invoke('pick_folder'); if (!d) return;
  await invoke('set_out_dir', { dir: d }); info.cfg.out_dir = d;
  alert('之後完成的影片會放到：\n' + d);
};

function seek(t, which) {
  if (which && detail[which]) setSource(which, t, true);
  else if (detail && detail[src]) setSource(src, t, true);
}

function overlapSec(a1, a2, b1, b2) { return Math.max(0, Math.min(a2, b2) - Math.max(a1, b1)); }
function isMuted(l) {
  if (addedMutes.some(m => overlapSec(l.s, l.e, m.start, m.end) > 0.15)) return true;
  return (detail?.mutes || []).some(m => !keepEdits.has(m.no) && overlapSec(l.s, l.e, m.start, m.end) > 0.15);
}
function toggleLineMute(i) {
  const l = detail.lines[i];
  if (!l) return;
  const hitAdded = addedMutes.filter(m => overlapSec(l.s, l.e, m.start, m.end) > 0.15);
  if (hitAdded.length) {
    addedMutes = addedMutes.filter(m => !hitAdded.includes(m));
  } else {
    const hitOrig = (detail.mutes || []).filter(m => overlapSec(l.s, l.e, m.start, m.end) > 0.15);
    if (hitOrig.length) {
      const anyActive = hitOrig.some(m => !keepEdits.has(m.no));
      for (const m of hitOrig) anyActive ? keepEdits.add(m.no) : keepEdits.delete(m.no);
    } else {
      const snippet = l.t.length > 24 ? l.t.slice(0, 24) + '…' : l.t;
      addedMutes.push({
        _tmpId: ++tmpMuteSeq,
        no: 0,
        start: l.s,
        end: l.e,
        reasons: ['手動消音'],
        note: `老師從逐字稿手動消音：「${snippet}」`,
        uncertain: false,
        keep: false,
      });
    }
  }
  const box = $('#lyrics');
  const prevTop = box.scrollTop;
  renderLyrics();
  box.scrollTop = prevTop;
  renderMutes();
}
function mergedMutesPayload() {
  return [
    ...(detail?.mutes || []).map(m => ({ ...m, keep: keepEdits.has(m.no) })),
    ...addedMutes.map(({ _tmpId, ...rest }) => rest),
  ];
}
function hasMuteChanges() {
  const orig = new Set((detail?.mutes || []).filter(m => m.keep).map(m => m.no));
  return addedMutes.length > 0 || orig.size !== keepEdits.size || [...keepEdits].some(n => !orig.has(n));
}
async function persistMutesIfNeeded() {
  if (!sel || !hasMuteChanges()) return;
  await invoke('save_mutes', { id: sel, mutes: mergedMutesPayload() });
  addedMutes = [];
}

function updateSelBar() {
  const bar = $('#selBar'), infoEl = $('#selInfo'), btns = $('#selBtns');
  if (!detail || !detail.lines.length || !selRange) {
    bar.classList.remove('active');
    infoEl.textContent = '拖曳滑選多句可重校／重轉錄；雙擊可改字';
    btns.classList.add('hidden');
    return;
  }
  const [a, b] = selRange;
  const s = detail.lines[a]?.s ?? 0, e = detail.lines[b]?.e ?? s;
  bar.classList.add('active');
  infoEl.textContent = `已選 ${b - a + 1} 句（${hms(s)}–${hms(e)}）`;
  btns.classList.remove('hidden');
}

function paintSelection() {
  const [a, b] = selRange || [-1, -1];
  $$('#lyrics .l[data-i]').forEach(el => {
    const i = +el.dataset.i;
    el.classList.toggle('sel', selRange !== null && i >= a && i <= b);
  });
  updateSelBar();
}

function startEditLine(idx) {
  const l = detail?.lines[idx];
  if (!l || editingIdx === idx) return;
  editingIdx = idx;
  const el = $(`#lyrics .l[data-i="${idx}"]`);
  if (!el) return;
  const txtSpan = el.querySelector('.txt');
  const inp = document.createElement('input');
  inp.type = 'text';
  inp.className = 'l-edit';
  inp.value = l.t;
  txtSpan.innerHTML = `<span class="t">${hms(l.s)}</span>`;
  txtSpan.appendChild(inp);
  inp.focus();
  inp.select();
  let done = false;
  const finish = async save => {
    if (done) return;
    done = true;
    editingIdx = -1;
    const val = inp.value.trim();
    if (save && val !== l.t) {
      try {
        await invoke('edit_line', { id: sel, lineI: l.i, text: val });
        dirtyText = true;
        if (!val) { await loadDetail(sel, true); return; }
        l.t = val;
      } catch (err) { alert('儲存修改失敗：' + err); }
    }
    const box = $('#lyrics'); const top = box.scrollTop;
    renderLyrics(); box.scrollTop = top;
    updateApply();
  };
  inp.onkeydown = ev => {
    if (ev.key === 'Enter') { ev.preventDefault(); finish(true); }
    else if (ev.key === 'Escape') { ev.preventDefault(); finish(false); }
  };
  inp.onblur = () => finish(true);
  inp.onclick = ev => ev.stopPropagation();
  inp.onmousedown = ev => ev.stopPropagation();
}

function renderLyrics() {
  const box = $('#lyrics');
  if (!detail.lines.length && liveLines.get(detail.id)?.length) {
    box.innerHTML = ''; liveLines.get(detail.id).forEach(p => addLive(box, p)); box.scrollTop = box.scrollHeight; updateSelBar(); return;
  }
  if (!detail.lines.length) {
    const j = jobs.get(detail.id);
    box.innerHTML = `<div class="empty">${j && j.state === 'running' ? '轉錄開始後，文字會在這裡出現' : '尚未轉錄'}</div>`; updateSelBar(); return;
  }
  const [sa, sb] = selRange || [-1, -1];
  box.innerHTML = detail.lines.map((l, i) => {
    const muted = isMuted(l);
    const inSel = selRange !== null && i >= sa && i <= sb;
    return `<div class="l ${muted ? 'm' : ''} ${i === lastNow ? 'now' : ''} ${inSel ? 'sel' : ''}" data-i="${i}">` +
      `<span class="txt"><span class="t">${hms(l.s)}</span>${esc(l.t)}</span>` +
      `<span class="l-ops">` +
        `<button class="l-btn l-edit-btn" data-edit-i="${i}" title="編輯這句文字">✎</button>` +
        `<button class="l-btn l-mute ${muted ? 'on' : ''}" data-mute-i="${i}" title="${muted ? '取消這句消音' : '把這句加入消音'}">${muted ? '↩' : '×'}</button>` +
      `</span>` +
      `</div>`;
  }).join('');
  updateSelBar();
}

/* 逐字稿點擊、雙擊編輯、滑鼠拖曳範圍選取 */
$('#lyrics').addEventListener('mousedown', ev => {
  userScrollUntil = Date.now() + 4000;
  if (ev.button !== 0 || ev.target.closest('button, input')) return;
  const el = ev.target.closest('.l[data-i]');
  if (!el || !detail?.lines.length) return;
  dragAnchor = +el.dataset.i;
  isDragging = false;
});
$('#lyrics').addEventListener('mousemove', ev => {
  if (dragAnchor < 0) return;
  const el = ev.target.closest('.l[data-i]');
  if (!el) return;
  const idx = +el.dataset.i;
  if (idx !== dragAnchor) {
    isDragging = true;
    $('#lyrics').classList.add('dragging');
  }
  if (isDragging) {
    selRange = [Math.min(dragAnchor, idx), Math.max(dragAnchor, idx)];
    paintSelection();
  }
});
window.addEventListener('mouseup', () => {
  if (dragAnchor >= 0) {
    dragAnchor = -1;
    $('#lyrics').classList.remove('dragging');
    setTimeout(() => { isDragging = false; }, 0);
  }
});
$('#lyrics').addEventListener('click', ev => {
  const mBtn = ev.target.closest('button[data-mute-i]');
  if (mBtn) { ev.stopPropagation(); toggleLineMute(+mBtn.dataset.muteI); return; }
  const eBtn = ev.target.closest('button[data-edit-i]');
  if (eBtn) { ev.stopPropagation(); startEditLine(+eBtn.dataset.editI); return; }
  if (ev.target.closest('input') || isDragging) return;
  const el = ev.target.closest('.l[data-i]');
  if (!el || !detail?.lines.length) return;
  const idx = +el.dataset.i;
  if (ev.shiftKey && lastClickIdx >= 0) {
    selRange = [Math.min(lastClickIdx, idx), Math.max(lastClickIdx, idx)];
    paintSelection();
    return;
  }
  lastClickIdx = idx;
  if (selRange) { selRange = null; paintSelection(); }
  seek(detail.lines[idx].s);
});
$('#lyrics').addEventListener('dblclick', ev => {
  if (ev.target.closest('button, input')) return;
  const el = ev.target.closest('.l[data-i]');
  if (!el || !detail?.lines.length) return;
  selRange = null; paintSelection();
  startEditLine(+el.dataset.i);
});
['wheel', 'touchmove'].forEach(ev => $('#lyrics').addEventListener(ev, () => userScrollUntil = Date.now() + 4000, { passive: true }));

$('#btnSelClear').onclick = () => { selRange = null; paintSelection(); };
$('#btnSelMute').onclick = () => {
  if (!selRange || !detail?.lines.length) return;
  const [a, b] = selRange;
  const s = detail.lines[a].s, e = detail.lines[b].e;
  const snippet = detail.lines[a].t.slice(0, 18) + (b > a ? ` …（共 ${b - a + 1} 句）` : '');
  addedMutes.push({
    _tmpId: ++tmpMuteSeq, no: 0, start: s, end: e,
    reasons: ['手動消音'], note: `老師滑選消音：「${snippet}」`, uncertain: false, keep: false,
  });
  selRange = null;
  const box = $('#lyrics'); const top = box.scrollTop;
  renderLyrics(); box.scrollTop = top;
  renderMutes();
};
$('#btnReproof').onclick = async () => {
  if (!selRange || !detail?.lines.length) return;
  const [a, b] = selRange;
  const startI = detail.lines[a].i, endI = detail.lines[b].i;
  await persistMutesIfNeeded();
  dirtyText = true;
  await invoke('reproofread_range', { id: sel, startI, endI });
  selRange = null; paintSelection();
  if (jobs.has(sel)) Object.assign(jobs.get(sel), { state: 'queued', stage: '排隊中（AI 重校）' });
  renderJobs();
};
$('#btnRetrans').onclick = async () => {
  if (!selRange || !detail?.lines.length) return;
  const [a, b] = selRange;
  const startS = detail.lines[a].s, endS = detail.lines[b].e;
  if (!confirm(`將重新轉錄 ${hms(startS)}–${hms(endS)}（共 ${b - a + 1} 句）並自動用 AI 重校，確定嗎？`)) return;
  await persistMutesIfNeeded();
  dirtyText = true;
  await invoke('retranscribe_range', { id: sel, startS, endS });
  selRange = null; paintSelection();
  if (jobs.has(sel)) Object.assign(jobs.get(sel), { state: 'queued', stage: '排隊中（重轉錄）' });
  renderJobs();
};

function renderMutes() {
  const ul = $('#mutes');
  const orig = (detail.mutes || []).map(m => ({ ...m, _isNew: false }));
  const added = addedMutes.map(m => ({ ...m, _isNew: true }));
  const all = [...orig, ...added].sort((a, b) => a.start - b.start);
  const shown = onlyUncertain ? all.filter(m => !m._isNew && m.uncertain) : all;
  const activeCount = orig.filter(m => !keepEdits.has(m.no)).length + added.length;
  $('#muteCount').textContent = all.length ? `${activeCount} 處` : '';
  const rb = $('#remuteBtn');
  if (rb) rb.classList.toggle('hidden', !detail || !detail.lines.length);
  if (!shown.length) {
    ul.innerHTML = `<li class="empty">${onlyUncertain && all.length ? '沒有標記為「疑似」的消音項目' : detail.lines.length ? '沒有需要消音的地方，可按上方「重跑 AI 消音」或點右側逐字稿「×」手動消音' : '處理完成後會列在這裡'}</li>`;
    updateApply(); return;
  }
  ul.innerHTML = shown.map(m => m._isNew ? `
    <li data-tmp="${m._tmpId}" class="new-mute">
      <span class="no">新增</span>
      <span><span class="time">${hms(m.start)}–${hms(m.end)}</span>
        <span class="tag new">手動消音</span></span>
      <span class="ops">
        <button class="small" data-act="original">聽原聲</button>
        <button class="small" data-act="remove">移除</button>
      </span>
      <span class="note">${esc(m.note)}</span>
    </li>` : `
    <li data-no="${m.no}" class="${keepEdits.has(m.no) ? 'kept' : ''}">
      <span class="no">#${String(m.no).padStart(2, '0')}</span>
      <span><span class="time">${hms(m.start)}–${hms(m.end)}</span>
        ${m.reasons.map(r => `<span class="tag ${m.uncertain ? 'q' : ''}">${m.uncertain ? '疑似' : ''}${esc(r)}</span>`).join('')}</span>
      <span class="ops">
        <button class="small" data-act="muted">聽成品</button>
        <button class="small" data-act="original">聽原聲</button>
        <label><input type="checkbox" data-act="keep" ${keepEdits.has(m.no) ? 'checked' : ''}>保留</label>
      </span>
      <span class="note">${esc(m.note)}</span>
    </li>`).join('');
  ul.querySelectorAll('li[data-no]').forEach(li => {
    const m = detail.mutes.find(x => x.no === +li.dataset.no);
    const from = Math.max(0, m.start - 3);
    li.onclick = ev => {
      const act = ev.target.dataset.act;
      if (act === 'keep') {
        ev.target.checked ? keepEdits.add(m.no) : keepEdits.delete(m.no);
        li.classList.toggle('kept', ev.target.checked);
        const box = $('#lyrics'); const prevTop = box.scrollTop; renderLyrics(); box.scrollTop = prevTop;
        updateApply(); return;
      }
      if (ev.target.tagName === 'LABEL' || ev.target.tagName === 'INPUT') return;
      seek(from, act === 'original' ? 'original' : act === 'muted' ? 'muted' : null);
    };
  });
  ul.querySelectorAll('li[data-tmp]').forEach(li => {
    const tid = +li.dataset.tmp;
    const m = addedMutes.find(x => x._tmpId === tid);
    const from = Math.max(0, m.start - 3);
    li.onclick = ev => {
      const act = ev.target.dataset.act;
      if (act === 'remove') {
        addedMutes = addedMutes.filter(x => x._tmpId !== tid);
        const box = $('#lyrics'); const prevTop = box.scrollTop; renderLyrics(); box.scrollTop = prevTop;
        renderMutes(); return;
      }
      seek(from, act === 'original' ? 'original' : null);
    };
  });
  updateApply();
}
function updateApply() {
  const btn = $('#applyKeeps');
  if (!detail || !detail.lines.length) { btn.classList.add('hidden'); return; }
  btn.classList.remove('hidden');
  const changed = hasMuteChanges() || dirtyText;
  if (!detail.muted) {
    btn.textContent = '確認並輸出影片';
    btn.className = 'primary small';
  } else if (changed) {
    btn.textContent = '套用並重新輸出';
    btn.className = 'primary small';
  } else {
    btn.textContent = '重新輸出影片';
    btn.className = 'small';
  }
}
$('#applyKeeps').onclick = async () => {
  const summary = [];
  if (addedMutes.length) summary.push(`新增 ${addedMutes.length} 處消音`);
  if (keepEdits.size) summary.push(`保留 ${keepEdits.size} 處不消音`);
  if (dirtyText) summary.push('套用修改後的逐字稿');
  const action = detail?.muted ? '重新輸出' : '輸出';
  const msg = summary.length ? `將${summary.join('、')}，並${action}影片與字幕到上傳資料夾。確定嗎？` : `確定現在${action}影片與字幕到上傳資料夾嗎？`;
  if (!confirm(msg)) return;
  if (hasMuteChanges()) {
    await invoke('update_mutes', { id: sel, mutes: mergedMutesPayload() });
    addedMutes = [];
  } else {
    await invoke('render_job', { id: sel });
  }
  if (jobs.has(sel)) Object.assign(jobs.get(sel), { state: 'queued', stage: '排隊輸出中' });
  renderJobs();
};
$('#onlyUncertain')?.addEventListener('change', e => {
  onlyUncertain = e.target.checked;
  if (detail) renderMutes();
});
$('#remuteBtn')?.addEventListener('click', async () => {
  if (!sel || !detail?.lines.length) return;
  if (!confirm('將使用最新版消音規則重新分析這部影片（會覆蓋目前的消音清單，保留已校對的逐字稿），確定嗎？')) return;
  await invoke('remute_job', { id: sel });
  if (jobs.has(sel)) Object.assign(jobs.get(sel), { state: 'queued', stage: '排隊中（重跑 AI 消音）' });
  renderJobs();
});
window.addEventListener('keydown', ev => {
  if (ev.target && /^(INPUT|TEXTAREA|SELECT)$/.test(ev.target.tagName)) return;
  const v = $('#video');
  if (!v || !v.src) return;
  if (ev.code === 'Space') { ev.preventDefault(); v.paused ? v.play().catch(() => {}) : v.pause(); }
  else if (ev.code === 'ArrowLeft') { ev.preventDefault(); v.currentTime = Math.max(0, v.currentTime - 5); }
  else if (ev.code === 'ArrowRight') { ev.preventDefault(); v.currentTime = Math.min(v.duration || 1e9, v.currentTime + 5); }
});

/* 播放時歌詞與清單跟著走 */
let lastNow = -1;
$('#video').addEventListener('timeupdate', () => {
  if (!detail || !detail.lines.length) return;
  const t = $('#video').currentTime, L = detail.lines;
  let lo = 0, hi = L.length - 1, k = -1;
  while (lo <= hi) { const mid = (lo + hi) >> 1; if (L[mid].s <= t) { k = mid; lo = mid + 1; } else hi = mid - 1; }
  if (k !== lastNow) {
    const box = $('#lyrics');
    box.querySelector('.l.now')?.classList.remove('now');
    const el = box.querySelector(`.l[data-i="${k}"]`);
    if (el) { el.classList.add('now'); if (Date.now() > userScrollUntil) box.scrollTop = el.offsetTop - box.clientHeight / 2 + el.clientHeight / 2; }
    lastNow = k;
  }
  $$('#mutes li[data-no]').forEach(li => { const m = detail.mutes.find(x => x.no === +li.dataset.no); li.classList.toggle('cur', t >= m.start && t <= m.end); });
});

/* ---------- Codex 即時剩餘額度與詳情彈窗 ---------- */
let lastQuota = null;
function fmtResetDetail(ts) {
  if (!ts) return '尚未開始計算或已重置';
  const d = new Date(ts * 1000);
  const diff = Math.max(0, Math.floor((ts * 1000 - Date.now()) / 60000));
  const abs = d.toLocaleString('zh-TW', { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  if (diff <= 0) return `已於 ${abs} 重置`;
  const days = Math.floor(diff / 1440), hrs = Math.floor((diff % 1440) / 60), mins = diff % 60;
  const rel = days > 0 ? `${days} 天 ${hrs} 小時` : hrs > 0 ? `${hrs} 小時 ${mins} 分` : `${mins} 分鐘`;
  return `重置時間：${abs}（約 ${rel} 後）`;
}
function renderQuota(q) {
  lastQuota = q;
  const el = $('#codexQuota');
  if (!el) return;
  if (!q || !q.ok) {
    el.className = 'quota';
    el.textContent = 'Codex 額度：無法讀取';
    if (!$('#quotaModal').classList.contains('hidden')) renderQuotaModal();
    return;
  }
  const parts = [];
  if (q.five_hr_left != null) parts.push(`5h 剩 ${q.five_hr_left}%`);
  if (q.week_left != null) parts.push(`週剩 ${q.week_left}%`);
  const minLeft = Math.min(q.five_hr_left ?? 100, q.week_left ?? 100);
  el.className = 'quota' + (minLeft <= 5 ? ' low' : minLeft <= 20 ? ' warn' : '');
  el.textContent = `Codex 額度：${parts.join('｜') || '正常'}`;
  if (!$('#quotaModal').classList.contains('hidden')) renderQuotaModal();
}
function renderQuotaModal() {
  const q = lastQuota;
  if (!q || !q.ok) {
    $('#quotaMeta').textContent = '尚未取得即時額度，請確認已登入 Codex 並按「重新整理」。';
    $('#q5Pct').textContent = '—'; $('#q5Bar').style.width = '0%'; $('#q5Reset').textContent = '';
    $('#q7Pct').textContent = '—'; $('#q7Bar').style.width = '0%'; $('#q7Reset').textContent = '';
    $('#qCredit').textContent = '—';
    return;
  }
  const upd = q.updated_at ? new Date(q.updated_at * 1000).toLocaleTimeString('zh-TW') : '剛剛';
  const plan = q.plan ? q.plan.toUpperCase() : 'Codex';
  const tag = q.source === 'live' ? '即時' : '快取';
  $('#quotaMeta').textContent = `方案：${plan}｜來源：${tag}｜更新時間：${upd}`;
  const setWin = (pctEl, barEl, resEl, left, reset) => {
    const v = left ?? 0;
    pctEl.textContent = left != null ? `剩餘 ${v}%` : '—';
    barEl.style.width = `${v}%`;
    barEl.style.background = v <= 5 ? 'var(--mute)' : v <= 20 ? 'var(--warn)' : 'var(--accent)';
    resEl.textContent = fmtResetDetail(reset);
  };
  setWin($('#q5Pct'), $('#q5Bar'), $('#q5Reset'), q.five_hr_left, q.five_hr_reset);
  setWin($('#q7Pct'), $('#q7Bar'), $('#q7Reset'), q.week_left, q.week_reset);
  $('#qCredit').textContent = q.has_credits ? `可用（餘額 ${q.credits_balance || '有'}）` : '目前無額外點數';
}
async function refreshQuota() {
  const btn = $('#quotaRefresh');
  if (btn) { btn.disabled = true; btn.textContent = '更新中…'; }
  try { renderQuota(await invoke('get_codex_quota')); } catch {}
  finally { if (btn) { btn.disabled = false; btn.textContent = '重新整理'; } }
}
listen('quota', e => renderQuota(e.payload));
$('#codexQuota').onclick = () => {
  $('#quotaModal').classList.remove('hidden');
  renderQuotaModal();
  refreshQuota();
};
$('#quotaRefresh').onclick = refreshQuota;
$('#quotaClose').onclick = () => $('#quotaModal').classList.add('hidden');
$('#quotaModal').onclick = ev => { if (ev.target.id === 'quotaModal') $('#quotaModal').classList.add('hidden'); };
$('#quotaOpenWeb').onclick = () => invoke('open_url', { url: 'https://chatgpt.com/codex/settings/usage' });

/* ---------- 麥克風錄音（16kHz 單聲道 WAV → 本地 Whisper 免費轉文字填入輸入框） ---------- */
const MIC_SVG = `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="2" width="6" height="12" rx="3"/><path d="M5 10a7 7 0 0 0 14 0"/><line x1="12" y1="17" x2="12" y2="22"/><line x1="8" y1="22" x2="16" y2="22"/></svg>`;
const STOP_SVG = `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor"><rect x="5" y="5" width="14" height="14" rx="2.5"/></svg>`;
let micState = null;
function encodeWav16k(chunks, srcRate) {
  let len = 0;
  for (const c of chunks) len += c.length;
  const merged = new Float32Array(len);
  let off = 0;
  for (const c of chunks) { merged.set(c, off); off += c.length; }
  const ratio = srcRate / 16000;
  const outLen = Math.max(1, Math.floor(merged.length / ratio));
  const buf = new ArrayBuffer(44 + outLen * 2);
  const v = new DataView(buf);
  const ws = (o, s) => { for (let i = 0; i < s.length; i++) v.setUint8(o + i, s.charCodeAt(i)); };
  ws(0, 'RIFF'); v.setUint32(4, 36 + outLen * 2, true); ws(8, 'WAVE');
  ws(12, 'fmt '); v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, 1, true);
  v.setUint32(24, 16000, true); v.setUint32(28, 32000, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
  ws(36, 'data'); v.setUint32(40, outLen * 2, true);
  for (let i = 0; i < outLen; i++) {
    const s = Math.max(-1, Math.min(1, merged[Math.min(merged.length - 1, Math.floor(i * ratio))]));
    v.setInt16(44 + i * 2, s < 0 ? s * 0x8000 : s * 0x7fff, true);
  }
  return Array.from(new Uint8Array(buf));
}
async function toggleMic(btn, targetInput, onStatus) {
  if (micState) {
    const cur = micState;
    micState = null;
    cur.btn.classList.remove('rec');
    cur.btn.innerHTML = MIC_SVG;
    try { cur.proc.disconnect(); cur.src.disconnect(); cur.ctx.close(); } catch {}
    cur.stream.getTracks().forEach(t => t.stop());
    if (cur.btn !== btn) return toggleMic(btn, targetInput, onStatus);
    cur.onStatus('語音轉文字中…');
    cur.btn.disabled = true;
    try {
      const wav = encodeWav16k(cur.chunks, cur.rate);
      const txt = await invoke('transcribe_voice', { wav });
      if (txt) {
        cur.targetInput.value = (cur.targetInput.value.trim() ? cur.targetInput.value.trim() + ' ' : '') + txt;
        cur.targetInput.focus();
        cur.onStatus('✓ 已轉成文字，請確認內容無誤後再按送出／匯入。');
      } else {
        cur.onStatus('沒有辨識到聲音，請再說一次。');
      }
    } catch (e) {
      cur.onStatus('⚠ ' + e);
    } finally {
      cur.btn.disabled = false;
    }
    return;
  }
  try {
    if (!navigator.mediaDevices?.getUserMedia) throw new Error('此環境不支援麥克風存取');
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    const ctx = new (window.AudioContext || window.webkitAudioContext)();
    const src = ctx.createMediaStreamSource(stream);
    const proc = ctx.createScriptProcessor(4096, 1, 1);
    const chunks = [];
    proc.onaudioprocess = ev => { chunks.push(new Float32Array(ev.inputBuffer.getChannelData(0))); };
    src.connect(proc);
    proc.connect(ctx.destination);
    micState = { btn, targetInput, onStatus, stream, ctx, src, proc, chunks, rate: ctx.sampleRate };
    btn.classList.add('rec');
    btn.innerHTML = STOP_SVG;
    onStatus('錄音中… 講完後再按一下停止錄音');
  } catch (e) {
    onStatus('⚠ 無法開啟麥克風（請在系統設定允許「課堂剪輯」取用麥克風）：' + (e.message || e));
  }
}

/* ---------- 整合更新中心（App 本體 + 四個核心工具） ---------- */
let allUpdates = [];
const activeUpdates = new Map(); // id -> { pct, msg }

function syncHeaderUpdateBtn() {
  const btn = $('#checkUpdate');
  if (!btn) return;
  if (activeUpdates.size > 0) {
    let sum = 0;
    for (const st of activeUpdates.values()) sum += st.pct || 0;
    const pct = Math.max(0, Math.min(100, Math.round(sum / activeUpdates.size)));
    btn.className = 'upd-btn updating';
    btn.style.setProperty('--p', `${pct}%`);
    btn.textContent = `更新中 ${pct}%`;
    return;
  }
  btn.style.removeProperty('--p');
  const cnt = allUpdates.filter(x => x.has_update).length;
  if (cnt > 0) {
    btn.className = 'primary small';
    btn.textContent = `有 ${cnt} 項更新`;
  } else {
    btn.className = 'ghost';
    const appItem = allUpdates.find(x => x.id === 'app');
    btn.textContent = appItem?.current ? `檢查更新 (${appItem.current})` : '檢查更新';
  }
}

async function checkUpdate(silent) {
  const reBtn = $('#updRecheck');
  if (!silent) {
    $('#updateModal').classList.remove('hidden');
    if (allUpdates.length) renderUpdateModal();
    $('#updMeta').textContent = '正在連線 GitHub 與官方載點檢查最新版本…';
    if (reBtn) { reBtn.disabled = true; reBtn.textContent = '檢查中…'; }
  }
  try {
    allUpdates = await invoke('check_all_updates');
    syncHeaderUpdateBtn();
    renderUpdateModal();
  } catch (e) {
    if (!silent) $('#updMeta').textContent = '檢查更新失敗：' + e;
  } finally {
    if (reBtn) { reBtn.disabled = false; reBtn.textContent = '重新檢查'; }
  }
}

function renderUpdateModal() {
  const ul = $('#updList');
  if (!allUpdates.length) {
    ul.innerHTML = '<li class="empty">尚無資料</li>';
    return;
  }
  const cnt = allUpdates.filter(x => x.has_update).length;
  $('#updMeta').textContent = activeUpdates.size > 0
    ? `有 ${activeUpdates.size} 個項目正在背景下載更新（可關閉視窗，主畫面按鈕會同步顯示進度）：`
    : cnt > 0
      ? `發現 ${cnt} 項可用更新，下方標示每個項目的版本變化與更新內容：`
      : 'App 與主要工具皆為最新版本（FFmpeg 等隨時可手動重新下載最新正式版）。';
  ul.innerHTML = allUpdates.map(u => {
    const act = activeUpdates.get(u.id);
    const pct = act ? Math.round(act.pct || 0) : 0;
    const btnLabel = act ? `更新中 ${pct}%` : (u.id === 'app' ? '更新並重啟' : u.has_update ? '更新' : '重裝最新版');
    return `
    <li class="upd-item ${u.has_update ? 'has' : ''}" id="upd-${u.id}">
      <div class="upd-top">
        <div>
          <b>${esc(u.name)}</b>
          <span class="upd-badge ${u.has_update ? 'new' : ''}">${act ? '下載中' : u.has_update ? '有新版' : '最新'}</span>
        </div>
        ${u.can_update ? `<button class="small ${u.has_update ? 'primary' : ''}" data-upd-id="${u.id}" ${act ? 'disabled' : ''}>${btnLabel}</button>` : ''}
      </div>
      <div class="upd-ver">目前：${esc(u.current)} → 最新：${esc(u.latest)}</div>
      <div class="upd-note">${esc(u.notes)}</div>
      <div class="upd-prog ${act ? '' : 'hidden'}"><div class="bar"><i style="width:${pct}%"></i></div><div class="upd-msg muted">${esc(act?.msg || '')}</div></div>
    </li>`;
  }).join('');

  ul.querySelectorAll('button[data-upd-id]').forEach(b => b.onclick = async () => {
    const id = b.dataset.updId;
    if (activeUpdates.has(id)) return;
    const item = allUpdates.find(x => x.id === id);
    if (!item) return;
    if (id === 'app') {
      if (!item.download_url) return alert('此版本尚未附上安裝檔，請稍候雲端編譯完成再試。');
      if (!confirm(`將更新「課堂剪輯」至 ${item.latest} 並自動重新啟動，確定嗎？`)) return;
      activeUpdates.set('app', { pct: 0, msg: '開始下載更新檔…' });
      syncHeaderUpdateBtn(); renderUpdateModal();
      try {
        await invoke('install_update', { downloadUrl: item.download_url });
      } catch (e) {
        activeUpdates.delete('app');
        syncHeaderUpdateBtn(); renderUpdateModal();
        alert('更新失敗：' + e);
      }
      return;
    }
    if (!confirm(`將下載並更新「${item.name}」至 ${item.latest}，確定嗎？`)) return;
    activeUpdates.set(id, { pct: 0, msg: '開始下載…' });
    syncHeaderUpdateBtn(); renderUpdateModal();
    try {
      await invoke('update_tool', { what: id, latest: item.latest });
      activeUpdates.delete(id);
      syncHeaderUpdateBtn();
      await checkUpdate($('#updateModal').classList.contains('hidden'));
    } catch (e) {
      activeUpdates.delete(id);
      syncHeaderUpdateBtn(); renderUpdateModal();
      const li = $(`#upd-${id}`);
      if (li) { li.querySelector('.upd-prog').classList.remove('hidden'); li.querySelector('.upd-msg').textContent = '失敗：' + e; }
    }
  });
}

listen('tool_update', e => {
  const { what, pct, msg } = e.payload;
  activeUpdates.set(what, { pct, msg });
  syncHeaderUpdateBtn();
  const li = $(`#upd-${what}`);
  if (!li) return;
  li.querySelector('.upd-prog').classList.remove('hidden');
  li.querySelector('i').style.width = `${pct}%`;
  li.querySelector('.upd-msg').textContent = msg;
  const b = li.querySelector(`button[data-upd-id="${what}"]`);
  if (b) { b.disabled = true; b.textContent = `更新中 ${Math.round(pct)}%`; }
});

$('#checkUpdate').onclick = () => {
  $('#updateModal').classList.remove('hidden');
  if (allUpdates.length) renderUpdateModal();
  if (activeUpdates.size === 0) checkUpdate(false);
};
$('#updRecheck').onclick = () => checkUpdate(false);
$('#updClose').onclick = () => $('#updateModal').classList.add('hidden');
$('#updateModal').onclick = ev => { if (ev.target.id === 'updateModal') $('#updateModal').classList.add('hidden'); };

/* ---------- 知識庫彈窗 ---------- */
let curKb = { version: 2, rules: [], terms: [], mishears: [], sources: [] };
async function openKbModal() {
  curKb = await invoke('get_kb');
  $('#kbRules').value = (curKb.rules || []).join('\n');
  $('#kbTerms').value = (curKb.terms || []).join('\n');
  $('#kbMishears').value = (curKb.mishears || []).join('\n');
  $('#kbSources').textContent = curKb.sources?.length ? `已收錄來源：${curKb.sources.join('、')}` : '尚未匯入講義 PDF';
  $('#kbStatus').textContent = `目前共 ${curKb.rules?.length || 0} 條規則、${curKb.terms?.length || 0} 個名詞／公式、${curKb.mishears?.length || 0} 條誤辨對照。`;
  $('#kbModal').classList.remove('hidden');
}
$('#openKb').onclick = openKbModal;
$('#kbClose').onclick = () => $('#kbModal').classList.add('hidden');
$('#kbModal').onclick = ev => { if (ev.target.id === 'kbModal') $('#kbModal').classList.add('hidden'); };
$('#kbMic').onclick = () => toggleMic($('#kbMic'), $('#kbVoiceInput'), msg => { $('#kbStatus').textContent = msg; });
$('#kbVoiceImport').onclick = async () => {
  const inp = $('#kbVoiceInput'), btn = $('#kbVoiceImport');
  const text = inp.value.trim();
  if (!text) return;
  btn.disabled = true; inp.disabled = true; btn.textContent = 'AI 整理中…';
  $('#kbStatus').textContent = 'Codex 正在理解你的說明並分類寫入規則、名詞與誤辨對照…';
  try {
    const msg = await invoke('import_text_kb', { text });
    inp.value = '';
    await openKbModal();
    $('#kbStatus').textContent = '✓ ' + msg;
    refreshQuota();
  } catch (e) {
    $('#kbStatus').textContent = '⚠ 匯入失敗：' + e;
  } finally {
    btn.disabled = false; inp.disabled = false; btn.textContent = 'AI 匯入';
  }
};
$('#kbVoiceInput').onkeydown = ev => { if (ev.key === 'Enter' && !ev.isComposing) { ev.preventDefault(); $('#kbVoiceImport').click(); } };
$('#kbSave').onclick = async () => {
  const splitLines = s => s.split(/\r?\n/).map(x => x.trim()).filter(Boolean);
  curKb.rules = splitLines($('#kbRules').value);
  curKb.terms = splitLines($('#kbTerms').value);
  curKb.mishears = splitLines($('#kbMishears').value);
  try {
    await invoke('save_kb', { kb: curKb });
    $('#kbStatus').textContent = `✓ 已儲存（${curKb.rules.length} 條規則、${curKb.terms.length} 個名詞／公式、${curKb.mishears.length} 條誤辨對照）。`;
  } catch (e) { alert('儲存知識庫失敗：' + e); }
};
$('#kbImportPdf').onclick = async () => {
  const path = await invoke('pick_pdf');
  if (!path) return;
  const btn = $('#kbImportPdf');
  btn.disabled = true; btn.textContent = '讀取講義中…';
  $('#kbStatus').textContent = 'Codex 正在閱讀講義 PDF 並整理專有名詞與公式（約 20–60 秒）…';
  try {
    const msg = await invoke('import_pdf_kb', { path });
    await openKbModal();
    $('#kbStatus').textContent = '✓ ' + msg;
    refreshQuota();
  } catch (e) {
    $('#kbStatus').textContent = '⚠ 匯入失敗：' + e;
  } finally {
    btn.disabled = false; btn.textContent = '匯入講義 PDF';
  }
};

/* ---------- 直接跟 Codex 對話改稿 ---------- */
$('#chatMic').onclick = () => toggleMic($('#chatMic'), $('#chatInput'), msg => {
  const rep = $('#chatReply'); rep.classList.remove('hidden'); rep.textContent = msg;
});
async function sendChat() {
  const inp = $('#chatInput'), btn = $('#chatSend'), rep = $('#chatReply');
  const msg = inp.value.trim();
  if (!msg || !sel) return;
  btn.disabled = true; inp.disabled = true;
  rep.classList.remove('hidden');
  rep.textContent = 'Codex 處理中…';
  try {
    await persistMutesIfNeeded();
    const reply = await invoke('chat_codex', { id: sel, message: msg });
    inp.value = '';
    dirtyText = true;
    rep.textContent = 'Codex：' + reply;
    await loadDetail(sel, true);
    refreshQuota();
  } catch (e) {
    rep.textContent = '⚠ ' + e;
  } finally {
    btn.disabled = false; inp.disabled = false; inp.focus();
  }
}
$('#chatSend').onclick = sendChat;
$('#chatInput').onkeydown = ev => { if (ev.key === 'Enter' && !ev.isComposing) { ev.preventDefault(); sendChat(); } };

boot();
