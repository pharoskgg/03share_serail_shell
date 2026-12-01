"use strict";

const $ = (selector) => document.querySelector(selector);
const terminal = new window.Terminal({
  cursorBlink: true,
  scrollback: 10000,
  fontSize: 13,
  convertEol: true,
  theme: { background: "#080b10", foreground: "#d8e1eb", cursor: "#e5ebf2" },
});
terminal.open($("#terminal"));
terminal.attachCustomKeyEventHandler((event) => {
  if (event.type !== "keydown" || !event.ctrlKey || event.altKey || event.metaKey) return true;
  const key = event.key.toLowerCase();
  if (key === "c") {
    if (terminal.hasSelection()) return false;
    if (event.shiftKey) return false;
    terminal.input("\x03");
    return false;
  }
  if (key === "v") return false;
  if (key === "u" && !event.shiftKey) {
    terminal.input("\x15");
    return false;
  }
  return true;
});
const state = {
  socket: undefined,
  connectionGeneration: 0,
  requestId: 1,
  pending: new Map(),
  sessions: [],
  current: undefined,
  subscription: undefined,
  attachGeneration: 0,
  requireAuthentication: false,
  reconnectTimer: undefined,
  ignoreResize: false,
  manualClose: false,
};

function showMessage(text) {
  const message = $("#message");
  message.textContent = text;
  message.hidden = !text;
}

function setConnection(text, online = false, error = false) {
  $("#connectionStatus").textContent = text;
  $("#connectionDot").className = `dot${online ? " online" : ""}${error ? " error" : ""}`;
}

function request(body) {
  const socket = state.socket;
  if (!socket || socket.readyState !== WebSocket.OPEN) {
    return Promise.reject(new Error("WebSocket 尚未连接。"));
  }
  const id = state.requestId++;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      state.pending.delete(id);
      reject(new Error("请求超时，请检查网络连接。"));
    }, 15000);
    state.pending.set(id, { resolve, reject, timer });
    socket.send(JSON.stringify({ id, ...body }));
  });
}

function rejectPending(error) {
  for (const pending of state.pending.values()) {
    clearTimeout(pending.timer);
    pending.reject(error);
  }
  state.pending.clear();
}

async function connect() {
  if (state.socket && state.socket.readyState <= WebSocket.OPEN) return;
  if (state.socket) {
    state.socket.close();
    state.socket = undefined;
    rejectPending(new Error("正在切换网页会话连接。"));
    state.attachGeneration += 1;
    state.subscription = undefined;
    state.current = undefined;
    terminal.reset();
    renderCurrent();
  }
  clearTimeout(state.reconnectTimer);
  state.manualClose = false;
  const generation = ++state.connectionGeneration;
  let response;
  let status;
  try {
    response = await fetch("/status", { cache: "no-store" });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    status = await response.json();
  } catch (error) {
    if (generation !== state.connectionGeneration) return;
    setConnection("无法读取服务状态，正在重试", false, true);
    showMessage(`连接失败：${error.message}`);
    if (!state.manualClose) {
      state.reconnectTimer = setTimeout(() => void connect(), 2500);
    }
    return;
  }
  if (generation !== state.connectionGeneration) return;
  state.requireAuthentication = Boolean(status.requireAuthentication);
  $("#authentication").hidden = !state.requireAuthentication;
  const tokenInput = $("#token");
  const token = state.requireAuthentication
    ? (tokenInput.value || localStorage.getItem("sharecore-web-token") || "").trim()
    : "";
  if (state.requireAuthentication && !token) {
    setConnection("需要访问令牌");
    tokenInput.focus();
    return;
  }

  state.manualClose = false;
  setConnection("正在连接");
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  const socket = new WebSocket(`${scheme}//${location.host}/v1`);
  const isCurrentConnection = () => generation === state.connectionGeneration && state.socket === socket;
  socket.binaryType = "arraybuffer";
  state.socket = socket;
  socket.addEventListener("open", () => {
    if (!isCurrentConnection()) {
      socket.close();
      return;
    }
    const hello = { type: "hello", version: 1, name: "web", role: "human", readonly: false, auth: token || null };
    socket.send(JSON.stringify(hello));
  });
  socket.addEventListener("message", (event) => {
    if (!isCurrentConnection()) return;
    void handleMessage(event.data, token).catch((error) => showMessage(`处理服务响应失败：${error.message}`));
  });
  socket.addEventListener("error", () => {
    if (isCurrentConnection()) setConnection("连接错误", false, true);
  });
  socket.addEventListener("close", () => {
    if (!isCurrentConnection()) return;
    rejectPending(new Error("连接已断开。"));
    state.socket = undefined;
    state.attachGeneration += 1;
    if (state.subscription !== undefined) {
      state.subscription = undefined;
      state.current = undefined;
      renderCurrent();
    }
    setConnection(state.manualClose ? "已断开" : "连接已断开，正在重连", false, !state.manualClose);
    if (!state.manualClose) {
      state.reconnectTimer = setTimeout(() => void connect(), 2500);
    }
  });
}

