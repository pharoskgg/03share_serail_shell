import * as vscode from "vscode";
import * as fs from "node:fs/promises";
import * as path from "node:path";
import { CoreClient } from "./coreClient";
import { connectClaudeMcp, disconnectClaudeMcp } from "./claudeMcp";
import { connectCodexMcp, disconnectCodexMcp } from "./codexMcp";
import { connectDeepSeekHarnessMcp } from "./deepSeekHarnessMcp";
import { pickSession, sessionFromArgument, SessionTreeProvider } from "./sessionProvider";
import { createSerialSession, createTerminalSession, sessionCreationError } from "./sessionCreation";
import { SharedSessionTerminal } from "./sessionTerminal";
import { ensureDeepSeekHarnessMcpLauncher } from "./runtime";

interface ExportOptionItem extends vscode.QuickPickItem {
  includeTimestamp: boolean;
  includeActor: boolean;
}

let sharedClient: CoreClient | undefined;
const terminalPtys = new Set<SharedSessionTerminal>();
const AI_ONBOARDING_PROMPTED_KEY = "sharecore.aiOnboardingPrompted";
const DSH_PROFILE_KEY = "sharecore.deepSeekHarnessProfile";

async function pickMcpClient(placeHolder: string): Promise<"claude" | "codex" | undefined> {
  const selected = await vscode.window.showQuickPick(
    [
      { label: "Claude Code", description: "当前用户级配置，可在各项目中使用", value: "claude" as const },
      { label: "Codex", description: "当前用户级配置，Codex CLI 与 IDE 共用", value: "codex" as const },
    ],
    { placeHolder, ignoreFocusOut: true },
  );
  return selected?.value;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function pickExportOptions(): Promise<{ includeTimestamp: boolean; includeActor: boolean } | undefined> {
  return new Promise((resolve) => {
    const picker = vscode.window.createQuickPick<ExportOptionItem>();
    const options: ExportOptionItem[] = [
      { label: "包含时间戳", description: "在数据和事件行中显示发生时间", includeTimestamp: true, includeActor: false },
      { label: "包含操作来源（Human / AI）", description: "显示数据来源及会话创建者", includeTimestamp: false, includeActor: true },
    ];
    picker.title = "选择日志导出内容";
    picker.placeholder = "可同时选择多个选项；默认包含时间戳和操作来源";
    picker.canSelectMany = true;
    picker.ignoreFocusOut = true;
    picker.items = options;
    picker.selectedItems = options;
    let completed = false;
    const finish = (value: { includeTimestamp: boolean; includeActor: boolean } | undefined) => {
      if (completed) {
        return;
      }
      completed = true;
      resolve(value);
      picker.dispose();
    };
    picker.onDidAccept(() => {
      const selected = new Set(picker.selectedItems.map((item) => item.label));
      finish({
        includeTimestamp: selected.has("包含时间戳"),
        includeActor: selected.has("包含操作来源（Human / AI）"),
      });
    });
    picker.onDidHide(() => finish(undefined));
    picker.show();
  });
}

async function claimAiOnboardingPrompt(context: vscode.ExtensionContext): Promise<boolean> {
  const storagePath = context.globalStorageUri.fsPath;
  const markerPath = path.join(storagePath, "ai-onboarding.prompted");
  await fs.mkdir(storagePath, { recursive: true });

  if (context.globalState.get<boolean>(AI_ONBOARDING_PROMPTED_KEY)) {
    try {
      await fs.writeFile(markerPath, "prompted\n", { encoding: "utf8", flag: "wx" });
    } catch (error) {
      const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
      if (code !== "EEXIST") {
        throw error;
      }
    }
    return false;
  }

  try {
    await fs.writeFile(markerPath, "prompted\n", { encoding: "utf8", flag: "wx" });
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code === "EEXIST") {
      await context.globalState.update(AI_ONBOARDING_PROMPTED_KEY, true);
      return false;
    }
    throw error;
  }

  await context.globalState.update(AI_ONBOARDING_PROMPTED_KEY, true);
  return true;
}

async function connectSelectedAiClient(
  context: vscode.ExtensionContext,
  output: vscode.OutputChannel,
  selected: "claude" | "deepseekharness" | undefined,
): Promise<void> {
  if (!selected) {
    return;
  }
  const label = selected === "claude" ? "Claude Code" : "DeepSeek Harness";
  try {
    if (selected === "claude") {
      await connectClaudeMcp(context);
    } else {
      await connectDeepSeekHarnessMcp(context, output);
    }
  } catch (error) {
    const message = errorText(error);
    output.appendLine(`接入 ${label} MCP 失败：${message}`);
    await vscode.window.showErrorMessage(`接入 ${label} MCP 失败：${message}`);
  }
}

