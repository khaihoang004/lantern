import { createRoom, isInvite, publish, subscribe } from "./transport.js";

const id = (name) => document.getElementById(name);
const video = id("video");
const empty = id("empty");
const status = id("status");
const role = id("role");
const subtitle = id("subtitle");
const badge = id("badge");
const stage = id("stage");
const navHost = id("nav-host");
const navClient = id("nav-client");

function setVideo(stream) {
  if (video.srcObject !== stream) video.srcObject = stream;
  video.hidden = !stream;
  empty.hidden = Boolean(stream);
}

function setBadge(label, live = false) {
  badge.hidden = !label;
  badge.classList.toggle("live", live);
  badge.textContent = label;
}

function stopTracks(stream) {
  for (const track of stream?.getTracks() ?? []) track.stop();
}

async function nativeRequest(action, data, options = {}) {
  const response = await fetch("/api/native/" + action, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(data),
    ...options,
  });
  const result = await response.json();
  if (!response.ok) throw new Error(result.error || "Không mở được máy phát native.");
  return result;
}

function makeStatsSampler(peer) {
  let previous = null;

  return async () => {
    if (!video.videoWidth) return "";
    const report = await peer.getStats();
    const inbound = [...report.values()].find(
      (row) => row.type === "inbound-rtp" && row.kind === "video",
    );
    const transport = inbound && report.get(inbound.transportId);
    const pair = transport && report.get(transport.selectedCandidatePairId);
    const parts = [video.videoWidth + " × " + video.videoHeight];

    if (inbound && Number.isFinite(inbound.framesDecoded)) {
      const sample = {
        frames: inbound.framesDecoded, time: inbound.timestamp, decode: inbound.totalDecodeTime,
        buffer: inbound.jitterBufferDelay, emitted: inbound.jitterBufferEmittedCount,
      };
      if (previous && sample.time > previous.time && sample.frames >= previous.frames) {
        const frames = sample.frames - previous.frames;
        parts.push(Math.round(1000 * frames / (sample.time - previous.time)) + " FPS");
        const decode = sample.decode - previous.decode;
        const buffer = sample.buffer - previous.buffer;
        const emitted = sample.emitted - previous.emitted;
        if (frames > 0 && Number.isFinite(decode) && decode >= 0) {
          parts.push((1000 * decode / frames).toFixed(1) + " ms giải mã");
        }
        if (emitted > 0 && Number.isFinite(buffer) && buffer >= 0) {
          parts.push((1000 * buffer / emitted).toFixed(1) + " ms đệm");
        }
      }
      previous = sample;
    }
    const local = pair && report.get(pair.localCandidateId);
    const remote = pair && report.get(pair.remoteCandidateId);
    if (local?.candidateType && remote?.candidateType) {
      parts.push([local.candidateType, remote.candidateType].includes("relay") ? "Qua TURN" : "Trực tiếp");
    }
    if (Number.isFinite(pair?.currentRoundTripTime)) {
      parts.push((1000 * pair.currentRoundTripTime).toFixed(1) + " ms RTT");
    }
    return parts.join(" · ");
  };
}

