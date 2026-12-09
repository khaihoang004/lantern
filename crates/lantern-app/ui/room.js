(() => {
  const $ = (id) => document.getElementById(id);
  const qs = new URLSearchParams(location.search);
  const sessionId = qs.get("session") || "";
  if (!sessionId) {
    location.href = "/";
    return;
  }

  const canvas = $("screen");
  const ctx = canvas.getContext("2d", { alpha: false });
  let ws = null;
  let myMemberId = null;
  let myRole = "viewer";
  let roomState = null;
  let awaitingKey = true;
  let videoDecoder = null;
  let currentCodec = -1;
  let framesThisSec = 0;
  let bytesThisSec = 0;
  let lastRttMs = 0;
  let audioMuted = false;
  let audioCtx = null;
  let audioDecoder = null;
  let audioNextTime = 0;

  function showToast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.hidden = false;
    clearTimeout(el._t);
    el._t = setTimeout(() => { el.hidden = true; }, 3500);
  }

  function formatCode(code) {
    const d = String(code || "").replace(/\D/g, "");
    return d.length === 9 ? `${d.slice(0, 3)} ${d.slice(3, 6)} ${d.slice(6, 9)}` : code;
  }

  function isPresenting() {
    return Boolean(roomState && myMemberId && roomState.active_presenter_id === myMemberId);
  }

  function canControlActivePresenter() {
    if (!roomState || isPresenting() || !roomState.active_presenter_id) return false;
    return roomState.room_mode === "remote_control" || roomState.remote_assist_member_id === myMemberId;
  }

  function sendJson(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
    }
  }

  function appendChat(name, text) {
    const list = $("chat-messages");
    const row = document.createElement("div");
    row.className = "chat-item";
    const strong = document.createElement("strong");
    strong.textContent = name;
    const span = document.createElement("span");
    span.textContent = text;
    row.append(strong, span);
    list.appendChild(row);
    list.scrollTop = list.scrollHeight;
  }

  function renderRoomState(rm) {
    roomState = rm;
    $("room-title").textContent = rm.title || "Phòng họp Lantern";
    $("room-code-pill").textContent = `Mã: ${formatCode(rm.room_code)}`;
    $("room-code-pill").onclick = async () => {
      try {
        await navigator.clipboard.writeText(rm.room_code);
        showToast("Đã copy mã phòng " + formatCode(rm.room_code));
      } catch {}
    };

    const me = (rm.members || []).find((m) => m.id === myMemberId);
    if (me) myRole = me.role;

    const modeBadge = $("room-mode-badge");
    if (rm.room_mode === "remote_control") {
      modeBadge.textContent = "Hỗ trợ điều khiển";
      modeBadge.className = "pill live";
    } else if (rm.room_mode === "present") {
      modeBadge.textContent = "Trình chiếu · Chỉ xem";
      modeBadge.className = "pill viewonly";
    } else if (rm.remote_assist_member_id === myMemberId) {
      modeBadge.textContent = "Bạn được cấp quyền điều khiển";
      modeBadge.className = "pill live";
    } else {
      modeBadge.textContent = "Phòng họp · Chỉ xem";
      modeBadge.className = "pill viewonly";
    }

    canvas.classList.toggle("interactive", canControlActivePresenter());

    const presenting = isPresenting();
    const canShare = myRole === "owner" || myRole === "presenter" || Boolean(rm.allow_anyone_share);
    $("btn-share").hidden = presenting || !canShare;
    $("btn-stop-share").hidden = !presenting;
    $("btn-req-share").hidden = presenting || canShare;
    $("btn-overlay-share").hidden = presenting || !canShare;

    const emptyEl = $("empty-stage");
    if (presenting) {
      emptyEl.hidden = false;
      $("empty-stage").querySelector("h2").textContent = "Bạn đang chia sẻ màn hình cho cả phòng";
      $("empty-hint").textContent = rm.remote_assist_member_id
        ? "Một thành viên đang được bạn cấp quyền hỗ trợ điều khiển từ xa."
        : "Mọi người khác đang xem ở chế độ Chỉ xem (không thể chạm chuột/phím của bạn).";
      $("dot").className = "dot ok";
      $("status-text").textContent = "Đang trình chiếu";
    } else if (rm.active_presenter_id) {
      emptyEl.hidden = true;
      $("dot").className = "dot ok";
      $("status-text").textContent = `Đang xem: ${rm.active_presenter_name || "Người chiếu"}`;
      sendStartStream();
    } else {
      emptyEl.hidden = false;
      $("empty-stage").querySelector("h2").textContent = "Chưa có ai chia sẻ màn hình";
      $("empty-hint").textContent = canShare
        ? "Bấm \"Bắt đầu chia sẻ màn hình\" để phát cho mọi người trong phòng."
        : "Chủ phòng đang giữ quyền trình chiếu. Bạn có thể bấm Xin chia sẻ ở thanh trên.";
      $("dot").className = "dot";
      $("status-text").textContent = "Đang chờ người chia sẻ";
      awaitingKey = true;
    }

    // Owner panel
    const isOwner = myRole === "owner";
    $("owner-controls").hidden = !isOwner;
    if (isOwner) {
      $("owner-mode-sel").value = rm.room_mode || "meeting";
      $("chk-room-anyone").checked = Boolean(rm.allow_anyone_share);
      $("chk-room-wait").checked = Boolean(rm.waiting_room);
      $("chk-room-lock").checked = Boolean(rm.locked);
    }

    // Waiting members for owner
    const waiting = (rm.members || []).filter((m) => !m.approved);
    $("waiting-list-box").hidden = !isOwner || waiting.length === 0;
    const wList = $("waiting-list");
    wList.innerHTML = "";
    for (const w of waiting) {
      const row = document.createElement("div");
      row.className = "member-row";
      const lbl = document.createElement("span");
      lbl.textContent = w.name;
      const acts = document.createElement("div");
      acts.className = "member-actions";
      const okBtn = document.createElement("button");
      okBtn.type = "button";
      okBtn.className = "emerald";
      okBtn.textContent = "Duyệt";
      okBtn.onclick = () => sendJson({ type: "approve_member", member_id: w.id });
      const noBtn = document.createElement("button");
      noBtn.type = "button";
      noBtn.className = "danger";
      noBtn.textContent = "Từ chối";
      noBtn.onclick = () => sendJson({ type: "deny_member", member_id: w.id });
      acts.append(okBtn, noBtn);
      row.append(lbl, acts);
      wList.appendChild(row);
    }

    // Approved members
    const approved = (rm.members || []).filter((m) => m.approved);
    $("members-header").textContent = `Thành viên (${approved.length})`;
    const mList = $("members-list");
    mList.innerHTML = "";
    for (const m of approved) {
      const row = document.createElement("div");
      row.className = "member-row";
      const left = document.createElement("div");
      const nameEl = document.createElement("strong");
      nameEl.textContent = m.id === myMemberId ? `${m.name} (Bạn)` : m.name;
      const badges = document.createElement("div");
      badges.className = "member-badges";
      if (m.role === "owner") {
        const b = document.createElement("span");
        b.className = "m-badge owner";
        b.textContent = "Chủ phòng";
        badges.appendChild(b);
      } else if (m.role === "presenter") {
        const b = document.createElement("span");
        b.className = "m-badge";
        b.textContent = "Được chiếu";
        badges.appendChild(b);
      }
      if (rm.active_presenter_id === m.id) {
        const b = document.createElement("span");
        b.className = "m-badge live";
        b.textContent = "Đang chiếu";
        badges.appendChild(b);
      }
      if (rm.remote_assist_member_id === m.id) {
        const b = document.createElement("span");
        b.className = "m-badge ctrl";
        b.textContent = "Có quyền ĐK";
        badges.appendChild(b);
      }
      left.append(nameEl, badges);

      const acts = document.createElement("div");
      acts.className = "member-actions";
      if (isOwner && m.id !== myMemberId && m.role !== "owner") {
        const pBtn = document.createElement("button");
        pBtn.type = "button";
        pBtn.textContent = m.role === "presenter" ? "Thu quyền chiếu" : "Cho chiếu";
        pBtn.onclick = () => sendJson({ type: "grant_presenter", member_id: m.id });
        acts.appendChild(pBtn);
      }
      if ((isOwner || presenting) && rm.active_presenter_id && m.id !== rm.active_presenter_id) {
        const cBtn = document.createElement("button");
        cBtn.type = "button";
        const granted = rm.remote_assist_member_id === m.id;
        cBtn.textContent = granted ? "Tắt ĐK" : "Cấp ĐK";
        cBtn.onclick = () => sendJson({ type: granted ? "revoke_control" : "grant_control", member_id: m.id });
        acts.appendChild(cBtn);
      }
      if (isOwner && m.id !== myMemberId) {
        const kBtn = document.createElement("button");
        kBtn.type = "button";
        kBtn.className = "danger";
        kBtn.textContent = "Đuổi";
        kBtn.onclick = () => sendJson({ type: "kick_member", member_id: m.id });
        acts.appendChild(kBtn);
      }
      row.append(left, acts);
      mList.appendChild(row);
    }
  }

  function sendStartStream() {
    const [w, h] = $("sel-res").value.split("x").map(Number);
    sendJson({
      t: "start",
      w,
      h,
      fps: Number($("sel-fps").value),
      bitrate: Number($("sel-bitrate").value),
      codec: 0,
    });
  }

  function ensureVideoDecoder(codec) {
    if (!("VideoDecoder" in window)) return false;
    if (videoDecoder && currentCodec === codec && videoDecoder.state !== "closed") return true;
    try { if (videoDecoder) videoDecoder.close(); } catch {}
    currentCodec = codec;
    awaitingKey = true;
    videoDecoder = new VideoDecoder({
      output(frame) {
        if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
        }
        ctx.drawImage(frame, 0, 0, canvas.width, canvas.height);
        frame.close();
        framesThisSec++;
      },
      error() {
        awaitingKey = true;
        sendJson({ t: "idr" });
      },
    });
    videoDecoder.configure({
      codec: codec === 1 ? "hvc1.1.6.L120.90" : "avc1.42E01F",
      optimizeForLatency: true,
    });
    return true;
  }

  function handleBinaryMedia(buf) {
    if (buf.byteLength <= 12) return;
    bytesThisSec += buf.byteLength;
    const view = new DataView(buf);
    const kind = view.getUint8(0);
    const flags = view.getUint8(1);
    const codec = view.getUint8(2);
    const tsUs = Number(view.getBigUint64(4, true));
    const payload = new Uint8Array(buf, 12);

    if (kind === 1) {
      if (!ensureVideoDecoder(codec)) return;
      const isKey = (flags & 1) !== 0;
      if (awaitingKey && !isKey) return;
      awaitingKey = false;
      try {
        videoDecoder.decode(new EncodedVideoChunk({
          type: isKey ? "key" : "delta",
          timestamp: tsUs,
          data: payload,
        }));
      } catch {
        awaitingKey = true;
        sendJson({ t: "idr" });
      }
    } else if (kind === 2 && !audioMuted && "AudioDecoder" in window) {
      try {
        if (!audioCtx) {
          audioCtx = new (window.AudioContext || window.webkitAudioContext)({ sampleRate: 48000, latencyHint: "interactive" });
        }
        if (audioCtx.state === "suspended") void audioCtx.resume();
        if (!audioDecoder || audioDecoder.state === "closed") {
          audioDecoder = new AudioDecoder({
            output(audioData) {
              const ch = audioData.numberOfChannels;
              const frames = audioData.numberOfFrames;
              const ab = audioCtx.createBuffer(ch, frames, audioData.sampleRate);
              for (let c = 0; c < ch; c++) {
                const plane = new Float32Array(frames);
                audioData.copyTo(plane, { planeIndex: c, format: "f32-planar" });
                ab.copyToChannel(plane, c);
              }
              audioData.close();
              const src = audioCtx.createBufferSource();
              src.buffer = ab;
              src.connect(audioCtx.destination);
              const now = audioCtx.currentTime;
              if (audioNextTime < now || audioNextTime > now + 0.12) audioNextTime = now + 0.02;
              src.start(audioNextTime);
              audioNextTime += ab.duration;
            },
            error() {},
          });
          audioDecoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });
        }
        audioDecoder.decode(new EncodedAudioChunk({ type: "key", timestamp: tsUs, data: payload }));
      } catch {}
    }
  }

  function connectRoomWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws/room/${encodeURIComponent(sessionId)}`);
    ws.binaryType = "arraybuffer";
    ws.onmessage = (ev) => {
      if (typeof ev.data !== "string") {
        handleBinaryMedia(ev.data);
        return;
      }
      let msg;
      try { msg = JSON.parse(ev.data); } catch { return; }
      if (msg.type === "room_welcome") {
        myMemberId = msg.member_id;
        myRole = msg.role || "viewer";
        $("waiting-overlay").hidden = Boolean(msg.approved);
        if (msg.room) renderRoomState(msg.room);
      } else if (msg.type === "room_approved") {
        $("waiting-overlay").hidden = true;
        showToast("Chủ phòng đã duyệt bạn vào phòng!");
        if (msg.room) renderRoomState(msg.room);
      } else if (msg.type === "room_waiting") {
        myMemberId = msg.member_id || myMemberId;
        $("waiting-overlay").hidden = false;
      } else if (msg.type === "room_state") {
        renderRoomState(msg);
      } else if (msg.type === "room_chat") {
        appendChat(msg.from_name || "Thành viên", msg.text || "");
      } else if (msg.type === "share_request") {
        showToast(`${msg.name} muốn xin quyền chia sẻ màn hình (cấp ở danh sách Thành viên)`);
      } else if (msg.type === "room_error") {
        showToast(msg.error || "Có lỗi xảy ra");
      } else if (msg.t === "pong") {
        lastRttMs = Math.max(0, Math.round(performance.now() - msg.ts));
      } else if (msg.t === "clip") {
        $("clip-text").value = msg.text || "";
        showToast("Đã nhận Clipboard từ người trình chiếu");
      }
    };
    ws.onclose = () => {
      $("dot").className = "dot err";
      $("status-text").textContent = "Đã ngắt kết nối phòng";
    };
  }

  $("btn-share").onclick = () => sendJson({ type: "start_share" });
  $("btn-overlay-share").onclick = () => sendJson({ type: "start_share" });
  $("btn-stop-share").onclick = () => sendJson({ type: "stop_share" });
  $("btn-req-share").onclick = () => {
    sendJson({ type: "request_share" });
    showToast("Đã gửi yêu cầu xin chia sẻ tới Chủ phòng.");
  };

  $("btn-audio").onclick = () => {
    audioMuted = !audioMuted;
    $("btn-audio").textContent = audioMuted ? "🔇 Âm thanh: Tắt" : "🔊 Âm thanh: Bật";
  };
  $("btn-full").onclick = () => {
    if (!document.fullscreenElement) void $("stage").requestFullscreen?.();
    else void document.exitFullscreen?.();
  };
  $("btn-sidebar").onclick = () => { $("sidebar").hidden = !$("sidebar").hidden; };
  $("btn-leave").onclick = async () => {
    try {
      await fetch("/api/rooms/leave", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ session_id: sessionId }),
      });
    } catch {}
    location.href = "/";
  };

  for (const el of [$("sel-res"), $("sel-fps"), $("sel-bitrate")]) {
    el.onchange = () => { if (roomState?.active_presenter_id && !isPresenting()) sendStartStream(); };
  }

  // Owner live settings
  function pushOwnerSettings() {
    sendJson({
      type: "update_room",
      room_mode: $("owner-mode-sel").value,
      allow_anyone_share: $("chk-room-anyone").checked,
      waiting_room: $("chk-room-wait").checked,
      locked: $("chk-room-lock").checked,
    });
  }
  $("owner-mode-sel").onchange = pushOwnerSettings;
  $("chk-room-anyone").onchange = pushOwnerSettings;
  $("chk-room-wait").onchange = pushOwnerSettings;
  $("chk-room-lock").onchange = pushOwnerSettings;

  // Chat
  $("chat-form").onsubmit = (ev) => {
    ev.preventDefault();
    const text = $("chat-input").value.trim();
    if (!text) return;
    sendJson({ type: "room_chat", text });
    $("chat-input").value = "";
  };

  // Clipboard modal
  $("btn-clip").onclick = () => { $("clip-modal").hidden = false; };
  $("btn-clip-close").onclick = () => { $("clip-modal").hidden = true; };
  $("btn-clip-pull").onclick = () => sendJson({ t: "get_clip" });
  $("btn-clip-push").onclick = () => {
    if (!canControlActivePresenter()) {
      showToast("Chế độ Chỉ xem không cho phép ghi Clipboard sang máy chiếu.");
      return;
    }
    sendJson({ t: "clip", text: $("clip-text").value });
    showToast("Đã gửi Clipboard");
  };

  // Input forwarding ONLY when authorized (Remote Control mode or granted Remote Assist)
  canvas.addEventListener("pointermove", (ev) => {
    if (!canControlActivePresenter()) return;
    const rect = canvas.getBoundingClientRect();
    const x = Math.round(((ev.clientX - rect.left) / rect.width) * 65535);
    const y = Math.round(((ev.clientY - rect.top) / rect.height) * 65535);
    sendJson({ t: "abs", x, y });
  });
  canvas.addEventListener("pointerdown", (ev) => {
    if (!canControlActivePresenter()) return;
    const btn = ev.button === 2 ? 3 : ev.button === 1 ? 2 : 1;
    sendJson({ t: "btn", b: btn, d: true });
  });
  canvas.addEventListener("pointerup", (ev) => {
    if (!canControlActivePresenter()) return;
    const btn = ev.button === 2 ? 3 : ev.button === 1 ? 2 : 1;
    sendJson({ t: "btn", b: btn, d: false });
  });
  canvas.addEventListener("contextmenu", (ev) => ev.preventDefault());
  canvas.addEventListener("wheel", (ev) => {
    if (!canControlActivePresenter()) return;
    ev.preventDefault();
    sendJson({ t: "wheel", dy: Math.round(-ev.deltaY) });
  }, { passive: false });
  window.addEventListener("keydown", (ev) => {
    if (!canControlActivePresenter() || ev.target.tagName === "INPUT" || ev.target.tagName === "TEXTAREA") return;
    sendJson({ t: "key", vk: ev.keyCode, d: true });
  });
  window.addEventListener("keyup", (ev) => {
    if (!canControlActivePresenter() || ev.target.tagName === "INPUT" || ev.target.tagName === "TEXTAREA") return;
    sendJson({ t: "key", vk: ev.keyCode, d: false });
  });

  setInterval(() => {
    const mbps = ((bytesThisSec * 8) / 1_000_000).toFixed(1);
    $("stats").textContent = `${framesThisSec} FPS | ${mbps} Mbps | ${lastRttMs} ms`;
    framesThisSec = 0;
    bytesThisSec = 0;
    if (roomState?.active_presenter_id && !isPresenting()) {
      sendJson({ t: "ping", ts: performance.now() });
    }
  }, 1000);

  connectRoomWs();
})();
