const $ = (id) => document.getElementById(id);

let pairedHosts = [];
let discoveredHosts = [];
let lastState = null;

async function api(path, body = null) {
  const res = await fetch(path, body ? {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  } : undefined);
  const data = await res.json();
  if (!res.ok) throw new Error(data.error || "Yêu cầu thất bại");
  return data;
}

function formatCode(code) {
  if (!code) return "--- --- ---";
  const digits = String(code).replace(/\D/g, "");
  return digits.length === 9
    ? `${digits.slice(0, 3)} ${digits.slice(3, 6)} ${digits.slice(6, 9)}`
    : code;
}

// Navigation tabs
for (const tab of document.querySelectorAll(".nav-tab")) {
  tab.onclick = () => {
    for (const t of document.querySelectorAll(".nav-tab")) t.classList.remove("active");
    tab.classList.add("active");
    const target = tab.dataset.tab;
    $("view-connect").hidden = target !== "connect";
    $("view-dashboard").hidden = target !== "dashboard";
    $("view-settings").hidden = target !== "settings";
  };
}

// Quick permission chips & Security Mode persistence
const strictCheckbox = $("opt-strict-pin");
const hostAcceptCheckbox = $("opt-host-accept");
const viewOnlyCheckbox = $("opt-view-only");
const noRelayCheckbox = $("opt-no-relay");
const modeBtn = $("btn-security-mode");
let policyHydrated = false;

function currentPerm(name) {
  return document.querySelector(`.toggle-chip[data-perm="${name}"]`)?.classList.contains("active") ?? true;
}

function setPermChip(name, active) {
  document.querySelector(`.toggle-chip[data-perm="${name}"]`)?.classList.toggle("active", Boolean(active));
}

function syncSecurityBadge() {
  const strict = Boolean(
    strictCheckbox?.checked || hostAcceptCheckbox?.checked || viewOnlyCheckbox?.checked || noRelayCheckbox?.checked
  );
  modeBtn.textContent = strict ? "🛡️ Strict Mode" : "⚡ Quick Mode";
  modeBtn.classList.toggle("strict", strict);
}

async function savePolicy() {
  syncSecurityBadge();
  const viewOnly = Boolean(viewOnlyCheckbox?.checked);
  if (viewOnly) {
    setPermChip("input", false);
    setPermChip("gamepad", false);
  }
  const payload = {
    strict_mode: Boolean(strictCheckbox?.checked),
    host_accept_required: Boolean(hostAcceptCheckbox?.checked),
    allow_audio: currentPerm("audio"),
    allow_input: !viewOnly && currentPerm("input"),
    allow_gamepad: !viewOnly && currentPerm("gamepad"),
    allow_clipboard: currentPerm("clipboard"),
    block_public_relay: Boolean(noRelayCheckbox?.checked),
    coord_url: ($("host-coord")?.value || $("code-coord")?.value || "https://lantern-coord-edge.khaihoang004.workers.dev").trim(),
    custom_relay: ($("custom-relay")?.value || "").trim(),
    update_url: ($("update-manifest-url")?.value || "").trim(),
    update_pubkey_hex: lastState?.policy?.update_pubkey_hex || "",
  };
  try {
    const saved = await api("/api/policy", payload);
    if ($("policy-status")) $("policy-status").textContent = "Đã lưu & áp dụng chính sách bảo mật.";
    return saved;
  } catch (err) {
    if ($("policy-status")) $("policy-status").textContent = err.message;
  }
}

modeBtn.onclick = () => {
  const next = !modeBtn.classList.contains("strict");
  strictCheckbox.checked = next;
  hostAcceptCheckbox.checked = next;
  if (!next) {
    viewOnlyCheckbox.checked = false;
    noRelayCheckbox.checked = false;
    setPermChip("input", true);
    setPermChip("gamepad", true);
  }
  void savePolicy();
};

for (const el of [strictCheckbox, hostAcceptCheckbox, viewOnlyCheckbox, noRelayCheckbox]) {
  if (el) el.onchange = () => void savePolicy();
}

