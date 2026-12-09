const $ = (id) => document.getElementById(id);

let pairedHosts = [];
let discoveredHosts = [];
let lastState = null;
let selectedShareMode = "remote_control";
let consentHydrated = false;

function askConsent({ title, target, detail }) {
  return new Promise((resolve) => {
    const modal = $("consent-modal");
    $("consent-title").textContent = title || "Xác nhận kết nối bên ngoài";
    $("consent-target").textContent = target || "";
    $("consent-detail").textContent = detail || "";
    modal.hidden = false;
    const cleanup = (ok) => {
      modal.hidden = true;
      $("btn-consent-allow").onclick = null;
      $("btn-consent-deny").onclick = null;
      resolve(ok);
    };
    $("btn-consent-allow").onclick = () => cleanup(true);
    $("btn-consent-deny").onclick = () => cleanup(false);
  });
}

async function api(path, body = null) {
  const res = await fetch(path, body !== null ? {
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
function switchTab(target) {
  for (const t of document.querySelectorAll(".nav-tab")) {
    t.classList.toggle("active", t.dataset.tab === target);
  }
  for (const id of ["connect", "rooms", "devices", "dashboard", "settings"]) {
    const pane = $(`view-${id}`);
    if (pane) pane.hidden = id !== target;
  }
  if (target === "devices") {
    void loadDevices();
    void loadTailscale();
  } else if (target === "settings") {
    void loadAccounts();
    void loadAutoRecommend();
  }
}

for (const tab of document.querySelectorAll(".nav-tab")) {
  tab.onclick = () => switchTab(tab.dataset.tab);
}

// 3-Way Share Mode Selector
for (const pill of document.querySelectorAll(".mode-pill[data-share-mode]")) {
  pill.onclick = () => {
    selectedShareMode = pill.dataset.shareMode;
    for (const p of document.querySelectorAll(".mode-pill[data-share-mode]")) {
      p.classList.toggle("active", p === pill);
    }
    if (selectedShareMode === "present") {
      setPermChip("input", false);
      setPermChip("gamepad", false);
    } else if (selectedShareMode === "remote_control") {
      setPermChip("input", true);
    }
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
      switchTab("dashboard");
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

function renderRecentRooms(rooms) {
  const el = $("recent-rooms-list");
  if (!el) return;
  el.innerHTML = "";
  if (!rooms || !rooms.length) {
    el.innerHTML = `<p class="muted">Chưa tham gia phòng nào gần đây.</p>`;
    return;
  }
  for (const r of rooms) {
    const modeLbl = r.room_mode === "present" ? "Trình chiếu" : r.room_mode === "remote_control" ? "Điều khiển" : "Phòng họp";
    el.appendChild(makeHostCard(r.title || r.room_code, `${formatCode(r.room_code)} · ${modeLbl}`, "Vào lại", () => {
      $("room-join-code").value = r.room_code;
      $("room-join-code").focus();
    }));
  }
}

async function loadState() {
  const state = await api("/api/state");
  lastState = state;
  pairedHosts = state.paired_hosts || [];
  renderHosts();
  renderRecentRooms(state.recent_rooms);

  const accBtn = $("btn-account");
  if (accBtn) {
    accBtn.textContent = state.active_account
      ? `🟢 @${state.active_account}`
      : `👤 ${state.guest_name || "Khách"}`;
  }
  if ($("guest-name-input") && document.activeElement !== $("guest-name-input")) {
    $("guest-name-input").value = state.guest_name || "";
  }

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
    if (state.auto_settings && $("auto-preset")) {
      $("auto-enabled").checked = Boolean(state.auto_settings.enabled);
      $("auto-preset").value = state.auto_settings.preset || "auto";
    }
    syncSecurityBadge();
  }
  if (state.consent && !consentHydrated) {
    consentHydrated = true;
    hydrateConsentCheckboxes(state.consent);
  }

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
    $("host-status").textContent = "Sẵn sàng chia sẻ với độ trễ phần cứng (PipeWire / DXGI + HW Encode).";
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

// ---------- Accounts & Guest Switcher ----------
function renderAccountsInto(container, snap) {
  if (!container) return;
  container.innerHTML = "";
  const guestRow = document.createElement("div");
  guestRow.className = "host-item";
  const gInfo = document.createElement("div");
  gInfo.innerHTML = `<strong>👤 Chế độ Khách (${snap.guest_name})</strong><div class="host-meta">Không cần đăng nhập · Nhập mã là vào</div>`;
  const gBtn = document.createElement("button");
  gBtn.type = "button";
  gBtn.textContent = snap.is_guest ? "Đang dùng" : "Chuyển sang";
  gBtn.disabled = snap.is_guest;
  gBtn.onclick = async () => {
    await api("/api/accounts/switch", { username: null });
    await loadAccounts();
    await loadState();
    await loadDevices();
  };
  guestRow.append(gInfo, gBtn);
  container.appendChild(guestRow);

  for (const a of snap.accounts || []) {
    const row = document.createElement("div");
    row.className = "host-item";
    const info = document.createElement("div");
    const st = document.createElement("strong");
    st.textContent = `${a.display_name} (@${a.username})`;
    const mt = document.createElement("div");
    mt.className = "host-meta";
    mt.textContent = `${a.device_count} thiết bị đã lưu · ${a.active ? "Đang hoạt động" : "Đã lưu"}`;
    info.append(st, mt);

    const acts = document.createElement("div");
    acts.className = "row";
    const sw = document.createElement("button");
    sw.type = "button";
    sw.className = a.active ? "emerald" : "primary";
    sw.textContent = a.active ? "Đang bật" : "Chuyển";
    sw.disabled = a.active;
    sw.onclick = async () => {
      await api("/api/accounts/switch", { username: a.username });
      await loadAccounts();
      await loadState();
      await loadDevices();
    };
    const out = document.createElement("button");
    out.type = "button";
    out.className = "danger";
    out.textContent = "Thoát";
    out.onclick = async () => {
      await api("/api/accounts/logout", { username: a.username });
      await loadAccounts();
      await loadState();
      await loadDevices();
    };
    acts.append(sw, out);
    row.append(info, acts);
    container.appendChild(row);
  }
}

async function loadAccounts() {
  const snap = await api("/api/accounts");
  renderAccountsInto($("saved-accounts-list"), snap);
  renderAccountsInto($("modal-accounts-list"), snap);
}

$("btn-account").onclick = async () => {
  await loadAccounts();
  $("account-modal").hidden = false;
};
$("btn-open-auth-modal").onclick = async () => {
  await loadAccounts();
  $("account-modal").hidden = false;
};
$("btn-close-auth-modal").onclick = () => { $("account-modal").hidden = true; };

$("auth-form").onsubmit = async (e) => {
  e.preventDefault();
  $("auth-status").textContent = "Đang đăng nhập…";
  try {
    await api("/api/accounts/login", {
      coord_url: $("host-coord").value.trim(),
      username: $("auth-username").value.trim(),
      password: $("auth-password").value,
    });
    $("auth-status").textContent = "Đăng nhập & đồng bộ thành công!";
    $("account-modal").hidden = true;
    await loadAccounts();
    await loadState();
    await loadDevices();
  } catch (err) {
    $("auth-status").textContent = err.message;
  }
};

$("btn-auth-register").onclick = async () => {
  $("auth-status").textContent = "Đang tạo tài khoản…";
  try {
    await api("/api/accounts/register", {
      coord_url: $("host-coord").value.trim(),
      username: $("auth-username").value.trim(),
      display_name: $("auth-display").value.trim(),
      password: $("auth-password").value,
    });
    $("auth-status").textContent = "Đã tạo tài khoản & đăng nhập!";
    $("account-modal").hidden = true;
    await loadAccounts();
    await loadState();
    await loadDevices();
  } catch (err) {
    $("auth-status").textContent = err.message;
  }
};

$("btn-save-guest").onclick = async () => {
  await api("/api/accounts/guest", { guest_name: $("guest-name-input").value.trim() || "Khách" });
  $("accounts-status").textContent = "Đã chuyển sang chế độ Khách.";
  await loadAccounts();
  await loadState();
};

// ---------- Saved Devices & Tailscale ----------
async function loadDevices() {
  const list = $("saved-devices-list");
  if (!list) return;
  try {
    const res = await api("/api/devices");
    list.innerHTML = "";
    const devs = res.devices || [];
    if (!devs.length) {
      list.innerHTML = `<p class="muted">Chưa có thiết bị nào. Bấm "+ Lưu máy này" hoặc nhập Peer từ Tailscale.</p>`;
      return;
    }
    for (const d of devs) {
      const ips = [d.tailscale_ip ? `TS ${d.tailscale_ip}` : null, ...(d.lan_ips || [])].filter(Boolean).join(", ");
      const meta = `${d.os || "pc"} · ${ips || d.active_code || "Chưa có IP"}`;
      const item = document.createElement("div");
      item.className = "host-item";
      const info = document.createElement("div");
      const st = document.createElement("strong");
      st.textContent = d.name;
      const mt = document.createElement("div");
      mt.className = "host-meta";
      mt.textContent = meta;
      info.append(st, mt);

      const acts = document.createElement("div");
      acts.className = "row";
      const connBtn = document.createElement("button");
      connBtn.type = "button";
      connBtn.className = "primary";
      connBtn.textContent = "Kết nối";
      connBtn.onclick = () => {
        const target = d.tailscale_ip || (d.lan_ips && d.lan_ips[0]) || d.active_code || "";
        $("quick-target").value = target;
        switchTab("connect");
        $("quick-pin").focus();
      };
      const delBtn = document.createElement("button");
      delBtn.type = "button";
      delBtn.className = "danger";
      delBtn.textContent = "Xóa";
      delBtn.onclick = async () => {
        await api("/api/devices/delete", { device_id: d.device_id });
        await loadDevices();
      };
      acts.append(connBtn, delBtn);
      item.append(info, acts);
      list.appendChild(item);
    }
  } catch (err) {
    $("devices-status").textContent = err.message;
  }
}

$("btn-save-self-device").onclick = async () => {
  await api("/api/devices/register-self", {});
  $("devices-status").textContent = "Đã lưu máy hiện tại vào danh sách.";
  await loadDevices();
};

$("btn-sync-devices").onclick = async () => {
  $("devices-status").textContent = "Đang đồng bộ từ Cloud…";
  try {
    await api("/api/devices/sync", {});
    $("devices-status").textContent = "Đã đồng bộ thiết bị & cài đặt từ tài khoản.";
    await loadDevices();
  } catch (err) {
    $("devices-status").textContent = err.message;
  }
};

$("add-device-form").onsubmit = async (e) => {
  e.preventDefault();
  const ip = $("dev-add-ip").value.trim();
  const isTs = ip.startsWith("100.");
  await api("/api/devices/upsert", {
    device_id: "",
    name: $("dev-add-name").value.trim(),
    os: "unknown",
    lan_ips: !isTs && ip ? [ip] : [],
    tailscale_ip: isTs ? ip : null,
    active_code: $("dev-add-code").value.trim() || null,
    tags: [],
    note: "",
    preferred_mode: "remote_control",
    last_seen_ms: 0,
    source: "manual",
  });
  $("dev-add-name").value = "";
  $("dev-add-ip").value = "";
  $("dev-add-code").value = "";
  await loadDevices();
};

const CONSENT_META = [
  {
    id: "consent-ts-local",
    key: "tailscale_local",
    title: "Liên kết Tailscale trên máy",
    target: "Lệnh cục bộ: tailscale status --json",
    detail: "App sẽ đọc trạng thái ứng dụng Tailscale đang đăng nhập trên máy này (IP 100.x, tên Tailnet và danh sách thiết bị đồng cấp) để bạn kết nối trực tiếp mà không qua Relay.",
  },
  {
    id: "consent-ts-api",
    key: "tailscale_api",
    title: "Liên kết Tailscale Cloud API",
    target: "HTTPS: https://api.tailscale.com/api/v2/tailnet/...",
    detail: "App sẽ gửi API Key bạn nhập lên api.tailscale.com để lấy danh sách thiết bị trong Tailnet của bạn.",
  },
  {
    id: "consent-public-stun",
    key: "public_stun",
    title: "Dùng máy chủ STUN công cộng",
    target: "UDP: stun.l.google.com:19302, stun.cloudflare.com:3478",
    detail: "Khi tạo/nhận mã 9 số WAN, app sẽ gửi gói STUN nhỏ ra máy chủ STUN của Google/Cloudflare để dò IP:Port công cộng phục vụ đục lỗ P2P UDP trực tiếp.",
  },
  {
    id: "consent-router-portmap",
    key: "router_portmap",
    title: "Tự động mở port Router cục bộ",
    target: "LAN Gateway: UPnP IGD / NAT-PMP",
    detail: "App sẽ gửi yêu cầu ánh xạ port UDP tạm thời lên Router mạng gia đình/văn phòng để tăng tỉ lệ nối P2P trực tiếp.",
  },
  {
    id: "consent-other-vpn",
    key: "other_vpn_overlays",
    title: "Hiển thị/Quảng bá VPN ngoài (ZeroTier / WireGuard)",
    target: "Interface ảo: zt*, wg*, wireguard",
    detail: "Cho phép đọc IP của card mạng ZeroTier / WireGuard trên máy để kết nối LAN ảo.",
  },
  {
    id: "consent-github-updates",
    key: "github_updates",
    title: "Kiểm tra & Tải cập nhật từ GitHub Releases",
    target: "HTTPS: https://github.com/khaihoang004/lantern/releases",
    detail: "Cho phép kết nối ra GitHub để kiểm tra phiên bản mới (latest.json) và tải bộ cài có chữ ký Ed25519.",
  },
];

function hydrateConsentCheckboxes(c) {
  for (const m of CONSENT_META) {
    const el = $(m.id);
    if (el) el.checked = Boolean(c[m.key]);
  }
}

async function pushConsentFromUi() {
  const payload = {};
  for (const m of CONSENT_META) {
    payload[m.key] = Boolean($(m.id)?.checked);
  }
  const saved = await api("/api/consent", payload);
  if (lastState) lastState.consent = saved;
  consentHydrated = true;
  if ($("consent-status")) {
    $("consent-status").textContent = "Đã cập nhật quyền kết nối bên ngoài.";
  }
  return saved;
}

for (const m of CONSENT_META) {
  const el = $(m.id);
  if (el) {
    el.onchange = async () => {
      if (el.checked) {
        const ok = await askConsent(m);
        if (!ok) {
          el.checked = false;
          return;
        }
      }
      await pushConsentFromUi();
      await loadState();
      await loadTailscale();
    };
  }
}

async function loadTailscale() {
  const list = $("ts-peers-list");
  if (!list) return;
  try {
    const ts = await api("/api/tailscale/status");
    const badge = $("ts-badge");
    $("ts-unlinked-box").hidden = Boolean(ts.linked);
    $("ts-linked-box").hidden = !ts.linked;
    if (!ts.linked) {
      badge.textContent = "Chưa liên kết";
      badge.classList.remove("ok");
      $("ts-config-form").hidden = true;
      return;
    }

    $("ts-config-form").hidden = !ts.api_consented;
    badge.textContent = ts.local_connected ? "Đã liên kết" : (ts.has_api_key ? "API Sẵn sàng" : "Chưa bật daemon");
    badge.classList.toggle("ok", Boolean(ts.local_connected || ts.has_api_key));
    $("ts-tailnet").value = ts.tailnet || "";
    $("ts-prefer-route").checked = Boolean(ts.prefer_tailscale_routing);
    $("ts-self-info").textContent = ts.local_connected
      ? `Máy này: ${ts.self_ip || "?"} (${ts.self_dns || ts.self_hostname}) · Tailnet: ${ts.tailnet || "mặc định"}`
      : (ts.api_error ? `Tailscale API: ${ts.api_error}` : "Đã cấp quyền nhưng Tailscale trên máy chưa đăng nhập/chưa bật.");

    list.innerHTML = "";
    if (!ts.peers || !ts.peers.length) {
      list.innerHTML = `<p class="muted">Không có peer Tailscale nào (hãy kiểm tra đã đăng nhập Tailscale chưa).</p>`;
      return;
    }
    for (const p of ts.peers) {
      const ip = (p.ips && p.ips[0]) || "";
      const st = p.online ? "🟢 Online" : "⚪ Offline";
      list.appendChild(makeHostCard(`${p.hostname} (${st})`, `${p.os} · ${ip} · ${p.dns_name}`, "Kết nối IP", () => {
        $("quick-target").value = ip;
        switchTab("connect");
        $("quick-pin").focus();
      }));
    }
  } catch (err) {
    $("ts-status").textContent = err.message;
  }
}

$("btn-ts-link-local").onclick = async () => {
  const ok = await askConsent({
    title: "Liên kết tài khoản Tailscale trên máy này?",
    target: "Lệnh cục bộ: tailscale status --json",
    detail: "Bạn có đồng ý cho phép Lantern Stream đọc trạng thái ứng dụng Tailscale đang đăng nhập (IP 100.x, tên Tailnet và danh sách thiết bị trong Tailnet) để kết nối trực tiếp P2P?",
  });
  if (!ok) return;
  try {
    await api("/api/tailscale/link", { confirm_consent: true, mode: "local", prefer_tailscale_routing: true });
    consentHydrated = false;
    $("ts-status").textContent = "Đã liên kết Tailscale cục bộ.";
    await loadState();
    await loadTailscale();
  } catch (err) {
    $("ts-status").textContent = err.message;
  }
};

$("btn-ts-show-api").onclick = () => {
  $("ts-config-form").hidden = !$("ts-config-form").hidden;
};

$("btn-ts-unlink").onclick = async () => {
  await api("/api/tailscale/unlink", {});
  consentHydrated = false;
  $("ts-apikey").value = "";
  $("ts-status").textContent = "Đã ngắt liên kết Tailscale và xóa API Key.";
  await loadState();
  await loadTailscale();
};

$("btn-ts-refresh").onclick = () => void loadTailscale();
$("btn-ts-import").onclick = async () => {
  try {
    const res = await api("/api/tailscale/import", {});
    $("ts-status").textContent = `Đã nhập ${res.imported} thiết bị Tailscale vào danh sách đã lưu.`;
    await loadDevices();
  } catch (err) {
    $("ts-status").textContent = err.message;
  }
};
$("ts-config-form").onsubmit = async (e) => {
  e.preventDefault();
  const apiKey = $("ts-apikey").value.trim();
  const ok = await askConsent({
    title: "Cho phép kết nối Tailscale Cloud API?",
    target: "HTTPS: https://api.tailscale.com",
    detail: "Lantern Stream sẽ gửi API Key tới api.tailscale.com để đồng bộ danh sách máy trong Tailnet của bạn.",
  });
  if (!ok) return;
  try {
    await api("/api/tailscale/link", {
      confirm_consent: true,
      mode: lastState?.consent?.tailscale_local ? "both" : "api",
      tailnet: $("ts-tailnet").value.trim(),
      api_key: apiKey,
      prefer_tailscale_routing: $("ts-prefer-route").checked,
    });
    consentHydrated = false;
    $("ts-status").textContent = "Đã liên kết Tailscale API.";
    await loadState();
    await loadTailscale();
  } catch (err) {
    $("ts-status").textContent = err.message;
  }
};

// ---------- Rooms & Meetings ----------
$("create-room-form").onsubmit = async (e) => {
  e.preventDefault();
  $("room-create-status").textContent = "Đang tạo phòng trên Coordinator…";
  try {
    const res = await api("/api/rooms/create", {
      coord_url: $("host-coord").value.trim(),
      title: $("room-create-title").value.trim() || null,
      room_mode: $("room-create-mode").value,
      access_pin: $("room-create-pin").value.trim(),
      allow_anyone_share: $("room-create-anyone").checked,
      waiting_room: $("room-create-wait").checked,
      display_name: $("room-create-name").value.trim() || null,
    });
    if (res.roomUrl) window.location.href = res.roomUrl;
  } catch (err) {
    $("room-create-status").textContent = err.message;
  }
};

$("join-room-form").onsubmit = async (e) => {
  e.preventDefault();
  $("room-join-status").textContent = "Đang vào phòng…";
  try {
    const res = await api("/api/rooms/join", {
      coord_url: $("code-coord").value.trim(),
      room_code: $("room-join-code").value.trim(),
      pin: $("room-join-pin").value.trim(),
      display_name: $("room-join-name").value.trim() || null,
    });
    if (res.roomUrl) window.location.href = res.roomUrl;
  } catch (err) {
    $("room-join-status").textContent = err.message;
  }
};

// ---------- Auto-Settings ----------
async function loadAutoRecommend() {
  try {
    const preset = $("auto-preset")?.value || "auto";
    const rec = await api(`/api/auto-settings/recommend?preset=${encodeURIComponent(preset)}`);
    if ($("auto-preview")) {
      $("auto-preview").textContent = `${rec.width}×${rec.height} @ ${rec.fps} FPS · ${rec.bitrate_kbps} kbps · ${rec.codec.toUpperCase()} (${rec.network_class}) — ${rec.reason}`;
    }
    return rec;
  } catch {
    return null;
  }
}

async function applyAutoSettings(presetOverride = null) {
  const res = await api("/api/auto-settings/apply", {
    preset: presetOverride || $("auto-preset")?.value || "auto",
  });
  const r = res.recommendation;
  if ($("play-res")) $("play-res").value = `${r.width}x${r.height}`;
  if ($("play-fps")) $("play-fps").value = String(r.fps);
  if ($("play-codec")) $("play-codec").value = r.codec;
  if ($("play-bitrate")) $("play-bitrate").value = String(r.bitrate_kbps);
  policyHydrated = false;
  await loadState();
  await loadAutoRecommend();
  if ($("auto-status")) $("auto-status").textContent = `Đã áp dụng hồ sơ ${r.preset}: ${r.reason}`;
  return r;
}

if ($("auto-preset")) $("auto-preset").onchange = () => void loadAutoRecommend();
if ($("btn-apply-auto")) $("btn-apply-auto").onclick = () => void applyAutoSettings();
if ($("btn-dash-autotune")) {
  $("btn-dash-autotune").onclick = async () => {
    const r = await applyAutoSettings("auto");
    $("play-status").textContent = `Auto-Tune: ${r.width}×${r.height} @ ${r.fps} FPS · ${r.bitrate_kbps} kbps (${r.network_class}).`;
  };
}

// ---------- Existing Actions + Smart Join ----------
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

  let target = raw;
  try {
    if (raw.startsWith("http://") || raw.startsWith("https://")) {
      const u = new URL(raw);
      target = u.searchParams.get("code") || u.hostname;
    }
  } catch {}

  const digits = target.replace(/\s+/g, "");
  status.textContent = "Đang dò loại phòng & kết nối…";
  try {
    if (/^\d{9}$/.test(digits)) {
      const res = await api("/api/smart-join", {
        coord_url: $("code-coord").value.trim(),
        device_code: digits,
        pin,
      });
      if (res.mode === "room" && res.roomUrl) {
        status.textContent = `Đang vào phòng "${res.title}"…`;
        window.location.href = res.roomUrl;
        return;
      }
      if (res.mode === "wan" && res.watchUrl) {
        const label = res.transport === "p2p-udp" ? "P2P Direct (UDP)" : "Cloudflare Relay (WSS)";
        status.textContent = `Đã nối ${res.hostname} qua ${label} (${res.rttMs} ms). Đang mở màn hình…`;
        window.location.href = res.watchUrl;
        return;
      }
      status.textContent = `Đã ghép ${res.hostname} qua ${res.address} (${res.route}, ${res.rttMs} ms).`;
    } else {
      if (!/^\d{4}$/.test(pin)) {
        status.textContent = "Hãy nhập PIN 4 số của máy đích để ghép đôi LAN/Tailscale.";
        $("quick-pin").focus();
        return;
      }
      const res = await api("/api/pair", { host: target, pin });
      status.textContent = `Đã ghép thành công với ${res.hostname} (${res.address}).`;
    }
    await loadState();
    await loadApps();
    switchTab("dashboard");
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
  if (selectedShareMode === "meeting") {
    $("host-status").textContent = "Đang tạo Phòng họp & mở màn hình trình chiếu…";
    try {
      const res = await api("/api/rooms/create", {
        coord_url: $("host-coord").value.trim(),
        room_mode: "meeting",
        allow_anyone_share: true,
      });
      if (res.roomUrl) window.location.href = res.roomUrl;
      return;
    } catch (err) {
      $("host-status").textContent = err.message;
      return;
    }
  }
  $("host-status").textContent = "Đang khởi động Host & mở port P2P…";
  try {
    const res = await api("/api/host/quick-share", {
      synthetic: false,
      room_mode: selectedShareMode,
    });
    await loadState();
    if (res.coordRegistered && res.deviceCode) {
      const modeText = selectedShareMode === "present" ? "Trình chiếu (Chỉ xem)" : "Điều khiển từ xa";
      $("host-status").textContent = `[${modeText}] Sẵn sàng · Mã P2P: ${formatCode(res.deviceCode)}.`;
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

async function ensureGithubUpdateConsent() {
  if (lastState?.consent?.github_updates) return true;
  const ok = await askConsent({
    title: "Cho phép kết nối GitHub Releases?",
    target: "HTTPS: https://github.com/khaihoang004/lantern/releases",
    detail: "Để kiểm tra hoặc tải bản cập nhật có chữ ký Ed25519, app cần gửi yêu cầu HTTPS tới github.com. Bạn có đồng ý không?",
  });
  if (!ok) return false;
  if ($("consent-github-updates")) $("consent-github-updates").checked = true;
  await pushConsentFromUi();
  return true;
}

if ($("btn-check-update")) {
  $("btn-check-update").onclick = async () => {
    const manifestUrl = ($("update-manifest-url")?.value || "").trim() || null;
    if (!(await ensureGithubUpdateConsent())) return;
    $("update-status").textContent = "Đang kiểm tra phiên bản mới từ GitHub Releases…";
    try {
      const res = await api("/api/update/check", {
        manifest_url: manifestUrl,
        confirm_consent: true,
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

if ($("btn-install-update")) {
  $("btn-install-update").onclick = async () => {
    if (!(await ensureGithubUpdateConsent())) return;
    $("update-status").textContent = "Đang tải gói cài đặt & xác minh chữ ký Ed25519 + SHA-256…";
    try {
      const res = await api("/api/update/install", {
        manifest_url: ($("update-manifest-url")?.value || "").trim() || null,
        launch_installer: true,
        confirm_consent: true,
      });
      $("update-status").textContent = res.launched
        ? `Đã xác minh & mở bộ cài v${res.version} (${(res.bytes / 1048576).toFixed(1)} MB).`
        : `Đã tải & xác minh Ed25519 v${res.version} tại: ${res.savedPath}`;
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
    switchTab("connect");
    $("quick-target")?.focus();
  }
});
void loadState().then(() => loadApps());
setInterval(() => {
  if (!document.hidden) void loadState().catch(() => {});
}, 1200);
