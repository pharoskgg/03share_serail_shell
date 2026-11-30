/* 将 sharecore 会话以 VS Code Pseudoterminal 方式 attach。 */

import * as vscode from "vscode";

import { CoreClient, CoreClientError } from "./coreClient";
import { CoreEvent, CoreFrame, CoreSession, FRAME_OUTPUT, FRAME_REPLAY, FRAME_SNAPSHOT } from "./protocol";

const CLEAR_SCREEN = "\x1b[H\x1b[2J";

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function isSessionMissing(error: unknown): boolean {
  return error instanceof CoreClientError && error.code === "not_found";
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export class SharedSessionTerminal implements vscode.Pseudoterminal, vscode.Disposable {
  private readonly writeEmitter = new vscode.EventEmitter<string>();
  private readonly closeEmitter = new vscode.EventEmitter<void>();
  private readonly subscriptions: vscode.Disposable[];
  private decoder = new TextDecoder("utf-8");
  private dimensions: vscode.TerminalDimensions | undefined;
  private lastSentSize: readonly [number, number] | undefined;
  private subId: number | undefined;
  private pendingFrames: CoreFrame[] = [];
  private subscriptionPromise: Promise<void> | undefined;
  private opened = false;
  private closed = false;
  private reconnecting = false;
  private subscribing = false;
  private inputDisabledNoticeShown = false;
  private clientRelease: Promise<void> | undefined;

  readonly onDidWrite = this.writeEmitter.event;
  readonly onDidClose = this.closeEmitter.event;

  constructor(
    private readonly client: CoreClient,
    readonly session: CoreSession,
    private readonly readonly = false,
    private readonly onClientDisposed?: () => void,
  ) {
    this.subscriptions = [
      client.onDidFrame((frame) => this.onFrame(frame)),
      client.onDidEvent((event) => this.onCoreEvent(event)),
      client.onDidDisconnect(() => this.onDisconnect()),
    ];
  }

  open(dimensions: vscode.TerminalDimensions | undefined): void {
    if (this.closed) {
      return;
    }
    this.opened = true;
    this.dimensions = dimensions;
    this.writeNotice(`正在连接会话“${this.session.name}”…`);
    void this.attachInitial();
  }

  close(): void {
    if (!this.closed) {
      this.closed = true;
      this.disposeSubscriptions();
    }
    void this.releaseClient(false);
    this.writeEmitter.dispose();
    this.closeEmitter.dispose();
  }

  dispose(): Promise<void> {
    this.close();
    return this.clientRelease ?? Promise.resolve();
  }

  handleInput(data: string): void {
    if (this.closed || this.readonly || data.length === 0) {
      if (this.readonly && data.length > 0 && !this.inputDisabledNoticeShown) {
        this.inputDisabledNoticeShown = true;
        this.writeNotice("当前 Attach 为只读模式，输入未发送。");
      }
      return;
    }

    void this.client.write(String(this.session.id), new TextEncoder().encode(data)).then(
      () => {
        this.inputDisabledNoticeShown = false;
      },
      (error: unknown) => this.onWriteError(error),
    );
  }

  setDimensions(dimensions: vscode.TerminalDimensions): void {
    this.dimensions = dimensions;
    if (this.closed || this.readonly || this.session.kind !== "terminal" || this.subId === undefined) {
      return;
    }
    void this.sendResize(dimensions);
  }

  private async attachInitial(): Promise<void> {
    try {
      await this.client.connect();
      if (this.closed) {
        return;
      }
      await this.sendInitialResize();
      await this.subscribe();
      await this.sendInitialResize();
      if (!this.closed) {
        this.writeNotice(`已 Attach 到“${this.session.name}”。关闭此终端只会断开，不会关闭共享会话。`);
      }
    } catch (error) {
      if (this.closed) {
        return;
      }
      if (isSessionMissing(error)) {
        this.finish(`会话“${this.session.name}”已不存在。`, true);
        return;
      }
      this.writeNotice(`连接失败：${errorMessage(error)}；正在重试。`);
      this.startReconnectLoop();
    }
  }

  private subscribe(): Promise<void> {
    if (this.closed || this.subId !== undefined) {
      return Promise.resolve();
    }
    if (this.subscriptionPromise) {
      return this.subscriptionPromise;
    }

    const operation = this.performSubscribe();
    this.subscriptionPromise = operation;
    return operation.finally(() => {
      if (this.subscriptionPromise === operation) {
        this.subscriptionPromise = undefined;
      }
    });
  }

  private async performSubscribe(): Promise<void> {
    this.subscribing = true;
    this.pendingFrames = [];
    let sub: number;
    try {
      sub = await this.client.subscribe(String(this.session.id));
    } finally {
      this.subscribing = false;
    }
    if (this.closed) {
      if (this.client.isConnected) {
        await this.client.unsubscribe(String(this.session.id)).catch(() => undefined);
      }
      return;
    }
    this.subId = sub;
    const earlyFrames = this.pendingFrames.splice(0);
    for (const frame of earlyFrames) {
      this.onFrame(frame);
    }
  }

  private async sendInitialResize(): Promise<void> {
    if (this.readonly || this.session.kind !== "terminal" || !this.dimensions) {
      return;
    }
    await this.sendResize(this.dimensions);
  }

  private async sendResize(dimensions: vscode.TerminalDimensions): Promise<void> {
    const cols = Math.max(1, Math.min(65535, Math.trunc(dimensions.columns)));
    const rows = Math.max(1, Math.min(65535, Math.trunc(dimensions.rows)));
    if (this.lastSentSize?.[0] === cols && this.lastSentSize[1] === rows) {
      return;
    }
    try {
      await this.client.resize(String(this.session.id), cols, rows);
      this.lastSentSize = [cols, rows];
    } catch (error) {
      this.writeNotice(`同步终端尺寸失败：${errorMessage(error)}`);
    }
  }

  private onFrame(frame: CoreFrame): void {
    if (this.closed || !this.opened) {
      return;
    }
    if (this.subId === undefined) {
      if (this.subscribing && this.pendingFrames.length < 256) {
        this.pendingFrames.push(frame);
      }
      return;
    }
    if (frame.sub !== this.subId) {
      return;
    }
    if (frame.type !== FRAME_OUTPUT && frame.type !== FRAME_SNAPSHOT && frame.type !== FRAME_REPLAY) {
      return;
    }

    if (frame.type === FRAME_SNAPSHOT) {
      const remainder = this.decoder.decode();
      if (remainder) {
        this.writeEmitter.fire(remainder);
      }
      this.decoder = new TextDecoder("utf-8");
      this.writeEmitter.fire(CLEAR_SCREEN);
    }

    const text = this.decoder.decode(frame.data, { stream: true });
    if (text) {
      this.writeEmitter.fire(text);
    }
  }

  private onCoreEvent(event: CoreEvent): void {
    if (this.closed) {
      return;
    }
    const sessionId = this.session.id;
    const eventId = typeof event.id === "number" ? event.id : undefined;

    if (event.event === "paused" && event.session === sessionId) {
      void this.continueAfterPause();
      return;
    }
    if (event.event === "events_lagged") {
      void this.resyncAfterLag();
      return;
    }
    if (eventId !== sessionId) {
      return;
    }

    if (event.event === "session_closed") {
      const reason = typeof event.reason === "string" ? event.reason : "已关闭";
      this.finish(`共享会话已关闭：${reason}。`, true);
    } else if (event.event === "exited") {
      const code = typeof event.code === "number" ? `，退出码 ${event.code}` : "";
      this.finish(`会话进程已退出${code}。`, true);
    } else if (event.event === "disconnected") {
      const reason = typeof event.reason === "string" ? `：${event.reason}` : "";
      this.writeNotice(`串口已断开，等待设备重连${reason}`);
    } else if (event.event === "reconnected") {
      this.writeNotice("串口已重新连接。");
    } else if (event.event === "input_changed") {
      this.inputDisabledNoticeShown = event.enabled === false;
      this.writeNotice(event.enabled === false ? "会话输入已禁用。" : "会话输入已启用。");
    }
  }

  private async continueAfterPause(): Promise<void> {
    try {
      await this.client.request({ type: "continue", session: String(this.session.id) });
    } catch (error) {
      if (this.closed) {
        return;
      }
      if (isSessionMissing(error)) {
        this.finish("共享会话已结束。", true);
      } else {
        this.writeNotice(`恢复会话输出失败：${errorMessage(error)}`);
      }
    }
  }

  private async resyncAfterLag(): Promise<void> {
    try {
      const sessions = await this.client.listSessions();
      if (this.closed) {
        return;
      }
      if (!sessions.some((session) => session.id === this.session.id)) {
        this.finish("共享会话已结束。", true);
        return;
      }
      if (this.subId === undefined) {
        await this.subscribe();
      }
      await this.client.request({ type: "continue", session: String(this.session.id) });
      this.writeNotice("已重新同步会话输出。");
    } catch (error) {
      if (this.closed) {
        return;
      }
      if (isSessionMissing(error)) {
        this.finish("共享会话已结束。", true);
      } else {
        this.writeNotice(`重新同步会话失败：${errorMessage(error)}`);
      }
    }
  }

  private onDisconnect(): void {
    if (this.closed || !this.opened) {
      return;
    }
    this.subId = undefined;
    this.lastSentSize = undefined;
    this.writeNotice("与 sharecore 的连接已中断，正在尝试重连…");
    this.startReconnectLoop();
  }

  private startReconnectLoop(): void {
    if (this.reconnecting || this.closed) {
      return;
    }
    this.reconnecting = true;
    void this.reconnectLoop();
  }

  private async reconnectLoop(): Promise<void> {
    let attempt = 0;
    try {
      while (!this.closed) {
        await delay(Math.min(5_000, 500 * 2 ** Math.min(attempt, 4)));
        if (this.closed) {
          return;
        }
        try {
          await this.client.connect();
          if (this.closed) {
            return;
          }
          await this.sendInitialResize();
          await this.subscribe();
          await this.sendInitialResize();
          if (!this.closed && this.subId !== undefined) {
            this.writeNotice(`已重新连接并 Attach 到“${this.session.name}”。`);
            return;
          }
        } catch (error) {
          if (isSessionMissing(error)) {
            this.finish(`会话“${this.session.name}”已不存在。`, true);
            return;
          }
          if (!this.closed) {
            this.writeNotice(`重连失败：${errorMessage(error)}。`);
          }
        }
        attempt += 1;
      }
    } finally {
      this.reconnecting = false;
    }
  }

  private onWriteError(error: unknown): void {
    if (this.closed) {
      return;
    }
    if (isSessionMissing(error)) {
      this.finish("共享会话已结束。", true);
      return;
    }
    if (error instanceof CoreClientError && (error.code === "input_disabled" || error.code === "readonly")) {
      if (!this.inputDisabledNoticeShown) {
        this.inputDisabledNoticeShown = true;
        this.writeNotice("当前会话已禁用输入，按键未发送。");
      }
      return;
    }
    this.writeNotice(`发送输入失败：${errorMessage(error)}`);
  }

  private finish(message: string, sessionEnded: boolean): void {
    if (this.closed) {
      return;
    }
    this.writeNotice(message);
    this.closed = true;
    this.disposeSubscriptions();
    void this.releaseClient(sessionEnded);
    this.closeEmitter.fire();
    this.writeEmitter.dispose();
    this.closeEmitter.dispose();
  }

  private releaseClient(sessionEnded: boolean): Promise<void> {
    if (this.clientRelease) {
      return this.clientRelease;
    }
    const hadSubscription = this.subId !== undefined;
    this.subId = undefined;
    this.clientRelease = (async () => {
      if (!sessionEnded && hadSubscription && this.client.isConnected) {
        await this.client.unsubscribe(String(this.session.id)).catch(() => undefined);
      }
      await this.client.dispose();
      this.onClientDisposed?.();
    })();
    return this.clientRelease;
  }

  private disposeSubscriptions(): void {
    for (const subscription of this.subscriptions.splice(0)) {
      subscription.dispose();
    }
  }

  private writeNotice(message: string): void {
    if (this.opened && !this.closed) {
      this.writeEmitter.fire(`\r\n[ShareCore] ${message}\r\n`);
    }
  }
}