for (const chip of document.querySelectorAll(".toggle-chip[data-perm]")) {
  chip.onclick = () => {
    chip.classList.toggle("active");
    if (chip.dataset.perm === "input" && chip.classList.contains("active")) {
      if (viewOnlyCheckbox) viewOnlyCheckbox.checked = false;
    }
    void savePolicy();
  };
}

if ($("btn-save-policy")) {
  $("btn-save-policy").onclick = () => {
    if ($("code-coord") && $("host-coord")) {
      $("code-coord").value = $("host-coord").value;
    }
    void savePolicy();
  };
}

function makeHostCard(title, meta, btnLabel, onClick) {
  const item = document.createElement("div");
  item.className = "host-item";
  const info = document.createElement("div");
  const strong = document.createElement("strong");
  strong.textContent = title;
  const sub = document.createElement("div");
  sub.className = "host-meta";
  sub.textContent = meta;
  info.append(strong, sub);

  const btn = document.createElement("button");
  btn.type = "button";
  btn.textContent = btnLabel;
  btn.onclick = onClick;
  item.append(info, btn);
  return item;
}

function renderHosts() {
  const listDash = $("hosts-list");
  const listQuick = $("hosts-list-quick");
  const select = $("play-host");
  listDash.innerHTML = "";
  listQuick.innerHTML = "";
  select.innerHTML = "";

  for (const h of pairedHosts) {
    const meta = `Đã ghép · ${h.addresses.join(", ")}`;
    listDash.appendChild(makeHostCard(h.name, meta, "Chọn", () => {
      select.value = h.name;
      void loadApps();
    }));
    listQuick.appendChild(makeHostCard(h.name, meta, "Mở ngay", () => {
      select.value = h.name;
      document.querySelector('.nav-tab[data-tab="dashboard"]').click();
      void loadApps();
    }));

    const opt = document.createElement("option");
    opt.value = h.name;
    opt.textContent = `${h.name} (${h.addresses[0]})`;
    select.appendChild(opt);
  }

  for (const d of discoveredHosts) {
    if (pairedHosts.some((p) => p.name.toLowerCase() === d.name.toLowerCase())) continue;
    const meta = `${d.kind} · ${d.addresses.join(", ")}`;
    const fillPair = () => {
      $("pair-host").value = d.addresses[0];
      $("quick-target").value = d.addresses[0];
      $("quick-pin").focus();
    };
    listDash.appendChild(makeHostCard(d.name, meta, "Ghép PIN", fillPair));
    listQuick.appendChild(makeHostCard(d.name, meta, "Chọn IP", fillPair));
  }

  if (!listDash.children.length) {
    listDash.innerHTML = `<p class="muted">Chưa có máy nào. Bấm "Quét LAN" hoặc nhập mã 9 số.</p>`;
  }
  if (!listQuick.children.length) {
    listQuick.innerHTML = `<p class="muted">Chưa thấy máy trên LAN. Nhập mã 9 số ở trên hoặc bấm "Quét LAN".</p>`;
  }
}

