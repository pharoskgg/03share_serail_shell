import * as vscode from "vscode";
import { createHash, randomBytes } from "node:crypto";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { CoreClient, resolveShareCoreHome } from "./coreClient";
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
const WEB_ENABLED_KEY = "sharecore.webClientEnabled";
const WEB_AUTH_KEY = "sharecore.webClientAuthRequired";
const WEB_TOKEN_KEY = "sharecore.webClientToken";
const WEB_HOME_KEY = "sharecore.webClientHome";
const WEB_PENDING_ENABLED_KEY = "sharecore.webClientPendingEnabled";
let webSyncQueue: Promise<void> = Promise.resolve();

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

async function configureAuthenticatedWebClient(context: vscode.ExtensionContext, client: CoreClient): Promise<void> {
  for (let attempt = 0; attempt < 5; attempt += 1) {
    let token = await context.secrets.get(WEB_TOKEN_KEY);
    if (!token) {
      token = randomBytes(32).toString("base64url");
      await context.secrets.store(WEB_TOKEN_KEY, token);
    }
    const tokenSha256 = createHash("sha256").update(token, "utf8").digest("hex");
    await client.configureWebClient({ enabled: true, requireAuthentication: true, tokenSha256 });
    if ((await context.secrets.get(WEB_TOKEN_KEY)) === token) return;
  }

  await client.configureWebClient({ enabled: false, requireAuthentication: false });
  throw new Error("多个 VS Code 窗口正在更新 Web 访问令牌，请稍后重试。为避免令牌与 core 配置不一致，网页服务已关闭。");
}

function queueWebClientSync(
  context: vscode.ExtensionContext,
  client: CoreClient,
  output: vscode.OutputChannel,
): Promise<void> {
  const operation = webSyncQueue.catch(() => undefined).then(() => synchronizeWebClientSettings(context, client, output));
  webSyncQueue = operation;
  return operation;
}

function sameHome(left: string, right: string): boolean {
  return process.platform === "win32" ? left.toLowerCase() === right.toLowerCase() : left === right;
}

function isUnregisteredWebSetting(error: unknown): boolean {
  const message = errorText(error);
  return message.includes("sharecore.webClient.enabled") &&
    (message.includes("没有注册配置") || /not a registered configuration/i.test(message));
}

async function setWebEnabledPreference(
  context: vscode.ExtensionContext,
  configuration: vscode.WorkspaceConfiguration,
  enabled: boolean,
): Promise<void> {
  if (!configuration.inspect<boolean>("enabled")) {
    await context.globalState.update(WEB_PENDING_ENABLED_KEY, enabled);
    return;
  }

  try {
    await configuration.update("enabled", enabled, vscode.ConfigurationTarget.Global);
    await context.globalState.update(WEB_PENDING_ENABLED_KEY, false);
  } catch (error) {
    if (!isUnregisteredWebSetting(error)) throw error;
    await context.globalState.update(WEB_PENDING_ENABLED_KEY, enabled);
  }
}

async function resolveWebEnabledPreference(
  context: vscode.ExtensionContext,
  configuration: vscode.WorkspaceConfiguration,
): Promise<boolean> {
  const setting = configuration.inspect<boolean>("enabled");
  const pending = context.globalState.get<boolean>(WEB_PENDING_ENABLED_KEY, false);
  if (!setting) {
    return pending || context.globalState.get<boolean>(WEB_ENABLED_KEY, false);
  }
  if (!pending) return configuration.get<boolean>("enabled", false);

  if (setting.globalValue !== undefined) {
    await context.globalState.update(WEB_PENDING_ENABLED_KEY, false);
    return configuration.get<boolean>("enabled", false);
  }

  try {
    await configuration.update("enabled", true, vscode.ConfigurationTarget.Global);
    if (configuration.get<boolean>("enabled", false)) {
      await context.globalState.update(WEB_PENDING_ENABLED_KEY, false);
    }
  } catch (error) {
    if (!isUnregisteredWebSetting(error)) throw error;
  }
  return true;
}

async function writeDisabledWebConfig(home: string): Promise<void> {
  const directory = path.join(home, "config");
  const destination = path.join(directory, "web-client.json");
  const temporary = path.join(directory, `web-client-${process.pid}-${randomBytes(5).toString("hex")}.tmp`);
  await fs.mkdir(directory, { recursive: true });
  try {
    await fs.writeFile(
      temporary,
      `${JSON.stringify({ enabled: false, require_authentication: false, token_sha256: null }, null, 2)}\n`,
      { encoding: "utf8", flag: "wx" },
    );
    await fs.rename(temporary, destination);
  } catch (error) {
    await fs.rm(temporary, { force: true }).catch(() => undefined);
    throw error;
  }
}

