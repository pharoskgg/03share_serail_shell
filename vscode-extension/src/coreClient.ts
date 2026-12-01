/* sharecore core 发现、自启动和 WebSocket v1 客户端。 */

import { spawn, type ChildProcess } from "node:child_process";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import * as vscode from "vscode";
import WebSocket, { type RawData } from "ws";

import {
  CoreErrorResponse,
  CoreEvent,
  CoreFrame,
  CoreSession,
  CoreWelcome,
  encodeRequest,
  PROTOCOL_VERSION,
  RequestBody,
  WebClientStatus,
} from "./protocol";
import { ensureBundledCore, getRuntimeTarget } from "./runtime";

const CONNECT_TIMEOUT_MS = 2_000;
const STARTUP_TIMEOUT_MS = 5_000;
const STARTUP_POLL_MS = 100;
const HANDSHAKE_TIMEOUT_MS = 5_000;
const CORE_UPGRADE_ATTEMPTS = 3;
const CORE_EXIT_TIMEOUT_MS = 5_000;
const CORE_UPGRADE_CLOSE_WAIT_MS = 500;
let coreUpgradePromise: Promise<void> | undefined;

interface DiscoveryInfo {
  port: number;
  pid?: number;
  version?: string;
}

interface PendingRequest {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
  timer: NodeJS.Timeout;
}

export class CoreClientError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = "CoreClientError";
  }
}

interface CoreClientOptions {
  homeOverride?: string;
  startCoreIfMissing?: boolean;
  upgradeCore?: boolean;
}

function toBuffer(data: RawData): Buffer {
  if (Buffer.isBuffer(data)) {
    return data;
  }
  if (Array.isArray(data)) {
    return Buffer.concat(data);
  }
  return Buffer.from(data as ArrayBuffer);
}

function wait(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function compareVersions(left: string | undefined, right: string): number | undefined {
  if (!left) {
    return undefined;
  }
  const leftMatch = /^(\d+)\.(\d+)\.(\d+)/.exec(left);
  const rightMatch = /^(\d+)\.(\d+)\.(\d+)/.exec(right);
  if (!leftMatch || !rightMatch) {
    return undefined;
  }
  for (let index = 1; index <= 3; index += 1) {
    const leftPart = Number(leftMatch[index]);
    const rightPart = Number(rightMatch[index]);
    if (leftPart !== rightPart) {
      return leftPart > rightPart ? 1 : -1;
    }
  }
  return 0;
}

function isNodeError(error: unknown): error is NodeJS.ErrnoException {
  return error !== null && typeof error === "object" && "code" in error;
}

function processIsRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return isNodeError(error) && error.code === "EPERM";
  }
}