function initSender(nativeAvailable, internetAvailable) {
  const start = id("start");
  const stop = id("stop");
  const create = id("create-room");
  const closeRoom = id("close-room");
  const audio = id("audio-source");
  const scope = id("scope");
  const engine = id("capture-engine");
  const stats = id("stats");
  const metrics = id("native-metrics");
  const pairing = id("pairing");
  const internet = scope.querySelector('[value="internet"]');
  engine.hidden = !nativeAvailable;
  id("capture-engine-label").hidden = !nativeAvailable;
  engine.value = nativeAvailable && !new URLSearchParams(location.search).has("room") ? "native" : "browser";
  const viewerLink = id("open-viewer");
  const viewerUrl = id("viewer-url");
  let capture = null;
  let published = null;
  let nativeId = null;
  let nativeViewer = null;
  let nativeTimer = null;
  let nativeStats = null;
  let generation = 0;

  function engineChanged() {
    const native = engine.value === "native";
    internet.hidden = native || !internetAvailable;
    internet.disabled = internet.hidden;
    if (internet.disabled && scope.value === "internet") scope.value = "local";
    create.hidden = native || Boolean(published);
    start.hidden = !native && !published;
    start.disabled = !native && !navigator.mediaDevices?.getDisplayMedia;
    status.textContent = native
      ? "Xem thử trên máy này hoặc chọn LAN để ghép đôi bằng PIN."
      : "Tạo phòng và mời khách trước khi bắt đầu phát.";
  }

  engine.onchange = engineChanged;
  engineChanged();

  function lockControls(locked) {
    start.disabled = locked;
    audio.disabled = locked;
    scope.disabled = locked;
    engine.disabled = locked;
    navClient.disabled = locked;
  }

  function end() {
    generation++;
    if (nativeId) {
      void nativeRequest("stop", { id: nativeId }, { keepalive: true }).catch(() => {});
      nativeId = null;
    }
    clearTimeout(nativeTimer);
    clearInterval(nativeStats);
    nativeViewer?.close();
    nativeViewer = null;
    stats.hidden = true;
    stats.textContent = "";
    metrics.hidden = true;
    metrics.textContent = "";
    pairing.hidden = true;
    id("pair-address").value = "";
    id("pair-pin").value = "";
    id("empty-title").textContent = "Chưa chia sẻ màn hình";
    published?.close();
    published = null;
    stopTracks(capture);
    capture = null;
    setVideo(null);
    lockControls(false);
    start.hidden = false;
    stop.hidden = true;
    closeRoom.hidden = true;
    id("invitation").hidden = true;
    viewerLink.removeAttribute("href");
    viewerUrl.value = "";
    setBadge("Sẵn sàng");
    engineChanged();
    status.textContent = "Đã đóng phiên.";
  }

  function followNative(state) {
    if (state.id !== nativeId) return;
    if (state.state === "error" || state.state === "stopped") {
      end();
      status.textContent = state.message;
      return;
    }
    if (state.pairing && ["ready", "connected"].includes(state.state)) {
      pairing.hidden = false;
      id("pair-address").value = state.pairing.address;
      id("pair-pin").value = state.pairing.pin;
      id("empty-title").textContent = state.state === "connected"
        ? "Máy nhận đã kết nối" : "Chờ Máy nhận ghép đôi";
      setBadge(state.state === "connected" ? "Đang phát native" : "Chờ ghép đôi", state.state === "connected");
      status.textContent = state.message;
    }
    if (state.state === "ready" && state.viewerToken && !nativeViewer) {
      nativeViewer = subscribe(state.viewerToken, {
        lowLatency: true,
        onStream(stream) {
          setVideo(stream);
        },
        onStatus() {
          setBadge("Đang phát native", true);
          status.textContent = "Máy nhận đang phát video từ NVENC.";
        },
        async onEnd(message) {
          if (state.id !== nativeId) return;
          const finalState = await nativeRequest("status", { id: state.id }).catch(() => null);
          if (state.id !== nativeId) return;
          end();
          status.textContent = finalState?.state === "error" ? finalState.message : message;
        },
      });
      const active = nativeViewer;
      const sample = makeStatsSampler(active.peer);
      nativeStats = setInterval(async () => {
        const line = await sample().catch(() => "");
        if (nativeViewer === active && line) {
          stats.textContent = line;
          stats.hidden = false;
        }
      }, 1000);
    }
    if (state.state !== "connected") status.textContent = state.message;
    if (state.metrics) {
      const { captureFps, encodeFps } = state.metrics;
      metrics.textContent = "Bắt hình " + captureFps + " FPS · NVENC " + encodeFps + " FPS";
      metrics.hidden = false;
    }
    nativeTimer = setTimeout(() => {
      if (state.id !== nativeId) return;
      nativeRequest("status", { id: state.id }).then(followNative).catch((error) => {
        if (state.id !== nativeId) return;
        end();
        status.textContent = error.message;
      });
    }, 350);
  }

  async function beginNative() {
    const session = crypto.randomUUID();
    nativeId = session;
    start.hidden = true;
    stop.hidden = false;
    setBadge("Đang mở máy phát");
    try {
      const state = await nativeRequest("start", { id: session, audio: audio.value, scope: scope.value });
      if (nativeId === session) followNative(state);
      else void nativeRequest("stop", { id: session }, { keepalive: true }).catch(() => {});
    } catch (error) {
      if (nativeId !== session) return;
      end();
      status.textContent = error.message;
    }
  }

  create.onclick = async () => {
    const current = ++generation;
    lockControls(true);
    create.disabled = true;
    status.textContent = "Đang tạo phòng…";
    try {
      const room = await createRoom(scope.value, true);
      const controller = publish(null, room, (message, fatal) => {
        if (fatal) end();
        status.textContent = message;
      });
      if (current !== generation) {
        controller.close();
        return;
      }
      published = controller;
      viewerLink.href = controller.viewerUrl;
      viewerUrl.value = controller.viewerUrl;
      id("invitation").hidden = false;
      create.hidden = true;
      closeRoom.hidden = false;
      start.hidden = false;
      start.disabled = !navigator.mediaDevices?.getDisplayMedia;
      audio.disabled = false;
      setBadge("Phòng đang mở");
      status.textContent = "Gửi link mời. Khách có thể vào phòng trước khi bạn phát.";
    } catch (error) {
      if (current === generation) {
        end();
        status.textContent = error.message;
      }
    } finally {
      create.disabled = false;
    }
  };
  closeRoom.onclick = end;

  start.onclick = async () => {
    lockControls(true);
    status.textContent = "Đang chờ bạn chọn nguồn chia sẻ…";
    if (engine.value === "native") {
      await beginNative();
      return;
    }
    const source = audio.value;
    const controller = published;
    if (!controller) {
      end();
      return;
    }

    try {
      const display = await navigator.mediaDevices.getDisplayMedia({
        video: { frameRate: { ideal: 60, max: 60 } },
        audio: source === "display",
      });
      if (controller !== published) {
        stopTracks(display);
        return;
      }
      capture = display;
      display.getVideoTracks()[0].addEventListener("ended", end, { once: true });

      if (source === "mic") {
        const mic = await navigator.mediaDevices.getUserMedia({ audio: true });
        if (capture !== display) {
          stopTracks(mic);
          return;
        }
        for (const track of mic.getAudioTracks()) display.addTrack(track);
      }

      await controller.start(capture);
      if (controller !== published) return;
      setVideo(capture);
      setBadge("Đang phát", true);
      status.textContent = capture.getAudioTracks().length
        ? "Đang phát hình và tiếng."
        : "Đang phát hình. Nguồn chia sẻ hiện không có tiếng.";
      start.hidden = true;
      stop.hidden = false;
    } catch (error) {
      if (controller !== published) return;
      stopTracks(capture);
      capture = null;
      start.disabled = false;
      audio.disabled = false;
      status.textContent = error.name === "NotAllowedError"
        ? "Bạn chưa cấp quyền chia sẻ hoặc đã hủy chọn nguồn. Phòng vẫn mở."
        : "Không thể bắt đầu phát: " + error.message;
    }
  };

  id("copy").onclick = async () => {
    try {
      await navigator.clipboard.writeText(viewerUrl.value);
      status.textContent = "Đã sao chép link.";
    } catch {
      viewerUrl.select();
      status.textContent = "Nhấn Ctrl+C để sao chép link.";
    }
  };
  stop.onclick = end;
  window.addEventListener("pagehide", end);
}

