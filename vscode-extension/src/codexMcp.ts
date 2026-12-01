/* 通过 Codex CLI 管理用户级 ShareCore MCP 配置。 */

import { spawn } from "node:child_process";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
import { isDeepStrictEqual } from "node:util";
import * as vscode from "vscode";

import { ensureBundledCore, getRuntimeTarget } from "./runtime";

const SERVER_NAME = "sharecore";
const SERVER_ARGS = ["mcp", "--name", "codex"];
const COMMAND_TIMEOUT_MS = 30_000;
const MAX_CAPTURE_BYTES = 128 * 1024;

interface CommandResult {
  code: number | null;
  stdout: string;
  stderr: string;
}

interface ResolvedCommand {
  executable: string;
  prefixArgs: string[];
}

interface CodexTransport {
  type?: unknown;
  command?: unknown;
  args?: unknown;
  env?: unknown;
  env_vars?: unknown;
  cwd?: unknown;
}

interface CodexEntry extends Record<string, unknown> {
  name?: unknown;
  enabled?: unknown;
  disabled_reason?: unknown;
  transport?: unknown;
  enabled_tools?: unknown;
  disabled_tools?: unknown;
  startup_timeout_sec?: unknown;
  tool_timeout_sec?: unknown;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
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
        reject(new Error(`Codex CLI 执行超时（${timeoutMs} 毫秒）：${executable} ${args.join(" ")}`));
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
    `${action}失败（退出码 ${result.code ?? "未知"}）${detail ? `：\n${detail}` : "，Codex CLI 未提供错误详情。"}`,
  );
}

async function whereFirstExecutable(name: string, cwd: string, env: NodeJS.ProcessEnv): Promise<string | undefined> {
  const result = await spawnCaptured("where.exe", [name], cwd, env, 5_000);
  if (result.code !== 0) {
    return undefined;
  }
  return result.stdout.split(/\r?\n/).map((line) => line.trim()).find(Boolean);
}

