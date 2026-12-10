import { DurableObject } from "cloudflare:workers";

const TTL_MS = 15 * 60 * 1000;
const ROOM_TTL_MS = 6 * 60 * 60 * 1000;
const ACCOUNT_TOKEN_TTL_MS = 30 * 24 * 60 * 60 * 1000;
const LOCKOUT_MS = 5 * 60 * 1000;
const MAX_FAILS = 3;
const MAX_GLOBAL_FAILS = 10;
const PBKDF2_ITERS = 100_000;
const INPUT_CMDS = new Set(["abs", "rel", "btn", "wheel", "key", "pad", "text"]);
const PRESENTER_CTRL_CMDS = new Set(["start", "abr", "idr", "ping"]);

function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Access-Control-Allow-Origin": "*",
      "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
      "Access-Control-Allow-Headers": "Content-Type, Authorization",
    },
  });
}

function bytesToHex(arr) {
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

function hexToBytes(hex) {
  const clean = (hex || "").trim();
  const out = new Uint8Array(clean.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16) || 0;
  }
  return out;
}

async function sha256Hex(text) {
  const buf = new TextEncoder().encode(text);
  const hash = await crypto.subtle.digest("SHA-256", buf);
  return bytesToHex(new Uint8Array(hash));
}

async function hmacSha256Hex(secretHex, text) {
  const key = await crypto.subtle.importKey(
    "raw",
    hexToBytes(secretHex),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(text));
  return bytesToHex(new Uint8Array(sig));
}

async function pbkdf2Hex(password, saltHex) {
  const baseKey = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password),
    "PBKDF2",
    false,
    ["deriveBits"],
  );
  const bits = await crypto.subtle.deriveBits(
    {
      name: "PBKDF2",
      salt: hexToBytes(saltHex),
      iterations: PBKDF2_ITERS,
      hash: "SHA-256",
    },
    baseKey,
    256,
  );
  return bytesToHex(new Uint8Array(bits));
}

function ctEqual(a, b) {
  if (typeof a !== "string" || typeof b !== "string" || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }
  return diff === 0;
}

function randomHex(bytes = 16) {
  const arr = new Uint8Array(bytes);
  crypto.getRandomValues(arr);
  return bytesToHex(arr);
}

function randomNineDigitCode() {
  const arr = new Uint32Array(1);
  crypto.getRandomValues(arr);
  return String((arr[0] % 900_000_000) + 100_000_000);
}

function normalizeUsername(raw) {
  return String(raw || "").trim().toLowerCase();
}

function validUsername(u) {
  return /^[a-z0-9._-]{3,32}$/.test(u);
}

function parseBearerToken(authHeader) {
  const raw = String(authHeader || "").trim();
  if (!raw.toLowerCase().startsWith("bearer ")) return null;
  const tok = raw.slice(7).trim();
  const parts = tok.split(".");
  if (parts.length < 3) return null;
  const sigHex = parts[parts.length - 1];
  const expiresMs = Number(parts[parts.length - 2]);
  const username = normalizeUsername(parts.slice(0, parts.length - 2).join("."));
  if (!validUsername(username) || !Number.isFinite(expiresMs) || !sigHex) return null;
  return { token: tok, username, expiresMs, sigHex };
}

function defaultAccountSettings() {
  return {
    auto_tune: true,
    preset: "auto",
    default_room_mode: "remote_control",
    theme: "dark",
    prefer_tailscale: true,
    tailnet_name: "",
    recent_rooms: [],
  };
}

function publicAccountPayload(acct) {
  return {
    profile: {
      username: acct.username,
      display_name: acct.displayName,
      created_at_ms: acct.createdAtMs,
    },
    devices: acct.devices || [],
    recent_rooms: acct.settings?.recent_rooms || [],
    settings: acct.settings || defaultAccountSettings(),
  };
}

function buildRoomStateMsg(room, members) {
  const list = Object.values(members).map((m) => ({
    id: m.id,
    name: m.name,
    account: m.account || null,
    role: m.role,
    approved: Boolean(m.approved),
    joined_at_ms: m.joinedAtMs,
    mic_on: Boolean(m.mic_on),
    cam_on: Boolean(m.cam_on),
    hand_raised: Boolean(m.hand_raised),
    noise_filter: Boolean(m.noise_filter),
    muted_by_host: Boolean(m.muted_by_host),
  }));
  const active = room.activePresenterId ? members[room.activePresenterId] : null;
  return {
    type: "room_state",
    room_code: room.roomCode,
    title: room.title,
    room_mode: room.roomMode,
    requires_pin: Boolean(room.requiresPin),
    waiting_room: Boolean(room.waitingRoom),
    locked: Boolean(room.locked),
    allow_anyone_share: Boolean(room.allowAnyoneShare),
    active_presenter_id: room.activePresenterId || null,
    active_presenter_name: active ? active.name : null,
    remote_assist_member_id: room.remoteAssistMemberId || null,
    spotlight_member_id: room.spotlightMemberId || null,
    participant_count: list.filter((m) => m.approved).length,
    members: list,
  };
}