function showSender() {
  navHost.setAttribute("aria-current", "page");
  navClient.removeAttribute("aria-current");
  role.textContent = "Máy phát";
  subtitle.textContent = "Chọn công nghệ bắt hình và nguồn tiếng để bắt đầu.";
  id("empty-title").textContent = "Chưa chia sẻ màn hình";
  id("join-controls").hidden = true;
  id("sender-controls").hidden = false;
  stage.hidden = false;
  setBadge("Sẵn sàng");

  id("capture-engine").dispatchEvent(new Event("change"));
}

function showJoin() {
  navHost.removeAttribute("aria-current");
  navClient.setAttribute("aria-current", "page");
  role.textContent = "Máy nhận";
  subtitle.textContent = "Nhập địa chỉ và mã PIN từ Máy phát."
  status.textContent = "";
  setBadge("");
  stage.hidden = true;
  id("sender-controls").hidden = true;
  id("join-controls").hidden = false;
  id("join-native").onsubmit = (event) => {
    event.preventDefault();
    const address = id("host-address").value.trim();
    const pin = id("host-pin").value.trim();
    try {
      if (!/^\d{1,3}(?:\.\d{1,3}){3}(?::\d{1,5})?$/.test(address) || !/^\d{8}$/.test(pin)) {
        throw new Error("invalid pair");
      }
      const host = new URL("http://" + address);
      if (!host.port && !address.endsWith(":80")) host.port = "4173";
      host.pathname = "/connect";
      host.hash = pin;
      location.assign(host.href);
    } catch {
      status.textContent = "Kiểm tra địa chỉ IPv4 của Máy phát và PIN 8 chữ số.";
    }
  };
  id("join").onsubmit = (event) => {
    event.preventDefault();
    try {
      const url = new URL(id("join-url").value);
      if (!["http:", "https:"].includes(url.protocol) || url.username || url.password ||
          url.pathname !== "/watch" || !isInvite(url.hash.slice(1))) {
        throw new Error("invalid link");
      }
      location.assign(url.href);
    } catch {
      status.textContent = "Link Lantern Stream không hợp lệ.";
    }
  };
}