async function loadState() {
  const state = await api("/api/state");
  lastState = state;
  pairedHosts = state.paired_hosts || [];
  renderHosts();

  const net = $("net-summary");
  net.innerHTML = "";
  for (const iface of state.interfaces || []) {
    const chip = document.createElement("div");
    chip.className = "net-chip";
    const vpn = iface.vpn_provider ? ` [${iface.vpn_provider}]` : "";
    chip.textContent = `${iface.kind}${vpn}: ${iface.name} → ${iface.ip}`;
    net.appendChild(chip);
  }

  const t = state.telemetry;
  const pill = $("telemetry-pill");
  $("btn-stop").hidden = !state.streaming;
  $("btn-play").disabled = state.streaming;

  if (t && t.connected) {
    pill.classList.add("live");
    const decMode = t.zero_copy ? "ZeroCopy-GPU" : (t.hw_accel ? "HW" : "SW");
    pill.textContent = `${t.render_fps} FPS · ${t.rtt_ms} ms · ${decMode}`;
    $("kpi-fps").textContent = `${t.render_fps} / ${t.decode_fps} FPS`;
    $("kpi-fps-sub").textContent = "Render / Decode thực tế";
    $("kpi-rtt").textContent = `${t.rtt_ms} ms`;
    $("kpi-rtt-sub").textContent = `Jitter: ${t.rtt_var_ms} ms`;
    $("kpi-gpu").textContent = `${(t.last_decode_us / 1000).toFixed(2)} ms`;
    $("kpi-gpu-sub").textContent = `Render ${(t.last_render_us / 1000).toFixed(2)} ms (${decMode})`;
    $("kpi-bw").textContent = `${Math.round(Number($("play-bitrate").value || 25000) / 1000)} Mbps`;
    $("kpi-bw-sub").textContent = `Drop: ${t.dropped_frames} frames`;
  } else {
    pill.classList.remove("live");
    pill.textContent = state.streaming ? "Đang kết nối…" : "Sẵn sàng";
  }

  if (state.app_version && $("app-ver-badge")) {
    $("app-ver-badge").textContent = `v${state.app_version}`;
  }
  if (state.policy && !policyHydrated) {
    policyHydrated = true;
    strictCheckbox.checked = Boolean(state.policy.strict_mode);
    if (hostAcceptCheckbox) hostAcceptCheckbox.checked = Boolean(state.policy.host_accept_required);
    viewOnlyCheckbox.checked = !state.policy.allow_input;
    noRelayCheckbox.checked = Boolean(state.policy.block_public_relay);
    setPermChip("audio", state.policy.allow_audio);
    setPermChip("input", state.policy.allow_input);
    setPermChip("gamepad", state.policy.allow_gamepad);
    setPermChip("clipboard", state.policy.allow_clipboard);
    if (state.policy.coord_url) {
      if ($("host-coord")) $("host-coord").value = state.policy.coord_url;
      if ($("code-coord")) $("code-coord").value = state.policy.coord_url;
    }
    if (state.policy.custom_relay && $("custom-relay")) {
      $("custom-relay").value = state.policy.custom_relay;
    }
    if (state.policy.update_url && $("update-manifest-url")) {
      $("update-manifest-url").value = state.policy.update_url;
    }
    syncSecurityBadge();
  }

  // Pending guest approvals (Host Accept Popup)
  const guestBox = $("guest-accept-box");
  const guestList = $("guest-accept-list");
  if (guestBox && guestList) {
    const pend = state.pending_guests || [];
    guestBox.hidden = pend.length === 0;
    guestList.innerHTML = "";
    for (const g of pend) {
      const row = document.createElement("div");
      row.className = "host-item";
      const info = document.createElement("div");
      const nameEl = document.createElement("strong");
      nameEl.textContent = g.client_name;
      const metaEl = document.createElement("div");
      metaEl.className = "host-meta";
      metaEl.textContent = g.remote_hint;
      info.append(nameEl, metaEl);

      const actions = document.createElement("div");
      actions.className = "row";
      const bView = document.createElement("button");
      bView.type = "button";
      bView.textContent = "Chỉ xem";
      bView.onclick = () => void api("/api/host/guest-decide", { request_id: g.id, approve: true, view_only: true }).then(() => loadState());
      const bFull = document.createElement("button");
      bFull.type = "button";
      bFull.className = "primary";
      bFull.textContent = "Cho phép";
      bFull.onclick = () => void api("/api/host/guest-decide", { request_id: g.id, approve: true, view_only: false }).then(() => loadState());
      const bDeny = document.createElement("button");
      bDeny.type = "button";
      bDeny.className = "danger";
      bDeny.textContent = "Từ chối";
      bDeny.onclick = () => void api("/api/host/guest-decide", { request_id: g.id, approve: false }).then(() => loadState());
      actions.append(bView, bFull, bDeny);
      row.append(info, actions);
      guestList.appendChild(row);
    }
  }

  // Host Share UI
  $("btn-host-start").hidden = state.host_running;
  $("btn-host-stop").hidden = !state.host_running;
  $("btn-host-pin").hidden = !state.host_running;
  $("host-share-box").hidden = !state.host_running;

  const badge = $("host-badge");
  if (state.host_running) {
    const ht = state.host_telemetry || {};
    const pm = state.port_mapping ? ` · ${state.port_mapping.protocol.toUpperCase()}` : "";
    badge.textContent = (ht.session_active ? "Đang phát trực tiếp" : "Đang chờ kết nối") + pm;
    badge.classList.add("ok");

    $("host-code-display").textContent = formatCode(state.host_device_code);
    $("host-pin-badge").textContent = state.host_pin ? `PIN: ${state.host_pin}` : "PIN: ----";

    const encMode = ht.cuda_zerocopy ? "NVENC ZeroCopy" : (ht.nvenc_active ? "NVENC" : "VAAPI/SW");
    if (ht.session_active) {
      $("host-status").textContent = `Đang phát ${ht.width}×${ht.height} @ ${ht.encode_fps} FPS · ${(ht.last_encode_us / 1000).toFixed(2)} ms (${encMode})`;
      if (!t || !t.connected) {
        $("kpi-fps").textContent = `${ht.encode_fps} FPS`;
        $("kpi-gpu").textContent = `${(ht.last_encode_us / 1000).toFixed(2)} ms`;
        $("kpi-gpu-sub").textContent = `Host ${encMode}`;
      }
    } else {
      $("host-status").textContent = "Máy phát đã bật (RTSP :48010). Bấm \"Lấy mã 9 số P2P\" hoặc chia sẻ Link Web.";
    }
  } else {
    badge.textContent = "Đang tắt";
    badge.classList.remove("ok");
    $("host-status").textContent = "Sẵn sàng chia sẻ với độ trễ phần cứng (PipeWire + NVENC/VA-API).";
  }
}

