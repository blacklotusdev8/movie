/* Lotus Downloader UI — talks to the Rust engine over the local JSON API. */

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

const state = {
  jobs: [],
  settings: {},
  stats: {},
  dir: "",
  version: "0.3.0",
  nav: "overview",
  tab: "general",
  search: "",
  settingsSearch: "",
  lastRender: "",
};

/* ------------------------------- helpers ------------------------------- */
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({
  "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
}[c]));

function bytes(n) {
  if (!n || n < 1) return "0 ميجابايت";
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)} جيجابايت`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(0)} ميجابايت`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(0)} كيلوبايت`;
  return `${n} بايت`;
}

function bytesPrecise(n) {
  if (!n || n < 1) return "0";
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)} جيجابايت`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(0)} ميجابايت`;
  return `${Math.max(1, Math.round(n / 1e3))} كيلوبايت`;
}

function speed(bps) {
  if (!bps || bps < 1) return "—";
  const mb = bps / 1e6;
  return `${mb >= 10 ? mb.toFixed(1) : mb.toFixed(1)} ميجابايت/ث`;
}

function eta(sec) {
  if (sec == null || !isFinite(sec)) return "—";
  if (sec < 1) return "لحظات";
  if (sec < 60) return `${Math.round(sec)} ثانية`;
  const m = Math.floor(sec / 60);
  if (m < 60) return `${m} دقيقة`;
  const h = Math.floor(m / 60);
  return `${h} ساعة`;
}

function pct(job) {
  if (job.status === "done") return 100;
  if (!job.bytes_total) return 0;
  return Math.min(100, Math.round((job.bytes_done / job.bytes_total) * 100));
}

const ICONS = {
  pause: '<svg viewBox="0 0 24 24"><path d="M9 6v12M15 6v12" stroke="currentColor" stroke-width="2.6" stroke-linecap="round"/></svg>',
  play: '<svg viewBox="0 0 24 24"><path d="M8 5.5l11 6.5-11 6.5z" fill="currentColor"/></svg>',
  check: '<svg viewBox="0 0 24 24"><path d="M6 12.5l4 4L18 7" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  retry: '<svg viewBox="0 0 24 24"><path d="M19 12a7 7 0 10-2.6 5.4M19 6v5h-5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  clock: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 7.5V12l3 1.8" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  bolt: '<svg viewBox="0 0 24 24"><path d="M13 3L6 14h5l-1 7 8-11h-6z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/></svg>',
  layers: '<svg viewBox="0 0 24 24"><path d="M12 4l8 4-8 4-8-4z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/><path d="M4 13l8 4 8-4" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/></svg>',
  file: '<svg viewBox="0 0 24 24"><path d="M7 3.5h6.5L18 8v12.5H7z" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/><path d="M13 3.5V8h5" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/></svg>',
  audio: '<svg viewBox="0 0 24 24"><path d="M9 17V6l9-2v11" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/><circle cx="7" cy="17.5" r="2.4" fill="none" stroke="currentColor" stroke-width="1.9"/><circle cx="16" cy="15.5" r="2.4" fill="none" stroke="currentColor" stroke-width="1.9"/></svg>',
  star: '<svg viewBox="0 0 24 24"><path d="M12 4.5l2.4 4.9 5.4.8-3.9 3.8.9 5.4-4.8-2.5-4.8 2.5.9-5.4L4.2 10.2l5.4-.8z" fill="currentColor"/></svg>',
};

const STATUS_LABEL = {
  queued: "في الانتظار",
  resolving: "قراءة القائمة",
  downloading: "قيد التحميل",
  muxing: "تحويل الملف",
  done: "مكتمل",
  paused: "متوقف",
  error: "خطأ",
  canceled: "ملغى",
};

/* ------------------------------- fetching ------------------------------ */
async function refresh() {
  try {
    const res = await fetch("/api/state", { cache: "no-store" });
    const data = await res.json();
    state.jobs = data.jobs || [];
    state.settings = data.settings || {};
    state.stats = data.stats || {};
    state.dir = data.dir || "";
    state.version = data.version || state.version;
    applyTheme(state.settings.theme || "cream");
    applyAccessibility();
    render();
  } catch (err) {
    /* engine restarting: keep the last frame */
  }
}

async function post(path, body) {
  const res = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  });
  return res.json().catch(() => ({}));
}

/* -------------------------------- theme -------------------------------- */
function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  $$(".swatch").forEach((s) => s.classList.toggle("is-active", s.dataset.theme === theme));
}

function applyAccessibility() {
  const s = state.settings;
  document.documentElement.style.fontSize = `${Math.round(16 * (s.font_scale || 1))}px`;
  document.body.classList.toggle("reduce-motion", !!s.reduce_motion);
  document.body.classList.toggle("reduce-transparency", !!s.reduce_transparency);
}

/* ------------------------------ navigation ----------------------------- */
const VIEWS = {
  overview: { title: "قيد التحميل الآن", kicker: "مساحة هادئة للتحميل", head: "حمّل ما تريد،<br>واتركه يصل.", sub: "روابط بث مباشر، سرعة ثابتة، وملفات مرتّبة — بدون ضجيج." },
  all: { title: "كل التحميلات", kicker: "الأرشيف", head: "كل ملف،<br>في مكانه.", sub: "سجل كامل لكل ما نزّلته، مرتّب بحسب الأحدث." },
  active: { title: "التحميلات النشطة", kicker: "قيد العمل", head: "ما يجري<br>الآن.", sub: "كل عملية تحميل جارية، مع السرعة والوقت المتبقي." },
  done: { title: "المكتملة", kicker: "المكتبة", head: "وصلت<br>بالسلامة.", sub: "ملفات جاهزة في مجلد التنزيلات." },
  scheduled: { title: "المجدولة", kicker: "لاحقًا", head: "في وقت<br>آخر.", sub: "لا شيء مجدول حاليًا — التحميلات تبدأ عند إضافتها." },
  favorites: { title: "المفضلة", kicker: "المختارة", head: "التي<br>تعود إليها.", sub: "الملفات التي علّمتها بنجمة." },
};

function setNav(nav) {
  state.nav = nav;
  const isSettings = nav === "settings";
  $$(".nav-item").forEach((b) => b.classList.toggle("is-active", b.dataset.nav === nav));
  $('[data-screen="downloads"]').hidden = isSettings;
  $('[data-screen="settings"]').hidden = !isSettings;
  if (!isSettings) {
    const view = VIEWS[nav] || VIEWS.overview;
    $("#list-title").textContent = view.title;
    $("#hero-kicker").textContent = view.kicker;
    $("#hero-title").innerHTML = view.head;
    $("#hero-sub").textContent = view.sub;
  }
  render();
}

/* -------------------------------- render ------------------------------- */
function visibleJobs() {
  const q = state.search.trim().toLowerCase();
  let list = state.jobs.slice();
  if (state.nav === "active") list = list.filter((j) => ["downloading", "resolving", "muxing", "queued", "paused"].includes(j.status));
  if (state.nav === "done") list = list.filter((j) => j.status === "done");
  if (state.nav === "favorites") list = list.filter((j) => j.favorite);
  if (state.nav === "scheduled") list = [];
  if (q) list = list.filter((j) => (j.name + " " + j.host).toLowerCase().includes(q));
  return list;
}

function rowHTML(job) {
  const p = pct(job);
  const isActive = ["downloading", "resolving", "muxing"].includes(job.status);
  const playIcon = isActive ? ICONS.pause : job.status === "done" ? ICONS.check : ICONS.play;
  const kindClass = job.name.match(/\.(mp3|m4a|aac)$/i) ? "kind-audio" : "";
  const meta = [];
  if (job.status === "downloading") {
    meta.push(`<span>${ICONS.clock}${esc(eta(job.eta_secs))} متبقية</span>`);
    meta.push(`<span>${ICONS.bolt}${esc(speed(job.speed_bps))}</span>`);
    meta.push(`<span>${ICONS.layers}${job.segments_done}/${job.segments_total} مقطع</span>`);
  } else if (job.status === "done") {
    meta.push(`<span>${ICONS.clock}${esc(STATUS_LABEL.done)}</span>`);
    if (job.quality) meta.push(`<span>${esc(job.quality)}</span>`);
    if (job.output) meta.push(`<span class="row-note">${esc(job.output.split(/[\\/]/).pop())}</span>`);
  } else if (job.status === "paused") {
    meta.push(`<span>${ICONS.clock}متوقف عند ${p}%</span>`);
    meta.push(`<span>${esc(bytes(job.bytes_done))} من ${esc(bytes(job.bytes_total))}</span>`);
  } else if (job.status === "error") {
    meta.push(`<span class="row-note">${esc(job.error || "فشل التحميل")}</span>`);
  } else {
    meta.push(`<span>${esc(STATUS_LABEL[job.status] || job.status)}</span>`);
  }
  if (job.note) meta.push(`<span class="row-note">${esc(job.note)}</span>`);
  const sizeLine = job.bytes_total
    ? `${esc(bytesPrecise(job.bytes_done))} من ${esc(bytesPrecise(job.bytes_total))} — ${p}%`
    : esc(bytes(job.bytes_done));

  return `
  <article class="row is-${esc(job.status)}" data-id="${esc(job.id)}">
    <button class="play" data-act="toggle" aria-label="تشغيل/إيقاف">${playIcon}</button>
    <div class="row-main">
      <div class="row-head">
        <span class="row-name">${esc(job.name)}</span>
        <span class="row-host">${esc(job.host)}</span>
        <span class="row-size">${sizeLine}</span>
      </div>
      <div class="bar"><i style="width:${p}%"></i></div>
      <div class="row-meta">${meta.join("")}</div>
    </div>
    <button class="tile ${kindClass}" data-act="favorite" aria-label="مفضلة">${job.favorite ? ICONS.star : ICONS.file}</button>
  </article>`;
}

function render() {
  const list = visibleJobs();
  const signature = JSON.stringify([state.nav, state.search, list.map((j) => [j.id, j.status, pct(j), j.speed_bps | 0, j.favorite, j.segments_done])]);
  if (signature !== state.lastRender) {
    state.lastRender = signature;
    $("#rows").innerHTML = list.map(rowHTML).join("");
    $("#empty").hidden = list.length > 0;
  }

  const active = state.jobs.filter((j) => ["downloading", "resolving", "muxing"].includes(j.status)).length;
  $("#nav-active").textContent = String(active);
  if (state.nav === "overview") {
    $("#list-title").textContent = active > 0 ? "قيد التحميل الآن" : "آخر التحميلات";
  }
  $("#count-label").textContent = `${active} تحميلات نشطة`;

  const s = state.stats;
  const quota = s.quota_bytes || 0;
  const used = s.used_bytes || 0;
  $("#storage-used").textContent = (used / 1e9).toFixed(used > 1e9 ? 1 : 2);
  $("#storage-total").textContent = Math.round(quota / 1e9) || 512;
  const ratio = quota ? Math.min(1, used / quota) : 0;
  $("#storage-fill").style.width = `${Math.max(2, ratio * 100)}%`;
  $("#storage-ring").style.strokeDashoffset = `${94.2 * (1 - Math.max(0.02, ratio))}`;

  $("#stat-free").textContent = bytes(Math.max(0, quota - used)).replace("جيجابايت", "جيجابايت");
  const files = s.library_files || 0;
  $("#stat-library").textContent = files === 1 ? "ملف واحد" : `${files} ملفات`;
  $("#stat-today").textContent = bytes(s.today_bytes || 0);
  $("#stat-speed").textContent = speed(s.speed_bps || 0);
  $("#version").textContent = state.version;

  const settingsSig = JSON.stringify(state.settings);
  if (settingsSig !== state.lastSettings) {
    state.lastSettings = settingsSig;
    renderSettings();
  }
}

/* ------------------------------- settings ------------------------------ */
const SETTING_TABS = {
  general: () => [
    { type: "toggle", key: "auto_start", label: "بدء التحميل تلقائيًا", desc: "يبدأ التحميل فور إضافة الرابط، بدلًا من انتظار تأكيد." },
    { type: "toggle", key: "notify", label: "إشعار عند اكتمال التحميل", desc: "تنبيه داخل البرنامج عند وصول الملف." },
    { type: "select", key: "language", label: "لغة الواجهة", desc: "العربية هي الافتراضية، والاتجاه من اليمين إلى اليسار.", options: [["ar", "العربية"], ["en", "English"]] },
    { type: "info", label: "مجلد التنزيلات", desc: state.dir, action: "open-folder", actionLabel: "فتح المجلد" },
  ],
  downloads: () => [
    { type: "select", key: "concurrency", label: "الاتصالات المتوازية", desc: "عدد المقاطع التي تُحمّل في وقت واحد. أكثر = أسرع، وأثقل على الشبكة.", options: [[2, "2"], [4, "4"], [8, "8"], [16, "16"]] },
    { type: "toggle", key: "auto_mux", label: "تحويل إلى MP4 تلقائيًا", desc: "يجمع المقاطع في ملف MP4 واحد بعد انتهاء التحميل." },
    { type: "toggle", key: "keep_parts", label: "الاحتفاظ بالمقاطع المؤقتة", desc: "يبقي ملفات المقاطع بعد الدمج، للاستئناف أو الفحص." },
    { type: "select", key: "sort", label: "ترتيب القائمة", desc: "الترتيب الافتراضي لعرض التحميلات.", options: [["recent", "الأحدث"], ["name", "الاسم"], ["size", "الحجم"]] },
  ],
  network: () => [
    { type: "select", key: "speed_limit", label: "حد السرعة", desc: "سقف تقريبي للسرعة لكل تحميل. صفر يعني بلا حد.", options: [[0, "بلا حد"], [5, "5 ميجابايت/ث"], [10, "10 ميجابايت/ث"], [20, "20 ميجابايت/ث"]] },
    { type: "info", label: "بروتوكول النقل", desc: "HTTP/2 عبر TLS (rustls) — بدون مكتبات نظام خارجية." },
    { type: "info", label: "المصدر المقبول", desc: "روابط .m3u8 مباشرة فقط (HLS)، مع دعم AES-128 وfMP4." },
  ],
  appearance: () => [
    { type: "swatches", key: "theme", label: "الثيم", desc: "خمس لوحات فوق تخطيط واحد. اللون المميز فقط يتغيّر." },
    { type: "toggle", key: "save_thumbnails", label: "حفظ صورة مصغّرة", desc: "يحفظ إطارًا من كل ملف مكتمل لعرضه في القائمة." },
  ],
  access: () => [
    { type: "select", key: "font_scale", label: "حجم الخط", desc: "يضبط مقياس النص في كل الواجهة.", options: [[0.9, "صغير"], [1, "عادي"], [1.1, "كبير"], [1.2, "أكبر"]] },
    { type: "toggle", key: "reduce_motion", label: "تقليل الحركة", desc: "يوقف حركة الرسوم والانتقالات." },
    { type: "toggle", key: "reduce_transparency", label: "تقليل الشفافية", desc: "يجعل الخلفيات معتمة بدلًا من شبه الشفافة." },
  ],
  advanced: () => [
    { type: "info", label: "المحرك", desc: "HLS نقي بلغة Rust — تحليل القائمة، تحميل متوازٍ، دمج MP4 بدون أدوات خارجية." },
    { type: "info", label: "الإصدار", desc: `Lotus Downloader ${state.version}` },
    { type: "info", label: "مدة التشغيل", desc: `${Math.round((state.stats.uptime_secs || 0) / 60)} دقيقة` },
    { type: "info", label: "مجلد العمل", desc: state.dir },
  ],
  about: () => [
    { type: "info", label: "Lotus Downloader", desc: "مدير تحميل عربي لروابط البث المباشر. يقرأ قائمة .m3u8، ينزّل مقاطعها، ويجمعها في ملف واحد." },
    { type: "info", label: "الترخيص", desc: "MIT — الاستخدام على مسؤولية المستخدم، وليست هذه الأداة موجهة لأي موقع بعينه." },
    { type: "info", label: "الإصدار", desc: `Lotus Downloader ${state.version}` },
  ],
};

const THEMES = [
  ["cream", "#0d5c45", "#f2ece0"],
  ["charcoal", "#ff7a33", "#131416"],
  ["tan", "#9a5427", "#e9dcc6"],
  ["slate", "#2563eb", "#eef2f6"],
  ["lilac", "#6d3fd1", "#efe9f7"],
];

function settingHTML(row) {
  const value = state.settings[row.key];
  let control = "";
  if (row.type === "toggle") {
    control = `<button class="toggle ${value ? "on" : ""}" data-setting="${row.key}" data-kind="bool" aria-pressed="${!!value}"></button>`;
  } else if (row.type === "select") {
    const opts = row.options.map(([v, label]) =>
      `<option value="${esc(v)}" ${String(v) === String(value) ? "selected" : ""}>${esc(label)}</option>`).join("");
    control = `<select class="select" data-setting="${row.key}" data-kind="select">${opts}</select>`;
  } else if (row.type === "swatches") {
    control = `<div class="theme-swatches">${THEMES.map(([name, accent, bg]) =>
      `<button class="swatch ${state.settings.theme === name ? "is-active" : ""}" data-theme="${name}"
        style="background:linear-gradient(135deg, ${bg} 45%, ${accent} 55%)" aria-label="${name}"></button>`).join("")}</div>`;
  } else if (row.type === "info") {
    control = row.action
      ? `<button class="btn btn-ghost small" data-action="${row.action}">${esc(row.actionLabel)}</button>`
      : "";
  }
  return `<div class="setting-row">
    <div class="setting-text">
      <div class="setting-label">${esc(row.label)}</div>
      <div class="setting-desc">${esc(row.desc || "")}</div>
    </div>
    ${control}
  </div>`;
}

function renderSettings() {
  const q = state.settingsSearch.trim().toLowerCase();
  const rows = (SETTING_TABS[state.tab] || SETTING_TABS.general)();
  const filtered = q
    ? rows.filter((r) => (r.label + " " + (r.desc || "")).toLowerCase().includes(q))
    : rows;
  $("#settings-body").innerHTML = filtered.length
    ? filtered.map(settingHTML).join("")
    : `<div class="setting-row"><div class="setting-text"><div class="setting-desc">لا إعدادات تطابق بحثك.</div></div></div>`;
}

async function saveSetting(key, value) {
  const patch = {};
  patch[key] = value;
  const data = await post("/api/settings", patch);
  if (data.settings) state.settings = data.settings;
  applyTheme(state.settings.theme);
  applyAccessibility();
  renderSettings();
}

/* -------------------------------- modal -------------------------------- */
let probeTimer = null;

function openModal() {
  $("#modal").hidden = false;
  $("#probe").hidden = true;
  $("#modal-error").hidden = true;
  $("#url-input").value = "";
  setTimeout(() => $("#url-input").focus(), 40);
}

function closeModal() {
  $("#modal").hidden = true;
}

async function runProbe() {
  const url = $("#url-input").value.trim();
  const box = $("#probe");
  if (!url) { box.hidden = true; return; }
  box.hidden = false;
  box.textContent = "جاري قراءة القائمة…";
  try {
    const res = await fetch(`/api/probe?url=${encodeURIComponent(url)}`, { cache: "no-store" });
    const data = await res.json();
    if (data.ok) {
      const p = data.probe;
      const mins = Math.round(p.duration_secs / 60);
      box.textContent = `قائمة صالحة — ${p.segments} مقطع، ${mins} دقيقة، ${p.quality}${p.encrypted ? "، مشفّرة AES-128" : ""}`;
    } else {
      box.textContent = data.error || "تعذّرت قراءة القائمة";
    }
  } catch (e) {
    box.textContent = "تعذّر الوصول إلى الرابط";
  }
}

async function startDownload() {
  const url = $("#url-input").value.trim();
  const err = $("#modal-error");
  err.hidden = true;
  if (!url) {
    err.hidden = false;
    err.textContent = "الصق رابط .m3u8 أولًا.";
    return;
  }
  const data = await post("/api/jobs", { url });
  if (data.error) {
    err.hidden = false;
    err.textContent = data.error;
    return;
  }
  closeModal();
  state.lastRender = "";
  refresh();
}

/* ------------------------------- wiring -------------------------------- */
function wire() {
  $$(".nav-item").forEach((btn) => btn.addEventListener("click", () => setNav(btn.dataset.nav)));

  $("#search").addEventListener("input", (e) => {
    state.search = e.target.value;
    render();
  });
  $("#settings-search").addEventListener("input", (e) => {
    state.settingsSearch = e.target.value;
    renderSettings();
  });

  $$(".tab").forEach((tab) => tab.addEventListener("click", () => {
    state.tab = tab.dataset.tab;
    $$(".tab").forEach((t) => t.classList.toggle("is-active", t === tab));
    renderSettings();
  }));

  $("#settings-body").addEventListener("click", async (e) => {
    const toggle = e.target.closest("[data-setting][data-kind=bool]");
    if (toggle) {
      const key = toggle.dataset.setting;
      await saveSetting(key, !state.settings[key]);
      return;
    }
    const action = e.target.closest("[data-action]");
    if (action && action.dataset.action === "open-folder") {
      await post("/api/open-folder", {});
      return;
    }
    const swatch = e.target.closest(".swatch");
    if (swatch) await saveSetting("theme", swatch.dataset.theme);
  });
  $("#settings-body").addEventListener("change", async (e) => {
    const sel = e.target.closest("select[data-setting]");
    if (!sel) return;
    const key = sel.dataset.setting;
    const raw = sel.value;
    const num = Number(raw);
    await saveSetting(key, Number.isNaN(num) || raw === "" ? raw : num);
  });

  $("#restore-defaults").addEventListener("click", async () => {
    await post("/api/settings", {
      theme: "cream", concurrency: 8, quota_gb: 512, keep_parts: false, auto_mux: true,
      notify: true, auto_start: true, speed_limit: 0, language: "ar", font_scale: 1,
      reduce_motion: false, reduce_transparency: false, save_thumbnails: true, sort: "recent",
    });
    refresh();
  });

  $("#rows").addEventListener("click", async (e) => {
    const row = e.target.closest(".row");
    if (!row) return;
    const id = row.dataset.id;
    const job = state.jobs.find((j) => j.id === id);
    if (!job) return;
    const act = e.target.closest("[data-act]");
    if (!act) return;
    if (act.dataset.act === "favorite") {
      await post(`/api/jobs/${id}/favorite`, {});
    } else if (act.dataset.act === "toggle") {
      if (["downloading", "resolving", "muxing", "queued"].includes(job.status)) {
        await post(`/api/jobs/${id}/pause`, {});
      } else if (job.status === "paused") {
        await post(`/api/jobs/${id}/resume`, {});
      } else if (job.status === "error") {
        await post(`/api/jobs/${id}/retry`, {});
      }
    }
    state.lastRender = "";
    refresh();
  });

  $("#new-download").addEventListener("click", openModal);
  $("#empty-add").addEventListener("click", openModal);
  $("#modal-close").addEventListener("click", closeModal);
  $("#modal-cancel").addEventListener("click", closeModal);
  $("#modal").addEventListener("click", (e) => { if (e.target.id === "modal") closeModal(); });
  $("#modal-start").addEventListener("click", startDownload);
  $("#open-folder").addEventListener("click", () => post("/api/open-folder", {}));

  $("#paste-btn").addEventListener("click", async () => {
    try {
      const text = await navigator.clipboard.readText();
      if (text) {
        $("#url-input").value = text.trim();
        runProbe();
      }
    } catch (e) {
      $("#url-input").focus();
    }
  });
  $("#url-input").addEventListener("input", () => {
    clearTimeout(probeTimer);
    probeTimer = setTimeout(runProbe, 550);
  });
  $("#url-input").addEventListener("keydown", (e) => { if (e.key === "Enter") startDownload(); });
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") closeModal(); });
  window.addEventListener("resize", () => { state.lastRender = ""; render(); });
}

wire();
renderSettings();
if (location.hash.startsWith("#settings")) {
  const tab = location.hash.split("/")[1];
  if (tab) {
    state.tab = tab;
    $$(".tab").forEach((t) => t.classList.toggle("is-active", t.dataset.tab === tab));
  }
  setNav("settings");
}
if (location.hash.startsWith("#new")) {
  setTimeout(() => {
    openModal();
    const q = location.hash.split("?")[1];
    if (q) {
      $("#url-input").value = decodeURIComponent(q);
      runProbe();
    }
  }, 250);
}
refresh();
setInterval(refresh, 900);