async function resolveCodexExecutable(cliPath: string, cwd: string, env: NodeJS.ProcessEnv): Promise<ResolvedCommand> {
  const configuredPath = cliPath.trim().replace(/^(["'])(.*)\1$/, "$2");
  if (!configuredPath) {
    throw new Error("sharecore.codexPath 不能为空。请将其设置为 codex 或 Codex CLI 可执行文件路径。");
  }
  if (process.platform !== "win32") {
    return { executable: configuredPath, prefixArgs: [] };
  }

  const hasPathSeparator = configuredPath.includes("\\") || configuredPath.includes("/");
  let resolvedPath: string | undefined;
  if (hasPathSeparator || path.isAbsolute(configuredPath)) {
    const candidate = path.isAbsolute(configuredPath) ? configuredPath : path.resolve(cwd, configuredPath);
    try {
      await fs.access(candidate);
      resolvedPath = candidate;
    } catch {
      throw new Error(`找不到 Codex CLI：${candidate}`);
    }
  } else {
    const lookup = await spawnCaptured("where.exe", [configuredPath], cwd, env, 5_000).catch((error: unknown) => {
      throw new Error(`无法在 PATH 中查找 Codex CLI“${configuredPath}”：${errorMessage(error)}`);
    });
    if (lookup.code !== 0) {
      throw new Error(`PATH 中找不到 Codex CLI“${configuredPath}”。请安装 Codex 或调整 sharecore.codexPath。`);
    }
    const candidates = lookup.stdout.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
    resolvedPath =
      candidates.find((candidate) => path.extname(candidate).toLowerCase() === ".cmd") ??
      candidates.find((candidate) => path.extname(candidate).toLowerCase() === ".exe") ??
      candidates[0];
  }

  if (path.extname(resolvedPath).toLowerCase() === ".exe") {
    return { executable: resolvedPath, prefixArgs: [] };
  }

  const shimDirectory = path.dirname(resolvedPath);
  const scriptCandidates = [
    path.join(shimDirectory, "node_modules", "@openai", "codex", "bin", "codex.js"),
    path.resolve(shimDirectory, "..", "node_modules", "@openai", "codex", "bin", "codex.js"),
  ];
  let scriptPath: string | undefined;
  for (const candidate of scriptCandidates) {
    try {
      await fs.access(candidate);
      scriptPath = candidate;
      break;
    } catch {
      /* 继续检查 npm 全局和本地安装的另一种目录布局。 */
    }
  }
  if (!scriptPath) {
    throw new Error(
      `Windows 上无法从命令包装器解析 Codex CLI：${resolvedPath}。请将 sharecore.codexPath 设置为可直接运行的 codex.exe 路径，或修复 npm 安装。`,
    );
  }

  const adjacentNode = path.join(shimDirectory, "node.exe");
  try {
    await fs.access(adjacentNode);
    return { executable: adjacentNode, prefixArgs: [scriptPath] };
  } catch {
    const nodePath = await whereFirstExecutable("node.exe", cwd, env);
    if (!nodePath) {
      throw new Error("找不到 Node.js 可执行文件，无法启动 Codex CLI 的 npm 包装器。");
    }
    return { executable: nodePath, prefixArgs: [scriptPath] };
  }
}

async function runCodex(cliPath: string, args: string[], env: NodeJS.ProcessEnv): Promise<CommandResult> {
  const cwd = os.homedir();
  const command = await resolveCodexExecutable(cliPath, cwd, env);
  try {
    return await spawnCaptured(command.executable, [...command.prefixArgs, ...args], cwd, env);
  } catch (error) {
    throw new Error(`无法启动 Codex CLI“${cliPath}”：${errorMessage(error)}。请检查 CLI 安装和 sharecore.codexPath。`);
  }
}

function samePath(left: string, right: string): boolean {
  const a = path.resolve(left);
  const b = path.resolve(right);
  return process.platform === "win32" ? a.toLowerCase() === b.toLowerCase() : a === b;
}

function parseCodexEntry(result: CommandResult): CodexEntry | undefined {
  const output = result.stdout.trim();
  try {
    const value: unknown = JSON.parse(output);
    return isRecord(value) ? (value as CodexEntry) : undefined;
  } catch (error) {
    throw new Error(`Codex CLI 返回的 MCP 配置不是有效 JSON：${errorMessage(error)}`);
  }
}

async function readCodexEntry(cliPath: string, env: NodeJS.ProcessEnv): Promise<CodexEntry | undefined> {
  const result = await runCodex(cliPath, ["mcp", "get", "--json", SERVER_NAME], env);
  if (result.code === 0) {
    const entry = parseCodexEntry(result);
    if (!entry || entry.name !== SERVER_NAME) {
      throw new Error("Codex CLI 返回了无法识别的 sharecore MCP 配置。");
    }
    return entry;
  }
  const output = `${result.stderr}\n${result.stdout}`;
  if (/No MCP server named ['"]?sharecore['"]? found/i.test(output)) {
    return undefined;
  }
  throw commandFailure("读取 Codex 用户级 MCP 配置", result);
}

function isSameConfiguration(
  entry: CodexEntry,
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
): boolean {
  const transport = isRecord(entry.transport) ? (entry.transport as CodexTransport) : {};
  const env = isRecord(transport.env) ? transport.env : {};
  const expectedEnvKeys = ["SHARECORE_SERIAL_APPEND_ENTER", ...(sharecoreHome ? ["SHARECORE_HOME"] : [])].sort();
  const actualEnvKeys = Object.keys(env).sort();
  return (
    entry.enabled === true &&
    (entry.disabled_reason === null || entry.disabled_reason === undefined) &&
    transport.type === "stdio" &&
    typeof transport.command === "string" &&
    samePath(transport.command, executablePath) &&
    Array.isArray(transport.args) &&
    transport.args.length === SERVER_ARGS.length &&
    transport.args.every((arg, index) => arg === SERVER_ARGS[index]) &&
    JSON.stringify(actualEnvKeys) === JSON.stringify(expectedEnvKeys) &&
    (!sharecoreHome || env.SHARECORE_HOME === sharecoreHome) &&
    env.SHARECORE_SERIAL_APPEND_ENTER === String(serialAppendEnter) &&
    (transport.env_vars === null || transport.env_vars === undefined || (Array.isArray(transport.env_vars) && transport.env_vars.length === 0)) &&
    (transport.cwd === null || transport.cwd === undefined) &&
    (entry.enabled_tools === null || entry.enabled_tools === undefined) &&
    (entry.disabled_tools === null || entry.disabled_tools === undefined) &&
    (entry.startup_timeout_sec === null || entry.startup_timeout_sec === undefined) &&
    (entry.tool_timeout_sec === null || entry.tool_timeout_sec === undefined)
  );
}

function canRestoreEntry(entry: CodexEntry): boolean {
  const transport = isRecord(entry.transport) ? (entry.transport as CodexTransport) : {};
  const env = transport.env;
  const allowedEntryKeys = [
    "name",
    "enabled",
    "disabled_reason",
    "transport",
    "enabled_tools",
    "disabled_tools",
    "startup_timeout_sec",
    "tool_timeout_sec",
  ];
  const allowedTransportKeys = ["type", "command", "args", "env", "env_vars", "cwd"];
  const envIsValid =
    env === null ||
    env === undefined ||
    (isRecord(env) && Object.values(env).every((value) => typeof value === "string"));
  return (
    Object.keys(entry).every((key) => allowedEntryKeys.includes(key)) &&
    Object.keys(transport).every((key) => allowedTransportKeys.includes(key)) &&
    entry.name === SERVER_NAME &&
    entry.enabled === true &&
    (entry.disabled_reason === null || entry.disabled_reason === undefined) &&
    transport.type === "stdio" &&
    typeof transport.command === "string" &&
    Array.isArray(transport.args) &&
    transport.args.every((arg) => typeof arg === "string") &&
    envIsValid &&
    (transport.env_vars === null || (Array.isArray(transport.env_vars) && transport.env_vars.length === 0)) &&
    (transport.cwd === null || transport.cwd === undefined) &&
    (entry.enabled_tools === null || entry.enabled_tools === undefined) &&
    (entry.disabled_tools === null || entry.disabled_tools === undefined) &&
    (entry.startup_timeout_sec === null || entry.startup_timeout_sec === undefined) &&
    (entry.tool_timeout_sec === null || entry.tool_timeout_sec === undefined)
  );
}

function addArguments(
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
): string[] {
  const args = ["mcp", "add", SERVER_NAME];
  if (sharecoreHome) {
    args.push("--env", `SHARECORE_HOME=${sharecoreHome}`);
  }
  args.push("--env", `SHARECORE_SERIAL_APPEND_ENTER=${serialAppendEnter}`);
  args.push("--", executablePath, ...SERVER_ARGS);
  return args;
}

function restoreArguments(entry: CodexEntry): string[] {
  const transport = entry.transport as CodexTransport;
  const args = ["mcp", "add", SERVER_NAME];
  if (isRecord(transport.env)) {
    for (const [key, value] of Object.entries(transport.env)) {
      args.push("--env", `${key}=${String(value)}`);
    }
  }
  args.push("--", transport.command as string, ...(transport.args as string[]));
  return args;
}

async function createRollbackFile(context: vscode.ExtensionContext, entry: CodexEntry): Promise<string> {
  const directory = path.join(context.globalStorageUri.fsPath, "mcp-rollback");
  await fs.mkdir(directory, { recursive: true });
  const filePath = path.join(directory, `sharecore-codex-${Date.now()}-${randomUUID()}.json`);
  await fs.writeFile(filePath, JSON.stringify(entry, null, 2), { encoding: "utf8", mode: 0o600 });
  return filePath;
}

async function restoreCodexEntry(
  cliPath: string,
  oldEntry: CodexEntry,
  executablePath: string,
  sharecoreHome: string | undefined,
  serialAppendEnter: boolean,
  env: NodeJS.ProcessEnv,
): Promise<string | undefined> {
  try {
    const current = await readCodexEntry(cliPath, env);
    if (current && isDeepStrictEqual(current, oldEntry)) {
      return undefined;
    }
    if (current) {
      if (!isSameConfiguration(current, executablePath, sharecoreHome, serialAppendEnter)) {
        return "当前 sharecore 配置已被其他操作修改，为避免覆盖新配置，自动恢复已停止。";
      }
      const removed = await runCodex(cliPath, ["mcp", "remove", SERVER_NAME], env);
      if (removed.code !== 0) {
        return commandFailure("清理未完成的新配置", removed).message;
      }
    }
    const restored = await runCodex(cliPath, restoreArguments(oldEntry), env);
    if (restored.code !== 0) {
      return commandFailure("恢复旧配置", restored).message;
    }
    const afterRestore = await readCodexEntry(cliPath, env);
    return afterRestore && isDeepStrictEqual(afterRestore, oldEntry) ? undefined : "Codex CLI 写入后旧配置未能完整恢复。";
  } catch (error) {
    return errorMessage(error);
  }
}

function configuredSharecoreHome(): string | undefined {
  const configuredHome = vscode.workspace.getConfiguration("sharecore").get<string>("home")?.trim();
  const inheritedHome = process.env.SHARECORE_HOME?.trim();
  return configuredHome
    ? path.resolve(configuredHome)
    : inheritedHome
      ? path.resolve(inheritedHome)
      : undefined;
}

export async function connectCodexMcp(context: vscode.ExtensionContext): Promise<void> {
  const settings = vscode.workspace.getConfiguration("sharecore");
  const cliPath = settings.get<string>("codexPath", "codex").trim() || "codex";
  const serialAppendEnter = settings.get<boolean>("serialDefaults.appendEnter", true);
  const env = { ...process.env };
  const sharecoreHome = configuredSharecoreHome();
  const executablePath = await ensureBundledCore(context, getRuntimeTarget());
  const existing = await readCodexEntry(cliPath, env);

  if (existing && isSameConfiguration(existing, executablePath, sharecoreHome, serialAppendEnter)) {
    await vscode.window.showInformationMessage(
      "当前用户已配置正确的 ShareCore MCP。Codex CLI 与 Codex IDE 共用用户级配置，其他项目可直接使用。",
    );
    return;
  }

  if (existing) {
    if (!canRestoreEntry(existing)) {
      await vscode.window.showWarningMessage(
        "当前 Codex sharecore 配置包含无法由 Codex CLI 原样恢复的自定义选项。为保留原配置，本次未修改；请先手动备份并移除该条目，再重新连接。",
      );
      return;
    }
    const transport = isRecord(existing.transport) ? (existing.transport as CodexTransport) : {};
    const detail = [
      `原命令：${typeof transport.command === "string" ? transport.command : "未知"}`,
      "替换只影响 Codex 用户级配置，Codex CLI 与 Codex IDE 共用该配置。",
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
    const result = await runCodex(cliPath, addArguments(executablePath, sharecoreHome, serialAppendEnter), env);
    if (result.code !== 0) {
      throw commandFailure("注册 Codex MCP", result);
    }
    const added = await readCodexEntry(cliPath, env);
    if (!added || !isSameConfiguration(added, executablePath, sharecoreHome, serialAppendEnter)) {
      throw new Error("Codex CLI 返回成功，但用户级配置中没有找到匹配的 ShareCore MCP。请检查 Codex 用户配置。");
    }
    await vscode.window.showInformationMessage(
      "已将 ShareCore MCP 注册到 Codex 用户级配置，Codex CLI 与 Codex IDE 均可使用。可能需要重新连接或重启 Codex 会话。",
    );
    return;
  }

  const rollbackPath = await createRollbackFile(context, existing);
  let removeError: string | undefined;
  try {
    const removed = await runCodex(cliPath, ["mcp", "remove", SERVER_NAME], env);
    if (removed.code !== 0) {
      removeError = commandFailure("移除旧 Codex MCP 配置", removed).message;
    }
  } catch (error) {
    removeError = errorMessage(error);
  }
  if (removeError) {
    const restoreError = await restoreCodexEntry(cliPath, existing, executablePath, sharecoreHome, serialAppendEnter, env);
    if (restoreError) {
      throw new Error(`移除旧配置失败：${removeError}\n恢复旧配置失败：${restoreError}\n旧配置备份保存在：${rollbackPath}`);
    }
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    throw new Error(`移除旧配置失败：${removeError}\n原有配置仍然保留。`);
  }

  let addError: string | undefined;
  try {
    const added = await runCodex(cliPath, addArguments(executablePath, sharecoreHome, serialAppendEnter), env);
    if (added.code !== 0) {
      addError = commandFailure("替换 Codex MCP", added).message;
    }
  } catch (error) {
    addError = errorMessage(error);
  }
  if (!addError) {
    try {
      const addedEntry = await readCodexEntry(cliPath, env);
      if (!addedEntry || !isSameConfiguration(addedEntry, executablePath, sharecoreHome, serialAppendEnter)) {
        addError = "Codex CLI 返回成功，但用户级配置中没有找到匹配的 ShareCore MCP。";
      }
    } catch (error) {
      addError = errorMessage(error);
    }
  }
  if (!addError) {
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    await vscode.window.showInformationMessage(
      "已替换为 VSIX 内置 ShareCore MCP，并写入 Codex 用户级配置。可能需要重新连接或重启 Codex 会话。",
    );
    return;
  }

  const restoreError = await restoreCodexEntry(cliPath, existing, executablePath, sharecoreHome, serialAppendEnter, env);
  if (!restoreError) {
    await fs.rm(rollbackPath, { force: true }).catch(() => undefined);
    throw new Error(`${addError}\n旧配置已通过 Codex CLI 恢复。`);
  }
  throw new Error(
    `${addError}\n` +
      `自动恢复旧配置失败：${restoreError}\n` +
      `旧配置备份保存在：${rollbackPath}。可查看备份中的 transport.command、transport.args 和 transport.env，` +
      "使用 codex mcp add sharecore [--env KEY=VALUE] -- <命令> <参数...> 恢复。",
  );
}

export async function disconnectCodexMcp(): Promise<void> {
  const cliPath = vscode.workspace.getConfiguration("sharecore").get<string>("codexPath", "codex").trim() || "codex";
  const env = { ...process.env };
  const existing = await readCodexEntry(cliPath, env);
  if (!existing) {
    await vscode.window.showInformationMessage("当前 Codex 用户级配置没有 sharecore MCP 条目。");
    return;
  }
  const result = await runCodex(cliPath, ["mcp", "remove", SERVER_NAME], env);
  if (result.code !== 0) {
    throw commandFailure("断开 Codex 用户级 MCP", result);
  }
  await vscode.window.showInformationMessage(
    "已移除 Codex 用户级配置中的 ShareCore MCP。Codex 当前会话可能需要重新连接。",
  );
}