async function handleMessage(data, connectionToken) {
  if (typeof data !== "string") {
    handleFrame(data);
    return;
  }
  let message;
  try {
    message = JSON.parse(data);
  } catch {
    return;
  }
  if (message.type === "event") {
    if (["session_created", "session_closed", "exited", "disconnected", "reconnected", "input_changed", "resized", "events_lagged"].includes(message.event)) {
      void refreshSessions().catch((error) => showMessage(`刷新会话失败：${error.message}`));
    }
    if (message.event === "paused" && Number(message.session) === Number(state.current?.id)) {
      showMessage("会话输出已暂停，请选择“继续输出”恢复。");
    }
    return;
  }
  if (message.type === "welcome") {
    if (state.requireAuthentication) {
      if (connectionToken) localStorage.setItem("sharecore-web-token", connectionToken);
      $("#authentication").hidden = true;
    }
    setConnection("已连接", true);
    showMessage("");
    await refreshSessions();
    await refreshPorts();
    return;
  }
  if (message.type === "error" && message.id == null) {
    showMessage(state.requireAuthentication ? "认证失败。请检查访问令牌后重试。" : `连接失败：${message.message || message.code}`);
    setConnection("连接失败", false, true);
    state.manualClose = true;
    state.socket?.close();
    return;
  }
  if (message.id !== undefined) {
    const pending = state.pending.get(message.id);
    if (!pending) return;
    clearTimeout(pending.timer);
    state.pending.delete(message.id);
    if (message.type === "ok") pending.resolve(message.result);
    else pending.reject(new Error(message.message || message.code || "请求失败"));
    return;
  }
}

function handleFrame(buffer) {
  if (!(buffer instanceof ArrayBuffer) || buffer.byteLength < 5) return;
  const view = new DataView(buffer);
  const subscription = view.getUint32(0, false);
  const type = view.getUint8(4);
  if (subscription !== state.subscription || !state.current) return;
  const bytes = new Uint8Array(buffer, 5);
  if (type === 1 && state.current.kind === "terminal") {
    terminal.reset();
    terminal.write(bytes);
    return;
  }
  if (type === 0 || type === 2) terminal.write(bytes);
}

async function refreshSessions() {
  const result = await request({ type: "list_sessions" });
  state.sessions = result.sessions || [];
  renderSessions();
  if (state.current) {
    const updated = state.sessions.find((session) => session.id === state.current.id);
    if (updated) {
      state.current = updated;
      if (updated.kind === "terminal" && updated.size) {
        state.ignoreResize = true;
        terminal.resize(updated.size[0], updated.size[1]);
        state.ignoreResize = false;
      }
    } else {
      state.current = undefined;
      state.subscription = undefined;
      terminal.reset();
    }
    renderCurrent();
  }
}