async function loadApps() {
  const host = $("play-host").value;
  if (!host) return;
  try {
    const apps = await api("/api/apps", { host });
    const sel = $("play-app");
    sel.innerHTML = "";
    for (const app of apps) {
      const opt = document.createElement("option");
      opt.value = app.title;
      opt.textContent = app.title;
      sel.appendChild(opt);
    }
    $("play-status").textContent = `Đã tải ${apps.length} mục từ ${host}.`;
  } catch (err) {
    $("play-status").textContent = err.message;
  }
}

$("btn-discover").onclick = async () => {
  $("quick-join-status").textContent = "Đang quét mạng LAN (mDNS)…";
  try {
    discoveredHosts = await api("/api/discover", {});
    renderHosts();
    $("quick-join-status").textContent = `Tìm thấy ${discoveredHosts.length} máy trên LAN.`;
  } catch (err) {
    $("quick-join-status").textContent = err.message;
  }
};

$("quick-join-form").onsubmit = async (e) => {
  e.preventDefault();
  const raw = $("quick-target").value.trim();
  const pin = $("quick-pin").value.trim();
  const status = $("quick-join-status");

  // Parse code from invite URL or raw 9 digits
  let target = raw;
  try {
    if (raw.startsWith("http://") || raw.startsWith("https://")) {
      const u = new URL(raw);
      target = u.searchParams.get("code") || u.hostname;
    }
  } catch {}

  const digits = target.replace(/\s+/g, "");
  status.textContent = "Đang dò lộ trình & kết nối…";
  try {
    if (/^\d{9}$/.test(digits)) {
      if (!/^\d{4,6}$/.test(pin)) {
        status.textContent = "Hãy nhập PIN đi kèm mã phòng 9 số.";
        $("quick-pin").focus();
        return;
      }
      const res = await api("/api/connect-code", {
        coord_url: $("code-coord").value.trim(),
        device_code: digits,
        pin,
      });
      if (res.mode === "wan" && res.watchUrl) {
        const label = res.transport === "p2p-udp" ? "P2P Direct (UDP)" : "Cloudflare Relay (WSS)";
        status.textContent = `Đã nối ${res.hostname} qua ${label} (${res.rttMs} ms). Đang mở màn hình…`;
        window.location.href = res.watchUrl;
        return;
      }
      status.textContent = `Đã ghép ${res.hostname} qua ${res.address} (${res.route}, ${res.rttMs} ms).`;
    } else {
      if (!/^\d{4}$/.test(pin)) {
        status.textContent = "Hãy nhập PIN 4 số của máy đích để ghép đôi LAN/VPN.";
        $("quick-pin").focus();
        return;
      }
      const res = await api("/api/pair", { host: target, pin });
      status.textContent = `Đã ghép thành công với ${res.hostname} (${res.address}).`;
    }
    await loadState();
    await loadApps();
    document.querySelector('.nav-tab[data-tab="dashboard"]').click();
  } catch (err) {
    status.textContent = err.message;
  }
};