export class RoomCoordinator extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    if (typeof WebSocketRequestResponsePair === "function" && typeof ctx?.setWebSocketAutoResponse === "function") {
      ctx.setWebSocketAutoResponse(
        new WebSocketRequestResponsePair('{"type":"keepalive"}', '{"type":"pong"}')
      );
    }
  }

  async issueAccountToken(acct) {
    const expiresAtMs = Date.now() + ACCOUNT_TOKEN_TTL_MS;
    const payload = `${acct.username}.${expiresAtMs}`;
    const sig = await hmacSha256Hex(acct.tokenSecret, payload);
    return { token: `${payload}.${sig}`, expires_at_ms: expiresAtMs };
  }

  async verifyAccountRequest(request) {
    const parsed = parseBearerToken(request.headers.get("Authorization"));
    if (!parsed) return null;
    const acct = await this.ctx.storage.get("account");
    if (!acct || acct.username !== parsed.username) return null;
    if (Date.now() > parsed.expiresMs) return null;
    const expected = await hmacSha256Hex(acct.tokenSecret, `${parsed.username}.${parsed.expiresMs}`);
    if (!ctEqual(expected, parsed.sigHex)) return null;
    return acct;
  }

  async handleAccountRoutes(request, url) {
    const now = Date.now();
    const clientIp = request.headers.get("CF-Connecting-IP") || "unknown";

    if (request.method === "POST" && url.pathname === "/v1/auth/register") {
      const body = await request.json().catch(() => null);
      if (!body) return json({ error: "Invalid JSON" }, 400);
      const username = normalizeUsername(body.username);
      const password = String(body.password || "");
      const displayName = String(body.display_name || username).trim().slice(0, 48) || username;
      if (!validUsername(username)) {
        return json({ error: "Username must be 3-32 chars (a-z, 0-9, ., _, -)" }, 400);
      }
      if (password.length < 6) {
        return json({ error: "Password must be at least 6 characters" }, 400);
      }
      const existing = await this.ctx.storage.get("account");
      if (existing) {
        return json({ error: "Account already exists" }, 409);
      }
      const saltHex = randomHex(16);
      const passHash = await pbkdf2Hex(password, saltHex);
      const acct = {
        username,
        displayName,
        saltHex,
        passHash,
        tokenSecret: randomHex(32),
        createdAtMs: now,
        devices: [],
        settings: defaultAccountSettings(),
      };
      await this.ctx.storage.put("account", acct);
      const issued = await this.issueAccountToken(acct);
      return json({ ...issued, ...publicAccountPayload(acct) });
    }

    if (request.method === "POST" && url.pathname === "/v1/auth/login") {
      const failKey = `authfail:${clientIp}`;
      const failState = (await this.ctx.storage.get(failKey)) || { count: 0, lockedUntilMs: 0 };
      if (failState.lockedUntilMs > now) {
        return json({ error: "Too many failed login attempts; temporarily locked" }, 429);
      }
      const body = await request.json().catch(() => null);
      if (!body) return json({ error: "Invalid JSON" }, 400);
      const username = normalizeUsername(body.username);
      const password = String(body.password || "");
      const acct = await this.ctx.storage.get("account");
      const hashAttempt = acct ? await pbkdf2Hex(password, acct.saltHex) : "";
      if (!acct || acct.username !== username || !ctEqual(hashAttempt, acct.passHash)) {
        const nextCount = failState.count + 1;
        await this.ctx.storage.put(failKey, {
          count: nextCount,
          lockedUntilMs: nextCount >= MAX_FAILS ? now + LOCKOUT_MS : 0,
        });
        return json({ error: "Invalid username or password" }, 401);
      }
      await this.ctx.storage.delete(failKey);
      const issued = await this.issueAccountToken(acct);
      return json({ ...issued, ...publicAccountPayload(acct) });
    }

    const acct = await this.verifyAccountRequest(request);
    if (!acct) {
      return json({ error: "Unauthorized" }, 401);
    }

    if (request.method === "GET" && url.pathname === "/v1/account/me") {
      return json(publicAccountPayload(acct));
    }

    if (request.method === "POST" && url.pathname === "/v1/account/devices/upsert") {
      const body = await request.json().catch(() => null);
      if (!body || !body.device_id) return json({ error: "device_id required" }, 400);
      const devId = String(body.device_id).trim().slice(0, 64);
      const dev = {
        device_id: devId,
        name: String(body.name || "Lantern Device").trim().slice(0, 64),
        os: String(body.os || "unknown").slice(0, 24),
        lan_ips: Array.isArray(body.lan_ips) ? body.lan_ips.slice(0, 8) : [],
        tailscale_ip: body.tailscale_ip ? String(body.tailscale_ip).slice(0, 64) : null,
        tailscale_dns: body.tailscale_dns ? String(body.tailscale_dns).slice(0, 128) : null,
        active_code: body.active_code ? String(body.active_code).slice(0, 16) : null,
        tags: Array.isArray(body.tags) ? body.tags.slice(0, 8).map((t) => String(t).slice(0, 24)) : [],
        note: String(body.note || "").slice(0, 160),
        preferred_mode: String(body.preferred_mode || "remote_control").slice(0, 24),
        last_seen_ms: Number(body.last_seen_ms) || now,
        source: String(body.source || "cloud").slice(0, 24),
      };
      const devices = Array.isArray(acct.devices) ? [...acct.devices] : [];
      const idx = devices.findIndex((d) => d.device_id === devId);
      if (idx >= 0) {
        devices[idx] = dev;
      } else {
        devices.unshift(dev);
      }
      acct.devices = devices.slice(0, 64);
      await this.ctx.storage.put("account", acct);
      return json({ ok: true, devices: acct.devices });
    }

    if (request.method === "POST" && url.pathname === "/v1/account/devices/delete") {
      const body = await request.json().catch(() => null);
      const devId = String(body?.device_id || "").trim();
      acct.devices = (acct.devices || []).filter((d) => d.device_id !== devId);
      await this.ctx.storage.put("account", acct);
      return json({ ok: true, devices: acct.devices });
    }

    if (request.method === "POST" && url.pathname === "/v1/account/settings") {
      const body = await request.json().catch(() => ({}));
      const prev = acct.settings || defaultAccountSettings();
      acct.settings = {
        ...prev,
        ...body,
        recent_rooms: Array.isArray(body.recent_rooms)
          ? body.recent_rooms.slice(0, 20)
          : prev.recent_rooms || [],
      };
      await this.ctx.storage.put("account", acct);
      return json({ ok: true, settings: acct.settings });
    }

    return json({ error: "Not found" }, 404);
  }

  findRoomSocket(memberId) {
    for (const ws of this.ctx.getWebSockets("rm")) {
      const tags = this.ctx.getTags(ws);
      if (tags[1] === memberId) return ws;
    }
    return null;
  }

  async closeRoomForAll(reason, skipMemberId = null) {
    const notice = JSON.stringify({ type: "room_closed", reason });
    for (const peer of this.ctx.getWebSockets("rm")) {
      const pid = this.ctx.getTags(peer)[1];
      if (skipMemberId && pid === skipMemberId) continue;
      try {
        peer.send(notice);
      } catch {}
      try {
        peer.close(4005, "Room closed by owner");
      } catch {}
    }
    await this.ctx.storage.delete(["room", "members"]);
  }

  broadcastRoom(room, members, payloadObj) {
    const msg = JSON.stringify(payloadObj);
    for (const ws of this.ctx.getWebSockets("rm")) {
      const tid = this.ctx.getTags(ws)[1];
      if (!members[tid]?.approved) continue;
      try {
        ws.send(msg);
      } catch {}
    }
  }

  broadcastRoomState(room, members) {
    const stateMsg = buildRoomStateMsg(room, members);
    const encoded = JSON.stringify(stateMsg);
    for (const ws of this.ctx.getWebSockets("rm")) {
      const tid = this.ctx.getTags(ws)[1];
      const m = members[tid];
      if (!m) continue;
      try {
        if (m.approved || m.role === "owner") {
          ws.send(encoded);
        } else {
          ws.send(
            JSON.stringify({
              type: "room_waiting",
              room_code: room.roomCode,
              title: room.title,
              room_mode: room.roomMode,
              member_id: tid,
            }),
          );
        }
      } catch {}
    }
  }

  async handleRoomRoutes(request, url) {
    const now = Date.now();
    if (request.method === "POST" && url.pathname === "/v1/rooms/create") {
      const body = await request.json().catch(() => ({}));
      const existingRoom = await this.ctx.storage.get("room");
      if (
        existingRoom &&
        now - existingRoom.updatedAtMs < ROOM_TTL_MS &&
        (!body.owner_secret || !ctEqual(String(body.owner_secret), existingRoom.ownerSecret))
      ) {
        return json({ error: "Room code already in use" }, 409);
      }
      const roomCode = url.searchParams.get("code") || body.room_code;
      const validMode = ["remote_control", "present", "meeting"].includes(body.room_mode)
        ? body.room_mode
        : "meeting";
      const pin = String(body.access_pin || "").trim();
      const ownerSecret = randomHex(16);
      const room = {
        roomCode,
        title: String(body.title || (validMode === "meeting" ? "Phòng họp Lantern" : validMode === "present" ? "Trình chiếu màn hình" : "Hỗ trợ từ xa")).slice(0, 64),
        roomMode: validMode,
        hostName: String(body.host_name || "Lantern Host").slice(0, 48),
        requiresPin: pin.length > 0,
        pinHash: pin.length > 0 ? await sha256Hex(`room:${roomCode}:${pin}`) : "",
        ownerSecret,
        ownerAccount: body.owner_account ? normalizeUsername(body.owner_account) : null,
        waitingRoom: Boolean(body.waiting_room),
        allowAnyoneShare: body.allow_anyone_share !== undefined ? Boolean(body.allow_anyone_share) : validMode === "meeting",
        locked: Boolean(body.locked),
        activePresenterId: null,
        remoteAssistMemberId: null,
        spotlightMemberId: null,
        createdAtMs: now,
        updatedAtMs: now,
      };
      await this.ctx.storage.put({ room, members: {} });
      await this.ctx.storage.setAlarm(now + ROOM_TTL_MS);
      return json({
        room_code: roomCode,
        owner_secret: ownerSecret,
        room: buildRoomStateMsg(room, {}),
      });
    }

    const inspectMatch = url.pathname.match(/^\/v1\/rooms\/(\d{9})$/);
    if (request.method === "GET" && inspectMatch) {
      const room = await this.ctx.storage.get("room");
      if (room && now - room.updatedAtMs <= ROOM_TTL_MS) {
        const members = room.requiresPin ? {} : (await this.ctx.storage.get("members")) || {};
        const state = buildRoomStateMsg(room, members);
        return json({ kind: "room", ...state });
      }
      const ticket = await this.ctx.storage.get("ticket");
      if (ticket && now - ticket.updatedAtMs <= TTL_MS) {
        return json({
          kind: "host",
          room_code: ticket.deviceCode,
          title: ticket.deviceName,
          room_mode: "remote_control",
          requires_pin: true,
          waiting_room: false,
          locked: false,
          allow_anyone_share: false,
          participant_count: 1,
        });
      }
      return json({ error: "Room or host code not found or expired" }, 404);
    }

    const room = await this.ctx.storage.get("room");
    if (!room || now - room.updatedAtMs > ROOM_TTL_MS) {
      return json({ error: "Room expired or not found" }, 404);
    }

    if (request.method === "POST" && url.pathname.endsWith("/settings")) {
      const body = await request.json().catch(() => ({}));
      if (!body.owner_secret || !ctEqual(String(body.owner_secret), room.ownerSecret)) {
        return json({ error: "Invalid owner_secret" }, 403);
      }
      if (typeof body.locked === "boolean") room.locked = body.locked;
      if (typeof body.waiting_room === "boolean") room.waitingRoom = body.waiting_room;
      if (typeof body.allow_anyone_share === "boolean") room.allowAnyoneShare = body.allow_anyone_share;
      if (["remote_control", "present", "meeting"].includes(body.room_mode)) {
        room.roomMode = body.room_mode;
        if (room.roomMode !== "remote_control") room.remoteAssistMemberId = null;
      }
      if (typeof body.title === "string" && body.title.trim()) {
        room.title = body.title.trim().slice(0, 64);
      }
      room.updatedAtMs = now;
      await this.ctx.storage.put("room", room);
      const members = (await this.ctx.storage.get("members")) || {};
      this.broadcastRoomState(room, members);
      return json({ ok: true, room: buildRoomStateMsg(room, members) });
    }

    if (request.headers.get("Upgrade") === "websocket" && url.pathname.endsWith("/ws")) {
      const ownerSecret = url.searchParams.get("owner_secret") || "";
      const isOwner = Boolean(ownerSecret) && ctEqual(ownerSecret, room.ownerSecret);
      if (!isOwner && room.locked) {
        return json({ error: "Room is locked by owner" }, 423);
      }
      if (!isOwner && room.requiresPin) {
        const clientIp = request.headers.get("CF-Connecting-IP") || "unknown";
        const failKey = `rfail:${clientIp}`;
        const failState = (await this.ctx.storage.get(failKey)) || { count: 0, lockedUntilMs: 0 };
        if (failState.lockedUntilMs > now) {
          return json({ error: "Too many wrong room PIN attempts" }, 429);
        }
        const pin = url.searchParams.get("pin") || "";
        const attempt = await sha256Hex(`room:${room.roomCode}:${pin}`);
        if (!ctEqual(attempt, room.pinHash)) {
          const nextCount = failState.count + 1;
          await this.ctx.storage.put(failKey, {
            count: nextCount,
            lockedUntilMs: nextCount >= MAX_FAILS ? now + LOCKOUT_MS : 0,
          });
          return json({ error: "Invalid room PIN" }, 401);
        }
        await this.ctx.storage.delete(failKey);
      }

      const memberId = randomHex(6);
      const displayName = String(url.searchParams.get("name") || (isOwner ? room.hostName : "Khách")).trim().slice(0, 48) || "Khách";
      const account = url.searchParams.get("account") ? normalizeUsername(url.searchParams.get("account")) : null;
      const role = isOwner ? "owner" : "viewer";
      const approved = isOwner || !room.waitingRoom;

      const members = (await this.ctx.storage.get("members")) || {};
      members[memberId] = {
        id: memberId,
        name: displayName,
        account,
        role,
        approved,
        joinedAtMs: now,
        mic_on: false,
        cam_on: false,
        hand_raised: false,
        noise_filter: false,
        muted_by_host: false,
      };
      room.updatedAtMs = now;
      await this.ctx.storage.put({ members, room });
      await this.ctx.storage.setAlarm(now + ROOM_TTL_MS);

      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      this.ctx.acceptWebSocket(server, ["rm", memberId]);

      server.send(
        JSON.stringify({
          type: "room_welcome",
          member_id: memberId,
          role,
          approved,
          room: buildRoomStateMsg(room, members),
        }),
      );
      this.broadcastRoomState(room, members);
      return new Response(null, { status: 101, webSocket: client });
    }

    return json({ error: "Not found" }, 404);
  }

  async fetch(request) {
    const url = new URL(request.url);
    const now = Date.now();

    if (url.pathname.startsWith("/v1/auth/") || url.pathname.startsWith("/v1/account/")) {
      return this.handleAccountRoutes(request, url);
    }
    if (url.pathname.startsWith("/v1/rooms/")) {
      return this.handleRoomRoutes(request, url);
    }

    if (request.method === "POST" && url.pathname === "/v1/register") {
      const body = await request.json();
      const existing = await this.ctx.storage.get("ticket");
      if (existing && now - existing.updatedAtMs < (existing.ttlMs || TTL_MS)) {
        if (!body.host_secret || existing.hostSecret !== body.host_secret) {
          return json({ error: "host_secret mismatch for active room" }, 403);
        }
      }
      const code = url.searchParams.get("code") || body.device_code;
      const hostSecret = existing?.hostSecret || body.host_secret || randomHex(16);
      const pinHash = await sha256Hex(`${code}:${body.access_pin || ""}`);
      const blindMode = !!body.blind_mode;
      const ttlMs = body.ttl_secs
        ? Math.min(Math.max(Number(body.ttl_secs), 60), 900) * 1000
        : TTL_MS;
      const ticket = {
        deviceCode: code,
        hostSecret,
        deviceName: body.device_name || "Lantern Host",
        httpPort: body.http_port || 47989,
        httpsPort: body.https_port || 47984,
        candidates: blindMode ? [] : (body.candidates || []),
        vpnIps: blindMode ? [] : (body.vpn_ips || []),
        blindMode,
        ttlMs,
        pinHash,
        updatedAtMs: now,
      };
      await this.ctx.storage.put("ticket", ticket);
      await this.ctx.storage.setAlarm(now + ttlMs);
      return json({
        device_code: code,
        host_secret: hostSecret,
        expires_in_secs: Math.floor(ttlMs / 1000),
      });
    }

    const ticket = await this.ctx.storage.get("ticket");
    if (!ticket || now - ticket.updatedAtMs > (ticket.ttlMs || TTL_MS)) {
      return json({ error: "Device code expired or not found" }, 404);
    }

    if (request.headers.get("Upgrade") === "websocket" && url.pathname.startsWith("/v1/ws/")) {
      const role = url.searchParams.get("role") || "client";
      if (role === "host") {
        const secret = url.searchParams.get("secret") || "";
        if (!secret || secret !== ticket.hostSecret) {
          return json({ error: "Invalid host secret" }, 403);
        }
        for (const existingHost of this.ctx.getWebSockets("host")) {
          try {
            existingHost.close(1000, "Replaced");
          } catch {}
        }
        const pair = new WebSocketPair();
        const [client, server] = Object.values(pair);
        this.ctx.acceptWebSocket(server, ["host"]);
        return new Response(null, { status: 101, webSocket: client });
      }
    }

    const clientIp = request.headers.get("CF-Connecting-IP") || "unknown";
    const failKey = `fail:${clientIp}`;
    const failState = (await this.ctx.storage.get(failKey)) || { count: 0, lockedUntilMs: 0 };
    const gFailState = (await this.ctx.storage.get("gfail")) || { count: 0, lockedUntilMs: 0 };
    if (failState.lockedUntilMs > now || gFailState.lockedUntilMs > now) {
      return json({ error: "Too many wrong PIN attempts; temporarily locked" }, 429);
    }

    if (
      request.headers.get("Upgrade") === "websocket" &&
      url.pathname.startsWith("/v1/ws/") &&
      url.searchParams.get("blind") === "1"
    ) {
      const cid = randomHex(6);
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      // Zero-Knowledge Blind Relay: defer auth to X25519 challenge-response between peers
      this.ctx.acceptWebSocket(server, ["client", cid, clientIp]);
      const notice = JSON.stringify({ type: "client_connected", clientId: cid, blind: true });
      for (const h of this.ctx.getWebSockets("host")) {
        try {
          h.send(notice);
        } catch {}
      }
      return new Response(null, { status: 101, webSocket: client });
    }

    const pinAttempt = url.searchParams.get("pin") ?? (request.method === "POST" ? (await request.clone().json()).access_pin : "");
    const attemptHash = await sha256Hex(`${ticket.deviceCode}:${pinAttempt || ""}`);
    if (attemptHash !== ticket.pinHash) {
      const nextCount = failState.count + 1;
      await this.ctx.storage.put(failKey, {
        count: nextCount,
        lockedUntilMs: nextCount >= MAX_FAILS ? now + LOCKOUT_MS : 0,
      });
      const nextGlobal = gFailState.count + 1;
      await this.ctx.storage.put("gfail", {
        count: nextGlobal,
        lockedUntilMs: nextGlobal >= MAX_GLOBAL_FAILS ? now + LOCKOUT_MS : 0,
      });
      return json({ error: "Invalid PIN" }, 401);
    }
    await this.ctx.storage.delete(failKey);

    if (request.headers.get("Upgrade") === "websocket" && url.pathname.startsWith("/v1/ws/")) {
      const cid = randomHex(6);
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      // Use Cloudflare WebSocket Hibernation API with authenticated role tags
      this.ctx.acceptWebSocket(server, ["client", cid]);
      const notice = JSON.stringify({ type: "client_connected", clientId: cid });
      for (const h of this.ctx.getWebSockets("host")) {
        try {
          h.send(notice);
        } catch {}
      }
      return new Response(null, { status: 101, webSocket: client });
    }

    if (request.method === "POST" && url.pathname === "/v1/resolve") {
      return json({
        device_name: ticket.deviceName,
        http_port: ticket.httpPort,
        https_port: ticket.httpsPort,
        candidates: ticket.candidates,
        vpn_ips: ticket.vpnIps,
      });
    }

    if (request.method === "POST" && url.pathname === "/v1/punch") {
      const body = await request.json();
      const offers = (await this.ctx.storage.get("offers")) || [];
      const tokenHex = randomHex(16);
      const offer = {
        from_role: body.from_role || "client",
        candidates: body.candidates || [],
        session_token_hex: tokenHex,
        created_at_ms: now,
      };
      offers.push(offer);
      const recent = offers.slice(-16);
      await this.ctx.storage.put("offers", recent);
      for (const ws of this.ctx.getWebSockets()) {
        try {
          ws.send(JSON.stringify({ type: "punch_offer", offer }));
        } catch {}
      }
      return json({ ok: true, offers: recent, session_token_hex: tokenHex });
    }

    if (request.method === "GET" && url.pathname.startsWith("/v1/punch/")) {
      const offers = (await this.ctx.storage.get("offers")) || [];
      return json({ offers });
    }

    return json({ error: "Not found" }, 404);
  }

  async handleRoomWebSocketMessage(ws, memberId, message) {
    const room = await this.ctx.storage.get("room");
    const members = (await this.ctx.storage.get("members")) || {};
    const me = members[memberId];
    if (!room || !me || !me.approved) return;

    if (typeof message !== "string") {
      // Zero-Media Coordinator: never relay binary media frames through Worker.
      return;
    }

    let cmd;
    try {
      cmd = JSON.parse(message);
    } catch {
      return;
    }

    const kind = cmd.type || cmd.t;
    if (!kind) return;

    if (cmd.type === "room_chat") {
      const text = String(cmd.text || "").trim().slice(0, 500);
      if (!text) return;
      this.broadcastRoom(room, members, {
        type: "room_chat",
        from_id: memberId,
        from_name: me.name,
        text,
        ts_ms: Date.now(),
      });
      return;
    }

    if (cmd.type === "start_share") {
      const canShare = me.role === "owner" || me.role === "presenter" || room.allowAnyoneShare;
      if (!canShare) {
        ws.send(JSON.stringify({ type: "room_error", error: "Chưa được cấp quyền chia sẻ màn hình" }));
        return;
      }
      room.activePresenterId = memberId;
      room.remoteAssistMemberId = null;
      room.updatedAtMs = Date.now();
      await this.ctx.storage.put("room", room);
      this.broadcastRoomState(room, members);
      return;
    }

    if (cmd.type === "stop_share") {
      if (room.activePresenterId === memberId || me.role === "owner") {
        room.activePresenterId = null;
        room.remoteAssistMemberId = null;
        room.updatedAtMs = Date.now();
        await this.ctx.storage.put("room", room);
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if (cmd.type === "end_room" && me.role === "owner") {
      await this.closeRoomForAll("Chủ phòng đã kết thúc phòng họp", memberId);
      return;
    }

    if (cmd.type === "request_share") {
      const ownerNotice = JSON.stringify({ type: "share_request", member_id: memberId, name: me.name });
      for (const peer of this.ctx.getWebSockets("rm")) {
        const pid = this.ctx.getTags(peer)[1];
        if (members[pid]?.role === "owner") {
          try {
            peer.send(ownerNotice);
          } catch {}
        }
      }
      return;
    }

    if (cmd.type === "grant_presenter" && me.role === "owner") {
      const target = members[cmd.member_id];
      if (target) {
        target.role = target.role === "presenter" ? "viewer" : "presenter";
        await this.ctx.storage.put("members", members);
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if (cmd.type === "approve_member" && me.role === "owner") {
      const target = members[cmd.member_id];
      if (target) {
        target.approved = true;
        await this.ctx.storage.put("members", members);
        const tws = this.findRoomSocket(cmd.member_id);
        if (tws) {
          try {
            tws.send(JSON.stringify({ type: "room_approved", room: buildRoomStateMsg(room, members) }));
          } catch {}
        }
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if ((cmd.type === "deny_member" || cmd.type === "kick_member") && me.role === "owner") {
      const targetId = cmd.member_id;
      if (targetId && targetId !== memberId) {
        delete members[targetId];
        if (room.activePresenterId === targetId) room.activePresenterId = null;
        if (room.remoteAssistMemberId === targetId) room.remoteAssistMemberId = null;
        if (room.spotlightMemberId === targetId) room.spotlightMemberId = null;
        await this.ctx.storage.put("members", members);
        await this.ctx.storage.put("room", room);
        const tws = this.findRoomSocket(targetId);
        if (tws) {
          try {
            tws.close(cmd.type === "deny_member" ? 4003 : 4004, cmd.type);
          } catch {}
        }
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if (cmd.type === "update_room" && me.role === "owner") {
      if (typeof cmd.locked === "boolean") room.locked = cmd.locked;
      if (typeof cmd.waiting_room === "boolean") room.waitingRoom = cmd.waiting_room;
      if (typeof cmd.allow_anyone_share === "boolean") room.allowAnyoneShare = cmd.allow_anyone_share;
      if (["remote_control", "present", "meeting"].includes(cmd.room_mode)) {
        room.roomMode = cmd.room_mode;
        if (room.roomMode !== "remote_control") room.remoteAssistMemberId = null;
      }
      room.updatedAtMs = Date.now();
      await this.ctx.storage.put("room", room);
      this.broadcastRoomState(room, members);
      return;
    }

    if (cmd.type === "grant_control") {
      if (me.role === "owner" || room.activePresenterId === memberId) {
        const targetId = cmd.member_id;
        if (targetId && members[targetId]?.approved && targetId !== room.activePresenterId) {
          room.remoteAssistMemberId = targetId;
          room.updatedAtMs = Date.now();
          await this.ctx.storage.put("room", room);
          this.broadcastRoomState(room, members);
        }
      }
      return;
    }

    if (cmd.type === "revoke_control") {
      if (me.role === "owner" || room.activePresenterId === memberId || room.remoteAssistMemberId === memberId) {
        room.remoteAssistMemberId = null;
        room.updatedAtMs = Date.now();
        await this.ctx.storage.put("room", room);
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if (cmd.type === "media_state") {
      if (typeof cmd.mic_on === "boolean") {
        me.mic_on = cmd.mic_on;
        if (me.mic_on) me.muted_by_host = false;
      }
      if (typeof cmd.cam_on === "boolean") me.cam_on = cmd.cam_on;
      if (typeof cmd.hand_raised === "boolean") me.hand_raised = cmd.hand_raised;
      if (typeof cmd.noise_filter === "boolean") me.noise_filter = cmd.noise_filter;
      await this.ctx.storage.put("members", members);
      this.broadcastRoomState(room, members);
      return;
    }

    if (cmd.type === "director_mute_mic" && me.role === "owner") {
      const tid = typeof cmd.member_id === "string" ? cmd.member_id : "";
      const targets =
        tid === "all"
          ? Object.values(members).filter((m) => m.approved && m.role !== "owner")
          : members[tid]?.approved && tid !== memberId
            ? [members[tid]]
            : [];
      for (const target of targets) {
        target.mic_on = false;
        target.muted_by_host = true;
        const tws = this.findRoomSocket(target.id);
        if (tws) {
          try {
            tws.send(JSON.stringify({ type: "director_cmd", action: "mute_mic", by: me.name }));
          } catch {}
        }
      }
      await this.ctx.storage.put("members", members);
      this.broadcastRoomState(room, members);
      return;
    }

    if (cmd.type === "director_stop_cam" && me.role === "owner") {
      const tid = typeof cmd.member_id === "string" ? cmd.member_id : "";
      const target = members[tid];
      if (target && target.approved && tid !== memberId) {
        target.cam_on = false;
        await this.ctx.storage.put("members", members);
        const tws = this.findRoomSocket(tid);
        if (tws) {
          try {
            tws.send(JSON.stringify({ type: "director_cmd", action: "stop_cam", by: me.name }));
          } catch {}
        }
        this.broadcastRoomState(room, members);
      }
      return;
    }

    if (cmd.type === "director_spotlight" && me.role === "owner") {
      const tid = typeof cmd.member_id === "string" && cmd.member_id ? cmd.member_id : null;
      if (tid && members[tid]?.approved && room.spotlightMemberId !== tid) {
        room.spotlightMemberId = tid;
      } else {
        room.spotlightMemberId = null;
      }
      room.updatedAtMs = Date.now();
      await this.ctx.storage.put("room", room);
      this.broadcastRoomState(room, members);
      return;
    }

    if (
      cmd.type === "room_mesh_hello" ||
      cmd.type === "room_mesh_offer" ||
      cmd.type === "room_mesh_turn" ||
      cmd.type === "room_mesh_ready" ||
      cmd.type === "room_mesh_failed"
    ) {
      const targetId = typeof cmd.target_id === "string" ? cmd.target_id : "";
      if (!targetId || targetId === memberId || !members[targetId]?.approved) return;
      const tws = this.findRoomSocket(targetId);
      if (tws) {
        try {
          tws.send(JSON.stringify({ ...cmd, from_id: memberId }));
        } catch {}
      }
      return;
    }

    if (
      cmd.type === "room_p2p_hello" ||
      cmd.type === "room_p2p_offer" ||
      cmd.type === "room_p2p_ready" ||
      cmd.type === "room_p2p_failed"
    ) {
      const targetId = typeof cmd.target_id === "string" ? cmd.target_id : "";
      if (!targetId || targetId === memberId || !members[targetId]?.approved) return;
      const roleOk =
        cmd.type === "room_p2p_hello"
          ? room.activePresenterId === targetId
          : cmd.type === "room_p2p_offer"
            ? room.activePresenterId === memberId
            : room.activePresenterId === memberId || room.activePresenterId === targetId;
      if (!roleOk) return;
      const tws = this.findRoomSocket(targetId);
      if (tws) {
        try {
          tws.send(JSON.stringify({ ...cmd, from_id: memberId }));
        } catch {}
      }
      return;
    }

    // Viewer <-> Active Presenter media & control commands ({"t": ...})
    if (cmd.t) {
      if (room.activePresenterId === memberId) {
        // Presenter -> viewers (pong, clip, stats)
        for (const peer of this.ctx.getWebSockets("rm")) {
          const pid = this.ctx.getTags(peer)[1];
          if (pid === memberId || !members[pid]?.approved) continue;
          try {
            peer.send(message);
          } catch {}
        }
        return;
      }
      const presenterWs = room.activePresenterId ? this.findRoomSocket(room.activePresenterId) : null;
      if (!presenterWs) return;
      if (PRESENTER_CTRL_CMDS.has(cmd.t) || cmd.t === "get_clip") {
        try {
          presenterWs.send(message);
        } catch {}
        return;
      }
      // Server-enforced View-Only gate for remote input & clipboard push
      const controlAllowed = room.roomMode === "remote_control" || room.remoteAssistMemberId === memberId;
      if (controlAllowed && (INPUT_CMDS.has(cmd.t) || cmd.t === "clip")) {
        try {
          presenterWs.send(message);
        } catch {}
      }
    }
  }

  async webSocketMessage(ws, message) {
    const tags = this.ctx.getTags(ws);
    if (tags.includes("rm")) {
      await this.handleRoomWebSocketMessage(ws, tags[1], message);
      return;
    }
    if (typeof message !== "string") {
      // Zero-Media Coordinator: never relay binary video/audio frames over 1-1 signaling WS.
      return;
    }
    if (tags.includes("host") && message.includes('"zk_auth_failed"')) {
      try {
        const parsed = JSON.parse(message);
        if (parsed.type === "zk_auth_failed") {
          const now = Date.now();
          const gFailState = (await this.ctx.storage.get("gfail")) || { count: 0, lockedUntilMs: 0 };
          let globalCount = gFailState.count;
          for (const c of this.ctx.getWebSockets("client")) {
            const cTags = this.ctx.getTags(c);
            const cid = cTags[1];
            const cip = cTags[2] || "unknown";
            if (parsed.clientId && parsed.clientId !== cid) continue;
            const failKey = `fail:${cip}`;
            const failState = (await this.ctx.storage.get(failKey)) || { count: 0, lockedUntilMs: 0 };
            const nextCount = failState.count + 1;
            await this.ctx.storage.put(failKey, {
              count: nextCount,
              lockedUntilMs: nextCount >= MAX_FAILS ? now + LOCKOUT_MS : 0,
            });
            globalCount += 1;
            try {
              c.send(JSON.stringify({ type: "zk_auth_failed", reason: parsed.reason || "Invalid proof" }));
              c.close(4001, "Auth failed");
            } catch {}
          }
          await this.ctx.storage.put("gfail", {
            count: globalCount,
            lockedUntilMs: globalCount >= MAX_GLOBAL_FAILS ? now + LOCKOUT_MS : gFailState.lockedUntilMs,
          });
          return;
        }
      } catch {}
    }
    const targets = tags.includes("host")
      ? this.ctx.getWebSockets("client")
      : this.ctx.getWebSockets("host");
    for (const peer of targets) {
      try {
        peer.send(message);
      } catch {}
    }
  }

  async webSocketClose(ws) {
    const tags = this.ctx.getTags(ws);
    if (tags.includes("rm")) {
      const memberId = tags[1];
      const room = await this.ctx.storage.get("room");
      const members = (await this.ctx.storage.get("members")) || {};
      const leaving = members[memberId];
      if (leaving) {
        if (leaving.role === "owner") {
          await this.closeRoomForAll("Chủ phòng đã rời và đóng phòng họp", memberId);
          return;
        }
        delete members[memberId];
        if (room) {
          if (room.activePresenterId === memberId) room.activePresenterId = null;
          if (room.remoteAssistMemberId === memberId) room.remoteAssistMemberId = null;
          if (room.spotlightMemberId === memberId) room.spotlightMemberId = null;
          await this.ctx.storage.put("room", room);
          await this.ctx.storage.put("members", members);
          this.broadcastRoomState(room, members);
        } else {
          await this.ctx.storage.put("members", members);
        }
      }
      return;
    }
    if (tags.includes("host")) {
      for (const c of this.ctx.getWebSockets("client")) {
        try {
          c.close(1011, "Host disconnected");
        } catch {}
      }
    } else {
      const notice = JSON.stringify({ type: "client_disconnected", clientId: tags[1] || "" });
      for (const h of this.ctx.getWebSockets("host")) {
        try {
          h.send(notice);
        } catch {}
      }
    }
  }

  async webSocketError(ws) {
    await this.webSocketClose(ws);
  }

  async alarm() {
    await this.ctx.storage.deleteAll();
  }
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return json({}, 204);
    }
    const url = new URL(request.url);
    if (url.pathname === "/healthz") {
      return json({ ok: true, service: "lantern-coord-edge", version: "0.8.0", zero_media: true });
    }

    if (url.pathname === "/v1/turn/credentials" && request.method === "POST") {
      if (env.CF_TURN_KEY_ID && env.CF_TURN_API_TOKEN) {
        try {
          const cfResp = await fetch(
            `https://rtc.live.cloudflare.com/v1/turn/keys/${env.CF_TURN_KEY_ID}/credentials/generate-ice-servers`,
            {
              method: "POST",
              headers: {
                Authorization: `Bearer ${env.CF_TURN_API_TOKEN}`,
                "Content-Type": "application/json",
              },
              body: JSON.stringify({ ttl: 3600 }),
            }
          );
          if (!cfResp.ok) {
            const errTxt = await cfResp.text().catch(() => "");
            return json({ available: false, error: `Cloudflare TURN API HTTP ${cfResp.status}: ${errTxt}` });
          }
          const data = await cfResp.json();
          const servers = Array.isArray(data.iceServers) ? data.iceServers : [];
          const turnEntry = servers.find((s) => s && s.username && s.credential && Array.isArray(s.urls));
          if (!turnEntry) {
            return json({ available: false, error: "Cloudflare TURN response missing iceServers credentials" });
          }
          const rawUrls = turnEntry.urls.filter(
            (u) => typeof u === "string" && u.startsWith("turn:") && !u.includes("transport=tcp")
          );
          const udpUrls = rawUrls
            .map((u) => u.replace(/^turn:/, "").split("?")[0])
            .filter(Boolean);
          return json({
            available: true,
            provider: "cloudflare-calls",
            ttl: 3600,
            udp_urls: udpUrls.length ? udpUrls : ["turn.cloudflare.com:3478", "turn.cloudflare.com:53"],
            username: turnEntry.username,
            credential: turnEntry.credential,
          });
        } catch (err) {
          return json({ available: false, error: `Cloudflare TURN fetch error: ${String(err)}` });
        }
      }
      if (env.TURN_URLS && env.TURN_USERNAME && env.TURN_CREDENTIAL) {
        const udpUrls = String(env.TURN_URLS)
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        return json({
          available: udpUrls.length > 0,
          provider: "custom-turn",
          ttl: 3600,
          udp_urls: udpUrls,
          username: env.TURN_USERNAME,
          credential: env.TURN_CREDENTIAL,
        });
      }
      return json({
        available: false,
        error: "TURN chưa được cấu hình trên Coordinator (thiếu CF_TURN_KEY_ID / CF_TURN_API_TOKEN)",
      });
    }

    if (url.pathname === "/v1/auth/register" || url.pathname === "/v1/auth/login") {
      const clone = request.clone();
      const body = await clone.json().catch(() => ({}));
      const username = normalizeUsername(body.username);
      if (!validUsername(username)) {
        return json({ error: "Username must be 3-32 chars (a-z, 0-9, ., _, -)" }, 400);
      }
      const id = env.ROOMS.idFromName(`acct:${username}`);
      return env.ROOMS.get(id).fetch(request);
    }

    if (url.pathname.startsWith("/v1/account/")) {
      const parsed = parseBearerToken(request.headers.get("Authorization"));
      if (!parsed) {
        return json({ error: "Missing or invalid Bearer token" }, 401);
      }
      const id = env.ROOMS.idFromName(`acct:${parsed.username}`);
      return env.ROOMS.get(id).fetch(request);
    }

    let code = null;
    if (url.pathname === "/v1/rooms/create" && request.method === "POST") {
      const clone = request.clone();
      const body = await clone.json().catch(() => ({}));
      code = /^\d{9}$/.test(String(body.room_code || "")) ? String(body.room_code) : randomNineDigitCode();
      url.searchParams.set("code", code);
    } else if (url.pathname.startsWith("/v1/rooms/")) {
      code = url.pathname.slice("/v1/rooms/".length).split("/")[0];
    } else if (url.pathname.startsWith("/v1/punch/")) {
      code = url.pathname.slice("/v1/punch/".length).split("/")[0];
    } else if (url.pathname.startsWith("/v1/ws/")) {
      code = url.pathname.slice("/v1/ws/".length).split("/")[0];
    } else if (request.method === "POST" && (url.pathname === "/v1/register" || url.pathname === "/v1/resolve" || url.pathname === "/v1/punch")) {
      const clone = request.clone();
      const body = await clone.json().catch(() => ({}));
      code = body.device_code || (url.pathname === "/v1/register" ? randomNineDigitCode() : null);
      if (url.pathname === "/v1/register" && code) {
        url.searchParams.set("code", code);
      }
    }

    if (!code || !/^\d{9}$/.test(code)) {
      return json({ error: "Valid 9-digit room/device code required" }, 400);
    }
    const id = env.ROOMS.idFromName(code);
    const stub = env.ROOMS.get(id);
    return stub.fetch(new Request(url.toString(), request));
  },
};