async function refreshPorts() {
  try {
    const result = await request({ type: "list_serial_ports" });
    const select = $("#serialForm select[name=port]");
    select.replaceChildren(new Option("请选择端口", ""));
    for (const port of result.ports || []) select.add(new Option(`${port.name} · ${port.description}`, port.name));
  } catch (error) {
    showMessage(`读取串口列表失败：${error.message}`);
  }
}

function renderSessions() {
  const root = $("#sessions");
  root.replaceChildren();
  if (!state.sessions.length) {
    root.innerHTML = '<div class="empty">当前没有共享会话。</div>';
    return;
  }
  for (const session of state.sessions) {
    const card = document.createElement("div");
    card.className = `session-card${state.current?.id === session.id ? " selected" : ""}`;
    const open = document.createElement("button");
    open.className = "session-open";
    open.type = "button";
    const title = document.createElement("strong");
    title.textContent = session.name;
    const detail = document.createElement("small");
    detail.textContent = `${session.kind === "terminal" ? "终端" : "串口"} · ${stateLabel(session.state)} · ${session.clients} 个客户端`;
    open.append(title, detail);
    open.addEventListener("click", () => void attachSession(session).catch((error) => showMessage(error.message)));
    const close = document.createElement("button");
    close.className = "session-close";
    close.type = "button";
    close.title = "关闭会话";
    close.textContent = "关闭";
    close.addEventListener("click", () => void closeSession(session));
    card.append(open, close);
    root.append(card);
  }
}

function stateLabel(value) {
  return value === "running" ? "运行中" : value === "disconnected" ? "等待重连" : "已退出";
}

async function attachSession(session) {
  const generation = ++state.attachGeneration;
  const previousSession = state.current;
  const previousSubscription = state.subscription;
  state.subscription = undefined;
  state.current = session;
  terminal.reset();
  state.ignoreResize = true;
  if (session.kind === "terminal") {
    const size = session.size || [100, 30];
    terminal.resize(size[0], size[1]);
  } else {
    terminal.resize(100, 30);
  }
  state.ignoreResize = false;
  renderCurrent();
  if (previousSubscription !== undefined && previousSession) {
    await request({ type: "unsubscribe", session: String(previousSession.id) }).catch(() => undefined);
  }
  if (generation !== state.attachGeneration) return;
  const result = await request({ type: "subscribe", session: String(session.id) });
  if (generation !== state.attachGeneration) {
    if (state.current?.id !== session.id) {
      await request({ type: "unsubscribe", session: String(session.id) }).catch(() => undefined);
    }
    return;
  }
  state.subscription = result.sub;
  renderSessions();
  terminal.focus();
}

function renderCurrent() {
  const session = state.current;
  $("#noSession").hidden = Boolean(session);
  $("#sessionView").hidden = !session;
  if (!session) {
    $("#sessionTitle").textContent = "会话";
    $("#sessionDetails").textContent = "";
    return;
  }
  $("#sessionTitle").textContent = session.name;
  $("#sessionDetails").textContent = `${session.kind === "terminal" ? "终端" : "串口"} · ${stateLabel(session.state)} · ${session.summary || "无摘要"}`;
  $("#terminalSize").hidden = session.kind !== "terminal";
  if (session.kind === "terminal") {
    const [cols, rows] = session.size || [100, 30];
    const size = `${cols}x${rows}`;
    if (![...$("#terminalSize").options].some((option) => option.value === size)) {
      $("#terminalSize").add(new Option(`${cols} × ${rows}`, size));
    }
    $("#terminalSize").value = size;
  }
  $("#inputButton").textContent = session.input_enabled ? "暂停输入" : "启用输入";
  $("#sessionHint").textContent = session.input_enabled
    ? "支持全屏交互和方向键；Ctrl+C 无选区时中断，Ctrl+C 有选区时复制，Ctrl+V 粘贴，Ctrl+U 发送清行控制键。"
    : "会话输入已暂停；启用后才能向设备或终端发送内容。";
  terminal.options.disableStdin = !session.input_enabled;
  renderSessions();
}

