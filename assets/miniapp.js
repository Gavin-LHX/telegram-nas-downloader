(() => {
  "use strict";

  const tg = window.Telegram && window.Telegram.WebApp ? window.Telegram.WebApp : null;
  const $ = (id) => document.getElementById(id);

  const state = {
    tab: "home",
    authToken: "",
    tgUser: null,
    overview: null,
    config: null,
    dialogs: [],
    savedChats: [],
    draftChats: [],
    chatsInit: false,
    dialogType: "all",
    dialogSearch: "",
    dl: { items: [], total: 0, limit: 20, offset: 0, status: "", search: "" },
    logs: [],
    sse: null,
  };

  function haptic(kind = "light") {
    try {
      if (!tg || !tg.HapticFeedback) return;
      if (kind === "success" || kind === "error" || kind === "warning") {
        tg.HapticFeedback.notificationOccurred(kind);
      } else {
        tg.HapticFeedback.impactOccurred(kind);
      }
    } catch (_) {}
  }

  function escapeHtml(v) {
    return String(v ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatBytes(bytes) {
    const val = Number(bytes || 0);
    if (!Number.isFinite(val) || val <= 0) return "0 B";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let n = val;
    let i = 0;
    while (n >= 1024 && i < units.length - 1) {
      n /= 1024;
      i += 1;
    }
    return i === 0 ? `${Math.round(n)} B` : `${n.toFixed(n >= 100 ? 0 : 1)} ${units[i]}`;
  }

  function formatSpeed(bps) {
    const v = Number(bps || 0);
    return v > 0 ? `${formatBytes(v)}/s` : "0 B/s";
  }

  function formatMb(bytes) {
    const v = Number(bytes);
    if (!Number.isFinite(v) || v < 0) return "-";
    return `${(v / 1048576).toFixed(1)} MB`;
  }

  function toast(msg, tone = "info") {
    const el = document.createElement("div");
    el.className = `ma-toast ${tone}`;
    el.textContent = msg;
    $("ma-toasts").appendChild(el);
    setTimeout(() => el.remove(), 3000);
  }

  function statusBadge(status) {
    const map = {
      done: ["已完成", "success"],
      downloading: ["下载中", "info"],
      failed: ["失败", "danger"],
      duplicate: ["重复", "muted"],
      skipped: ["跳过", "warning"],
    };
    const [label, cls] = map[status] || [status, "muted"];
    return `<span class="ma-badge ${cls}">${escapeHtml(label)}</span>`;
  }

  function avatarColor(seed) {
    const palette = ["#0284c7", "#2563eb", "#7c3aed", "#059669", "#d97706", "#db2777"];
    let h = 0;
    for (const c of String(seed || "")) h = (h * 31 + c.charCodeAt(0)) >>> 0;
    return palette[h % palette.length];
  }

  function withAuthQuery(url) {
    if (!state.authToken) return url;
    const sep = url.includes("?") ? "&" : "?";
    return `${url}${sep}auth_token=${encodeURIComponent(state.authToken)}`;
  }

  async function api(path, options = {}) {
    const headers = { ...(options.headers || {}) };
    if (state.authToken) headers["X-Auth-Token"] = state.authToken;
    const init = { credentials: "same-origin", ...options, headers };
    if (init.body && typeof init.body === "object") {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(init.body);
    }
    const resp = await fetch(path, init);
    const ct = resp.headers.get("content-type") || "";
    const data = ct.includes("application/json") ? await resp.json() : await resp.text();
    if (!resp.ok) {
      throw new Error(typeof data === "object" && data?.detail ? data.detail : `请求失败 (${resp.status})`);
    }
    return data;
  }

  // ==================== TELEGRAM SDK & AUTH ====================

  function initTelegramTheme() {
    if (!tg) return;
    try {
      tg.ready();
      tg.expand();
      const scheme = tg.colorScheme === "light" ? "light" : "dark";
      document.documentElement.setAttribute("data-theme", scheme);
      if (tg.themeParams) {
        const root = document.documentElement.style;
        if (tg.themeParams.bg_color) root.setProperty("--tg-theme-bg-color", tg.themeParams.bg_color);
        if (tg.themeParams.secondary_bg_color) root.setProperty("--tg-theme-secondary-bg-color", tg.themeParams.secondary_bg_color);
        if (tg.themeParams.text_color) root.setProperty("--tg-theme-text-color", tg.themeParams.text_color);
        if (tg.themeParams.hint_color) root.setProperty("--tg-theme-hint-color", tg.themeParams.hint_color);
        if (tg.themeParams.button_color) root.setProperty("--tg-theme-button-color", tg.themeParams.button_color);
        if (tg.themeParams.button_text_color) root.setProperty("--tg-theme-button-text-color", tg.themeParams.button_text_color);
      }
    } catch (_) {}
  }

  function showGate(message, { showPassword = false, error = "", showRetry = false } = {}) {
    $("ma-app").classList.add("hidden");
    $("ma-gate").classList.remove("hidden");
    $("ma-gate-message").textContent = message;
    $("ma-password-form").classList.toggle("hidden", !showPassword);
    $("ma-retry-auth-btn").classList.toggle("hidden", !showRetry);
    const errEl = $("ma-gate-error");
    errEl.textContent = error;
    errEl.classList.toggle("hidden", !error);
  }

  function showApp() {
    $("ma-gate").classList.add("hidden");
    $("ma-app").classList.remove("hidden");
  }

  async function authenticate() {
    const initData = tg && tg.initData ? tg.initData : "";
    if (initData) {
      showGate("正在校验 Telegram Mini App 身份...");
      try {
        const res = await api("/api/miniapp/auth", {
          method: "POST",
          body: { init_data: initData },
        });
        state.authToken = res.token || "";
        state.tgUser = res.user || null;
        enterApp();
        return;
      } catch (err) {
        haptic("error");
        showGate("Telegram 身份校验未通过", { error: err.message, showRetry: true });
        return;
      }
    }

    // Outside Telegram (browser preview / direct mobile browser)
    try {
      const auth = await api("/api/auth/status");
      if (!auth.auth_enabled || auth.authenticated) {
        enterApp();
      } else {
        showGate("当前在普通浏览器中打开，请输入 WebUI 访问密码（从 Telegram 内打开可自动免密登录）。", {
          showPassword: true,
        });
      }
    } catch (err) {
      showGate("无法连接服务", { error: err.message, showRetry: true });
    }
  }

  async function enterApp() {
    showApp();
    await loadOverview();
    connectSSE();
  }

  // ==================== SSE ====================

  function connectSSE() {
    if (state.sse) state.sse.close();
    const es = new EventSource(withAuthQuery("/api/events"));
    state.sse = es;

    es.onopen = () => {
      const pill = $("ma-live-pill");
      pill.classList.remove("err");
      pill.classList.add("ok");
      $("ma-live-text").textContent = "实时";
    };
    es.onerror = () => {
      const pill = $("ma-live-pill");
      pill.classList.remove("ok");
      pill.classList.add("err");
      $("ma-live-text").textContent = "重连";
    };
    es.addEventListener("snapshot", (ev) => {
      try {
        state.overview = JSON.parse(ev.data);
        renderOverview();
      } catch (_) {}
    });
    es.addEventListener("status", (ev) => {
      try {
        if (state.overview) {
          state.overview.status = JSON.parse(ev.data);
          renderOverview();
        }
      } catch (_) {}
    });
    es.addEventListener("progress", (ev) => {
      try {
        const d = JSON.parse(ev.data);
        if (state.overview && state.overview.status) {
          const active = d.active || [];
          state.overview.status.active_downloads = active;
          state.overview.status.active_count = active.length;
          state.overview.status.total_speed_bps = active.reduce((a, b) => a + Number(b.speed_bps || 0), 0);
          renderHome();
        }
      } catch (_) {}
    });
    es.addEventListener("stats", (ev) => {
      try {
        if (state.overview) {
          state.overview.stats = JSON.parse(ev.data);
          renderHome();
        }
      } catch (_) {}
    });
    es.addEventListener("download", () => {
      if (state.tab === "downloads") loadDownloads();
    });
    es.addEventListener("log", (ev) => {
      try {
        state.logs.push(JSON.parse(ev.data));
        if (state.logs.length > 100) state.logs.shift();
        if (state.tab === "bot") renderLogs();
      } catch (_) {}
    });
  }

  // ==================== NAVIGATION ====================

  function switchTab(tab) {
    haptic("light");
    state.tab = tab;
    document.querySelectorAll(".ma-tab-btn").forEach((b) => b.classList.toggle("active", b.dataset.tab === tab));
    document.querySelectorAll(".ma-tab").forEach((s) => s.classList.toggle("active", s.id === `tab-${tab}`));
    if (tab === "home") loadOverview();
    if (tab === "chats") loadChats();
    if (tab === "downloads") loadDownloads();
    if (tab === "bot") loadBotTab();
  }

  // ==================== HOME / OVERVIEW ====================

  async function loadOverview() {
    try {
      state.overview = await api("/api/overview");
      renderOverview();
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function renderOverview() {
    if (!state.overview) return;
    renderHome();
    if (state.tab === "bot") renderBotStatus();
  }

  function renderHome() {
    const { status: st, stats, disk } = state.overview;
    const counts = stats.counts || {};

    if (state.tgUser) {
      $("ma-user-sub").textContent = state.tgUser.username ? `@${state.tgUser.username}` : state.tgUser.first_name || "Mini App";
    } else if (st.me) {
      $("ma-user-sub").textContent = st.me.username ? `@${st.me.username}` : st.me.display_name;
    } else {
      $("ma-user-sub").textContent = "NAS 视频归档助手";
    }

    const listenerBtn = $("ma-listener-btn");
    const bfBtn = $("ma-open-backfill-btn");
    if (st.connection_state === "authorized") {
      listenerBtn.disabled = false;
      bfBtn.disabled = false;
      if (st.listener_state === "listening") {
        $("ma-hero-state").textContent = "实时监听中";
        $("ma-hero-detail").textContent = `正在监听 ${st.resolved_chats.length || st.configured_chats_count} 个频道 · ${st.workers} 并发`;
        listenerBtn.textContent = "暂停监听";
        listenerBtn.dataset.action = "stop";
      } else {
        $("ma-hero-state").textContent = st.listener_state === "error" ? "监听异常" : "监听已暂停";
        $("ma-hero-detail").textContent = st.listener_error || `已配置 ${st.configured_chats_count} 个频道`;
        listenerBtn.textContent = "启动监听";
        listenerBtn.dataset.action = "start";
      }
    } else {
      listenerBtn.disabled = true;
      bfBtn.disabled = true;
      $("ma-hero-state").textContent = st.connection_state === "unconfigured" ? "待配置 API 凭据" : "待登录个人账号";
      $("ma-hero-detail").textContent = st.connection_error || "请在桌面 WebUI 完成初始配置与登录";
    }

    $("ma-speed-pill").textContent = formatSpeed(st.total_speed_bps || 0);

    const lowSpace = Boolean(st.disk_low_space);
    const diskFill = $("ma-disk-fill");
    diskFill.classList.remove("warn", "danger");
    if (disk && disk.total_bytes > 0) {
      $("ma-disk-text").textContent = `${formatBytes(disk.free_bytes)} / ${formatBytes(disk.total_bytes)}${lowSpace ? " · 空间不足" : ""}`;
      diskFill.style.width = `${Math.min(100, disk.used_percent)}%`;
      if (lowSpace || disk.used_percent >= 90) diskFill.classList.add("danger");
      else if (disk.used_percent >= 75) diskFill.classList.add("warn");
    } else {
      $("ma-disk-text").textContent = "-";
    }

    // Memory pill
    const mem = st.memory;
    if (mem) {
      $("ma-mem-pill").textContent = `RSS ${formatMb(mem.rss_bytes)}`;
      $("ma-mem-peak").textContent = mem.hwm_bytes ? `峰值 ${formatMb(mem.hwm_bytes)}` : "";
    } else {
      $("ma-mem-pill").textContent = "RSS --";
      $("ma-mem-peak").textContent = "";
    }

    // Backfill card
    const bf = st.backfill || {};
    const bfCard = $("ma-backfill-card");
    if (bf.running || bf.finished_at) {
      bfCard.classList.remove("hidden");
      const p = bf.progress || {};
      $("ma-bf-badge").textContent = bf.running ? "运行中" : p.cancelled ? "已停止" : "已完成";
      $("ma-bf-stop-btn").classList.toggle("hidden", !bf.running);
      $("ma-bf-summary").textContent = `频道 ${p.completed_chats || 0}/${p.total_chats || 0} · 已扫 ${p.messages_scanned || 0} · 新下 ${p.downloaded || 0} · 失败 ${p.failed || 0}`;
    } else {
      bfCard.classList.add("hidden");
    }

    // Active downloads
    const active = st.active_downloads || [];
    $("ma-active-badge").textContent = `${active.length}`;
    const limitMbps = Number(st.speed_limit_mbps || 0);
    const limitBadge = $("ma-limit-badge");
    if (limitMbps > 0) {
      limitBadge.textContent = `限速 ${limitMbps} MB/s`;
      limitBadge.classList.remove("hidden");
    } else {
      limitBadge.classList.add("hidden");
    }
    const activeEl = $("ma-active-list");
    if (!active.length) {
      activeEl.innerHTML = `<div class="ma-empty">当前没有正在下载的视频</div>`;
    } else {
      activeEl.innerHTML = active
        .map((it) => {
          const taskId = it.task_id || it.key || `${it.chat_id}:${it.message_id}`;
          const rawPct = Number(it.percent || 0);
          const pct = Number.isFinite(rawPct) ? Math.max(0, Math.min(100, rawPct)) : 0;
          return `
          <div class="ma-active-item">
            <div class="ma-active-top">
              <div class="ma-item-title">${escapeHtml(it.filename)}</div>
              <button type="button" class="ma-btn ma-btn-danger ma-btn-xs ma-active-cancel" data-task-id="${escapeHtml(taskId)}">取消</button>
            </div>
            <div class="ma-track"><div class="ma-fill" style="width:${pct}%"></div></div>
            <div class="ma-item-meta">
              <span>${formatBytes(it.received_bytes)} / ${it.total_bytes ? formatBytes(it.total_bytes) : "--"} (${pct}%)</span>
              <span>${formatSpeed(it.speed_bps)}</span>
            </div>
          </div>`;
        })
        .join("");
    }

    // KPIs
    $("ma-kpi-done").textContent = String(counts.done || 0);
    $("ma-kpi-bytes").textContent = formatBytes(stats.total_done_bytes || 0);
    $("ma-kpi-failed").textContent = String(counts.failed || 0);
    $("ma-kpi-24h").textContent = `+${stats.recent_24h_count || 0}`;
  }

  // ==================== CHATS ====================

  function chatKey(v) {
    if (typeof v === "number") return `int:${v}`;
    const s = String(v).trim();
    return /^-?\d+$/.test(s) ? `int:${Number(s)}` : `str:${s.toLowerCase().replace(/^@/, "")}`;
  }

  function chatsDirty() {
    const a = state.savedChats.map(chatKey).sort().join("|");
    const b = state.draftChats.map(chatKey).sort().join("|");
    return a !== b;
  }

  async function loadChats(refresh = false) {
    try {
      const wasDirty = state.chatsInit && chatsDirty();
      const cfg = await api("/api/config");
      state.config = cfg;
      state.savedChats = [...(cfg.download.chats || [])];
      if (!wasDirty || refresh) state.draftChats = [...state.savedChats];
      state.chatsInit = true;
      renderChatsChips();
      updateChatsBar();
    } catch (err) {
      toast(err.message, "error");
    }

    if (state.overview?.status?.connection_state === "authorized") {
      try {
        const d = await api(`/api/telegram/dialogs?refresh=${refresh ? "true" : "false"}&limit=200`);
        state.dialogs = d.items || [];
      } catch (err) {
        toast(err.message, "error");
      }
    }
    renderDialogs();
  }

  function updateChatsBar() {
    const dirty = chatsDirty();
    $("ma-chats-dirty").classList.toggle("hidden", !dirty);
    $("ma-chats-dirty-text").textContent = `已选 ${state.draftChats.length} 个频道（未保存）`;
  }

  function renderChatsChips() {
    const el = $("ma-watched-chips");
    if (!state.draftChats.length) {
      el.innerHTML = `<span class="ma-muted ma-xs">暂无监听频道</span>`;
      return;
    }
    el.innerHTML = state.draftChats
      .map(
        (c, i) => `
      <span class="ma-chip">
        <span>${escapeHtml(String(c))}</span>
        <button type="button" data-rm="${i}">×</button>
      </span>`
      )
      .join("");
  }

  function renderDialogs() {
    const el = $("ma-dialogs-list");
    if (state.overview?.status?.connection_state !== "authorized") {
      el.innerHTML = `<div class="ma-empty">请先在桌面 WebUI 登录个人 Telegram 账号，再加载完整会话列表；你仍可在上方手动添加频道 ID。</div>`;
      return;
    }
    const keys = new Set(state.draftChats.map(chatKey));
    const q = state.dialogSearch.trim().toLowerCase();
    const list = state.dialogs.filter((d) => {
      const watched = keys.has(chatKey(d.id)) || (d.username && keys.has(chatKey(d.username)));
      if (state.dialogType === "watched" && !watched) return false;
      if (!["all", "watched"].includes(state.dialogType) && d.type !== state.dialogType) return false;
      if (q && !`${d.name} ${d.username} ${d.id}`.toLowerCase().includes(q)) return false;
      return true;
    });
    if (!list.length) {
      el.innerHTML = `<div class="ma-empty">没有匹配的群组或频道</div>`;
      return;
    }
    el.innerHTML = list
      .map((d) => {
        const watched = keys.has(chatKey(d.id)) || (d.username && keys.has(chatKey(d.username)));
        return `
          <div class="ma-dialog-row">
            <div class="ma-avatar" style="background:${avatarColor(d.id)}">${escapeHtml((d.name || "?").slice(0, 1).toUpperCase())}</div>
            <div class="ma-dialog-info">
              <div class="ma-item-title">${escapeHtml(d.name)}</div>
              <div class="ma-muted ma-xs tabular">${escapeHtml(d.username || String(d.id))}</div>
            </div>
            <input type="checkbox" class="ma-switch ma-dialog-sw" data-id="${d.id}" data-uname="${escapeHtml(d.username || "")}" ${watched ? "checked" : ""} />
          </div>`;
      })
      .join("");
  }

  // ==================== DOWNLOADS ====================

  async function loadDownloads() {
    const p = new URLSearchParams({ limit: String(state.dl.limit), offset: String(state.dl.offset) });
    if (state.dl.status) p.set("status", state.dl.status);
    if (state.dl.search) p.set("search", state.dl.search);
    try {
      const res = await api(`/api/downloads?${p.toString()}`);
      state.dl.items = res.items || [];
      state.dl.total = res.total || 0;
      renderDownloads();
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function renderDownloads() {
    const failedCount = state.overview?.stats?.counts?.failed || 0;
    $("ma-retry-all-btn").classList.toggle("hidden", failedCount <= 0);
    $("ma-retry-all-btn").textContent = `批量重试全部失败 (${failedCount})`;

    const list = $("ma-dl-list");
    if (!state.dl.items.length) {
      list.innerHTML = `<div class="ma-empty">暂无符合条件的下载记录</div>`;
    } else {
      list.innerHTML = state.dl.items
        .map(
          (it) => `
          <div class="ma-dl-card">
            <div class="ma-dl-top">
              <div style="min-width:0;flex:1;">
                <div class="ma-item-title">${escapeHtml(it.filename || `消息 #${it.message_id}`)}</div>
                <div class="ma-muted ma-xs">${escapeHtml(it.chat_title)} · ${formatBytes(it.size)} · ${escapeHtml(it.updated_at || "")}</div>
              </div>
              ${statusBadge(it.status)}
            </div>
            ${it.error ? `<div class="ma-dl-err">${escapeHtml(it.error)}</div>` : ""}
            <div class="ma-dl-actions">
              ${it.file_exists ? `<button class="ma-btn ma-btn-secondary ma-btn-xs ma-dl-play" data-id="${it.id}">播放预览</button>` : ""}
              <button class="ma-btn ma-btn-secondary ma-btn-xs ma-dl-retry" data-id="${it.id}">重试</button>
              <button class="ma-btn ma-btn-ghost ma-btn-xs ma-dl-del" data-id="${it.id}">删除记录</button>
            </div>
          </div>`
        )
        .join("");
    }

    const page = Math.floor(state.dl.offset / state.dl.limit) + 1;
    const totalPages = Math.max(1, Math.ceil(state.dl.total / state.dl.limit));
    $("ma-dl-page").textContent = `${page} / ${totalPages}（共 ${state.dl.total} 条）`;
    $("ma-dl-prev").disabled = state.dl.offset <= 0;
    $("ma-dl-next").disabled = state.dl.offset + state.dl.limit >= state.dl.total;
  }

  // ==================== BOT & CONTROL TAB ====================

  async function loadBotTab() {
    await loadOverview();
    renderBotStatus();
    try {
      const data = await api("/api/logs?limit=50");
      state.logs = data.items || [];
      renderLogs();
    } catch (_) {}
  }

  function renderBotStatus() {
    const bot = state.overview?.status?.bot;
    if (!bot) return;
    const badge = $("ma-bot-badge");
    const stateMap = {
      running: ["运行中", "success"],
      connecting: ["连接中", "info"],
      disabled: ["未启用", "muted"],
      unconfigured: ["未配置", "warning"],
      error: ["异常", "danger"],
    };
    const [label, cls] = stateMap[bot.state] || [bot.state, "muted"];
    badge.className = `ma-badge ${cls}`;
    badge.textContent = label;

    $("ma-bot-sub").textContent = bot.bot?.username
      ? `@${bot.bot.username} (${bot.bot.name})`
      : bot.error || "请在桌面 WebUI「系统设置」中配置 Bot Token";

    const ids = bot.effective_allowed_user_ids || [];
    $("ma-bot-whitelist").textContent = ids.length
      ? `授权白名单：${ids.join(", ")}${bot.using_owner_default ? "（自动跟随个人账号）" : ""}`
      : "当前无授权用户（请登录个人账号或设置 allowed_user_ids）";

    $("ma-sw-complete").checked = Boolean(bot.notify_on_complete);
    $("ma-sw-failure").checked = Boolean(bot.notify_on_failure);
    $("ma-sw-backfill").checked = Boolean(bot.notify_on_backfill);
    $("ma-sw-direct").checked = Boolean(bot.allow_direct_downloads);
  }

  function renderLogs() {
    const box = $("ma-logs-box");
    box.innerHTML = state.logs
      .slice(-40)
      .map((l) => `<div class="ma-log-line"><span class="ma-muted">${escapeHtml(l.timestamp.slice(11))}</span> [${escapeHtml(l.level)}] ${escapeHtml(l.message)}</div>`)
      .join("");
    box.scrollTop = box.scrollHeight;
  }

  // ==================== SHEETS & EVENTS ====================

  function openSheet(id) {
    $(id).classList.remove("hidden");
  }

  function closeSheet(id) {
    $(id).classList.add("hidden");
    if (id === "ma-sheet-preview") {
      const v = $("ma-preview-video");
      v.pause();
      v.removeAttribute("src");
      v.load();
    }
  }

  function bindEvents() {
    $("ma-password-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const res = await api("/api/auth/login", {
          method: "POST",
          body: { password: $("ma-password-input").value },
        });
        state.authToken = res.token || "";
        enterApp();
      } catch (err) {
        haptic("error");
        showGate("密码验证失败", { showPassword: true, error: err.message });
      }
    });

    $("ma-retry-auth-btn").addEventListener("click", authenticate);

    document.querySelectorAll(".ma-tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });

    document.addEventListener("click", (e) => {
      const c = e.target.closest("[data-close-sheet]");
      if (c) closeSheet(c.dataset.closeSheet);
    });

    $("ma-refresh-btn").addEventListener("click", () => {
      haptic("light");
      if (state.tab === "home") loadOverview();
      else if (state.tab === "chats") loadChats(true);
      else if (state.tab === "downloads") loadDownloads();
      else loadBotTab();
    });

    $("ma-listener-btn").addEventListener("click", async (e) => {
      const action = e.currentTarget.dataset.action || "start";
      haptic("medium");
      try {
        await api(`/api/listener/${action}`, { method: "POST" });
        haptic("success");
        toast(action === "start" ? "已启动实时监听" : "已暂停监听", "success");
        await loadOverview();
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      }
    });

    $("ma-open-backfill-btn").addEventListener("click", () => {
      haptic("light");
      openSheet("ma-sheet-backfill");
    });

    $("ma-gc-btn").addEventListener("click", async () => {
      const btn = $("ma-gc-btn");
      btn.disabled = true;
      const origText = btn.textContent;
      btn.textContent = "释放中...";
      haptic("medium");
      try {
        const res = await api("/api/system/gc", { method: "POST" });
        haptic("success");
        if (res.before && res.after) {
          toast(`内存已回收：RSS ${formatMb(res.before.rss_bytes)} → ${formatMb(res.after.rss_bytes)}`, "success");
        } else {
          toast("已执行内存缓存回收", "success");
        }
        await loadOverview();
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
      }
    });

    $("ma-active-list").addEventListener("click", async (e) => {
      const cancelBtn = e.target.closest(".ma-active-cancel");
      if (!cancelBtn) return;
      const taskId = cancelBtn.dataset.taskId;
      if (!taskId) return;
      cancelBtn.disabled = true;
      cancelBtn.textContent = "取消中...";
      haptic("medium");
      try {
        await api(`/api/downloads/active/${encodeURIComponent(taskId)}/cancel`, { method: "POST" });
        haptic("success");
        toast("已发送取消下载请求", "info");
        await loadOverview();
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
        cancelBtn.disabled = false;
        cancelBtn.textContent = "取消";
      }
    });

    $("ma-bf-stop-btn").addEventListener("click", async () => {
      haptic("medium");
      try {
        await api("/api/backfill/stop", { method: "POST" });
        toast("已发送停止信号");
      } catch (err) {
        toast(err.message, "error");
      }
    });

    document.querySelectorAll(".ma-bf-preset").forEach((b) => {
      b.addEventListener("click", () => {
        $("ma-bf-limit").value = b.dataset.limit;
      });
    });

    $("ma-bf-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const limit = Number($("ma-bf-limit").value || 200);
      try {
        await api("/api/backfill/start", { method: "POST", body: { limit } });
        haptic("success");
        closeSheet("ma-sheet-backfill");
        toast(`已启动历史补抓（${limit} 条/频道）`, "success");
        await loadOverview();
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      }
    });

    $("ma-link-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("ma-link-input").value.trim();
      if (!text) return;
      const btn = $("ma-link-submit");
      btn.disabled = true;
      try {
        const res = await api("/api/downloads/from-link", { method: "POST", body: { text } });
        haptic("success");
        $("ma-link-input").value = "";
        const first = (res.items || [])[0];
        toast(first ? `${first.detail}` : "已提交下载任务", "success");
        await loadOverview();
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("ma-kpi-failed-box").addEventListener("click", () => {
      state.dl.status = "failed";
      state.dl.offset = 0;
      $("ma-dl-filters").querySelectorAll(".ma-chip-tab").forEach((p) => {
        p.classList.toggle("active", p.dataset.status === "failed");
      });
      switchTab("downloads");
    });

    // Chats events
    $("ma-manual-chat-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const raw = $("ma-manual-chat-input").value.trim();
      if (!raw) return;
      const val = /^-?\d+$/.test(raw) ? Number(raw) : raw;
      if (!state.draftChats.some((c) => chatKey(c) === chatKey(val))) {
        state.draftChats.push(val);
        renderChatsChips();
        renderDialogs();
        updateChatsBar();
      }
      $("ma-manual-chat-input").value = "";
    });

    $("ma-watched-chips").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-rm]");
      if (!btn) return;
      state.draftChats.splice(Number(btn.dataset.rm), 1);
      renderChatsChips();
      renderDialogs();
      updateChatsBar();
    });

    $("ma-dialogs-list").addEventListener("change", (e) => {
      const sw = e.target.closest(".ma-dialog-sw");
      if (!sw) return;
      haptic("light");
      const id = Number(sw.dataset.id);
      const uname = sw.dataset.uname;
      const k1 = chatKey(id);
      const k2 = uname ? chatKey(uname) : null;
      const idx = state.draftChats.findIndex((c) => chatKey(c) === k1 || (k2 && chatKey(c) === k2));
      if (idx >= 0) state.draftChats.splice(idx, 1);
      else state.draftChats.push(id);
      renderChatsChips();
      updateChatsBar();
    });

    $("ma-dialog-search").addEventListener("input", (e) => {
      state.dialogSearch = e.target.value;
      renderDialogs();
    });

    $("ma-dialog-filters").addEventListener("click", (e) => {
      const tab = e.target.closest(".ma-chip-tab");
      if (!tab) return;
      state.dialogType = tab.dataset.type;
      $("ma-dialog-filters").querySelectorAll(".ma-chip-tab").forEach((t) => t.classList.toggle("active", t === tab));
      renderDialogs();
    });

    $("ma-dialogs-refresh").addEventListener("click", () => loadChats(true));
    $("ma-chats-revert").addEventListener("click", () => {
      state.draftChats = [...state.savedChats];
      renderChatsChips();
      renderDialogs();
      updateChatsBar();
    });
    $("ma-chats-save").addEventListener("click", async () => {
      try {
        const res = await api("/api/chats", { method: "PUT", body: { chats: state.draftChats } });
        state.savedChats = [...(res.configured_chats || [])];
        state.draftChats = [...state.savedChats];
        haptic("success");
        renderChatsChips();
        updateChatsBar();
        toast("监听列表已保存并热重载", "success");
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      }
    });

    // Downloads events
    $("ma-dl-filters").addEventListener("click", (e) => {
      const tab = e.target.closest(".ma-chip-tab");
      if (!tab) return;
      state.dl.status = tab.dataset.status;
      state.dl.offset = 0;
      $("ma-dl-filters").querySelectorAll(".ma-chip-tab").forEach((t) => t.classList.toggle("active", t === tab));
      loadDownloads();
    });

    let dlDebounce = null;
    $("ma-dl-search").addEventListener("input", (e) => {
      clearTimeout(dlDebounce);
      dlDebounce = setTimeout(() => {
        state.dl.search = e.target.value;
        state.dl.offset = 0;
        loadDownloads();
      }, 280);
    });

    $("ma-retry-all-btn").addEventListener("click", async () => {
      try {
        const res = await api("/api/downloads/retry-failed", { method: "POST" });
        haptic("success");
        toast(res.message || `已开始重试 ${res.total} 条`, "success");
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("ma-dl-prev").addEventListener("click", () => {
      state.dl.offset = Math.max(0, state.dl.offset - state.dl.limit);
      loadDownloads();
    });
    $("ma-dl-next").addEventListener("click", () => {
      if (state.dl.offset + state.dl.limit < state.dl.total) {
        state.dl.offset += state.dl.limit;
        loadDownloads();
      }
    });

    $("ma-dl-list").addEventListener("click", async (e) => {
      const play = e.target.closest(".ma-dl-play");
      if (play) {
        const item = state.dl.items.find((x) => x.id === Number(play.dataset.id));
        if (item) {
          $("ma-preview-title").textContent = item.filename || `#${item.message_id}`;
          $("ma-preview-meta").textContent = `${item.chat_title} · ${formatBytes(item.size)}`;
          $("ma-preview-video").src = withAuthQuery(`/api/downloads/${item.id}/file`);
          openSheet("ma-sheet-preview");
        }
        return;
      }
      const retry = e.target.closest(".ma-dl-retry");
      if (retry) {
        try {
          await api(`/api/downloads/${retry.dataset.id}/retry`, { method: "POST" });
          haptic("success");
          toast("已加入重新下载队列", "success");
        } catch (err) {
          toast(err.message, "error");
        }
        return;
      }
      const del = e.target.closest(".ma-dl-del");
      if (del) {
        if (!confirm("仅删除数据库记录（保留本地文件），确定继续吗？")) return;
        try {
          await api(`/api/downloads/${del.dataset.id}?delete_file=false`, { method: "DELETE" });
          toast("已删除记录", "success");
          loadDownloads();
        } catch (err) {
          toast(err.message, "error");
        }
      }
    });

    // Bot control toggles
    const bindBotToggle = (id, key) => {
      $(id).addEventListener("change", async (e) => {
        haptic("light");
        try {
          await api("/api/config", { method: "PUT", body: { bot: { [key]: e.target.checked } } });
          toast("已更新 Bot 配置", "success");
        } catch (err) {
          e.target.checked = !e.target.checked;
          toast(err.message, "error");
        }
      });
    };
    bindBotToggle("ma-sw-complete", "notify_on_complete");
    bindBotToggle("ma-sw-failure", "notify_on_failure");
    bindBotToggle("ma-sw-backfill", "notify_on_backfill");
    bindBotToggle("ma-sw-direct", "allow_direct_downloads");

    $("ma-bot-test-btn").addEventListener("click", async () => {
      haptic("medium");
      try {
        const res = await api("/api/bot/test-notify", { method: "POST" });
        haptic("success");
        toast(`测试推送已发送（成功 ${res.sent}/${res.total}）`, "success");
      } catch (err) {
        haptic("error");
        toast(err.message, "error");
      }
    });

    $("ma-bot-reconnect-btn").addEventListener("click", async () => {
      try {
        await api("/api/bot/reconnect", { method: "POST" });
        toast("已重启 Telegram Bot", "success");
        await loadBotTab();
      } catch (err) {
        toast(err.message, "error");
      }
    });
  }

  document.addEventListener("DOMContentLoaded", () => {
    initTelegramTheme();
    bindEvents();
    authenticate();
  });
})();
