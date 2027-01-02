(() => {
  "use strict";

  const PAGE_META = {
    dashboard: { title: "总览", subtitle: "实时监控 Telegram 视频下载状态与 NAS 归档进度" },
    chats: { title: "频道与群组", subtitle: "可视化选择需要自动监听和历史补抓的 Telegram 会话" },
    downloads: { title: "下载记录", subtitle: "按状态与频道检索历史归档、在线预览或重试失败任务" },
    account: { title: "Telegram 账号", subtitle: "管理 Telegram 登录会话，支持手机号验证码、2FA 与二维码扫码" },
    logs: { title: "实时日志", subtitle: "实时流式查看运行日志与错误排查信息" },
    settings: { title: "系统设置", subtitle: "编辑下载策略、代理网络、Xray VLESS 配置与 WebUI 安全选项" },
  };

  const state = {
    page: "dashboard",
    auth: { auth_enabled: false, authenticated: true, password_from_env: false },
    overview: null,
    config: null,
    dialogs: [],
    dialogsLoaded: false,
    savedChats: [],
    draftChats: [],
    chatsInitialized: false,
    dialogTypeFilter: "all",
    dialogSearch: "",
    downloads: {
      items: [],
      total: 0,
      limit: 50,
      offset: 0,
      status: "",
      chatId: "",
      search: "",
    },
    logs: [],
    logLevel: "ALL",
    logSearch: "",
    logPaused: false,
    sse: null,
    qrPollTimer: null,
    deleteTargetId: null,
    refreshTimer: null,
  };

  const $ = (id) => document.getElementById(id);

  // ==================== UTILITIES ====================

  function escapeHtml(str) {
    return String(str ?? "")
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
    const val = Number(bps || 0);
    if (!Number.isFinite(val) || val <= 0) return "0 B/s";
    return `${formatBytes(val)}/s`;
  }

  function formatMb(bytes) {
    const val = Number(bytes);
    if (!Number.isFinite(val) || val < 0) return "-";
    return `${(val / 1048576).toFixed(1)} MB`;
  }

  function parseCommaKeywords(raw) {
    return String(raw || "")
      .split(/[,，]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function formatEta(seconds) {
    if (seconds == null || !Number.isFinite(seconds)) return "--";
    const s = Math.max(0, Math.round(seconds));
    if (s < 60) return `${s}s`;
    const m = Math.floor(s / 60);
    if (m < 60) return `${m}m ${s % 60}s`;
    return `${Math.floor(m / 60)}h ${m % 60}m`;
  }

  function avatarColor(seed) {
    const palette = ["#0284c7", "#2563eb", "#7c3aed", "#059669", "#d97706", "#db2777", "#0891b2"];
    let hash = 0;
    const str = String(seed || "");
    for (let i = 0; i < str.length; i += 1) {
      hash = (hash * 31 + str.charCodeAt(i)) >>> 0;
    }
    return palette[hash % palette.length];
  }

  function statusBadge(status) {
    const map = {
      done: ["已完成", "success"],
      downloading: ["下载中", "info"],
      failed: ["失败", "danger"],
      duplicate: ["重复", "muted"],
      skipped: ["已跳过", "warning"],
    };
    const [label, tone] = map[status] || [status || "-", "muted"];
    return `<span class="badge ${tone}">${escapeHtml(label)}</span>`;
  }

  function toast(message, tone = "info") {
    const container = $("toast-container");
    const el = document.createElement("div");
    el.className = `toast ${tone}`;
    el.textContent = message;
    container.appendChild(el);
    setTimeout(() => {
      el.style.opacity = "0";
      el.style.transform = "translateX(16px)";
      el.style.transition = "all 0.2s";
      setTimeout(() => el.remove(), 220);
    }, 3400);
  }

  async function api(path, options = {}) {
    const init = {
      credentials: "same-origin",
      headers: { ...(options.headers || {}) },
      ...options,
    };
    if (init.body && typeof init.body === "object" && !(init.body instanceof FormData)) {
      init.headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(init.body);
    }
    const resp = await fetch(path, init);
    if (resp.status === 401 && !path.startsWith("/api/auth/")) {
      state.auth.authenticated = false;
      showLoginScreen();
      throw new Error("登录状态已失效，请重新输入密码。");
    }
    const contentType = resp.headers.get("content-type") || "";
    const data = contentType.includes("application/json") ? await resp.json() : await resp.text();
    if (!resp.ok) {
      const detail = typeof data === "object" && data && data.detail ? data.detail : `请求失败 (${resp.status})`;
      throw new Error(detail);
    }
    return data;
  }

  // ==================== THEME & NAVIGATION ====================

  function initTheme() {
    const saved = localStorage.getItem("tgnas_theme") || "dark";
    applyTheme(saved);
  }

  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    localStorage.setItem("tgnas_theme", theme);
    $("theme-toggle-label").textContent = theme === "dark" ? "浅色模式" : "深色模式";
  }

  function closeMobileSidebar() {
    $("sidebar").classList.remove("open");
    $("sidebar-backdrop").classList.add("hidden");
  }

  function navigate(page) {
    if (!PAGE_META[page]) return;
    state.page = page;
    document.querySelectorAll(".nav-item").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.page === page);
    });
    document.querySelectorAll(".page").forEach((sec) => {
      sec.classList.toggle("active", sec.id === `page-${page}`);
    });
    $("page-title").textContent = PAGE_META[page].title;
    $("page-subtitle").textContent = PAGE_META[page].subtitle;
    closeMobileSidebar();

    if (page === "dashboard") {
      loadOverview();
    } else if (page === "chats") {
      loadChatsPage();
    } else if (page === "downloads") {
      loadDownloadChats();
      loadDownloads();
    } else if (page === "account") {
      loadOverview().then(renderAccountPage);
    } else if (page === "logs") {
      loadLogs();
    } else if (page === "settings") {
      loadSettingsPage();
    }
  }

  // ==================== AUTH GATE ====================

  function showLoginScreen() {
    disconnectSSE();
    $("app-shell").classList.add("hidden");
    $("login-screen").classList.remove("hidden");
    $("login-error").classList.add("hidden");
    $("login-password-input").value = "";
    setTimeout(() => $("login-password-input").focus(), 50);
  }

  function showAppShell() {
    $("login-screen").classList.add("hidden");
    $("app-shell").classList.remove("hidden");
    $("webui-logout-btn").classList.toggle("hidden", !state.auth.auth_enabled);
  }

  async function bootstrap() {
    initTheme();
    bindEvents();
    try {
      state.auth = await api("/api/auth/status");
      if (state.auth.auth_enabled && !state.auth.authenticated) {
        showLoginScreen();
        return;
      }
      showAppShell();
      await loadOverview();
      connectSSE();
    } catch (err) {
      toast(err.message || "初始化失败", "error");
    }
  }

  // ==================== SSE REALTIME STREAM ====================

  function setSseIndicator(mode, text) {
    const el = $("sse-indicator");
    el.classList.remove("live", "offline");
    if (mode) el.classList.add(mode);
    el.querySelector(".sse-label").textContent = text;
  }

  function connectSSE() {
    disconnectSSE();
    setSseIndicator("", "正在连接实时流...");
    const es = new EventSource("/api/events");
    state.sse = es;

    es.onopen = () => {
      setSseIndicator("live", "实时同步已连接");
    };

    es.onerror = () => {
      setSseIndicator("offline", "实时流重连中...");
    };

    es.addEventListener("snapshot", (ev) => {
      try {
        state.overview = JSON.parse(ev.data);
        renderAllFromOverview();
      } catch (_) {}
    });

    es.addEventListener("status", (ev) => {
      try {
        const status = JSON.parse(ev.data);
        if (state.overview) {
          state.overview.status = status;
          renderAllFromOverview();
        }
      } catch (_) {}
    });

    es.addEventListener("progress", (ev) => {
      try {
        const data = JSON.parse(ev.data);
        if (state.overview && state.overview.status) {
          const active = data.active || [];
          state.overview.status.active_downloads = active;
          state.overview.status.active_count = active.length;
          state.overview.status.total_speed_bps = active.reduce((acc, it) => acc + Number(it.speed_bps || 0), 0);
          renderDashboardKpis();
          renderActiveDownloads();
          renderNavBadges();
        }
      } catch (_) {}
    });

    es.addEventListener("stats", (ev) => {
      try {
        const stats = JSON.parse(ev.data);
        if (state.overview) {
          state.overview.stats = stats;
          renderDashboardKpis();
          renderChatBreakdown();
          renderNavBadges();
        }
      } catch (_) {}
    });

    es.addEventListener("download", () => {
      scheduleQuietRefresh();
    });

    es.addEventListener("log", (ev) => {
      try {
        const entry = JSON.parse(ev.data);
        state.logs.push(entry);
        if (state.logs.length > 600) {
          state.logs.splice(0, state.logs.length - 600);
        }
        if (state.page === "logs" && !state.logPaused) {
          appendLogLine(entry);
        }
      } catch (_) {}
    });
  }

  function disconnectSSE() {
    if (state.sse) {
      state.sse.close();
      state.sse = null;
    }
  }

  function scheduleQuietRefresh() {
    if (state.refreshTimer) return;
    state.refreshTimer = setTimeout(() => {
      state.refreshTimer = null;
      if (state.page === "dashboard") loadOverview();
      if (state.page === "downloads") loadDownloads();
    }, 650);
  }

  // ==================== OVERVIEW & DASHBOARD ====================

  async function loadOverview() {
    try {
      state.overview = await api("/api/overview");
      renderAllFromOverview();
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function renderAllFromOverview() {
    if (!state.overview) return;
    const status = state.overview.status;
    $("app-version").textContent = `v${status.version || "0.2.4"}`;
    renderTopbarStatus();
    renderNavBadges();
    renderSetupBanner();
    renderDashboardKpis();
    renderMemoryCard();
    renderBackfillCard();
    renderActiveDownloads();
    renderChatBreakdown();
    renderRecentDownloads();
    renderRetryBatchBanner();
    if (state.page === "account") {
      renderAccountPage();
    }
    if (state.page === "settings") {
      renderBotSettingsBadge();
    }
  }

  function renderTopbarStatus() {
    const st = state.overview.status;
    const chip = $("topbar-status-chip");
    const text = $("topbar-status-text");
    const listenerBtn = $("topbar-listener-btn");
    const bfBtn = $("topbar-backfill-btn");

    chip.classList.remove("ok", "warn", "err");
    if (st.connection_state === "authorized") {
      const name = st.me ? (st.me.username ? `@${st.me.username}` : st.me.display_name) : "已登录";
      if (st.listener_state === "listening") {
        chip.classList.add("ok");
        text.textContent = `${name} · 监听中 (${st.resolved_chats.length || st.configured_chats_count})`;
      } else if (st.listener_state === "error") {
        chip.classList.add("err");
        text.textContent = `${name} · 监听异常`;
      } else {
        chip.classList.add("warn");
        text.textContent = `${name} · 监听已暂停`;
      }
      listenerBtn.disabled = false;
      bfBtn.disabled = false;
      if (st.listener_state === "listening") {
        listenerBtn.textContent = "暂停监听";
        listenerBtn.dataset.action = "stop";
      } else {
        listenerBtn.textContent = "启动监听";
        listenerBtn.dataset.action = "start";
      }
    } else if (st.connection_state === "unconfigured") {
      chip.classList.add("warn");
      text.textContent = "未配置 API 凭据";
      listenerBtn.disabled = true;
      bfBtn.disabled = true;
    } else if (st.connection_state === "unauthorized") {
      chip.classList.add("warn");
      text.textContent = "待登录 Telegram";
      listenerBtn.disabled = true;
      bfBtn.disabled = true;
    } else if (st.connection_state === "connecting") {
      chip.classList.add("warn");
      text.textContent = "正在连接 Telegram...";
      listenerBtn.disabled = true;
      bfBtn.disabled = true;
    } else {
      chip.classList.add("err");
      text.textContent = "Telegram 连接异常";
      listenerBtn.disabled = true;
      bfBtn.disabled = true;
    }
  }

  function renderNavBadges() {
    const st = state.overview.status;
    const counts = state.overview.stats.counts || {};

    const activeBadge = $("nav-badge-active");
    activeBadge.textContent = String(st.active_count || 0);
    activeBadge.classList.toggle("hidden", !(st.active_count > 0));

    $("nav-badge-chats").textContent = String(st.configured_chats_count || 0);

    const failedBadge = $("nav-badge-failed");
    const failed = counts.failed || 0;
    failedBadge.textContent = String(failed);
    failedBadge.classList.toggle("hidden", failed <= 0);

    const dot = $("nav-dot-account");
    dot.classList.remove("ok", "warn", "err");
    if (st.connection_state === "authorized") dot.classList.add("ok");
    else if (st.connection_state === "error") dot.classList.add("err");
    else dot.classList.add("warn");
  }

  function renderSetupBanner() {
    const st = state.overview.status;
    const step1 = st.has_credentials;
    const step2 = st.connection_state === "authorized";
    const step3 = (st.configured_chats_count || 0) > 0;
    const allDone = step1 && step2 && step3;

    $("setup-banner").classList.toggle("hidden", allDone);
    $("setup-step-1").classList.toggle("done", step1);
    $("setup-step-2").classList.toggle("done", step2);
    $("setup-step-3").classList.toggle("done", step3);
  }

  function renderDashboardKpis() {
    const { status: st, stats, disk } = state.overview;
    const counts = stats.counts || {};

    $("kpi-done-count").textContent = String(counts.done || 0);
    $("kpi-done-size").textContent = formatBytes(stats.total_done_bytes || 0);
    $("kpi-24h").textContent = `近 24h +${stats.recent_24h_count || 0}`;

    $("kpi-speed").textContent = formatSpeed(st.total_speed_bps || 0);
    $("kpi-active-workers").textContent = `活跃 ${st.active_count || 0} / ${st.workers || 2} 并发`;
    const listenerLabels = {
      listening: "实时监听中",
      starting: "正在启动...",
      stopped: "监听已暂停",
      error: "监听异常",
    };
    $("kpi-listener-label").textContent = listenerLabels[st.listener_state] || st.listener_state;

    $("kpi-failed-count").textContent = String(counts.failed || 0);
    $("kpi-dup-skip").textContent = `去重 ${counts.duplicate || 0} · 跳过 ${counts.skipped || 0}`;

    const lowSpace = Boolean(st.disk_low_space);
    const minFreeGb = Number(st.min_free_gb || 0);
    const diskCard = $("kpi-disk-card");
    const lowBadge = $("kpi-disk-low-badge");
    if (diskCard) diskCard.classList.toggle("disk-low-warning", lowSpace);
    if (lowBadge) lowBadge.classList.toggle("hidden", !lowSpace);

    if (disk && disk.total_bytes > 0) {
      $("kpi-disk-free").textContent = formatBytes(disk.free_bytes);
      const bar = $("kpi-disk-bar");
      bar.style.width = `${Math.min(100, disk.used_percent)}%`;
      bar.classList.remove("warn", "danger");
      if (lowSpace || disk.used_percent >= 90) bar.classList.add("danger");
      else if (disk.used_percent >= 75) bar.classList.add("warn");
      const lowSuffix = lowSpace
        ? minFreeGb > 0
          ? ` · 低于保留阈值 ${minFreeGb} GB`
          : " · 空间不足"
        : "";
      $("kpi-disk-detail").textContent = `已用 ${formatBytes(disk.used_bytes)} / ${formatBytes(disk.total_bytes)} (${disk.used_percent}%)${lowSuffix}`;
    } else {
      $("kpi-disk-free").textContent = "未知";
      $("kpi-disk-detail").textContent = disk?.path || "-";
    }
  }

  function renderMemoryCard() {
    const mem = state.overview && state.overview.status && state.overview.status.memory;
    const badge = $("mem-status-badge");
    const hint = $("mem-hint");
    if (mem) {
      $("mem-rss").textContent = formatMb(mem.rss_bytes);
      $("mem-anon").textContent = formatMb(mem.anon_bytes);
      $("mem-hwm").textContent = formatMb(mem.hwm_bytes);
      badge.textContent = `RSS ${formatMb(mem.rss_bytes)}`;
      badge.className = "badge info tabular";
      hint.textContent = "低内存 NAS 模式 · 可手动回收缓存或清理缺失记录与残留临时文件";
    } else {
      $("mem-rss").textContent = "-";
      $("mem-anon").textContent = "-";
      $("mem-hwm").textContent = "-";
      badge.textContent = "暂不支持采样";
      badge.className = "badge muted tabular";
      hint.textContent = "当前运行环境未提供 /proc 内存统计，仍可手动回收缓存与清理残留";
    }
  }

  function renderBackfillCard() {
    const bf = state.overview.status.backfill;
    const card = $("backfill-card");
    if (!bf || (!bf.running && !bf.finished_at)) {
      card.classList.add("hidden");
      return;
    }
    card.classList.remove("hidden");
    const badge = $("backfill-badge");
    const stopBtn = $("backfill-stop-btn");
    const p = bf.progress || {};

    if (bf.running) {
      badge.className = "badge info";
      badge.textContent = "补抓进行中";
      stopBtn.classList.remove("hidden");
    } else if (bf.error) {
      badge.className = "badge danger";
      badge.textContent = "补抓出错";
      stopBtn.classList.add("hidden");
    } else if (p.cancelled) {
      badge.className = "badge warning";
      badge.textContent = "已手动停止";
      stopBtn.classList.add("hidden");
    } else {
      badge.className = "badge success";
      badge.textContent = "最近补抓完成";
      stopBtn.classList.add("hidden");
    }

    $("backfill-metrics").innerHTML = `
      <div class="bf-stat"><span>当前频道</span><strong>${escapeHtml(p.current_chat || "-")}</strong></div>
      <div class="bf-stat"><span>频道进度</span><strong>${p.completed_chats || 0} / ${p.total_chats || 0}</strong></div>
      <div class="bf-stat"><span>已扫描消息</span><strong>${p.messages_scanned || 0}</strong></div>
      <div class="bf-stat"><span>发现视频</span><strong>${p.videos_found || 0}</strong></div>
      <div class="bf-stat"><span>新下载</span><strong>${p.downloaded || 0}</strong></div>
      <div class="bf-stat"><span>已存在 / 去重</span><strong>${(p.already_done || 0) + (p.duplicate || 0)}</strong></div>
      <div class="bf-stat"><span>失败</span><strong>${p.failed || 0}</strong></div>
    `;
  }

  function renderActiveDownloads() {
    const st = state.overview.status;
    const active = st.active_downloads || [];
    $("active-count-badge").textContent = `${active.length} 个任务`;

    const totalSpeed = Number(st.total_speed_bps || 0);
    const speedBadge = $("active-speed-badge");
    speedBadge.textContent = `总速度 ${formatSpeed(totalSpeed)}`;
    speedBadge.classList.toggle("hidden", active.length === 0 && totalSpeed <= 0);

    const limitMbps = Number(st.speed_limit_mbps || 0);
    const limitBadge = $("active-limit-badge");
    if (limitMbps > 0) {
      limitBadge.textContent = `限速 ${limitMbps} MB/s`;
      limitBadge.classList.remove("hidden");
    } else {
      limitBadge.classList.add("hidden");
    }

    const list = $("active-downloads-list");

    if (active.length === 0) {
      let msg = "当前没有正在下载的视频。";
      if (st.listener_state === "listening") {
        msg = `队列空闲 · 正在实时监听 ${st.resolved_chats.length || st.configured_chats_count} 个频道的新视频消息。`;
      } else if (st.listener_state === "error" && st.listener_error) {
        msg = `监听启动失败：${st.listener_error}`;
      } else if (st.connection_state !== "authorized") {
        msg = "完成 Telegram 账号登录后即可开始实时监听或历史补抓。";
      }
      list.innerHTML = `<div class="empty-state">${escapeHtml(msg)}</div>`;
      return;
    }

    list.innerHTML = active
      .map((item) => {
        const taskId = item.task_id || item.key || `${item.chat_id}:${item.message_id}`;
        const rawPct = Number(item.percent || 0);
        const pct = Number.isFinite(rawPct) ? Math.max(0, Math.min(100, rawPct)) : 0;
        return `
      <div class="active-item">
        <div class="active-item-top">
          <div class="active-name" title="${escapeHtml(item.target_path)}">${escapeHtml(item.filename)}</div>
          <div class="active-item-right">
            <span class="badge info">${escapeHtml(item.chat_title)} #${escapeHtml(item.message_id)}</span>
            <button type="button" class="btn btn-danger btn-xs active-cancel-btn" data-task-id="${escapeHtml(taskId)}" title="取消该下载任务">取消</button>
          </div>
        </div>
        <div class="progress-track">
          <div class="progress-fill" style="width:${pct}%"></div>
        </div>
        <div class="active-meta">
          <span>${formatBytes(item.received_bytes)} / ${item.total_bytes ? formatBytes(item.total_bytes) : "未知大小"} (${pct}%)</span>
          <span>${formatSpeed(item.speed_bps)} · ETA ${formatEta(item.eta_seconds)}</span>
        </div>
      </div>`;
      })
      .join("");
  }

  function renderChatBreakdown() {
    const rows = (state.overview.stats && state.overview.stats.by_chat) || [];
    const container = $("chat-breakdown-list");
    if (!rows.length) {
      container.innerHTML = `<div class="empty-state">暂无已归档频道统计数据。</div>`;
      return;
    }
    const maxBytes = Math.max(1, ...rows.map((r) => r.total_bytes || 0));
    container.innerHTML = rows
      .slice(0, 8)
      .map((row) => {
        const pct = Math.max(4, Math.round(((row.total_bytes || 0) / maxBytes) * 100));
        return `
          <div class="breakdown-row">
            <div class="breakdown-top">
              <span class="breakdown-name" title="${escapeHtml(row.chat_title)}">${escapeHtml(row.chat_title)}</span>
              <span class="muted tabular sm">${row.done_count} 个 · ${formatBytes(row.total_bytes)}</span>
            </div>
            <div class="progress-track sm">
              <div class="progress-fill" style="width:${pct}%"></div>
            </div>
          </div>`;
      })
      .join("");
  }

  function renderRecentDownloads() {
    const items = state.overview.recent_downloads || [];
    const container = $("recent-downloads-list");
    if (!items.length) {
      container.innerHTML = `<div class="empty-state">暂无下载记录，触发历史补抓或等待新视频消息。</div>`;
      return;
    }
    container.innerHTML = items
      .map(
        (item) => `
      <div class="recent-row">
        <div class="recent-main">
          <div class="recent-title" title="${escapeHtml(item.file_path || "")}">${escapeHtml(item.filename || `消息 #${item.message_id}`)}</div>
          <div class="recent-sub">${escapeHtml(item.chat_title)} · ${formatBytes(item.size)} · ${escapeHtml(item.updated_at || "")}</div>
        </div>
        ${statusBadge(item.status)}
      </div>`
      )
      .join("");
  }

  // ==================== CHATS & DIALOGS ====================

  function chatKey(val) {
    if (typeof val === "number") return `int:${val}`;
    const s = String(val).trim();
    if (/^-?\d+$/.test(s)) return `int:${Number(s)}`;
    return `str:${s.toLowerCase().replace(/^@/, "")}`;
  }

  function isDraftDirty() {
    const a = state.savedChats.map(chatKey).sort().join("|");
    const b = state.draftChats.map(chatKey).sort().join("|");
    return a !== b;
  }

  async function loadChatsPage(forceRefreshDialogs = false) {
    try {
      const wasDirty = state.chatsInitialized && isDraftDirty();
      const cfg = await api("/api/config");
      state.config = cfg;
      state.savedChats = [...(cfg.download.chats || [])];
      if (!wasDirty || forceRefreshDialogs) {
        state.draftChats = [...state.savedChats];
      }
      state.chatsInitialized = true;
      renderWatchedChips();
      updateChatsDirtyBar();
    } catch (err) {
      toast(err.message, "error");
    }

    if (state.overview && state.overview.status.connection_state === "authorized") {
      await fetchDialogs(forceRefreshDialogs);
    } else {
      renderDialogs();
    }
  }

  async function fetchDialogs(refresh = false) {
    const container = $("dialogs-container");
    if (!state.dialogsLoaded || refresh) {
      container.innerHTML = `<div class="empty-state">正在从 Telegram 加载群组与频道列表...</div>`;
    }
    try {
      const data = await api(`/api/telegram/dialogs?refresh=${refresh ? "true" : "false"}&limit=250`);
      state.dialogs = data.items || [];
      state.dialogsLoaded = true;
      renderDialogs();
    } catch (err) {
      container.innerHTML = `<div class="empty-state">加载会话列表失败：${escapeHtml(err.message)}</div>`;
    }
  }

  function toggleDraftChat(chatValue, username = "") {
    const key = chatKey(chatValue);
    const altKey = username ? chatKey(username) : null;
    const existsIdx = state.draftChats.findIndex((item) => {
      const k = chatKey(item);
      return k === key || (altKey && k === altKey);
    });
    if (existsIdx >= 0) {
      state.draftChats.splice(existsIdx, 1);
    } else {
      state.draftChats.push(chatValue);
    }
    renderWatchedChips();
    renderDialogs();
    updateChatsDirtyBar();
  }

  function renderWatchedChips() {
    const container = $("watched-chats-chips");
    if (!state.draftChats.length) {
      container.innerHTML = `<span class="muted sm">尚未选择任何监听频道。</span>`;
      return;
    }
    const dialogMap = new Map();
    state.dialogs.forEach((d) => {
      dialogMap.set(chatKey(d.id), d.name);
      if (d.username) dialogMap.set(chatKey(d.username), d.name);
    });

    container.innerHTML = state.draftChats
      .map((item, idx) => {
        const label = dialogMap.get(chatKey(item));
        const text = label ? `${label} (${item})` : String(item);
        return `
          <span class="chat-chip">
            <span>${escapeHtml(text)}</span>
            <button type="button" class="chip-remove-btn" data-index="${idx}" title="移除">×</button>
          </span>`;
      })
      .join("");
  }

  function updateChatsDirtyBar() {
    const dirty = isDraftDirty();
    $("chats-dirty-bar").classList.toggle("hidden", !dirty);
    $("chats-dirty-summary").textContent = `（已选 ${state.draftChats.length} 个频道/群组）`;
  }

  function renderDialogs() {
    const container = $("dialogs-container");
    if (!state.overview || state.overview.status.connection_state !== "authorized") {
      $("dialogs-count-badge").textContent = "未登录";
      container.innerHTML = `<div class="empty-state">请先在「Telegram 账号」页面完成登录，即可在此加载并勾选所有可访问的群组和频道。你仍可在上方手动添加频道 ID 或 @username。</div>`;
      return;
    }
    const draftKeys = new Set(state.draftChats.map(chatKey));
    const q = state.dialogSearch.trim().toLowerCase();
    const typeFilter = state.dialogTypeFilter;

    const filtered = state.dialogs.filter((d) => {
      const watched = draftKeys.has(chatKey(d.id)) || (d.username && draftKeys.has(chatKey(d.username)));
      if (typeFilter === "watched" && !watched) return false;
      if (typeFilter !== "all" && typeFilter !== "watched" && d.type !== typeFilter) return false;
      if (q) {
        const hay = `${d.name} ${d.username} ${d.id}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    $("dialogs-count-badge").textContent = `${filtered.length} / ${state.dialogs.length}`;
    if (!filtered.length) {
      container.innerHTML = `<div class="empty-state">没有匹配的群组或频道。</div>`;
      return;
    }

    const typeNames = {
      channel: "频道",
      supergroup: "超级群",
      group: "群组",
      user: "私聊",
      bot: "机器人",
      other: "会话",
    };

    container.innerHTML = filtered
      .map((d) => {
        const watched = draftKeys.has(chatKey(d.id)) || (d.username && draftKeys.has(chatKey(d.username)));
        const initial = (d.name || "?").trim().slice(0, 1).toUpperCase();
        return `
          <div class="dialog-card ${watched ? "watched" : ""}">
            <div class="dialog-avatar" style="background:${avatarColor(d.id)}">${escapeHtml(initial)}</div>
            <div class="dialog-body">
              <div class="dialog-name" title="${escapeHtml(d.name)}">${escapeHtml(d.name)}</div>
              <div class="dialog-sub">
                <span class="badge muted">${typeNames[d.type] || d.type}</span>
                ${d.username ? `<span>${escapeHtml(d.username)}</span>` : ""}
                <button type="button" class="dialog-id-btn" data-copy="${d.id}" title="点击复制 ID">${d.id}</button>
              </div>
            </div>
            <input
              type="checkbox"
              class="switch dialog-toggle"
              data-id="${d.id}"
              data-username="${escapeHtml(d.username || "")}"
              ${watched ? "checked" : ""}
              aria-label="切换监听 ${escapeHtml(d.name)}"
            />
          </div>`;
      })
      .join("");
  }

  // ==================== DOWNLOADS ====================

  async function loadDownloadChats() {
    try {
      const data = await api("/api/downloads/chats");
      const select = $("dl-chat-filter");
      const prev = state.downloads.chatId;
      select.innerHTML =
        `<option value="">全部频道</option>` +
        (data.items || [])
          .map((c) => `<option value="${c.chat_id}">${escapeHtml(c.chat_title)} (${c.count})</option>`)
          .join("");
      select.value = prev;
    } catch (_) {}
  }

  async function loadDownloads() {
    const params = new URLSearchParams();
    params.set("limit", String(state.downloads.limit));
    params.set("offset", String(state.downloads.offset));
    if (state.downloads.status) params.set("status", state.downloads.status);
    if (state.downloads.chatId) params.set("chat_id", state.downloads.chatId);
    if (state.downloads.search) params.set("search", state.downloads.search);

    try {
      const data = await api(`/api/downloads?${params.toString()}`);
      state.downloads.items = data.items || [];
      state.downloads.total = data.total || 0;
      renderDownloadsTable();
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function renderRetryBatchBanner() {
    const rf = state.overview && state.overview.status && state.overview.status.retry_failed;
    const banner = $("retry-batch-banner");
    if (!rf || !rf.running) {
      banner.classList.add("hidden");
      return;
    }
    banner.classList.remove("hidden");
    banner.textContent = `正在批量重试失败任务：${rf.processed} / ${rf.total}（成功 ${rf.succeeded}，失败 ${rf.failed}）`;
  }

  function renderDownloadsTable() {
    const tbody = $("downloads-tbody");
    const items = state.downloads.items;
    const total = state.downloads.total;
    const { limit, offset } = state.downloads;

    if (!items.length) {
      tbody.innerHTML = `<tr><td colspan="6"><div class="empty-state">当前筛选条件下没有下载记录。</div></td></tr>`;
    } else {
      tbody.innerHTML = items
        .map((item) => {
          const playBtn = item.file_exists
            ? `<button class="icon-btn dl-preview-btn" data-id="${item.id}" title="在线播放预览">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="5 3 19 12 5 21 5 3"/></svg>
               </button>
               <a class="icon-btn" href="/api/downloads/${item.id}/file?download=true" title="下载到本地">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
               </a>`
            : "";

          return `
            <tr>
              <td class="file-cell">
                <div class="file-name" title="${escapeHtml(item.filename || "")}">${escapeHtml(item.filename || `消息 #${item.message_id}`)}</div>
                ${item.file_path ? `<div class="file-path" title="${escapeHtml(item.file_path)}">${escapeHtml(item.file_path)}</div>` : ""}
                ${item.error ? `<div class="file-err">${escapeHtml(item.error)}</div>` : ""}
              </td>
              <td>
                <div>${escapeHtml(item.chat_title)}</div>
                <div class="muted sm tabular">#${item.message_id}</div>
              </td>
              <td class="tabular">${formatBytes(item.size)}</td>
              <td>${statusBadge(item.status)}</td>
              <td class="muted sm tabular">${escapeHtml(item.updated_at || "")}</td>
              <td class="align-right">
                <div class="row-actions">
                  ${playBtn}
                  <button class="icon-btn dl-retry-btn" data-id="${item.id}" title="重新下载">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/></svg>
                  </button>
                  <button class="icon-btn danger dl-delete-btn" data-id="${item.id}" data-name="${escapeHtml(item.filename || `#${item.message_id}`)}" title="删除记录">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="3 6 5 6 21 6"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6M14 11v6"/></svg>
                  </button>
                </div>
              </td>
            </tr>`;
        })
        .join("");
    }

    const pageNum = Math.floor(offset / limit) + 1;
    const totalPages = Math.max(1, Math.ceil(total / limit));
    $("dl-page-info").textContent = `共 ${total} 条记录 · 第 ${pageNum} / ${totalPages} 页`;
    $("dl-prev-btn").disabled = offset <= 0;
    $("dl-next-btn").disabled = offset + limit >= total;
  }

  // ==================== ACCOUNT & LOGIN ====================

  function renderAccountPage() {
    if (!state.overview) return;
    const st = state.overview.status;

    const noCreds = $("account-no-creds");
    const errBox = $("account-conn-error");
    const profileCard = $("account-profile-card");
    const wizard = $("account-login-wizard");

    noCreds.classList.toggle("hidden", st.has_credentials);
    errBox.classList.toggle("hidden", !(st.connection_state === "error" && st.connection_error));
    if (st.connection_error) {
      $("account-conn-error-text").textContent = st.connection_error;
    }

    if (st.connection_state === "authorized" && st.me) {
      stopQrPolling();
      profileCard.classList.remove("hidden");
      wizard.classList.add("hidden");
      const me = st.me;
      $("profile-avatar").textContent = (me.display_name || "TG").slice(0, 1).toUpperCase();
      $("profile-name").textContent = me.display_name || "Telegram 用户";
      $("profile-meta").textContent = me.username ? `@${me.username}` : "未设置用户名";
      $("profile-id").textContent = String(me.id || "-");
      $("profile-phone").textContent = me.phone_masked || "-";
      $("profile-proxy").textContent = st.proxy_redacted || "无代理直连";
    } else if (st.has_credentials) {
      profileCard.classList.add("hidden");
      wizard.classList.remove("hidden");
      if (st.awaiting_2fa) {
        showTwoFactorStep();
      }
    } else {
      profileCard.classList.add("hidden");
      wizard.classList.add("hidden");
    }
  }

  function setWizardStep(step) {
    document.querySelectorAll(".w-step").forEach((el) => {
      const s = Number(el.dataset.step);
      el.classList.toggle("active", s === step);
      el.classList.toggle("done", s < step);
    });
  }

  function resetPhoneWizard() {
    $("tg-phone-form").classList.remove("hidden");
    $("tg-code-form").classList.add("hidden");
    $("tg-2fa-form").classList.add("hidden");
    setWizardStep(1);
  }

  function showTwoFactorStep() {
    $("tg-phone-form").classList.add("hidden");
    $("tg-code-form").classList.add("hidden");
    $("tg-2fa-form").classList.remove("hidden");
    setWizardStep(3);
  }

  function stopQrPolling() {
    if (state.qrPollTimer) {
      clearInterval(state.qrPollTimer);
      state.qrPollTimer = null;
    }
  }

  async function startQrLogin() {
    stopQrPolling();
    const canvas = $("qr-canvas");
    const statusText = $("qr-status-text");
    canvas.innerHTML = `<span class="muted">正在生成二维码...</span>`;
    try {
      const data = await api("/api/telegram/auth/qr/start", { method: "POST" });
      if (data.status === "authorized") {
        toast("Telegram 登录成功！", "success");
        await loadOverview();
        renderAccountPage();
        return;
      }
      if (data.svg) {
        canvas.innerHTML = data.svg;
        statusText.textContent = "请使用手机 Telegram 扫描上方二维码（约 30 秒内有效）";
      }
      state.qrPollTimer = setInterval(async () => {
        try {
          const qr = await api("/api/telegram/auth/qr/status");
          if (qr.status === "authorized") {
            stopQrPolling();
            toast("扫码登录成功！", "success");
            await loadOverview();
            renderAccountPage();
          } else if (qr.status === "password_required") {
            stopQrPolling();
            statusText.textContent = "扫码成功！请输入两步验证密码。";
            showTwoFactorStep();
          } else if (qr.status === "expired") {
            stopQrPolling();
            canvas.innerHTML = `<span class="muted">二维码已过期</span>`;
            statusText.textContent = "二维码已过期，请点击下方按钮重新生成。";
          } else if (qr.status === "error") {
            stopQrPolling();
            statusText.textContent = `扫码出错：${qr.error || "未知错误"}`;
          }
        } catch (_) {}
      }, 1500);
    } catch (err) {
      canvas.innerHTML = `<span class="muted">生成失败</span>`;
      toast(err.message, "error");
    }
  }

  // ==================== LOGS ====================

  async function loadLogs() {
    try {
      const data = await api("/api/logs?limit=400");
      state.logs = data.items || [];
      renderLogs();
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function matchesLogFilter(entry) {
    if (state.logLevel !== "ALL") {
      const order = { DEBUG: 10, INFO: 20, WARNING: 30, ERROR: 40, CRITICAL: 50 };
      if ((order[entry.level] || 0) < (order[state.logLevel] || 0)) return false;
    }
    if (state.logSearch) {
      const hay = `${entry.timestamp} ${entry.level} ${entry.logger} ${entry.message}`.toLowerCase();
      if (!hay.includes(state.logSearch.toLowerCase())) return false;
    }
    return true;
  }

  function formatLogElement(entry) {
    const div = document.createElement("div");
    div.className = "log-line";
    div.innerHTML = `
      <span class="log-ts">${escapeHtml(entry.timestamp)}</span>
      <span class="log-lvl ${escapeHtml(entry.level)}">${escapeHtml(entry.level)}</span>
      <span class="log-msg">${escapeHtml(entry.message)}</span>`;
    return div;
  }

  function renderLogs() {
    const vp = $("log-viewport");
    vp.innerHTML = "";
    const frag = document.createDocumentFragment();
    state.logs.filter(matchesLogFilter).forEach((entry) => {
      frag.appendChild(formatLogElement(entry));
    });
    vp.appendChild(frag);
    if ($("log-autoscroll").checked) {
      vp.scrollTop = vp.scrollHeight;
    }
  }

  function appendLogLine(entry) {
    if (!matchesLogFilter(entry)) return;
    const vp = $("log-viewport");
    vp.appendChild(formatLogElement(entry));
    while (vp.children.length > 600) {
      vp.firstChild.remove();
    }
    if ($("log-autoscroll").checked) {
      vp.scrollTop = vp.scrollHeight;
    }
  }

  // ==================== SETTINGS & XRAY ====================

  async function loadSettingsPage() {
    try {
      const [cfg, xray] = await Promise.all([api("/api/config"), api("/api/xray/status")]);
      state.config = cfg;
      populateSettingsForm(cfg);
      renderXrayStatus(xray);
    } catch (err) {
      toast(err.message, "error");
    }
  }

  function populateSettingsForm(cfg) {
    $("cfg-path-display").textContent = cfg.config_path + (cfg.config_exists ? "" : "（保存后将自动创建）");
    $("cfg-api-id").value = cfg.telegram.api_id || "";
    $("cfg-api-hash").value = "";
    $("cfg-api-hash-status").textContent = cfg.telegram.has_api_hash
      ? `（已配置：${cfg.telegram.api_hash_masked}）`
      : "（未配置）";
    $("cfg-session").value = cfg.telegram.session || "";
    $("cfg-db").value = cfg.state.db || "";

    $("cfg-destination").value = cfg.download.destination || "";
    $("cfg-tmp-dir").value = cfg.download.tmp_dir || "";
    $("cfg-workers").value = cfg.download.workers || 2;
    $("cfg-history-limit").value = cfg.download.history_limit ?? 200;
    $("cfg-min-mb").value = cfg.download.min_bytes ? Number((cfg.download.min_bytes / 1048576).toFixed(2)) : 0;
    $("cfg-max-mb").value = cfg.download.max_bytes ? Number((cfg.download.max_bytes / 1048576).toFixed(2)) : 0;
    $("cfg-speed-limit").value = cfg.download.speed_limit_mbps ?? 0;
    $("cfg-min-free-gb").value = cfg.download.min_free_gb ?? 0;
    $("cfg-layout").value = cfg.download.layout || "";
    updateLayoutPreview();
    $("cfg-extensions").value = (cfg.download.video_extensions || []).join(", ");
    $("cfg-include-keywords").value = (cfg.download.include_keywords || []).join(", ");
    $("cfg-exclude-keywords").value = (cfg.download.exclude_keywords || []).join(", ");
    $("cfg-scan-on-start").checked = Boolean(cfg.download.scan_on_start);
    $("cfg-dedupe").checked = Boolean(cfg.download.dedupe_by_media);
    $("cfg-overwrite").checked = Boolean(cfg.download.overwrite);
    $("cfg-generate-nfo").checked = Boolean(cfg.download.generate_nfo);

    $("cfg-proxy-url").value = cfg.network.proxy_url || "";
    $("cfg-proxy-rdns").checked = Boolean(cfg.network.proxy_rdns);
    $("proxy-test-result").classList.add("hidden");

    $("cfg-log-level").value = cfg.logging.level || "INFO";
    $("cfg-xray-path").value = cfg.web.xray_config_path || "";
    $("cfg-web-host").value = cfg.web.host || "0.0.0.0";
    $("cfg-web-port").value = cfg.web.port || 8080;
    $("cfg-auto-start").checked = Boolean(cfg.web.auto_start_listener);

    const pwdStatus = $("cfg-pwd-status");
    const pwdControls = $("cfg-pwd-controls");
    if (cfg.web.password_from_env) {
      pwdStatus.textContent = "当前状态：已启用密码保护（由环境变量 WEBUI_PASSWORD 接管，请在 .env / Docker 中修改）";
      pwdControls.classList.add("hidden");
    } else if (cfg.web.auth_enabled) {
      pwdStatus.textContent = "当前状态：已启用密码保护（来自 config.yaml）";
      pwdControls.classList.remove("hidden");
      $("cfg-clear-pwd-btn").classList.remove("hidden");
    } else {
      pwdStatus.textContent = "当前状态：未设置密码（局域网免密直接访问）";
      pwdControls.classList.remove("hidden");
      $("cfg-clear-pwd-btn").classList.add("hidden");
    }

    const bot = cfg.bot || {};
    $("cfg-bot-enabled").checked = Boolean(bot.enabled);
    $("cfg-bot-token").value = "";
    $("cfg-bot-token-status").textContent = bot.token_from_env
      ? `（由环境变量 TELEGRAM_BOT_TOKEN 控制：${bot.token_masked}）`
      : bot.has_token
      ? `（已配置：${bot.token_masked}）`
      : "（未配置）";
    $("cfg-bot-miniapp-url").value = bot.miniapp_url || "";
    $("cfg-bot-allowed-users").value = (bot.allowed_user_ids || []).join(", ");
    const eff = bot.effective_allowed_user_ids || [];
    $("cfg-bot-effective-users").textContent = eff.length
      ? `当前生效白名单：${eff.join(", ")}${!(bot.allowed_user_ids || []).length ? "（自动跟随个人登录账号）" : ""}`
      : "当前暂无生效白名单（登录个人 Telegram 账号后将自动放行你本人，或直接填入你的 User ID）";
    $("cfg-bot-direct").checked = bot.allow_direct_downloads !== false;
    $("cfg-bot-notify-done").checked = bot.notify_on_complete !== false;
    $("cfg-bot-notify-fail").checked = bot.notify_on_failure !== false;
    $("cfg-bot-notify-bf").checked = bot.notify_on_backfill !== false;
    renderBotSettingsBadge();
    populatePostprocessForm(cfg);
  }

  function populatePostprocessForm(cfg) {
    const pp = (cfg && cfg.postprocess) || {};
    $("cfg-emby-url").value = pp.emby_url || "";
    $("cfg-emby-api-key").value = "";
    if (pp.emby_api_key_from_env) {
      $("cfg-emby-key-status").textContent = "（由环境变量 EMBY_API_KEY 控制）";
    } else if (pp.emby_api_key_set) {
      $("cfg-emby-key-status").textContent = "（已配置，留空保持不变）";
    } else {
      $("cfg-emby-key-status").textContent = "（未配置）";
    }
    $("cfg-emby-clear-key").checked = false;
    $("cfg-emby-clear-key-wrap").classList.toggle("hidden", !pp.emby_api_key_set || Boolean(pp.emby_api_key_from_env));
    $("cfg-webhook-url").value = pp.webhook_url || "";
    $("postprocess-test-result").classList.add("hidden");
  }

  function buildPostprocessPayload() {
    const clearKey = $("cfg-emby-clear-key").checked;
    const apiKey = $("cfg-emby-api-key").value.trim();
    const payload = {
      emby_url: $("cfg-emby-url").value.trim(),
      webhook_url: $("cfg-webhook-url").value.trim(),
    };
    if (clearKey) {
      payload.clear_emby_api_key = true;
    } else if (apiKey) {
      payload.emby_api_key = apiKey;
    }
    return payload;
  }

  function renderBotSettingsBadge() {
    const botSt = state.overview && state.overview.status && state.overview.status.bot;
    const badge = $("cfg-bot-status-badge");
    const desc = $("cfg-bot-status-desc");
    if (!botSt || !badge) return;
    const map = {
      running: ["运行中", "success"],
      connecting: ["连接中", "info"],
      disabled: ["未启用", "muted"],
      unconfigured: ["待配置", "warning"],
      error: ["连接异常", "danger"],
    };
    const [label, cls] = map[botSt.state] || [botSt.state, "muted"];
    badge.className = `badge ${cls}`;
    badge.textContent = botSt.bot && botSt.bot.username ? `${label} · @${botSt.bot.username}` : label;
    if (botSt.error) {
      desc.textContent = `Bot 状态提示：${botSt.error}`;
    } else if (botSt.state === "running" && botSt.bot) {
      desc.textContent = `Bot @${botSt.bot.username || botSt.bot.name} 在线运行中，支持命令遥控、转发视频直下与主动推送。`;
    }
  }

  function updateLayoutPreview() {
    const raw = $("cfg-layout").value || "";
    const rendered = raw
      .replaceAll("{chat_title}", "示例频道")
      .replaceAll("{chat_id}", "-1001234567890")
      .replaceAll("{message_id}", "12345")
      .replaceAll("{filename}", "demo_video.mp4")
      .replaceAll("{ext}", ".mp4")
      .replace(/\{date:[^}]+\}/g, "2026-06")
      .replaceAll("{date}", "2026-06-01");
    $("cfg-layout-preview").textContent = rendered || "(空)";
  }

  function renderXrayStatus(xray) {
    const badge = $("xray-status-badge");
    const box = $("xray-summary-box");
    if (!xray || !xray.exists) {
      badge.className = "badge muted";
      badge.textContent = "未生成";
      box.classList.add("hidden");
      return;
    }
    if (xray.error) {
      badge.className = "badge danger";
      badge.textContent = "解析失败";
      box.className = "inline-alert error";
      box.textContent = `配置文件存在但解析出错：${xray.error}`;
      return;
    }
    badge.className = "badge success";
    badge.textContent = "已配置";
    box.className = "inline-alert info";
    box.innerHTML = `
      <div>
        <strong>当前 Xray 节点：</strong>
        <code>${escapeHtml(xray.protocol || "vless")}://${escapeHtml(xray.address)}:${escapeHtml(xray.port)}</code>
        （传输：<code>${escapeHtml(xray.network || "tcp")}</code> · 安全：<code>${escapeHtml(xray.security || "none")}</code> · SOCKS：<code>${escapeHtml(xray.socks_port)}</code> · HTTP：<code>${escapeHtml(xray.http_port)}</code>）
        <div class="sm muted">更新于 ${escapeHtml(xray.updated_at || "-")} · 文件：${escapeHtml(xray.path || "")}</div>
      </div>`;
  }

  // ==================== MODALS ====================

  function openModal(id) {
    $(id).classList.remove("hidden");
  }

  function closeModal(id) {
    $(id).classList.add("hidden");
    if (id === "modal-preview") {
      const video = $("preview-video");
      video.pause();
      video.removeAttribute("src");
      video.load();
    }
  }

  async function openBackfillModal() {
    let chats = state.savedChats;
    if (!chats.length) {
      try {
        const cfg = await api("/api/config");
        chats = cfg.download.chats || [];
        $("bf-limit-input").value = cfg.download.history_limit || 500;
      } catch (_) {}
    } else if (state.config) {
      $("bf-limit-input").value = state.config.download.history_limit || 500;
    }

    const list = $("bf-chat-list");
    if (!chats.length) {
      list.innerHTML = `<div class="muted sm">尚未配置监听频道，请先前往「频道与群组」添加。</div>`;
    } else {
      const titleMap = new Map();
      (state.overview?.status?.resolved_chats || []).forEach((c) => {
        titleMap.set(chatKey(c.input), c.title);
        titleMap.set(chatKey(c.id), c.title);
      });
      state.dialogs.forEach((d) => {
        titleMap.set(chatKey(d.id), d.name);
        if (d.username) titleMap.set(chatKey(d.username), d.name);
      });

      list.innerHTML = chats
        .map((c) => {
          const title = titleMap.get(chatKey(c));
          const label = title ? `${title} (${c})` : String(c);
          return `
            <label class="bf-chat-opt">
              <input type="checkbox" class="bf-chat-check" value="${escapeHtml(String(c))}" checked />
              <span>${escapeHtml(label)}</span>
            </label>`;
        })
        .join("");
    }
    openModal("modal-backfill");
  }

  function openPreviewModal(item) {
    $("modal-preview-title").textContent = item.filename || `消息 #${item.message_id}`;
    $("modal-preview-meta").textContent = `${item.chat_title} · ${formatBytes(item.size)} · ${item.file_path || ""}`;
    const video = $("preview-video");
    video.src = `/api/downloads/${item.id}/file`;
    $("preview-download-link").href = `/api/downloads/${item.id}/file?download=true`;
    openModal("modal-preview");
  }

  // ==================== EVENT BINDINGS ====================

  function bindEvents() {
    // Login form
    $("login-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("login-submit-btn");
      const errBox = $("login-error");
      errBox.classList.add("hidden");
      btn.disabled = true;
      try {
        await api("/api/auth/login", {
          method: "POST",
          body: { password: $("login-password-input").value },
        });
        state.auth.authenticated = true;
        showAppShell();
        await loadOverview();
        connectSSE();
      } catch (err) {
        errBox.textContent = err.message;
        errBox.classList.remove("hidden");
      } finally {
        btn.disabled = false;
      }
    });

    // Logout WebUI
    $("webui-logout-btn").addEventListener("click", async () => {
      try {
        await api("/api/auth/logout", { method: "POST" });
        state.auth.authenticated = false;
        showLoginScreen();
      } catch (err) {
        toast(err.message, "error");
      }
    });

    // Sidebar navigation & shortcuts
    document.querySelectorAll(".nav-item").forEach((btn) => {
      btn.addEventListener("click", () => navigate(btn.dataset.page));
    });

    document.addEventListener("click", (e) => {
      const gotoBtn = e.target.closest("[data-goto]");
      if (gotoBtn) {
        navigate(gotoBtn.dataset.goto);
        return;
      }
      const closeBtn = e.target.closest("[data-close-modal]");
      if (closeBtn) {
        closeModal(closeBtn.dataset.closeModal);
      }
    });

    $("sidebar-open-btn").addEventListener("click", () => {
      $("sidebar").classList.add("open");
      $("sidebar-backdrop").classList.remove("hidden");
    });
    $("sidebar-close-btn").addEventListener("click", closeMobileSidebar);
    $("sidebar-backdrop").addEventListener("click", closeMobileSidebar);

    $("theme-toggle-btn").addEventListener("click", () => {
      const current = document.documentElement.getAttribute("data-theme") || "dark";
      applyTheme(current === "dark" ? "light" : "dark");
    });

    // Topbar actions
    $("topbar-listener-btn").addEventListener("click", async (e) => {
      const btn = e.currentTarget;
      const action = btn.dataset.action || "start";
      btn.disabled = true;
      try {
        await api(`/api/listener/${action}`, { method: "POST" });
        toast(action === "start" ? "已启动实时监听" : "已暂停实时监听", "success");
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("topbar-backfill-btn").addEventListener("click", openBackfillModal);
    $("chats-backfill-all-btn").addEventListener("click", openBackfillModal);

    $("dash-reload-listener-btn").addEventListener("click", async () => {
      try {
        await api("/api/listener/reload", { method: "POST" });
        toast("监听配置已热重载", "success");
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("dash-gc-btn").addEventListener("click", async () => {
      const btn = $("dash-gc-btn");
      btn.disabled = true;
      const origText = btn.textContent;
      btn.textContent = "释放中...";
      try {
        const res = await api("/api/system/gc", { method: "POST" });
        if (res.before && res.after) {
          const diffMb = (Number(res.before.rss_bytes || 0) - Number(res.after.rss_bytes || 0)) / 1048576;
          const delta = diffMb > 0.05 ? `（释放 ${diffMb.toFixed(1)} MB）` : "";
          toast(`内存回收完成：RSS ${formatMb(res.before.rss_bytes)} → ${formatMb(res.after.rss_bytes)}${delta}`, "success");
        } else {
          toast("已执行内存缓存回收", "success");
        }
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
      }
    });

    $("dash-cleanup-btn").addEventListener("click", async () => {
      const btn = $("dash-cleanup-btn");
      btn.disabled = true;
      const origText = btn.textContent;
      btn.textContent = "清理中...";
      try {
        const res = await api("/api/downloads/cleanup", { method: "POST" });
        const freedMb = (Number(res.freed_bytes || 0) / 1048576).toFixed(2);
        toast(
          `清理完成：移除 ${res.removed_records || 0} 条失效记录、${res.removed_tmp_files || 0} 个残留临时文件，释放 ${freedMb} MB`,
          "success"
        );
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
      }
    });

    $("dash-link-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("dash-link-input").value.trim();
      if (!text) {
        toast("请先粘贴至少一条 t.me 消息链接", "warning");
        return;
      }
      const btn = $("dash-link-submit");
      btn.disabled = true;
      const origText = btn.textContent;
      btn.textContent = "处理中...";
      try {
        const res = await api("/api/downloads/from-link", { method: "POST", body: { text } });
        $("dash-link-input").value = "";
        const items = res.items || [];
        const okCount = items.filter((x) => x.outcome === "done").length;
        const failCount = items.filter((x) => x.outcome === "failed").length;
        if (items.length === 1) {
          toast(`链接处理完成：${items[0].detail || items[0].outcome}`, okCount > 0 ? "success" : failCount > 0 ? "warning" : "info");
        } else if (items.length > 1) {
          toast(
            `已处理 ${items.length} 条链接（成功 ${okCount}${failCount > 0 ? `，失败 ${failCount}` : ""}）`,
            okCount > 0 ? "success" : "info"
          );
        } else {
          toast(res.message || "已提交下载任务", "success");
        }
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
      }
    });

    $("active-downloads-list").addEventListener("click", async (e) => {
      const cancelBtn = e.target.closest(".active-cancel-btn");
      if (!cancelBtn) return;
      const taskId = cancelBtn.dataset.taskId;
      if (!taskId) return;
      cancelBtn.disabled = true;
      cancelBtn.textContent = "取消中...";
      try {
        await api(`/api/downloads/active/${encodeURIComponent(taskId)}/cancel`, { method: "POST" });
        toast("已发送取消下载请求", "info");
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
        cancelBtn.disabled = false;
        cancelBtn.textContent = "取消";
      }
    });

    $("backfill-stop-btn").addEventListener("click", async () => {
      try {
        await api("/api/backfill/stop", { method: "POST" });
        toast("已发送停止补抓信号", "info");
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("kpi-failed-card").addEventListener("click", () => {
      state.downloads.status = "failed";
      state.downloads.offset = 0;
      document.querySelectorAll("#dl-status-filter .pill").forEach((p) => {
        p.classList.toggle("active", p.dataset.status === "failed");
      });
      navigate("downloads");
    });

    // Backfill modal
    document.querySelectorAll(".preset-limit").forEach((btn) => {
      btn.addEventListener("click", () => {
        $("bf-limit-input").value = btn.dataset.limit;
      });
    });

    $("backfill-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const limit = Number($("bf-limit-input").value);
      const checked = Array.from(document.querySelectorAll(".bf-chat-check:checked")).map((el) => {
        return /^-?\d+$/.test(el.value) ? Number(el.value) : el.value;
      });
      if (!checked.length) {
        toast("请至少勾选一个频道", "warning");
        return;
      }
      const btn = $("bf-submit-btn");
      btn.disabled = true;
      try {
        await api("/api/backfill/start", {
          method: "POST",
          body: { limit, chats: checked },
        });
        closeModal("modal-backfill");
        toast(`已启动历史补抓（每频道最多 ${limit} 条消息）`, "success");
        navigate("dashboard");
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    // Chats page
    $("manual-chat-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const raw = $("manual-chat-input").value.trim();
      if (!raw) return;
      const val = /^-?\d+$/.test(raw) ? Number(raw) : raw;
      if (!state.draftChats.some((c) => chatKey(c) === chatKey(val))) {
        state.draftChats.push(val);
        renderWatchedChips();
        renderDialogs();
        updateChatsDirtyBar();
      }
      $("manual-chat-input").value = "";
    });

    $("watched-chats-chips").addEventListener("click", (e) => {
      const btn = e.target.closest(".chip-remove-btn");
      if (!btn) return;
      const idx = Number(btn.dataset.index);
      state.draftChats.splice(idx, 1);
      renderWatchedChips();
      renderDialogs();
      updateChatsDirtyBar();
    });

    $("dialogs-container").addEventListener("change", (e) => {
      const sw = e.target.closest(".dialog-toggle");
      if (!sw) return;
      toggleDraftChat(Number(sw.dataset.id), sw.dataset.username);
    });

    $("dialogs-container").addEventListener("click", (e) => {
      const copyBtn = e.target.closest(".dialog-id-btn");
      if (!copyBtn) return;
      navigator.clipboard?.writeText(copyBtn.dataset.copy).then(() => {
        toast(`已复制 ID: ${copyBtn.dataset.copy}`, "info");
      });
    });

    $("dialogs-search").addEventListener("input", (e) => {
      state.dialogSearch = e.target.value;
      renderDialogs();
    });

    $("dialogs-type-filter").addEventListener("click", (e) => {
      const pill = e.target.closest(".pill");
      if (!pill) return;
      state.dialogTypeFilter = pill.dataset.type;
      $("dialogs-type-filter").querySelectorAll(".pill").forEach((p) => p.classList.toggle("active", p === pill));
      renderDialogs();
    });

    $("dialogs-refresh-btn").addEventListener("click", () => fetchDialogs(true));

    $("chats-revert-btn").addEventListener("click", () => {
      state.draftChats = [...state.savedChats];
      renderWatchedChips();
      renderDialogs();
      updateChatsDirtyBar();
    });

    $("chats-save-btn").addEventListener("click", async () => {
      const btn = $("chats-save-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/chats", {
          method: "PUT",
          body: { chats: state.draftChats },
        });
        state.savedChats = [...(res.configured_chats || [])];
        state.draftChats = [...state.savedChats];
        renderWatchedChips();
        renderDialogs();
        updateChatsDirtyBar();
        toast("监听列表已保存并热重载", "success");
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    // Downloads page
    $("dl-link-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("dl-link-input").value.trim();
      if (!text) return;
      const btn = $("dl-link-submit");
      btn.disabled = true;
      try {
        const res = await api("/api/downloads/from-link", { method: "POST", body: { text } });
        $("dl-link-input").value = "";
        const items = res.items || [];
        const okCount = items.filter((x) => x.outcome === "done").length;
        toast(
          items.length === 1
            ? `链接处理完成：${items[0].detail}`
            : `已处理 ${items.length} 条链接（成功下载 ${okCount} 个）`,
          okCount > 0 ? "success" : "info"
        );
        loadDownloads();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("dl-status-filter").addEventListener("click", (e) => {
      const pill = e.target.closest(".pill");
      if (!pill) return;
      state.downloads.status = pill.dataset.status;
      state.downloads.offset = 0;
      $("dl-status-filter").querySelectorAll(".pill").forEach((p) => p.classList.toggle("active", p === pill));
      loadDownloads();
    });

    $("dl-chat-filter").addEventListener("change", (e) => {
      state.downloads.chatId = e.target.value;
      state.downloads.offset = 0;
      loadDownloads();
    });

    let searchDebounce = null;
    $("dl-search-input").addEventListener("input", (e) => {
      clearTimeout(searchDebounce);
      searchDebounce = setTimeout(() => {
        state.downloads.search = e.target.value;
        state.downloads.offset = 0;
        loadDownloads();
      }, 280);
    });

    $("dl-refresh-btn").addEventListener("click", loadDownloads);

    $("dl-retry-all-btn").addEventListener("click", async () => {
      try {
        const res = await api("/api/downloads/retry-failed", { method: "POST" });
        toast(res.message || `已开始批量重试 ${res.total} 条失败记录`, "info");
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("dl-prev-btn").addEventListener("click", () => {
      state.downloads.offset = Math.max(0, state.downloads.offset - state.downloads.limit);
      loadDownloads();
    });

    $("dl-next-btn").addEventListener("click", () => {
      if (state.downloads.offset + state.downloads.limit < state.downloads.total) {
        state.downloads.offset += state.downloads.limit;
        loadDownloads();
      }
    });

    $("downloads-tbody").addEventListener("click", async (e) => {
      const previewBtn = e.target.closest(".dl-preview-btn");
      if (previewBtn) {
        const id = Number(previewBtn.dataset.id);
        const item = state.downloads.items.find((x) => x.id === id);
        if (item) openPreviewModal(item);
        return;
      }

      const retryBtn = e.target.closest(".dl-retry-btn");
      if (retryBtn) {
        const id = Number(retryBtn.dataset.id);
        try {
          await api(`/api/downloads/${id}/retry`, { method: "POST" });
          toast("已加入重新下载队列", "info");
        } catch (err) {
          toast(err.message, "error");
        }
        return;
      }

      const delBtn = e.target.closest(".dl-delete-btn");
      if (delBtn) {
        state.deleteTargetId = Number(delBtn.dataset.id);
        $("delete-record-name").textContent = delBtn.dataset.name || `#${state.deleteTargetId}`;
        $("delete-local-file-check").checked = false;
        openModal("modal-delete");
      }
    });

    $("confirm-delete-btn").addEventListener("click", async () => {
      if (!state.deleteTargetId) return;
      const deleteFile = $("delete-local-file-check").checked;
      const btn = $("confirm-delete-btn");
      btn.disabled = true;
      try {
        const res = await api(
          `/api/downloads/${state.deleteTargetId}?delete_file=${deleteFile ? "true" : "false"}`,
          { method: "DELETE" }
        );
        closeModal("modal-delete");
        toast(res.file_deleted ? "已删除记录和本地文件" : "已删除下载记录", "success");
        loadDownloads();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
        state.deleteTargetId = null;
      }
    });

    // Account page
    $("quick-creds-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        await api("/api/config", {
          method: "PUT",
          body: {
            telegram: {
              api_id: Number($("quick-api-id").value),
              api_hash: $("quick-api-hash").value.trim(),
            },
            network: {
              proxy_url: $("quick-proxy-url").value.trim(),
            },
          },
        });
        toast("API 凭据已保存，正在连接 Telegram...", "success");
        await loadOverview();
        renderAccountPage();
      } catch (err) {
        toast(err.message, "error");
      }
    });

    const handleReconnect = async () => {
      try {
        await api("/api/telegram/reconnect", { method: "POST" });
        toast("已重新连接 Telegram", "info");
        await loadOverview();
        renderAccountPage();
      } catch (err) {
        toast(err.message, "error");
      }
    };
    $("account-reconnect-btn").addEventListener("click", handleReconnect);
    $("profile-reconnect-btn").addEventListener("click", handleReconnect);

    $("profile-logout-btn").addEventListener("click", async () => {
      if (!confirm("确定退出当前 Telegram 登录会话吗？退出后将停止监听下载，需重新登录。")) return;
      try {
        await api("/api/telegram/auth/logout", { method: "POST" });
        toast("已退出 Telegram 登录", "info");
        await loadOverview();
        renderAccountPage();
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("login-mode-tabs").addEventListener("click", (e) => {
      const pill = e.target.closest(".pill");
      if (!pill) return;
      const mode = pill.dataset.mode;
      $("login-mode-tabs").querySelectorAll(".pill").forEach((p) => p.classList.toggle("active", p === pill));
      $("login-panel-phone").classList.toggle("hidden", mode !== "phone");
      $("login-panel-qr").classList.toggle("hidden", mode !== "qr");
      if (mode !== "qr") stopQrPolling();
    });

    $("tg-phone-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("tg-send-code-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/telegram/auth/send-code", {
          method: "POST",
          body: { phone: $("tg-phone-input").value.trim() },
        });
        if (res.status === "authorized") {
          toast("Telegram 已登录！", "success");
          await loadOverview();
          renderAccountPage();
          return;
        }
        $("tg-code-phone").textContent = res.phone || $("tg-phone-input").value.trim();
        $("tg-phone-form").classList.add("hidden");
        $("tg-code-form").classList.remove("hidden");
        setWizardStep(2);
        $("tg-code-input").focus();
        toast("验证码已发送", "success");
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("tg-back-phone-btn").addEventListener("click", resetPhoneWizard);

    $("tg-code-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("tg-verify-code-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/telegram/auth/verify-code", {
          method: "POST",
          body: { code: $("tg-code-input").value.trim() },
        });
        if (res.status === "password_required") {
          showTwoFactorStep();
          $("tg-2fa-input").focus();
          toast("需要输入两步验证密码", "info");
        } else {
          resetPhoneWizard();
          toast("Telegram 登录成功！", "success");
          await loadOverview();
          renderAccountPage();
        }
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("tg-2fa-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("tg-verify-2fa-btn");
      btn.disabled = true;
      try {
        await api("/api/telegram/auth/verify-password", {
          method: "POST",
          body: { password: $("tg-2fa-input").value },
        });
        $("tg-2fa-input").value = "";
        resetPhoneWizard();
        toast("两步验证通过，登录成功！", "success");
        await loadOverview();
        renderAccountPage();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("tg-2fa-cancel-btn").addEventListener("click", () => {
      stopQrPolling();
      resetPhoneWizard();
    });

    $("qr-start-btn").addEventListener("click", startQrLogin);

    // Logs page
    $("log-level-filter").addEventListener("click", (e) => {
      const pill = e.target.closest(".pill");
      if (!pill) return;
      state.logLevel = pill.dataset.level;
      $("log-level-filter").querySelectorAll(".pill").forEach((p) => p.classList.toggle("active", p === pill));
      renderLogs();
    });

    $("log-search-input").addEventListener("input", (e) => {
      state.logSearch = e.target.value;
      renderLogs();
    });

    $("log-pause-btn").addEventListener("click", (e) => {
      state.logPaused = !state.logPaused;
      e.currentTarget.textContent = state.logPaused ? "恢复实时输出" : "暂停滚动";
      if (!state.logPaused) renderLogs();
    });

    $("log-clear-btn").addEventListener("click", () => {
      state.logs = [];
      $("log-viewport").innerHTML = "";
    });

    $("log-export-btn").addEventListener("click", () => {
      const text = state.logs
        .filter(matchesLogFilter)
        .map((l) => `${l.timestamp} ${l.level} ${l.logger}: ${l.message}`)
        .join("\n");
      const blob = new Blob([text], { type: "text/plain;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `telegram-nas-logs-${new Date().toISOString().slice(0, 19).replace(/:/g, "-")}.txt`;
      a.click();
      URL.revokeObjectURL(url);
    });

    // Settings page
    $("cfg-layout").addEventListener("input", updateLayoutPreview);
    document.querySelectorAll(".var-chip").forEach((chip) => {
      chip.addEventListener("click", () => {
        const input = $("cfg-layout");
        const pos = input.selectionStart ?? input.value.length;
        const val = chip.dataset.var;
        input.value = input.value.slice(0, pos) + val + input.value.slice(pos);
        updateLayoutPreview();
        input.focus();
      });
    });

    $("cfg-test-proxy-btn").addEventListener("click", async () => {
      const btn = $("cfg-test-proxy-btn");
      const box = $("proxy-test-result");
      btn.disabled = true;
      box.className = "inline-alert info span-2";
      box.textContent = "正在测试网络连通性...";
      try {
        const res = await api("/api/network/test-proxy", {
          method: "POST",
          body: { proxy_url: $("cfg-proxy-url").value.trim() },
        });
        box.className = `inline-alert ${res.ok ? "success" : "error"} span-2`;
        box.textContent = `${res.target}：${res.message}`;
      } catch (err) {
        box.className = "inline-alert error span-2";
        box.textContent = err.message;
      } finally {
        btn.disabled = false;
      }
    });

    $("settings-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("settings-save-btn");
      btn.disabled = true;
      try {
        const minMb = Number($("cfg-min-mb").value || 0);
        const maxMb = Number($("cfg-max-mb").value || 0);
        const exts = $("cfg-extensions")
          .value.split(/[,;\s]+/)
          .map((s) => s.trim())
          .filter(Boolean);

        const payload = {
          telegram: {
            api_id: $("cfg-api-id").value.trim(),
            api_hash: $("cfg-api-hash").value.trim(),
            session: $("cfg-session").value.trim(),
          },
          network: {
            proxy_url: $("cfg-proxy-url").value.trim(),
            proxy_rdns: $("cfg-proxy-rdns").checked,
          },
          download: {
            destination: $("cfg-destination").value.trim(),
            tmp_dir: $("cfg-tmp-dir").value.trim(),
            workers: Number($("cfg-workers").value || 2),
            history_limit: Number($("cfg-history-limit").value || 0),
            min_bytes: Math.round(Math.max(0, minMb) * 1048576),
            max_bytes: Math.round(Math.max(0, maxMb) * 1048576),
            speed_limit_mbps: Math.max(0, Number($("cfg-speed-limit").value || 0)),
            min_free_gb: Math.max(0, Number($("cfg-min-free-gb").value || 0)),
            layout: $("cfg-layout").value.trim(),
            video_extensions: exts,
            include_keywords: parseCommaKeywords($("cfg-include-keywords").value),
            exclude_keywords: parseCommaKeywords($("cfg-exclude-keywords").value),
            scan_on_start: $("cfg-scan-on-start").checked,
            dedupe_by_media: $("cfg-dedupe").checked,
            overwrite: $("cfg-overwrite").checked,
            generate_nfo: $("cfg-generate-nfo").checked,
          },
          postprocess: buildPostprocessPayload(),
          state: {
            db: $("cfg-db").value.trim(),
          },
          logging: {
            level: $("cfg-log-level").value,
          },
          web: {
            host: $("cfg-web-host").value.trim(),
            port: Number($("cfg-web-port").value || 8080),
            auto_start_listener: $("cfg-auto-start").checked,
            xray_config_path: $("cfg-xray-path").value.trim(),
          },
          bot: {
            enabled: $("cfg-bot-enabled").checked,
            token: $("cfg-bot-token").value.trim(),
            miniapp_url: $("cfg-bot-miniapp-url").value.trim(),
            allowed_user_ids: $("cfg-bot-allowed-users").value.trim(),
            allow_direct_downloads: $("cfg-bot-direct").checked,
            notify_on_complete: $("cfg-bot-notify-done").checked,
            notify_on_failure: $("cfg-bot-notify-fail").checked,
            notify_on_backfill: $("cfg-bot-notify-bf").checked,
          },
        };

        const res = await api("/api/config", { method: "PUT", body: payload });
        state.config = res.config;
        populateSettingsForm(res.config);
        toast(
          res.reconnected
            ? "设置已保存并重新连接 Telegram"
            : res.bot_restarted
            ? "设置已保存并已重启 Telegram Bot"
            : "设置已保存并生效",
          "success"
        );
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("cfg-set-pwd-btn").addEventListener("click", async () => {
      const pwd = $("cfg-new-password").value.trim();
      if (pwd.length < 4) {
        toast("密码长度至少 4 位", "warning");
        return;
      }
      try {
        await api("/api/config", {
          method: "PUT",
          body: { web: { password_action: "set", password: pwd } },
        });
        $("cfg-new-password").value = "";
        toast("WebUI 访问密码已更新，请使用新密码登录", "success");
        state.auth = await api("/api/auth/status");
        showLoginScreen();
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("cfg-clear-pwd-btn").addEventListener("click", async () => {
      if (!confirm("确定关闭 WebUI 访问密码保护吗？关闭后任何可访问该端口的设备都可直接操作面板。")) return;
      try {
        const res = await api("/api/config", {
          method: "PUT",
          body: { web: { password_action: "clear" } },
        });
        state.auth = await api("/api/auth/status");
        showAppShell();
        populateSettingsForm(res.config);
        toast("已关闭 WebUI 密码保护", "info");
      } catch (err) {
        toast(err.message, "error");
      }
    });

    $("cfg-bot-test-btn").addEventListener("click", async () => {
      const btn = $("cfg-bot-test-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/bot/test-notify", { method: "POST" });
        toast(`测试推送已发送（成功 ${res.sent}/${res.total}）`, "success");
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("cfg-bot-reconnect-btn").addEventListener("click", async () => {
      const btn = $("cfg-bot-reconnect-btn");
      btn.disabled = true;
      try {
        await api("/api/bot/reconnect", { method: "POST" });
        toast("已重新启动 Telegram Bot", "info");
        await loadOverview();
        renderBotSettingsBadge();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    // Emby / Jellyfin & Webhook postprocess
    $("cfg-emby-api-key").addEventListener("input", () => {
      if ($("cfg-emby-api-key").value.trim()) {
        $("cfg-emby-clear-key").checked = false;
      }
    });

    $("cfg-pp-save-btn").addEventListener("click", async () => {
      const btn = $("cfg-pp-save-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/config", {
          method: "PUT",
          body: { postprocess: buildPostprocessPayload() },
        });
        state.config = res.config;
        populatePostprocessForm(res.config);
        toast("Emby / Webhook 联动配置已保存", "success");
        await loadOverview();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("cfg-test-emby-btn").addEventListener("click", async () => {
      const btn = $("cfg-test-emby-btn");
      const box = $("postprocess-test-result");
      btn.disabled = true;
      box.className = "inline-alert info span-2";
      box.textContent = "正在测试 Emby / Jellyfin 媒体库刷新...";
      try {
        const res = await api("/api/postprocess/test-emby", {
          method: "POST",
          body: {
            emby_url: $("cfg-emby-url").value.trim(),
            emby_api_key: $("cfg-emby-api-key").value.trim(),
          },
        });
        const msg = res.message || "Emby / Jellyfin 媒体库刷新触发成功";
        box.className = "inline-alert success span-2";
        box.textContent = msg;
        toast(msg, "success");
      } catch (err) {
        box.className = "inline-alert error span-2";
        box.textContent = err.message;
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    $("cfg-test-webhook-btn").addEventListener("click", async () => {
      const btn = $("cfg-test-webhook-btn");
      const box = $("postprocess-test-result");
      btn.disabled = true;
      box.className = "inline-alert info span-2";
      box.textContent = "正在发送测试 Webhook 请求...";
      try {
        const res = await api("/api/postprocess/test-webhook", {
          method: "POST",
          body: {
            webhook_url: $("cfg-webhook-url").value.trim(),
          },
        });
        const msg = res.message || "Webhook 测试推送成功";
        box.className = "inline-alert success span-2";
        box.textContent = msg;
        toast(msg, "success");
      } catch (err) {
        box.className = "inline-alert error span-2";
        box.textContent = err.message;
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });

    // Xray VLESS generator
    $("xray-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("xray-generate-btn");
      btn.disabled = true;
      try {
        const res = await api("/api/xray/generate", {
          method: "POST",
          body: {
            vless_link: $("xray-vless-link").value.trim(),
            listen: $("xray-listen").value.trim(),
            socks_port: Number($("xray-socks-port").value || 10808),
            http_port: Number($("xray-http-port").value || 10809),
            apply_proxy_url: $("xray-apply-proxy").value || null,
          },
        });
        $("xray-vless-link").value = "";
        renderXrayStatus(res.xray);
        toast(
          res.applied_proxy
            ? `Xray 配置已生成，并已自动设置代理为 ${res.applied_proxy}`
            : "Xray 配置文件已生成",
          "success"
        );
        await loadSettingsPage();
      } catch (err) {
        toast(err.message, "error");
      } finally {
        btn.disabled = false;
      }
    });
  }

  document.addEventListener("DOMContentLoaded", bootstrap);
})();