function encodeBase64(text) {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

$("#terminalForm").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = new FormData(event.currentTarget);
  const params = { cols: Number(form.get("cols")), rows: Number(form.get("rows")) };
  const program = String(form.get("program") || "").trim();
  if (program) params.program = program;
  const args = String(form.get("args") || "").split(/\r?\n/).map((arg) => arg.trim()).filter(Boolean);
  if (args.length) params.args = args;
  const cwd = String(form.get("cwd") || "").trim();
  if (cwd) params.cwd = cwd;
  try {
    const result = await request({ type: "create_session", kind: "terminal", name: String(form.get("name") || "").trim() || undefined, params });
    await refreshSessions();
    await attachSession(result.session);
    showMessage("");
  } catch (error) {
    showMessage(`创建终端会话失败：${error.message}`);
  }
});

$("#serialForm").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = new FormData(event.currentTarget);
  const params = {
    port: String(form.get("port")),
    baud: Number(form.get("baud")),
    data_bits: Number(form.get("data_bits")),
    parity: String(form.get("parity")),
    stop_bits: Number(form.get("stop_bits")),
    flow: String(form.get("flow")),
    reconnect: form.has("reconnect"),
  };
  try {
    const result = await request({ type: "create_session", kind: "serial", name: String(form.get("name") || "").trim() || undefined, params });
    await refreshSessions();
    await attachSession(result.session);
    showMessage("");
  } catch (error) {
    showMessage(`创建串口会话失败：${error.message}`);
  }
});

terminal.onData((data) => {
  if (!state.current || !state.current.input_enabled) return;
  void request({ type: "write", session: String(state.current.id), data: encodeBase64(data) })
    .catch((error) => showMessage(`发送失败：${error.message}`));
});

terminal.onResize(({ cols, rows }) => {
  if (!state.ignoreResize && state.current?.kind === "terminal") {
    void request({ type: "resize", session: String(state.current.id), cols, rows })
      .catch((error) => showMessage(`调整终端尺寸失败：${error.message}`));
  }
});

$("#inputButton").addEventListener("click", async () => {
  if (!state.current) return;
  try {
    const enabled = !state.current.input_enabled;
    await request({ type: "set_input", session: String(state.current.id), enabled });
    state.current.input_enabled = enabled;
    renderCurrent();
  } catch (error) {
    showMessage(`更新输入状态失败：${error.message}`);
  }
});

$("#continueButton").addEventListener("click", async () => {
  if (!state.current) return;
  try {
    await request({ type: "continue", session: String(state.current.id) });
  } catch (error) {
    showMessage(`继续会话失败：${error.message}`);
  }
});

$("#terminalSize").addEventListener("change", async (event) => {
  if (!state.current || state.current.kind !== "terminal") return;
  const [cols, rows] = event.target.value.split("x").map(Number);
  terminal.resize(cols, rows);
});

async function closeSession(session) {
  if (!window.confirm(`确定关闭“${session.name}”吗？这会结束关联的终端进程或释放串口。`)) return;
  try {
    await request({ type: "close_session", session: String(session.id) });
    if (state.current?.id === session.id) {
      state.current = undefined;
      state.subscription = undefined;
      renderCurrent();
    }
    await refreshSessions();
  } catch (error) {
    showMessage(`关闭会话失败：${error.message}`);
  }
}

$("#closeButton").addEventListener("click", () => {
  if (state.current) void closeSession(state.current);
});
$("#refreshButton").addEventListener("click", () => void refreshSessions().catch((error) => showMessage(error.message)));
$("#connectButton").addEventListener("click", () => {
  showMessage("");
  void connect();
});
$("#token").addEventListener("keydown", (event) => {
  if (event.key === "Enter") $("#connectButton").click();
});

void connect();
