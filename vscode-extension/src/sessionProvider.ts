/* 会话树数据源、会话选择和关闭确认。 */

import * as vscode from "vscode";

import { CoreClient } from "./coreClient";
import { CoreEvent, CoreSession, SessionKind, SessionState } from "./protocol";

export class SessionTreeItem extends vscode.TreeItem {
  readonly contextValue = "sharecore.session";

  constructor(readonly session: CoreSession) {
    super(session.name, vscode.TreeItemCollapsibleState.None);
    this.description = [
      kindLabel(session.kind),
      stateLabel(session.state),
      session.summary,
      `客户端 ${session.clients}`,
      session.input_enabled ? "输入已启用" : "输入已禁用",
    ]
      .filter(Boolean)
      .join(" · ");
    this.tooltip = new vscode.MarkdownString(
      [
        `**${escapeMarkdown(session.name)}**`,
        "",
        `- 类型：${kindLabel(session.kind)}`,
        `- 状态：${stateLabel(session.state)}`,
        `- 摘要：${escapeMarkdown(session.summary || "无")}`,
        `- 订阅客户端：${session.clients}`,
        `- 输入：${session.input_enabled ? "已启用" : "已禁用"}`,
        `- 创建者：${escapeMarkdown(session.creator)}`,
        `- 会话 ID：${session.id}`,
      ].join("\n"),
    );
    this.iconPath = sessionIcon(session.kind, session.state);
    this.command = {
      command: "sharecore.attachSession",
      title: "Attach 会话",
      arguments: [this],
    };
  }
}

export class SessionTreeProvider implements vscode.TreeDataProvider<SessionTreeItem>, vscode.Disposable {
  private readonly changeEmitter = new vscode.EventEmitter<SessionTreeItem | undefined | null | void>();
  private readonly eventSubscription: vscode.Disposable;
  private sessions: CoreSession[] = [];
  private disposed = false;

  readonly onDidChangeTreeData = this.changeEmitter.event;

  constructor(
    private readonly client: CoreClient,
    private readonly output: vscode.OutputChannel,
  ) {
    this.eventSubscription = client.onDidEvent((event) => this.onCoreEvent(event));
    void this.refresh().catch((error) => this.reportRefreshError(error));
  }

  getChildren(element?: SessionTreeItem): SessionTreeItem[] {
    if (element) {
      return [];
    }
    return this.sessions.map((session) => new SessionTreeItem(session));
  }

  getTreeItem(element: SessionTreeItem): vscode.TreeItem {
    return element;
  }

  async refresh(): Promise<void> {
    const sessions = await this.client.listSessions();
    if (this.disposed) {
      return;
    }
    this.sessions = sessions;
    this.changeEmitter.fire();
  }

  async getSessions(): Promise<CoreSession[]> {
    const sessions = await this.client.listSessions();
    if (!this.disposed) {
      this.sessions = sessions;
      this.changeEmitter.fire();
    }
    return sessions;
  }

  findSession(key: string): CoreSession | undefined {
    return this.sessions.find((session) => String(session.id) === key || session.name === key);
  }

  dispose(): void {
    this.disposed = true;
    this.eventSubscription.dispose();
    this.changeEmitter.dispose();
  }

  private onCoreEvent(event: CoreEvent): void {
    if (
      event.event !== "session_created" &&
      event.event !== "session_closed" &&
      event.event !== "exited" &&
      event.event !== "disconnected" &&
      event.event !== "reconnected" &&
      event.event !== "input_changed" &&
      event.event !== "events_lagged"
    ) {
      return;
    }

    void this.refresh().catch((error) => this.reportRefreshError(error));
  }

  private reportRefreshError(error: unknown): void {
    const message = error instanceof Error ? error.message : String(error);
    this.output.appendLine(`刷新会话列表失败：${message}`);
  }
}

export async function pickSession(
  provider: SessionTreeProvider,
  sessions?: CoreSession[],
): Promise<CoreSession | undefined> {
  const available = sessions ?? (await provider.getSessions());
  if (available.length === 0) {
    await vscode.window.showInformationMessage("当前没有可 attach 的共享会话。");
    return undefined;
  }

  const selected = await vscode.window.showQuickPick(
    available.map((session) => ({
      label: session.name,
      description: `${kindLabel(session.kind)} · ${stateLabel(session.state)} · 客户端 ${session.clients}`,
      detail: session.summary,
      session,
    })),
    { placeHolder: "选择要操作的共享会话" },
  );
  return selected?.session;
}

export function sessionFromArgument(
  argument: unknown,
  provider: SessionTreeProvider,
): CoreSession | undefined {
  if (argument instanceof SessionTreeItem) {
    return argument.session;
  }
  if (typeof argument === "string") {
    return provider.findSession(argument);
  }
  if (argument && typeof argument === "object" && "session" in argument) {
    const session = (argument as { session?: unknown }).session;
    if (isCoreSession(session)) {
      return session;
    }
  }
  return isCoreSession(argument) ? argument : undefined;
}

function isCoreSession(value: unknown): value is CoreSession {
  if (!value || typeof value !== "object") {
    return false;
  }
  const session = value as Partial<CoreSession>;
  return typeof session.id === "number" && typeof session.name === "string" &&
    (session.kind === "terminal" || session.kind === "serial");
}

function kindLabel(kind: SessionKind): string {
  return kind === "terminal" ? "终端" : "串口";
}

function stateLabel(state: SessionState): string {
  switch (state) {
    case "running":
      return "运行中";
    case "disconnected":
      return "已断开，等待重连";
    case "exited":
      return "已退出";
  }
}

function sessionIcon(kind: SessionKind, state: SessionState): vscode.ThemeIcon {
  if (state === "disconnected") {
    return new vscode.ThemeIcon("debug-pause");
  }
  if (state === "exited") {
    return new vscode.ThemeIcon("circle-slash");
  }
  return new vscode.ThemeIcon(kind === "terminal" ? "terminal" : "plug");
}

function escapeMarkdown(value: string): string {
  return value.replace(/[\\`*_{}\[\]()#+.!|>-]/g, "\\$&");
}