async function showAiConnectionPrompt(context: vscode.ExtensionContext, output: vscode.OutputChannel): Promise<void> {
  const choice = await vscode.window.showInformationMessage(
    "ShareCore 已安装。现在接入一个 AI 客户端，即可在 Claude Code 或 DeepSeek Harness 中使用共享串口和终端。",
    "接入 Claude Code",
    "接入 DeepSeek Harness",
    "稍后",
  );
  if (choice === "接入 Claude Code") {
    await connectSelectedAiClient(context, output, "claude");
  } else if (choice === "接入 DeepSeek Harness") {
    await connectSelectedAiClient(context, output, "deepseekharness");
  }
}

async function showAiOnboardingOnce(context: vscode.ExtensionContext, output: vscode.OutputChannel): Promise<void> {
  try {
    if (await claimAiOnboardingPrompt(context)) {
      await showAiConnectionPrompt(context, output);
    }
  } catch (error) {
    output.appendLine(`显示 AI 客户端接入提示失败：${errorText(error)}`);
  }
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

  const exportLogCommand = vscode.commands.registerCommand(
    "sharecore.exportLog",
    async (argument?: unknown) => {
      try {
        let session = sessionFromArgument(argument, provider);
        if (!session) {
          session = await pickSession(provider);
        }
        if (!session) {
          return;
        }

        const options = await pickExportOptions();
        if (!options) {
          return;
        }
        const defaultName = `sharecore-${session.name.replace(/[\\/:*?"<>|]/g, "_")}.txt`;
        const destination = await vscode.window.showSaveDialog({
          defaultUri: vscode.Uri.file(defaultName),
          saveLabel: "导出日志",
          filters: { "文本日志": ["txt"] },
        });
        if (!destination) {
          return;
        }
        const content = await client.exportLog(String(session.id), options);
        await fs.writeFile(destination.fsPath, content, "utf8");
        await vscode.window.showInformationMessage(`已导出会话“${session.name}”的日志。`);
      } catch (error) {
        const message = errorText(error);
        output.appendLine(`导出会话日志失败：${message}`);
        await vscode.window.showErrorMessage(`导出会话日志失败：${message}`);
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

  const connectAiClientCommand = vscode.commands.registerCommand("sharecore.connectAiClient", async () => {
    await showAiConnectionPrompt(context, output);
  });

  const connectMcpCommand = vscode.commands.registerCommand("sharecore.connectMcp", async () => {
    const selected = await pickMcpClient("选择要接入 ShareCore MCP 的 AI 客户端");
    if (!selected) {
      return;
    }
    try {
      if (selected === "claude") {
        await connectClaudeMcp(context);
      } else {
        await connectCodexMcp(context);
      }
    } catch (error) {
      const message = errorText(error);
      output.appendLine(`连接 ${selected === "claude" ? "Claude Code" : "Codex"} MCP 失败：${message}`);
      await vscode.window.showErrorMessage(`连接 ${selected === "claude" ? "Claude Code" : "Codex"} MCP 失败：${message}`);
    }
  });

  const disconnectMcpCommand = vscode.commands.registerCommand("sharecore.disconnectMcp", async () => {
    const selected = await pickMcpClient("选择要断开的 AI 客户端");
    if (!selected) {
      return;
    }
    try {
      if (selected === "claude") {
        await disconnectClaudeMcp();
      } else {
        await disconnectCodexMcp();
      }
    } catch (error) {
      const message = errorText(error);
      output.appendLine(`断开 ${selected === "claude" ? "Claude Code" : "Codex"} MCP 失败：${message}`);
      await vscode.window.showErrorMessage(`断开 ${selected === "claude" ? "Claude Code" : "Codex"} MCP 失败：${message}`);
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
    exportLogCommand,
    openTerminalCommand,
    createTerminalCommand,
    createSerialCommand,
    configureSerialDefaultsCommand,
    connectMcpCommand,
    disconnectMcpCommand,
    connectAiClientCommand,
    closeCommand,
  );

  if (context.globalState.get<string>(DSH_PROFILE_KEY)) {
    void ensureDeepSeekHarnessMcpLauncher(context).catch((error: unknown) => {
      output.appendLine(`更新 DeepSeek Harness MCP 启动器失败：${errorText(error)}`);
    });
  }
  void showAiOnboardingOnce(context, output);
}

export async function deactivate(): Promise<void> {
  const terminals = Array.from(terminalPtys);
  terminalPtys.clear();
  await Promise.all(terminals.map((terminal) => terminal.dispose()));
  const client = sharedClient;
  sharedClient = undefined;
  await client?.dispose();
}
