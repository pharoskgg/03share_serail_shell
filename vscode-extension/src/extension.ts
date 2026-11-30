import * as vscode from "vscode";
import { CoreClient } from "./coreClient";
import { connectClaudeMcp, disconnectClaudeMcp } from "./claudeMcp";
import { pickSession, sessionFromArgument, SessionTreeProvider } from "./sessionProvider";
import { createSerialSession, createTerminalSession, sessionCreationError } from "./sessionCreation";
import { SharedSessionTerminal } from "./sessionTerminal";

let sharedClient: CoreClient | undefined;
const terminalPtys = new Set<SharedSessionTerminal>();

async function pickWorkspaceFolder(): Promise<vscode.WorkspaceFolder | undefined> {
  const folders = vscode.workspace.workspaceFolders;
  if (!folders || folders.length === 0) {
    await vscode.window.showErrorMessage("请先打开一个工作区文件夹，再管理 Claude Code MCP。");
    return undefined;
  }
  if (folders.length === 1) {
    return folders[0];
  }
  return vscode.window.showWorkspaceFolderPick({ placeHolder: "选择要配置 ShareCore MCP 的项目" });
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function getCoreClient(): CoreClient {
  if (!sharedClient) {
    throw new Error("ShareCore 客户端尚未初始化。");
  }
  return sharedClient;
}

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel("ShareCore");
  const client = new CoreClient(context, output);
  sharedClient = client;
  const provider = new SessionTreeProvider(client, output);
  const treeView = vscode.window.createTreeView("sharecore.sessions", {
    treeDataProvider: provider,
  });
  const refreshCommand = vscode.commands.registerCommand("sharecore.refreshSessions", async () => {
    try {
      await provider.refresh();
      await vscode.window.showInformationMessage(`已刷新共享会话，共 ${provider.getChildren().length} 个。`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      output.appendLine(`连接失败：${message}`);
      await vscode.window.showErrorMessage(`无法连接 sharecore：${message}`);
    }
  });

  const attachCommand = vscode.commands.registerCommand(
    "sharecore.attachSession",
    async (argument?: unknown) => {
      try {
        let session = sessionFromArgument(argument, provider);
        if (!session) {
          const sessions = await provider.getSessions();
          session = await pickSession(provider, sessions);
        }
        if (!session) {
          return;
        }
        await vscode.commands.executeCommand("sharecore.openSessionTerminal", session);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        output.appendLine(`Attach 会话失败：${message}`);
        await vscode.window.showErrorMessage(`无法 Attach 会话：${message}`);
      }
    },
  );

  const openTerminalCommand = vscode.commands.registerCommand(
    "sharecore.openSessionTerminal",
    async (argument?: unknown, readonly = false) => {
      const session = sessionFromArgument(argument, provider);
      if (!session) {
        await vscode.window.showErrorMessage("无法打开会话终端：会话信息无效或已过期。");
        return;
      }

      let pty: SharedSessionTerminal;
      const terminalClient = new CoreClient(context, output);
      pty = new SharedSessionTerminal(terminalClient, session, readonly, () => terminalPtys.delete(pty));
      terminalPtys.add(pty);
      const terminal = vscode.window.createTerminal({
        name: `ShareCore: ${session.name}`,
        pty,
      });
      terminal.show(true);
    },
  );

  const createTerminalCommand = vscode.commands.registerCommand("sharecore.createTerminal", async () => {
    try {
      const session = await createTerminalSession(client);
      if (!session) {
        return;
      }
      await provider.refresh();
      const action = await vscode.window.showInformationMessage(
        `终端会话“${session.name}”已创建。`,
        "立即 Attach",
        "稍后",
      );
      if (action === "立即 Attach") {
        await vscode.commands.executeCommand("sharecore.openSessionTerminal", session);
      }
    } catch (error) {
      const message = sessionCreationError(error);
      output.appendLine(message);
      await vscode.window.showErrorMessage(message);
    }
  });

  const createSerialCommand = vscode.commands.registerCommand("sharecore.createSerial", async () => {
    try {
      const session = await createSerialSession(client);
      if (!session) {
        return;
      }
      await provider.refresh();
      const action = await vscode.window.showInformationMessage(
        `串口会话“${session.name}”已就绪。`,
        "立即 Attach",
        "稍后",
      );
      if (action === "立即 Attach") {
        await vscode.commands.executeCommand("sharecore.openSessionTerminal", session);
      }
    } catch (error) {
      const message = sessionCreationError(error);
      output.appendLine(message);
      await vscode.window.showErrorMessage(message);
    }
  });

  const configureSerialDefaultsCommand = vscode.commands.registerCommand(
    "sharecore.configureSerialDefaults",
    async () => {
      await vscode.commands.executeCommand("workbench.action.openSettings", "sharecore.serialDefaults");
    },
  );

  const connectClaudeCommand = vscode.commands.registerCommand("sharecore.connectClaude", async () => {
    const folder = await pickWorkspaceFolder();
    if (!folder) {
      return;
    }
    try {
      await connectClaudeMcp(context, folder);
    } catch (error) {
      const message = errorText(error);
      output.appendLine(`连接 Claude Code MCP 失败：${message}`);
      await vscode.window.showErrorMessage(`连接 Claude Code MCP 失败：${message}`);
    }
  });

  const disconnectClaudeCommand = vscode.commands.registerCommand("sharecore.disconnectClaude", async () => {
    const folder = await pickWorkspaceFolder();
    if (!folder) {
      return;
    }
    try {
      await disconnectClaudeMcp(folder);
    } catch (error) {
      const message = errorText(error);
      output.appendLine(`断开 Claude Code MCP 失败：${message}`);
      await vscode.window.showErrorMessage(`断开 Claude Code MCP 失败：${message}`);
    }
  });

  const closeCommand = vscode.commands.registerCommand(
    "sharecore.closeSession",
    async (argument?: unknown) => {
      try {
        let session = sessionFromArgument(argument, provider);
        if (!session) {
          const sessions = await provider.getSessions();
          session = await pickSession(provider, sessions);
        }
        if (!session) {
          return;
        }

        const choice = await vscode.window.showWarningMessage(
          `关闭“${session.name}”会结束关联的终端进程或释放串口，是否继续？`,
          { modal: true },
          "关闭会话",
        );
        if (choice !== "关闭会话") {
          return;
        }

        await client.closeSession(String(session.id));
        await provider.refresh();
        await vscode.window.showInformationMessage(`已关闭共享会话“${session.name}”。`);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        output.appendLine(`关闭会话失败：${message}`);
        await vscode.window.showErrorMessage(`无法关闭会话：${message}`);
      }
    },
  );

  context.subscriptions.push(
    output,
    client,
    provider,
    treeView,
    refreshCommand,
    attachCommand,
    openTerminalCommand,
    createTerminalCommand,
    createSerialCommand,
    configureSerialDefaultsCommand,
    connectClaudeCommand,
    disconnectClaudeCommand,
    closeCommand,
  );
}

export async function deactivate(): Promise<void> {
  const terminals = Array.from(terminalPtys);
  terminalPtys.clear();
  await Promise.all(terminals.map((terminal) => terminal.dispose()));
  const client = sharedClient;
  sharedClient = undefined;
  await client?.dispose();
}