/** 与扩展、MCP 子进程共用同一 ShareCore 数据目录。 */
export function resolveShareCoreHome(): string {
  const configured = vscode.workspace.getConfiguration("sharecore").get<string>("home")?.trim();
  if (configured) {
    return path.resolve(configured);
  }
  const fromEnvironment = process.env.SHARECORE_HOME?.trim();
  if (fromEnvironment) {
    return path.resolve(fromEnvironment);
  }

  switch (process.platform) {
    case "win32":
      return path.join(process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local"), "sharecore");
    case "darwin":
      return path.join(os.homedir(), "Library", "Application Support", "sharecore");
    default:
      return path.join(process.env.XDG_DATA_HOME || path.join(os.homedir(), ".local", "share"), "sharecore");
  }
}

async function terminateCoreProcess(pid: number): Promise<void> {
  if (!Number.isInteger(pid) || pid < 2 || pid === process.pid) {
    throw new Error(`拒绝结束无效的 ShareCore 进程号：${pid}`);
  }

  try {
    process.kill(pid, "SIGTERM");
  } catch (error) {
    if (!isNodeError(error) || error.code !== "ESRCH") {
      throw new Error(`无法结束旧 ShareCore 进程 ${pid}：${errorMessage(error)}`);
    }
    return;
  }

  const deadline = Date.now() + CORE_EXIT_TIMEOUT_MS;
  while (Date.now() < deadline) {
    if (!processIsRunning(pid)) {
      return;
    }
    await wait(100);
  }

  try {
    process.kill(pid, "SIGKILL");
  } catch (error) {
    if (!isNodeError(error) || error.code !== "ESRCH") {
      throw new Error(`旧 ShareCore 进程 ${pid} 未能正常退出，也无法强制结束：${errorMessage(error)}`);
    }
  }
  const killDeadline = Date.now() + 1_000;
  while (Date.now() < killDeadline) {
    if (!processIsRunning(pid)) {
      return;
    }
    await wait(100);
  }
  throw new Error(`旧 ShareCore 进程 ${pid} 仍在运行，无法启动新版本。`);
}

export class CoreClient implements vscode.Disposable {
  private readonly eventEmitter = new vscode.EventEmitter<CoreEvent>();
  private readonly frameEmitter = new vscode.EventEmitter<CoreFrame>();
  private readonly disconnectEmitter = new vscode.EventEmitter<void>();
  private readonly homeOverride?: string;
  private readonly startCoreIfMissing: boolean;
  private readonly allowCoreUpgrade: boolean;
  private readonly pending = new Map<number, PendingRequest>();
  private socket: WebSocket | undefined;
  private connecting: Promise<void> | undefined;
  private serverProcess: ChildProcess | undefined;
  private connectedServerPid: number | undefined;
  private nextId = 1;
  private disposed = false;

  readonly onDidEvent = this.eventEmitter.event;
  readonly onDidFrame = this.frameEmitter.event;
  readonly onDidDisconnect = this.disconnectEmitter.event;

  get isConnected(): boolean {
    return this.socket?.readyState === WebSocket.OPEN;
  }

  constructor(
    private readonly context: vscode.ExtensionContext,
    private readonly output: vscode.OutputChannel,
    options: CoreClientOptions = {},
  ) {
    this.homeOverride = options.homeOverride;
    this.startCoreIfMissing = options.startCoreIfMissing ?? true;
    this.allowCoreUpgrade = options.upgradeCore ?? true;
  }

  async reconnectToConfiguredHome(): Promise<void> {
    if (this.connecting) {
      await this.connecting.catch(() => undefined);
    }
    const socket = this.socket;
    if (!socket) {
      return;
    }
    if (socket.readyState === WebSocket.CLOSED) {
      if (this.socket === socket) this.socket = undefined;
      return;
    }
    const closed = new Promise<void>((resolve) => socket.once("close", () => resolve()));
    if (socket.readyState < WebSocket.CLOSING) socket.close();
    await Promise.race([
      closed,
      wait(1_000).then(() => {
        if (socket.readyState !== WebSocket.CLOSED) socket.terminate();
      }),
    ]);
    if (this.socket === socket) this.socket = undefined;
  }

  async connect(): Promise<void> {
    if (this.disposed) {
      throw new Error("ShareCore 客户端已关闭。");
    }
    if (this.socket?.readyState === WebSocket.OPEN) {
      return;
    }
    if (this.connecting) {
      return this.connecting;
    }

    this.connecting = this.connectInternal().finally(() => {
      this.connecting = undefined;
    });
    return this.connecting;
  }

  async request<T>(body: RequestBody): Promise<T> {
    await this.connect();
    const socket = this.socket;
    if (!socket || socket.readyState !== WebSocket.OPEN) {
      throw new Error("ShareCore WebSocket 连接不可用。");
    }

    const id = this.nextId++;
    const timeoutMs = body.type === "wait" ? Math.max(10_000, body.timeout_ms + 5_000) : 30_000;

    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`ShareCore 请求超时：${body.type}`));
      }, timeoutMs);

      this.pending.set(id, {
        resolve: (value) => resolve(value as T),
        reject,
        timer,
      });

      socket.send(encodeRequest(id, body), (error) => {
        if (!error) {
          return;
        }
        const pending = this.pending.get(id);
        if (pending) {
          clearTimeout(pending.timer);
          this.pending.delete(id);
          pending.reject(error);
        }
      });
    });
  }

  async listSessions(): Promise<CoreSession[]> {
    const result = await this.request<{ sessions: CoreSession[] }>({ type: "list_sessions" });
    return result.sessions;
  }

  async closeSession(session: string): Promise<void> {
    await this.request<Record<string, never>>({ type: "close_session", session });
  }

  async subscribe(session: string): Promise<number> {
    const result = await this.request<{ sub: number }>({ type: "subscribe", session });
    return result.sub;
  }

  async unsubscribe(session: string): Promise<void> {
    await this.request<Record<string, never>>({ type: "unsubscribe", session });
  }

  async write(session: string, data: Uint8Array): Promise<void> {
    await this.request<Record<string, never>>({
      type: "write",
      session,
      data: Buffer.from(data).toString("base64"),
    });
  }

  async resize(session: string, cols: number, rows: number): Promise<void> {
    await this.request<Record<string, never>>({ type: "resize", session, cols, rows });
  }

  async exportLog(session: string, options: { includeTimestamp: boolean; includeActor: boolean }): Promise<string> {
    const result = await this.request<{ content: string }>({
      type: "export_log",
      session,
      format: "text",
      include_timestamp: options.includeTimestamp,
      include_actor: options.includeActor,
    });
    return result.content;
  }

  async configureWebClient(options: {
    enabled: boolean;
    requireAuthentication: boolean;
    tokenSha256?: string;
  }): Promise<void> {
    await this.request({
      type: "configure_web_client",
      enabled: options.enabled,
      require_authentication: options.requireAuthentication,
      token_sha256: options.tokenSha256,
    });
  }

  async getWebClientStatus(): Promise<WebClientStatus> {
    return this.request<WebClientStatus>({ type: "web_client_status" });
  }

  async dispose(): Promise<void> {
    if (this.disposed) {
      return;
    }
    this.disposed = true;
    const socket = this.socket;
    this.socket = undefined;
    if (socket && socket.readyState < WebSocket.CLOSING) {
      socket.close();
    }
    this.rejectPending(new Error("ShareCore 客户端已关闭。"));
    this.eventEmitter.dispose();
    this.frameEmitter.dispose();
    this.disconnectEmitter.dispose();
  }

  private async connectInternal(): Promise<void> {
    const home = this.getHome();
    const discovery = await this.readDiscovery(home);
    const expectedVersion = String(this.context.extension.packageJSON.version ?? "0.0.0");
    let lastError: unknown;
    let connectedToDiscovery = false;

    if (discovery) {
      try {
        await this.connectPort(discovery.port);
        connectedToDiscovery = true;
      } catch (error) {
        if (error instanceof CoreClientError) {
          throw error;
        }
        lastError = error;
        this.output.appendLine(`发现文件中的 core 不可连接，将尝试启动：${errorMessage(error)}`);
      }
    }

    if (connectedToDiscovery && discovery) {
      if (!this.allowCoreUpgrade) {
        return;
      }
      if (discovery.version !== expectedVersion) {
        const versionOrder = compareVersions(discovery.version, expectedVersion);
        if (versionOrder === undefined) {
          throw new Error(
            `无法比较当前 ShareCore core 版本“${discovery.version ?? "未知"}”与插件内置版本“${expectedVersion}”；为避免意外降级或结束会话，未自动替换正在运行的 core。`,
          );
        }
        if (versionOrder > 0) {
          this.output.appendLine(
            `当前 ShareCore core 版本 ${discovery.version} 高于插件内置版本 ${expectedVersion}，继续连接现有服务。`,
          );
          return;
        }
        const runningPid = this.connectedServerPid ?? discovery.pid;
        if (!runningPid) {
          throw new Error("ShareCore 版本不匹配，但无法确认旧服务进程号；为避免结束其他进程，自动升级已停止。");
        }
        const actualVersion = discovery.version ?? "未知";
        const processInfo = `（PID ${runningPid}）`;
        const message =
          `ShareCore 正在从 ${actualVersion}${processInfo} 自动升级到 ${expectedVersion}。` +
          "正在准备重启旧 core。";
        this.output.appendLine(message);

        if (!coreUpgradePromise) {
          coreUpgradePromise = this.upgradeCore(home, runningPid, expectedVersion).finally(() => {
            coreUpgradePromise = undefined;
          });
        }
        await coreUpgradePromise;
        const deadline = Date.now() + STARTUP_TIMEOUT_MS;
        let upgradeConnectError: unknown;
        while (Date.now() < deadline) {
          const current = await this.readDiscovery(home);
          if (!current) {
            await wait(STARTUP_POLL_MS);
            continue;
          }
          const currentOrder = compareVersions(current.version, expectedVersion);
          if (currentOrder === undefined) {
            throw new Error(`无法比较升级后的 ShareCore core 版本“${current.version ?? "未知"}”与插件内置版本“${expectedVersion}”。`);
          }
          if (currentOrder < 0) {
            await wait(STARTUP_POLL_MS);
            continue;
          }
          try {
            await this.connectPort(current.port, deadline);
            if (currentOrder > 0) {
              this.output.appendLine(`检测到更高版本 ShareCore core ${current.version}，已连接现有服务。`);
            }
            return;
          } catch (error) {
            upgradeConnectError = error;
            await wait(STARTUP_POLL_MS);
          }
        }
        throw new Error(`ShareCore 自动升级后未能连接版本 ${expectedVersion}：${errorMessage(upgradeConnectError ?? "没有发现新服务")}`);
      }
      return;
    }

    if (!this.startCoreIfMissing) {
      throw new Error(`无法连接数据目录“${home}”中已运行的 ShareCore core：${errorMessage(lastError ?? "未找到运行中的 core")}`);
    }

    const executablePath = await ensureBundledCore(this.context, getRuntimeTarget());
    const deadline = Date.now() + STARTUP_TIMEOUT_MS;
    await this.startCore(executablePath, home);

    while (Date.now() < deadline) {
      await wait(STARTUP_POLL_MS);
      if (Date.now() >= deadline) {
        break;
      }
      const current = await this.readDiscovery(home);
      if (!current) {
        continue;
      }
      if (current.version !== expectedVersion) {
        lastError = new Error(`等待新 core ${expectedVersion}，当前发现 ${current.version ?? "未知"}`);
        continue;
      }
      try {
        await this.connectPort(current.port, deadline);
        return;
      } catch (error) {
        lastError = error;
      }
    }

    throw new Error(`ShareCore 在 ${STARTUP_TIMEOUT_MS} 毫秒内未就绪：${errorMessage(lastError ?? "没有发现文件")}`);
  }

  private async upgradeCore(
    home: string,
    initialPid: number,
    expectedVersion: string,
  ): Promise<void> {
    let serverPid = initialPid;
    const executablePath = await ensureBundledCore(this.context, getRuntimeTarget());

    for (let attempt = 1; attempt <= CORE_UPGRADE_ATTEMPTS; attempt += 1) {
      await this.stopConnectedCore(home, serverPid);

      await this.startCore(executablePath, home);
      const deadline = Date.now() + STARTUP_TIMEOUT_MS;
      let outdated: DiscoveryInfo | undefined;
      let lastError: unknown;
      while (Date.now() < deadline) {
        await wait(STARTUP_POLL_MS);
        const current = await this.readDiscovery(home);
        if (!current) {
          continue;
        }
        if (current.version === expectedVersion) {
          this.output.appendLine(`ShareCore core 已升级到 ${expectedVersion}。`);
          return;
        }
        const currentOrder = compareVersions(current.version, expectedVersion);
        if (currentOrder === undefined) {
          throw new Error(`无法比较升级期间发现的 ShareCore core 版本“${current.version ?? "未知"}”与目标版本“${expectedVersion}”。`);
        }
        if (currentOrder > 0) {
          this.output.appendLine(`升级期间发现更高版本 ShareCore core ${current.version}，保留现有服务。`);
          return;
        }
        if (current.pid !== serverPid) {
          outdated = current;
          break;
        }
        lastError = new Error(`仍发现旧版 core ${current.version ?? "未知"}`);
      }

      if (outdated) {
        this.output.appendLine(`检测到其他旧版 core ${outdated.version ?? "未知"} 重新启动，将再次切换到 ${expectedVersion}。`);
        await this.connectPort(outdated.port);
        serverPid = this.connectedServerPid ?? outdated.pid ?? 0;
        if (!serverPid) {
          throw new Error("无法确认重新启动的旧 core 进程号。");
        }
        if (attempt === CORE_UPGRADE_ATTEMPTS) {
          await this.stopConnectedCore(home, serverPid);
          throw new Error(`ShareCore core 在 ${CORE_UPGRADE_ATTEMPTS} 次尝试后仍被旧版进程重新启动。`);
        }
        continue;
      }

      throw new Error(
        `ShareCore core 升级到 ${expectedVersion} 失败：${errorMessage(lastError ?? "未发现新服务")}`,
      );
    }
    throw new Error(`ShareCore core 在 ${CORE_UPGRADE_ATTEMPTS} 次尝试后仍未升级到 ${expectedVersion}。`);
  }

  private async stopConnectedCore(home: string, serverPid: number): Promise<void> {
    const sessions = await this.listSessions();
    if (sessions.length > 0) {
      void vscode.window.showInformationMessage(
        `ShareCore 正在升级，将关闭 ${sessions.length} 个旧会话；关联终端程序会结束，串口会释放。`,
      );
    }
    for (const session of sessions) {
      await this.closeSession(String(session.id));
    }
    this.output.appendLine(`已正常关闭旧 core 的 ${sessions.length} 个会话，准备结束进程 ${serverPid}。`);
    await wait(CORE_UPGRADE_CLOSE_WAIT_MS);
    await terminateCoreProcess(serverPid);

    const currentDiscovery = await this.readDiscovery(home);
    if (currentDiscovery?.pid === serverPid) {
      await fs.rm(path.join(home, "run", "core.json"), { force: true });
    }
  }

  private getHome(): string {
    return this.homeOverride ?? resolveShareCoreHome();
  }

  private async readDiscovery(home: string): Promise<DiscoveryInfo | undefined> {
    try {
      const contents = await fs.readFile(path.join(home, "run", "core.json"), "utf8");
      const value = JSON.parse(contents) as Partial<DiscoveryInfo>;
      if (!Number.isInteger(value.port) || Number(value.port) < 1 || Number(value.port) > 65535) {
        return undefined;
      }
      return value as DiscoveryInfo;
    } catch {
      return undefined;
    }
  }

  private async startCore(executablePath: string, home: string): Promise<void> {
    const env = { ...process.env };
    /* 把最终解析后的绝对路径传给 core，避免相对 SHARECORE_HOME 因子进程 cwd 不同而分叉。 */
    env.SHARECORE_HOME = home;

    const child = spawn(executablePath, ["server"], {
      cwd: this.context.extensionPath,
      detached: true,
      env,
      stdio: "ignore",
      windowsHide: true,
    });

    await new Promise<void>((resolve, reject) => {
      child.once("spawn", resolve);
      child.once("error", reject);
    });
    child.unref();
    this.serverProcess = child;
    this.output.appendLine(`已启动 sharecore server，数据目录：${home}`);
  }

  private async connectPort(port: number, deadline?: number): Promise<void> {
    this.connectedServerPid = undefined;
    const timeoutWithinDeadline = (maximum: number): number => {
      if (deadline === undefined) {
        return maximum;
      }
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        throw new Error("启动 ShareCore 超时。");
      }
      return Math.min(maximum, remaining);
    };

    const socket = new WebSocket(`ws://127.0.0.1:${port}/v1`, {
      handshakeTimeout: timeoutWithinDeadline(CONNECT_TIMEOUT_MS),
      perMessageDeflate: false,
    });
    this.socket = socket;
    socket.on("message", this.onMessage);
    const onClose = (code: number, reason: Buffer): void => this.handleClose(socket, code, reason);
    socket.on("close", onClose);
    socket.on("error", this.onSocketError);

    try {
      await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(
          () => finish(new Error("连接 ShareCore 超时。")),
          timeoutWithinDeadline(CONNECT_TIMEOUT_MS),
        );
        const onOpen = (): void => finish();
        const onError = (error: Error): void => finish(error);
        const onClose = (): void => finish(new Error("ShareCore 在连接建立前关闭了 WebSocket。"));
        const finish = (error?: Error): void => {
          clearTimeout(timer);
          socket.off("open", onOpen);
          socket.off("error", onError);
          socket.off("close", onClose);
          if (error) {
            reject(error);
          } else {
            resolve();
          }
        };
        socket.once("open", onOpen);
        socket.once("error", onError);
        socket.once("close", onClose);
      });

      await this.handshake(socket, timeoutWithinDeadline(HANDSHAKE_TIMEOUT_MS));
      this.output.appendLine(`已连接 sharecore，端口 ${port}。`);
    } catch (error) {
      socket.terminate();
      socket.off("message", this.onMessage);
      socket.off("close", onClose);
      socket.off("error", this.onSocketError);
      if (this.socket === socket) {
        this.socket = undefined;
      }
      throw error;
    }
  }

  private async handshake(socket: WebSocket, timeoutMs: number): Promise<void> {
    const name = vscode.workspace.getConfiguration("sharecore").get<string>("clientName", "vscode").trim();
    const hello = {
      type: "hello",
      version: PROTOCOL_VERSION,
      name: name || "vscode",
      role: "human",
      readonly: false,
    };

    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => finish(new Error("等待 ShareCore welcome 超时。")), timeoutMs);
      const onMessage = (data: RawData, isBinary: boolean): void => {
        if (isBinary) {
          finish(new Error("ShareCore 在握手阶段返回了二进制帧。"));
          return;
        }

        let response: CoreWelcome | CoreErrorResponse;
        try {
          response = JSON.parse(toBuffer(data).toString("utf8")) as CoreWelcome | CoreErrorResponse;
        } catch {
          finish(new Error("ShareCore 返回了无法解析的握手消息。"));
          return;
        }

        if (response.type === "welcome") {
          if (response.version !== PROTOCOL_VERSION) {
            finish(new Error(`ShareCore 协议版本不匹配：${response.version}`));
            return;
          }
          if (!Number.isInteger(response.server_pid) || response.server_pid < 2) {
            finish(new Error("ShareCore welcome 中的服务进程号无效。"));
            return;
          }
          this.connectedServerPid = response.server_pid;
          finish();
          return;
        }
        if (response.type === "error") {
          finish(new CoreClientError(response.code, response.message));
          return;
        }
        finish(new Error("ShareCore 返回了意外的握手消息。"));
      };
      const onError = (error: Error): void => finish(error);
      const onClose = (): void => finish(new Error("ShareCore 在握手完成前关闭了 WebSocket。"));
      const finish = (error?: Error): void => {
        clearTimeout(timer);
        socket.off("message", onMessage);
        socket.off("error", onError);
        socket.off("close", onClose);
        if (error) {
          reject(error);
        } else {
          resolve();
        }
      };

      socket.once("message", onMessage);
      socket.once("error", onError);
      socket.once("close", onClose);
      socket.send(JSON.stringify(hello), (error) => {
        if (error) {
          finish(error);
        }
      });
    });
  }

  private readonly onMessage = (data: RawData, isBinary: boolean): void => {
    if (isBinary) {
      const bytes = toBuffer(data);
      const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      if (bytes.byteLength < 5) {
        return;
      }
      const type = view.getUint8(4);
      if (type !== 0 && type !== 1 && type !== 2) {
        return;
      }
      this.frameEmitter.fire({ sub: view.getUint32(0, false), type, data: bytes.slice(5) });
      return;
    }

    let message: Record<string, unknown>;
    try {
      message = JSON.parse(toBuffer(data).toString("utf8")) as Record<string, unknown>;
    } catch (error) {
      this.output.appendLine(`忽略无法解析的 core 消息：${errorMessage(error)}`);
      return;
    }

    if (message.type === "event") {
      this.eventEmitter.fire(message as CoreEvent);
      return;
    }

    const id = typeof message.id === "number" ? message.id : undefined;
    if (id === undefined) {
      return;
    }
    const pending = this.pending.get(id);
    if (!pending) {
      return;
    }

    clearTimeout(pending.timer);
    this.pending.delete(id);
    if (message.type === "ok") {
      pending.resolve(message.result);
    } else if (message.type === "error") {
      const response = message as unknown as CoreErrorResponse;
      pending.reject(new CoreClientError(response.code, response.message));
    }
  };

  private handleClose(socket: WebSocket, code: number, reason: Buffer): void {
    this.output.appendLine(`sharecore 连接已关闭（${code}）：${reason.toString("utf8")}`);
    if (this.socket !== socket) {
      return;
    }
    this.socket = undefined;
    this.rejectPending(new Error("ShareCore 连接已关闭。"));
    if (!this.disposed) {
      this.disconnectEmitter.fire();
    }
  }

  private readonly onSocketError = (error: Error): void => {
    this.output.appendLine(`ShareCore WebSocket 错误：${error.message}`);
  };

  private rejectPending(error: Error): void {
    for (const [id, pending] of this.pending) {
      clearTimeout(pending.timer);
      pending.reject(error);
      this.pending.delete(id);
    }
  }
}
