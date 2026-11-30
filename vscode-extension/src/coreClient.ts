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
} from "./protocol";
import { ensureBundledCore, getRuntimeTarget } from "./runtime";

const CONNECT_TIMEOUT_MS = 2_000;
const STARTUP_TIMEOUT_MS = 5_000;
const STARTUP_POLL_MS = 100;
const HANDSHAKE_TIMEOUT_MS = 5_000;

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

export class CoreClient implements vscode.Disposable {
  private readonly eventEmitter = new vscode.EventEmitter<CoreEvent>();
  private readonly frameEmitter = new vscode.EventEmitter<CoreFrame>();
  private readonly disconnectEmitter = new vscode.EventEmitter<void>();
  private readonly pending = new Map<number, PendingRequest>();
  private socket: WebSocket | undefined;
  private connecting: Promise<void> | undefined;
  private serverProcess: ChildProcess | undefined;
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
  ) {}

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
    let lastError: unknown;

    if (discovery) {
      try {
        await this.connectPort(discovery.port);
        return;
      } catch (error) {
        if (error instanceof CoreClientError) {
          throw error;
        }
        lastError = error;
        this.output.appendLine(`发现文件中的 core 不可连接，将尝试启动：${errorMessage(error)}`);
      }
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
      try {
        await this.connectPort(current.port, deadline);
        return;
      } catch (error) {
        lastError = error;
      }
    }

    throw new Error(`ShareCore 在 ${STARTUP_TIMEOUT_MS} 毫秒内未就绪：${errorMessage(lastError ?? "没有发现文件")}`);
  }

  private getHome(): string {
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
    const configuredHome = vscode.workspace.getConfiguration("sharecore").get<string>("home")?.trim();
    const env = { ...process.env };
    if (configuredHome) {
      env.SHARECORE_HOME = path.resolve(configuredHome);
    }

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
    socket.on("close", this.onClose);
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
      socket.off("close", this.onClose);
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

  private readonly onClose = (code: number, reason: Buffer): void => {
    this.output.appendLine(`sharecore 连接已关闭（${code}）：${reason.toString("utf8")}`);
    this.socket = undefined;
    this.rejectPending(new Error("ShareCore 连接已关闭。"));
    if (!this.disposed) {
      this.disconnectEmitter.fire();
    }
  };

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