function isProcessRunning(pid: number | undefined): boolean {
  if (!pid || !Number.isInteger(pid) || pid < 2) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    const code = error !== null && typeof error === "object" && "code" in error ? error.code : undefined;
    return code !== "ESRCH";
  }
}

async function disableWebClientAtHome(context: vscode.ExtensionContext, output: vscode.OutputChannel, home: string): Promise<void> {
  const client = new CoreClient(context, output, {
    homeOverride: home,
    startCoreIfMissing: false,
    upgradeCore: false,
  });
  try {
    await client.connect();
    await client.configureWebClient({ enabled: false, requireAuthentication: false });
    return;
  } catch (error) {
    const discoveryPath = path.join(home, "run", "core.json");
    let discoveryMayExist = true;
    try {
      await fs.access(discoveryPath);
    } catch (accessError) {
      const code = accessError && typeof accessError === "object" && "code" in accessError ? accessError.code : undefined;
      discoveryMayExist = code !== "ENOENT";
    }
    if (discoveryMayExist) {
      let discovery: { pid?: number } | undefined;
      try {
        discovery = JSON.parse(await fs.readFile(discoveryPath, "utf8")) as { pid?: number };
      } catch {
        discovery = undefined;
      }
      if (!discovery?.pid || isProcessRunning(discovery.pid)) {
        throw new Error(`无法关闭旧数据目录“${home}”中的 Web 服务：${errorText(error)}`);
      }
    }
    await writeDisabledWebConfig(home);
    output.appendLine(`旧数据目录“${home}”没有运行中的 core，已清除其持久化 Web 启用状态。`);
  } finally {
    await client.dispose();
  }
}

async function synchronizeWebClientSettings(
  context: vscode.ExtensionContext,
  client: CoreClient,
  output: vscode.OutputChannel,
): Promise<void> {
  const currentHome = resolveShareCoreHome();
  const previousHome = context.globalState.get<string>(WEB_HOME_KEY);
  if (previousHome && !sameHome(previousHome, currentHome)) {
    await disableWebClientAtHome(context, output, previousHome);
    await context.globalState.update(WEB_HOME_KEY, currentHome);
    await client.reconnectToConfiguredHome();
  }

  const configuration = vscode.workspace.getConfiguration("sharecore.webClient");
  const enabled = await resolveWebEnabledPreference(context, configuration);
  const authenticationSetting = configuration.inspect<boolean>("requireAuthentication");
  const requireAuthentication = authenticationSetting
    ? configuration.get<boolean>("requireAuthentication", false)
    : context.globalState.get<boolean>(WEB_AUTH_KEY, false);
  const wasEnabled = context.globalState.get<boolean>(WEB_ENABLED_KEY, false);
  const previouslyAuthenticated = context.globalState.get<boolean>(WEB_AUTH_KEY, false);
  const authenticationChanged = wasEnabled && previouslyAuthenticated !== requireAuthentication;
  const requiresWarning = enabled && (!wasEnabled || authenticationChanged);

  if (requiresWarning) {
    const detail = requireAuthentication
      ? "已启用令牌认证，但令牌和会话数据仍通过未加密网络传输。"
      : "当前未启用访问令牌，同一局域网内的设备可以完整控制共享终端和串口。";
    const choice = await vscode.window.showWarningMessage(
      `ShareCore 网页端使用未加密的 HTTP/WebSocket，仅应在可信局域网使用。${detail}`,
      { modal: true },
      "继续启用",
    );
    if (choice !== "继续启用") {
      if (wasEnabled) {
        await configuration.update("requireAuthentication", previouslyAuthenticated, vscode.ConfigurationTarget.Global);
      } else {
        await setWebEnabledPreference(context, configuration, false);
        await client.configureWebClient({ enabled: false, requireAuthentication: false });
        await context.secrets.delete(WEB_TOKEN_KEY);
        await context.globalState.update(WEB_ENABLED_KEY, false);
        await context.globalState.update(WEB_AUTH_KEY, false);
        await context.globalState.update(WEB_HOME_KEY, currentHome);
      }
      return;
    }
  }

  if (!enabled) {
    await client.configureWebClient({ enabled: false, requireAuthentication: false });
    await context.secrets.delete(WEB_TOKEN_KEY);
    await context.globalState.update(WEB_ENABLED_KEY, false);
    await context.globalState.update(WEB_AUTH_KEY, false);
    await context.globalState.update(WEB_HOME_KEY, currentHome);
    return;
  }

  try {
    if (requireAuthentication) {
      await configureAuthenticatedWebClient(context, client);
    } else {
      await context.secrets.delete(WEB_TOKEN_KEY);
      await client.configureWebClient({ enabled: true, requireAuthentication: false });
    }
  } catch (error) {
    if (requireAuthentication) {
      try {
        await client.configureWebClient({ enabled: false, requireAuthentication: false });
      } catch (disableError) {
        throw new Error(`${errorText(error)}；无法确认 Web 服务已关闭：${errorText(disableError)}`);
      }
    }
    throw error;
  }
  await context.globalState.update(WEB_ENABLED_KEY, true);
  await context.globalState.update(WEB_AUTH_KEY, requireAuthentication);
  await context.globalState.update(WEB_HOME_KEY, currentHome);
}

