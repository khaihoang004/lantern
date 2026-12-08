const get = (id) => document.getElementById(id);
const status = get("engine-status");
let changing = false;
let lookupVersion = 0;
const scope = get("host-scope");
const addressPanel = get("public-address-panel");
const lookup = get("lookup-ip");
const address = get("public-address");
const addressLabel = get("public-address-label");
const addressStatus = get("public-address-status");

function showInternetHelp() {
  get("internet-help").hidden = scope.value !== "internet";
}

scope.onchange = showInternetHelp;

function showStates(states) {
  for (const [role, state] of Object.entries(states)) {
    get(role + "-panel").hidden = false;
    const badge = get(role + "-state");
    badge.textContent = state.running ? "Đang chạy"
      : state.exitCode ? "Đã thoát (" + state.exitCode + ")"
      : state.available ? "Sẵn sàng" : "Chưa cài engine";
    badge.classList.toggle("live", state.running);
    get(role + "-start").hidden = state.running;
    get(role + "-start").disabled = changing || !state.available;
    get(role + "-stop").hidden = !state.running;
    get(role + "-stop").disabled = changing;
    if (role === "host") {
      if (state.running) scope.value = state.scope;
      scope.disabled = changing || state.running;
      showInternetHelp();
      get("host-settings").hidden = !state.running;
      const showAddress = state.running && state.scope === "internet";
      if (!showAddress && !addressPanel.hidden) {
        lookupVersion++;
        address.value = "";
        address.hidden = addressLabel.hidden = true;
        lookup.disabled = false;
        addressStatus.textContent = "";
      }
      addressPanel.hidden = !showAddress;
    }
  }
}

async function refresh() {
  const response = await fetch("/api/desktop");
  if (!response.ok) throw new Error("Không đọc được trạng thái engine.");
  showStates(await response.json());
}

async function run(role, action) {
  if (changing) return;
  changing = true;
  status.textContent = "";
  for (const button of document.querySelectorAll(".actions button")) button.disabled = true;
  try {
    const response = await fetch("/api/desktop", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ role, action, scope: scope.value }),
    });
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || "Không chạy được engine.");
    if (action === "start" && role === "host") {
      status.textContent = "Nếu hệ điều hành hỏi quyền bắt màn hình, hãy chọn nguồn và cấp quyền.";
    }
  } catch (error) {
    status.textContent = error.message;
  } finally {
    changing = false;
    await refresh().catch((error) => { status.textContent = error.message; });
  }
}

lookup.onclick = async () => {
  const version = ++lookupVersion;
  lookup.disabled = true;
  addressStatus.textContent = "Đang lấy địa chỉ…";
  address.hidden = addressLabel.hidden = true;
  try {
    const response = await fetch("/api/desktop", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ role: "host", action: "public-address" }),
    });
    const data = await response.json();
    if (version !== lookupVersion) return;
    if (!response.ok) throw new Error(data.error);
    address.value = data.address;
    address.hidden = addressLabel.hidden = false;
    addressStatus.textContent = "Thử kết nối từ mạng khác để kiểm tra router đã cho lưu lượng đi qua.";
  } catch (error) {
    if (version === lookupVersion) addressStatus.textContent = error.message;
  } finally {
    if (version === lookupVersion) lookup.disabled = false;
  }
};

for (const role of ["host", "client"]) {
  for (const action of ["start", "stop"]) {
    get(role + "-" + action).onclick = () => run(role, action);
  }
}
refresh().then(() => {
  const unavailable = [...document.querySelectorAll(".desktop-panel:not([hidden]) .badge")]
    .some((badge) => badge.textContent === "Chưa cài engine");
  status.textContent = unavailable
    ? "Cài engine tương ứng hoặc chạy lại Lantern với đường dẫn tới executable."
    : "";
}).catch((error) => {
  status.textContent = error.message;
});
setInterval(() => {
  if (!changing && !document.hidden) void refresh().catch(() => {});
}, 1800);

get("watch-invite").onsubmit = (event) => {
  event.preventDefault();
  try {
    const url = new URL(get("watch-link").value.trim());
    if (!["https:", "http:"].includes(url.protocol) || url.username || url.password ||
        url.pathname !== "/watch" || !/^#[A-Za-z0-9_-]{43}$/.test(url.hash)) {
      throw new Error("invalid invite");
    }
    location.assign(url.href);
  } catch {
    status.textContent = "Link mời Lantern không hợp lệ.";
  }
};
