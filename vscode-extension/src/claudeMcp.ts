/* 通过 Claude Code CLI 管理当前用户 User 作用域的 ShareCore MCP。 */

import { spawn } from "node:child_process";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
import { isDeepStrictEqual } from "node:util";
import * as vscode from "vscode";

import { ensureBundledCore, getRuntimeTarget } from "./runtime";

const SERVER_NAME = "sharecore";
const SERVER_ARGS = ["mcp", "--name", "claude"];
const COMMAND_TIMEOUT_MS = 30_000;
const MAX_CAPTURE_BYTES = 128 * 1024;

interface CommandResult {
  code: number | null;
  stdout: string;
  stderr: string;
}

interface UserMcpEntry {
  value: Record<string, unknown>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function getClaudeConfigPath(env: NodeJS.ProcessEnv): string {
  const configDirectory = env.CLAUDE_CONFIG_DIR?.trim();
  return path.join(configDirectory ? path.resolve(configDirectory) : os.homedir(), ".claude.json");
}

function getClaudeEnvironment(): NodeJS.ProcessEnv {
  const env = { ...process.env };
  const configDirectory = env.CLAUDE_CONFIG_DIR?.trim();
  if (configDirectory && !path.isAbsolute(configDirectory)) {
    env.CLAUDE_CONFIG_DIR = path.resolve(os.homedir(), configDirectory);
  }
  return env;
}

async function readUserEntry(env: NodeJS.ProcessEnv): Promise<UserMcpEntry | undefined> {
  const configPath = getClaudeConfigPath(env);
  let contents: string;
  try {
    contents = await fs.readFile(configPath, "utf8");
  } catch (error) {
    if (isNodeError(error) && error.code === "ENOENT") {
      return undefined;
    }
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(`无法读取 Claude Code 配置 ${configPath}：${detail}`);
  }

  let config: unknown;
  try {
    config = JSON.parse(contents) as unknown;
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(`Claude Code 配置 ${configPath} 不是有效 JSON：${detail}`);
  }
  if (!isRecord(config) || !isRecord(config.mcpServers)) {
    return undefined;
  }
  const entry = config.mcpServers[SERVER_NAME];
  return isRecord(entry) ? { value: entry } : undefined;
}

function samePath(left: string, right: string): boolean {
  const a = path.resolve(left);
  const b = path.resolve(right);
  return process.platform === "win32" ? a.toLowerCase() === b.toLowerCase() : a === b;
}

function isSameConfiguration(
  entry: Record<string, unknown>,
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
): boolean {
  const args = entry.args;
  const env = isRecord(entry.env) ? entry.env : {};
  const expectedEnvKeys = ["SHARECORE_SERIAL_APPEND_ENTER", ...(sharecoreHome ? ["SHARECORE_HOME"] : [])];
  const actualEnvKeys = Object.keys(env).sort();
  const expectedSortedKeys = expectedEnvKeys.sort();
  return (
    (entry.type === undefined || entry.type === "stdio") &&
    typeof entry.command === "string" &&
    samePath(entry.command, executablePath) &&
    Array.isArray(args) &&
    args.length === SERVER_ARGS.length &&
    args.every((arg, index) => arg === SERVER_ARGS[index]) &&
    JSON.stringify(actualEnvKeys) === JSON.stringify(expectedSortedKeys) &&
    (!sharecoreHome || env.SHARECORE_HOME === sharecoreHome) &&
    env.SHARECORE_SERIAL_APPEND_ENTER === String(serialAppendEnter)
  );
}

function isNodeError(error: unknown): error is NodeJS.ErrnoException {
  return error !== null && typeof error === "object" && "code" in error;
}

async function spawnCaptured(
  executable: string,
  args: string[],
  cwd: string,
  env: NodeJS.ProcessEnv,
  timeoutMs = COMMAND_TIMEOUT_MS,
): Promise<CommandResult> {
  return new Promise<CommandResult>((resolve, reject) => {
    let child;
    try {
      child = spawn(executable, args, {
        cwd,
        env,
        windowsHide: true,
        shell: false,
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (error) {
      reject(error);
      return;
    }

    let stdout = "";
    let stderr = "";
    let capturedBytes = 0;
    const capture = (target: "stdout" | "stderr", chunk: Buffer): void => {
      if (capturedBytes >= MAX_CAPTURE_BYTES) {
        return;
      }
      const remaining = MAX_CAPTURE_BYTES - capturedBytes;
      const value = chunk.subarray(0, remaining).toString("utf8");
      capturedBytes += chunk.byteLength;
      if (target === "stdout") {
        stdout += value;
      } else {
        stderr += value;
      }
    };
    child.stdout?.on("data", (chunk: Buffer) => capture("stdout", chunk));
    child.stderr?.on("data", (chunk: Buffer) => capture("stderr", chunk));

    let settled = false;
    const timer = setTimeout(() => {
      child.kill();
      if (!settled) {
        settled = true;
        reject(new Error(`Claude Code CLI 执行超时（${timeoutMs} 毫秒）：${executable} ${args.join(" ")}`));
      }
    }, timeoutMs);

    child.once("error", (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(error);
      }
    });
    child.once("close", (code) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({ code, stdout, stderr });
      }
    });
  });
}

function commandFailure(action: string, result: CommandResult): Error {
  const detail = [result.stderr.trim(), result.stdout.trim()].filter(Boolean).join("\n");
  return new Error(
    `${action}失败（退出码 ${result.code ?? "未知"}）${detail ? `：\n${detail}` : "，Claude Code CLI 未提供错误详情。"}`,
  );
}

async function resolveClaudeExecutable(cliPath: string, cwd: string, env: NodeJS.ProcessEnv): Promise<string> {
  const configuredPath = cliPath.trim().replace(/^(["'])(.*)\1$/, "$2");
  if (!configuredPath) {
    throw new Error("sharecore.claudePath 不能为空。请将其设置为 claude 或 Claude Code CLI 可执行文件路径。");
  }

  if (process.platform !== "win32") {
    return configuredPath;
  }

  const hasPathSeparator = configuredPath.includes("\\") || configuredPath.includes("/");
  let resolvedPath: string | undefined;
  if (hasPathSeparator || path.isAbsolute(configuredPath)) {
    const candidate = path.isAbsolute(configuredPath) ? configuredPath : path.resolve(cwd, configuredPath);
    try {
      await fs.access(candidate);
      resolvedPath = candidate;
    } catch {
      throw new Error(`找不到 Claude Code CLI：${candidate}`);
    }
  } else {
    const lookup = await spawnCaptured("where.exe", [configuredPath], cwd, env, 5_000).catch((error: unknown) => {
      throw new Error(`无法在 PATH 中查找 Claude Code CLI“${configuredPath}”：${errorMessage(error)}`);
    });
    if (lookup.code !== 0) {
      throw new Error(`PATH 中找不到 Claude Code CLI“${configuredPath}”。请安装 Claude Code 或调整 sharecore.claudePath。`);
    }
    const candidates = lookup.stdout.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
    resolvedPath = candidates.find((candidate) => path.extname(candidate).toLowerCase() === ".exe") ?? candidates[0];
  }

  if (path.extname(resolvedPath).toLowerCase() === ".exe") {
    return resolvedPath;
  }
  const shimDirectory = path.dirname(resolvedPath);
  const nativeCandidates = [
    path.join(shimDirectory, "node_modules", "@anthropic-ai", "claude-code", "bin", "claude.exe"),
    path.resolve(shimDirectory, "..", "@anthropic-ai", "claude-code", "bin", "claude.exe"),
  ];
  for (const candidate of nativeCandidates) {
    try {
      await fs.access(candidate);
      return candidate;
    } catch {
      /* 继续检查 npm 全局和本地安装的另一种目录布局。 */
    }
  }
  throw new Error(
    `Windows 上无法从命令包装器解析 Claude Code 可执行文件：${resolvedPath}。` +
      "请将 sharecore.claudePath 设置为 claude.exe 的完整路径。",
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function runClaude(
  cliPath: string,
  args: string[],
  cwd: string,
  env: NodeJS.ProcessEnv,
): Promise<CommandResult> {
  const executable = await resolveClaudeExecutable(cliPath, cwd, env);
  try {
    return await spawnCaptured(executable, args, cwd, env);
  } catch (error) {
    throw new Error(
      `无法启动 Claude Code CLI“${cliPath}”：${errorMessage(error)}。请检查 CLI 安装和 sharecore.claudePath。`,
    );
  }
}

function addArguments(
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
): string[] {
  const args = ["mcp", "add", "--scope", "user", SERVER_NAME];
  if (sharecoreHome) {
    args.push("--env", `SHARECORE_HOME=${sharecoreHome}`);
  }
  args.push("--env", `SHARECORE_SERIAL_APPEND_ENTER=${serialAppendEnter}`);
  args.push("--", executablePath, ...SERVER_ARGS);
  return args;
}

async function createRollbackFile(context: vscode.ExtensionContext, entry: Record<string, unknown>): Promise<string> {
  const directory = path.join(context.globalStorageUri.fsPath, "mcp-rollback");
  await fs.mkdir(directory, { recursive: true });
  const filePath = path.join(directory, `sharecore-user-${Date.now()}-${randomUUID()}.json`);
  await fs.writeFile(filePath, JSON.stringify(entry, null, 2), { encoding: "utf8", mode: 0o600 });
  return filePath;
}

async function addServer(
  cliPath: string,
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
  cwd: string,
  env: NodeJS.ProcessEnv,
): Promise<CommandResult> {
  return runClaude(cliPath, addArguments(executablePath, sharecoreHome, serialAppendEnter), cwd, env);
}

async function restoreUserEntry(
  cliPath: string,
  oldEntry: Record<string, unknown>,
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
  cwd: string,
  env: NodeJS.ProcessEnv,
): Promise<string | undefined> {
  try {
    const current = await readUserEntry(env);
    if (current && isDeepStrictEqual(current.value, oldEntry)) {
      return undefined;
    }

    if (current) {
      if (!isSameConfiguration(current.value, executablePath, sharecoreHome, serialAppendEnter)) {
        return "用户级 sharecore 配置已被其他操作修改，为避免覆盖新配置，自动恢复已停止。";
      }
      const removed = await runClaude(
        cliPath,
        ["mcp", "remove", SERVER_NAME, "--scope", "user"],
        cwd,
        env,
      );
      if (removed.code !== 0) {
        return commandFailure("清理未完成的新配置", removed).message;
      }
    }

    const restored = await runClaude(
      cliPath,
      ["mcp", "add-json", "--scope", "user", SERVER_NAME, JSON.stringify(oldEntry)],
      cwd,
      env,
    );
    if (restored.code !== 0) {
      return commandFailure("恢复旧配置", restored).message;
    }

    const afterRestore = await readUserEntry(env);
    return afterRestore && isDeepStrictEqual(afterRestore.value, oldEntry)
      ? undefined
      : "Claude Code CLI 写入后旧配置未能完整恢复。";
  } catch (error) {
    return errorMessage(error);
  }
}

export async function connectClaudeMcp(
  context: vscode.ExtensionContext,
): Promise<void> {
  const settings = vscode.workspace.getConfiguration("sharecore");
  const cliPath = settings.get<string>("claudePath", "claude").trim() || "claude";
  const serialAppendEnter = settings.get<boolean>("serialDefaults.appendEnter", true);
  const configuredHome = settings.get<string>("home")?.trim();
  const inheritedHome = process.env.SHARECORE_HOME?.trim();
  const sharecoreHome = configuredHome
    ? path.resolve(configuredHome)
    : inheritedHome
      ? path.resolve(inheritedHome)
      : undefined;
  const env = getClaudeEnvironment();
  const cwd = os.homedir();
  const executablePath = await ensureBundledCore(context, getRuntimeTarget());
  const existing = await readUserEntry(env);

  if (existing && isSameConfiguration(existing.value, executablePath, sharecoreHome, serialAppendEnter)) {
    await vscode.window.showInformationMessage(
      "当前用户已配置正确的 ShareCore MCP。其他项目可直接使用；若 Claude 当前会话还未显示工具，请重新连接或重启会话。",
    );
    return;
  }

  if (existing) {
    const detail = [
      `原命令：${typeof existing.value.command === "string" ? existing.value.command : "未知"}`,
      "替换仅影响当前用户 User 作用域中的 sharecore 条目。项目 Local 或 Project 作用域的同名配置仍可能优先。",
    ].join("\n");
    const choice = await vscode.window.showWarningMessage(
      "当前用户已存在不同配置的 sharecore MCP。是否替换为 VSIX 内置版本？",
      { modal: true, detail },
      "替换用户级配置",
    );
    if (choice !== "替换用户级配置") {
      return;
    }
  }

  if (!existing) {
    const result = await addServer(cliPath, executablePath, sharecoreHome, serialAppendEnter, cwd, env);
    if (result.code !== 0) {
      throw commandFailure("注册 Claude Code MCP", result);
    }
    const added = await readUserEntry(env);
    if (!added || !isSameConfiguration(added.value, executablePath, sharecoreHome, serialAppendEnter)) {
      throw new Error("Claude Code CLI 返回成功，但用户级配置中没有找到匹配的 ShareCore MCP。请检查 Claude Code 用户配置。");
    }
    await vscode.window.showInformationMessage(
      "已将 ShareCore MCP 注册到当前用户 User 作用域，可在其他项目中使用。首次使用仍需 Claude Code 按其流程审查/批准；同名项目 Local 或 Project 配置可能优先，可能需要重新连接或重启会话。",
    );
    return;
  }

  const rollbackPath = await createRollbackFile(context, existing.value);
  let removed: CommandResult | undefined;
  let removeError: string | undefined;
  try {
    removed = await runClaude(
      cliPath,
      ["mcp", "remove", SERVER_NAME, "--scope", "user"],
      cwd,
      env,
    );
    if (removed.code !== 0) {
      removeError = commandFailure("移除旧的用户级 MCP 配置", removed).message;
    }
  } catch (error) {
    removeError = errorMessage(error);
  }
  if (removeError) {
    const restoreError = await restoreUserEntry(
      cliPath,
      existing.value,
      executablePath,
      sharecoreHome,
      serialAppendEnter,
      cwd,
      env,
    );
    if (restoreError) {
      throw new Error(
        `移除旧配置失败：${removeError}\n自动确认/恢复旧配置失败：${restoreError}\n旧配置备份保存在：${rollbackPath}`,
      );
    }
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    throw new Error(`移除旧配置失败：${removeError}\n原有配置仍然保留。`);
  }

  let added: CommandResult | undefined;
  let addError: string | undefined;
  try {
    added = await addServer(cliPath, executablePath, sharecoreHome, serialAppendEnter, cwd, env);
    if (added.code !== 0) {
      addError = commandFailure("替换 ShareCore MCP", added).message;
    }
  } catch (error) {
    addError = errorMessage(error);
  }
  if (!addError) {
    try {
      const addedEntry = await readUserEntry(env);
      if (!addedEntry || !isSameConfiguration(addedEntry.value, executablePath, sharecoreHome, serialAppendEnter)) {
        addError = "Claude Code CLI 返回成功，但用户级配置中没有找到匹配的 ShareCore MCP。";
      }
    } catch (error) {
      addError = errorMessage(error);
    }
  }
  if (!addError) {
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    await vscode.window.showInformationMessage(
      "已替换为 VSIX 内置 ShareCore MCP，并写入当前用户 User 配置。Claude 可能需要重新连接或重启会话。",
    );
    return;
  }

  const restoreError = await restoreUserEntry(
    cliPath,
    existing.value,
    executablePath,
    sharecoreHome,
    serialAppendEnter,
    cwd,
    env,
  );
  if (!restoreError) {
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    throw new Error(`${addError}\n旧配置已通过 Claude Code CLI 恢复。`);
  }

  throw new Error(
    `${addError}\n` +
      `自动恢复旧配置也失败：${restoreError}\n` +
      `旧配置备份保存在：${rollbackPath}。可在修复 Claude Code CLI 后运行 ` +
      `claude mcp add-json --scope user sharecore "<备份文件内容>" 恢复。`,
  );
}

export async function disconnectClaudeMcp(): Promise<void> {
  const cliPath = vscode.workspace.getConfiguration("sharecore").get<string>("claudePath", "claude").trim() || "claude";
  const env = getClaudeEnvironment();
  const cwd = os.homedir();
  const existing = await readUserEntry(env);
  if (!existing) {
    await vscode.window.showInformationMessage("当前用户 User 作用域没有 sharecore MCP 配置。");
    return;
  }

  const result = await runClaude(
    cliPath,
    ["mcp", "remove", SERVER_NAME, "--scope", "user"],
    cwd,
    env,
  );
  if (result.code !== 0) {
    throw commandFailure("断开用户级 ShareCore MCP", result);
  }
  await vscode.window.showInformationMessage(
    "已移除当前用户 User 作用域中的 ShareCore MCP。项目 Local 或 Project 作用域配置未修改；Claude 当前会话可能需要重连。",
  );
}