function viewer(token) {
  const connect = id("connect");
  const sound = id("sound");
  const fullscreen = id("fullscreen");
  const stats = id("stats");
  let subscription = null;
  let timer = null;

  function end(message) {
    clearInterval(timer);
    timer = null;
    subscription?.close();
    subscription = null;
    setVideo(null);
    sound.hidden = true;
    fullscreen.hidden = true;
    video.muted = true;
    sound.textContent = "Bật tiếng";
    stats.hidden = true;
    stats.textContent = "";
    connect.disabled = false;
    setBadge("Chưa kết nối");
    if (message) status.textContent = message;
  }

  function begin() {
    end();
    connect.disabled = true;
    setBadge("Đang kết nối");
    status.textContent = "Đang kết nối tới máy phát…";

    subscription = subscribe(token, {
      onStream(stream) {
        setVideo(stream);
        sound.hidden = stream.getAudioTracks().length === 0;
        fullscreen.hidden = !video.requestFullscreen;
      },
      onStatus(message) {
        const activeStream = message === "Đang nhận stream.";
        setBadge(activeStream ? "Đang nhận" : "Đang chờ phát", activeStream);
        status.textContent = message;
      },
      onEnd: end,
    });

    const active = subscription;
    const sample = makeStatsSampler(active.peer);
    timer = setInterval(async () => {
      const line = await sample().catch(() => "");
      if (subscription !== active || !line) return;
      stats.textContent = line;
      stats.hidden = false;
    }, 1000);
  }

  sound.onclick = async () => {
    video.muted = !video.muted;
    sound.textContent = video.muted ? "Bật tiếng" : "Tắt tiếng";
    try {
      await video.play();
    } catch {
      video.muted = true;
      sound.textContent = "Bật tiếng";
    }
  };
  fullscreen.onclick = () => video.requestFullscreen().catch(() => {});
  connect.onclick = begin;
  window.addEventListener("pagehide", () => end());
  role.textContent = "Máy nhận";
  subtitle.textContent = "Xem stream từ máy phát.";
  id("empty-title").textContent = "Chờ hình từ máy phát";
  stage.hidden = false;
  id("viewer-controls").hidden = false;
  begin();
}

async function init() {
  if (!window.RTCPeerConnection) {
    status.textContent = "Trình duyệt này chưa hỗ trợ WebRTC.";
    return;
  }
  if (location.pathname === "/connect") {
    role.textContent = "Máy nhận";
    status.textContent = "Đang xác thực PIN…";
    const pin = location.hash.slice(1);
    if (!/^\d{8}$/.test(pin)) {
      status.textContent = "PIN phải có 8 chữ số.";
      return;
    }
    try {
      const session = await nativeRequest("pair", { pin });
      history.replaceState(null, "", location.pathname);
      viewer(session.viewerToken);
    } catch (error) {
      history.replaceState(null, "", "/");
      showJoin();
      id("host-address").value = location.host;
      status.textContent = error.message;
    }
    return;
  }
  if (location.pathname === "/watch") {
    const token = location.hash.slice(1);
    if (isInvite(token)) viewer(token);
    else status.textContent = "Link máy nhận không hợp lệ.";
    return;
  }

  const response = await fetch("/api/options");
  if (!response.ok) throw new Error("Không đọc được cấu hình ứng dụng.");
  const { mode, internet, native } = await response.json();
  if (mode === "full" || mode === "host") {
    navHost.hidden = false;
    navHost.onclick = showSender;
    initSender(native, internet);
  }
  if (mode === "full" || mode === "client") {
    navClient.hidden = false;
    navClient.onclick = showJoin;
  }
  if (mode === "full" || mode === "host") showSender();
  else showJoin();
}

init().catch((error) => { status.textContent = "Không mở được ứng dụng: " + error.message; });