$("pair-form").onsubmit = async (e) => {
  e.preventDefault();
  $("pair-status").textContent = "Đang ghép đôi…";
  try {
    const res = await api("/api/pair", {
      host: $("pair-host").value.trim(),
      pin: $("pair-pin").value.trim(),
    });
    $("pair-status").textContent = `Đã ghép thành công với ${res.hostname} (${res.address}).`;
    await loadState();
    await loadApps();
  } catch (err) {
    $("pair-status").textContent = err.message;
  }
};

$("btn-load-apps").onclick = () => void loadApps();

$("btn-play").onclick = async () => {
  const host = $("play-host").value;
  if (!host) {
    $("play-status").textContent = "Hãy ghép đôi và chọn một máy trước.";
    return;
  }
  const [width, height] = $("play-res").value.split("x").map(Number);
  $("play-status").textContent = "Đang mở luồng stream…";
  try {
    await api("/api/play", {
      host,
      app: $("play-app").value || "Desktop",
      width,
      height,
      fps: Number($("play-fps").value),
      bitrate_kbps: Number($("play-bitrate").value),
      codec: $("play-codec").value,
      vsync: $("play-vsync").checked,
      fullscreen: $("play-fullscreen").checked,
    });
    $("play-status").textContent = "Cửa sổ stream Lantern đã mở (Ctrl+Alt+Shift+Q để thoát).";
    await loadState();
  } catch (err) {
    $("play-status").textContent = err.message;
  }
};

$("btn-stop").onclick = async () => {
  await api("/api/stop", {});
  await loadState();
};

$("btn-host-start").onclick = async () => {
  $("host-status").textContent = "Đang khởi động Host & mở port P2P…";
  try {
    const res = await api("/api/host/quick-share", { synthetic: false });
    await loadState();
    if (res.coordRegistered && res.deviceCode) {
      $("host-status").textContent = `Sẵn sàng chia sẻ · Mã P2P: ${formatCode(res.deviceCode)} · Link mời đã sẵn sàng.`;
    } else {
      $("host-status").textContent = "Máy phát đã bật (LAN/Web sẵn sàng; Coordinator P2P hiện chưa bật).";
    }
  } catch (err) {
    $("host-status").textContent = err.message;
  }
};

$("btn-host-stop").onclick = async () => {
  await api("/api/host/stop", {});
  await loadState();
};

$("btn-host-pin").onclick = async () => {
  try {
    await api("/api/host/pin", {});
    await loadState();
  } catch (err) {
    $("host-status").textContent = err.message;
  }
};

$("btn-host-code").onclick = async () => {
  $("host-status").textContent = "Đang đăng ký mã 9 số với Coordinator…";
  try {
    const res = await api("/api/host/register-code", {
      coord_url: $("host-coord").value.trim(),
    });
    await loadState();
    const stunInfo = (res.stunMapped && res.stunMapped.length)
      ? ` · STUN: ${res.stunMapped[0]}${res.symmetricNat ? " (Symmetric NAT)" : ""}`
      : "";
    $("host-status").textContent += ` · Sẵn sàng (${res.deviceCode} / PIN ${res.accessPin}${stunInfo})`;
  } catch (err) {
    $("host-status").textContent = err.message;
  }
};