async function waitForWebClientStatus(client: CoreClient): Promise<Awaited<ReturnType<CoreClient["getWebClientStatus"]>>> {
  let status = await client.getWebClientStatus();
  for (let attempt = 0; attempt < 15 && !status.enabled && !status.error; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 200));
    status = await client.getWebClientStatus();
  }
  return status;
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
        const defaultFolder = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath ?? os.homedir();
        const destination = await vscode.window.showSaveDialog({
          defaultUri: vscode.Uri.file(path.join(defaultFolder, defaultName)),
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

  const openWebClientCommand = vscode.commands.registerCommand("sharecore.openWebClient", async () => {
    try {
      const configuration = vscode.workspace.getConfiguration("sharecore.webClient");
      if (!(await resolveWebEnabledPreference(context, configuration))) {
        const choice = await vscode.window.showInformationMessage(
          "局域网网页端当前已关闭。启用后，局域网设备可控制共享会话。",
          "启用并打开",
        );
        if (choice !== "启用并打开") {
          return;
        }
        await setWebEnabledPreference(context, configuration, true);
      }
      await queueWebClientSync(context, client, output);
      const status = await waitForWebClientStatus(client);
      if (status.error) {
        await vscode.window.showErrorMessage(status.error);
        return;
      }
      if (!status.enabled || status.urls.length === 0) {
        await vscode.window.showWarningMessage("ShareCore 网页端没有可用的局域网地址。请检查网卡和网络权限。");
        return;
      }
      let url = status.urls[0];
      if (status.urls.length > 1) {
        const selected = await vscode.window.showQuickPick(
          status.urls.map((value) => ({ label: value, value })),
          { placeHolder: "选择要打开的局域网地址" },
        );
        if (!selected) {
          return;
        }
        url = selected.value;
      }
      await vscode.env.openExternal(vscode.Uri.parse(url));
    } catch (error) {
      const message = errorText(error);
      output.appendLine(`打开 Web 客户端失败：${message}`);
      await vscode.window.showErrorMessage(`打开 Web 客户端失败：${message}`);
    }
  });

  const copyWebTokenCommand = vscode.commands.registerCommand("sharecore.copyWebToken", async () => {
    if (!vscode.workspace.getConfiguration("sharecore.webClient").get<boolean>("requireAuthentication", false)) {
      await vscode.window.showInformationMessage("当前未启用 Web 访问令牌认证。");
      return;
    }
    const token = await context.secrets.get(WEB_TOKEN_KEY);
    if (!token) {
      await vscode.window.showWarningMessage("尚未生成 Web 访问令牌。请先启用并配置访问令牌认证。");
      return;
    }
    await vscode.env.clipboard.writeText(token);
    await vscode.window.showInformationMessage("Web 访问令牌已复制到剪贴板。");
  });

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

  const webSettingsListener = vscode.workspace.onDidChangeConfiguration((event) => {
    if (event.affectsConfiguration("sharecore.webClient") || event.affectsConfiguration("sharecore.home")) {
      void queueWebClientSync(context, client, output).catch(async (error: unknown) => {
        const message = errorText(error);
        output.appendLine(`同步 Web 客户端设置失败：${message}`);
        await vscode.window.showErrorMessage(`同步 Web 客户端设置失败：${message}`);
      });
    }
  });

  context.subscriptions.push(
    output,
    client,
    provider,
    treeView,
    refreshCommand,
    attachCommand,
    exportLogCommand,
    openWebClientCommand,
    copyWebTokenCommand,
    openTerminalCommand,
    createTerminalCommand,
    createSerialCommand,
    configureSerialDefaultsCommand,
    connectMcpCommand,
    disconnectMcpCommand,
    connectAiClientCommand,
    closeCommand,
    webSettingsListener,
  );

  if (context.globalState.get<string>(DSH_PROFILE_KEY)) {
    void ensureDeepSeekHarnessMcpLauncher(context).catch((error: unknown) => {
      output.appendLine(`更新 DeepSeek Harness MCP 启动器失败：${errorText(error)}`);
    });
  }
  void queueWebClientSync(context, client, output).catch(async (error: unknown) => {
    const message = errorText(error);
    output.appendLine(`同步 Web 客户端设置失败：${message}`);
    await vscode.window.showErrorMessage(`同步 Web 客户端设置失败：${message}`);
  });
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