$("btn-copy-code").onclick = async () => {
  const code = lastState?.host_device_code;
  if (!code) {
    $("host-status").textContent = "Hãy bấm \"Lấy mã 9 số P2P\" trước.";
    return;
  }
  await navigator.clipboard?.writeText(code);
  $("host-status").textContent = `Đã copy mã phòng ${formatCode(code)}.`;
};

$("btn-copy-invite").onclick = async () => {
  const url = lastState?.invite_url || `${window.location.protocol}//${window.location.hostname}:4175/watch?token=${lastState?.viewer_token || ""}`;
  await navigator.clipboard?.writeText(url);
  $("host-status").textContent = `Đã copy link mời Web Viewer: ${url}`;
};

if ($("btn-check-update")) {
  $("btn-check-update").onclick = async () => {
    $("update-status").textContent = "Đang kiểm tra phiên bản mới từ GitHub Releases…";
    try {
      const res = await api("/api/update/check", {
        manifest_url: ($("update-manifest-url")?.value || "").trim() || null,
      });
      if (res.updateAvailable) {
        const sig = res.signatureVerified ? "Chữ ký Ed25519 hợp lệ" : "Chưa có chữ ký xác minh";
        $("update-status").textContent = `Có bản mới v${res.latestVersion} (${sig}): ${res.asset?.url || ""}`;
      } else {
        $("update-status").textContent = `Bạn đang dùng bản mới nhất (v${res.currentVersion}).`;
      }
    } catch (err) {
      $("update-status").textContent = err.message;
    }
  };
}

$("code-form").onsubmit = async (e) => {
  e.preventDefault();
  $("code-status").textContent = "Đang dò lộ trình & ghép đôi…";
  try {
    const res = await api("/api/connect-code", {
      coord_url: $("code-coord").value.trim(),
      device_code: $("code-value").value.trim(),
      pin: $("code-pin").value.trim(),
    });
    if (res.mode === "wan" && res.watchUrl) {
      const label = res.transport === "p2p-udp" ? "P2P Direct (UDP)" : "Cloudflare Relay (WSS)";
      $("code-status").textContent = `Đã nối ${res.hostname} qua ${label} (${res.rttMs} ms). Đang mở màn hình…`;
      window.location.href = res.watchUrl;
      return;
    }
    const vpn = res.vpnProvider ? ` [${res.vpnProvider}]` : "";
    $("code-status").textContent = `Đã ghép ${res.hostname} qua ${res.address} (${res.route}${vpn}, ${res.rttMs} ms).`;
    await loadState();
    await loadApps();
  } catch (err) {
    $("code-status").textContent = err.message;
  }
};

const themeBtn = $("btn-theme");
function applyTheme(theme) {
  const isLight = theme === "light";
  document.documentElement.setAttribute("data-theme", isLight ? "light" : "dark");
  if (themeBtn) themeBtn.textContent = isLight ? "☀️ Light" : "🌙 Dark";
  try { localStorage.setItem("lantern_theme", isLight ? "light" : "dark"); } catch {}
}
if (themeBtn) {
  themeBtn.onclick = () => {
    const cur = document.documentElement.getAttribute("data-theme") === "light" ? "light" : "dark";
    applyTheme(cur === "light" ? "dark" : "light");
  };
}
try {
  applyTheme(localStorage.getItem("lantern_theme") || "dark");
} catch {
  applyTheme("dark");
}

syncSecurityBadge();
document.addEventListener("keydown", (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    document.querySelector('.nav-tab[data-tab="connect"]').click();
    $("quick-target")?.focus();
  }
});
void loadState().then(() => loadApps());
setInterval(() => {
  if (!document.hidden) void loadState().catch(() => {});
}, 1000);
