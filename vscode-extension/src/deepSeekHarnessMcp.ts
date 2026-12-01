/* 为 DeepSeek Harness 的指定 profile 配置 ShareCore MCP。 */

import { spawn, type ChildProcess } from "node:child_process";
import { constants, type Dirent } from "node:fs";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
import * as vscode from "vscode";
import { isSeq, parseDocument } from "yaml";

import { resolveShareCoreHome } from "./coreClient";
import { ensureDeepSeekHarnessMcpLauncher } from "./runtime";

const MCP_CLIENT_PACKAGE = "@deepseek-ai/dsh-mcp-client";
const START_MARKER = "# >>> SHARECORE MANAGED MCP (VS CODE EXTENSION)";
const END_MARKER = "# <<< SHARECORE MANAGED MCP (VS CODE EXTENSION)";
const COMMAND_TIMEOUT_MS = 5 * 60 * 1000;
const MAX_CAPTURE_BYTES = 128 * 1024;

interface CommandResult {
  code: number | null;
  stdout: string;
  stderr: string;
}

interface JsonRecord {
  [key: string]: unknown;
}

function isRecord(value: unknown): value is JsonRecord {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function resolveDshHome(): string {
  const configured = process.env.DSH_HOME?.trim();
  if (!configured) {
    return path.join(os.homedir(), ".dsh");
  }
  if (configured === "~") {
    return os.homedir();
  }
  if (configured.startsWith("~/") || configured.startsWith("~\\")) {
    return path.resolve(os.homedir(), configured.slice(2));
  }
  return path.resolve(configured);
}

async function listProfiles(dshHome: string): Promise<string[]> {
  const profilesPath = path.join(dshHome, "profiles");
  let entries: Dirent<string>[];
  try {
    entries = await fs.readdir(profilesPath, { withFileTypes: true });
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code === "ENOENT") {
      return [];
    }
    throw new Error(`无法读取 DeepSeek Harness profile 目录“${profilesPath}”：${errorMessage(error)}`);
  }

  const profiles: string[] = [];
  for (const entry of entries) {
    if (!entry.isDirectory() || entry.name === "." || entry.name === "..") {
      continue;
    }
    try {
      const manifest = JSON.parse(await fs.readFile(path.join(profilesPath, entry.name, "package.json"), "utf8")) as unknown;
      if (isRecord(manifest)) {
        profiles.push(entry.name);
      }
    } catch {
      /* 忽略尚未初始化或清单损坏的目录，让用户只选择可识别的 profile。 */
    }
  }
  return profiles.sort((left, right) => left.localeCompare(right));
}

async function readProfileManifest(profilePath: string): Promise<JsonRecord> {
  const manifestPath = path.join(profilePath, "package.json");
  try {
    const value: unknown = JSON.parse(await fs.readFile(manifestPath, "utf8"));
    if (!isRecord(value)) {
      throw new Error("package.json 根节点不是对象。");
    }
    return value;
  } catch (error) {
    throw new Error(`无法读取 DeepSeek Harness profile 清单“${manifestPath}”：${errorMessage(error)}`);
  }
}

function hasMcpClientDependency(manifest: JsonRecord): boolean {
  for (const sectionName of ["dependencies", "devDependencies", "optionalDependencies"]) {
    const section = manifest[sectionName];
    if (isRecord(section) && typeof section[MCP_CLIENT_PACKAGE] === "string") {
      return true;
    }
  }
  return false;
}

function powershellEncodedCommand(command: string, args: string[]): string {
  const payload = Buffer.from(JSON.stringify({ command, args }), "utf8").toString("base64");
  const script = [
    "$ErrorActionPreference = 'Stop'",
    "try {",
    `  $payload = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('${payload}'))`,
    "  $spec = ConvertFrom-Json -InputObject $payload",
    "  $arguments = @($spec.args | ForEach-Object { [string]$_ })",
    "  & ([string]$spec.command) @arguments",
    "  if ($null -eq $LASTEXITCODE) { exit 1 }",
    "  exit $LASTEXITCODE",
    "} catch {",
    "  [Console]::Error.WriteLine($_.Exception.Message)",
    "  exit 1",
    "}",
  ].join("\n");
  return Buffer.from(script, "utf16le").toString("base64");
}

function spawnCaptured(
  executable: string,
  args: string[],
  cwd: string,
  env: NodeJS.ProcessEnv,
): Promise<CommandResult> {
  return new Promise((resolve, reject) => {
    let child: ChildProcess;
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
    let settled = false;
    const capture = (target: "stdout" | "stderr", chunk: Buffer): void => {
      if (capturedBytes >= MAX_CAPTURE_BYTES) {
        return;
      }
      const value = chunk.subarray(0, MAX_CAPTURE_BYTES - capturedBytes).toString("utf8");
      capturedBytes += chunk.byteLength;
      if (target === "stdout") {
        stdout += value;
      } else {
        stderr += value;
      }
    };
    child.stdout?.on("data", (chunk: Buffer) => capture("stdout", chunk));
    child.stderr?.on("data", (chunk: Buffer) => capture("stderr", chunk));

    const timer = setTimeout(() => {
      child.kill();
      if (!settled) {
        settled = true;
        reject(new Error(`DeepSeek Harness CLI 执行超时（${COMMAND_TIMEOUT_MS} 毫秒）。`));
      }
    }, COMMAND_TIMEOUT_MS);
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

async function runDshCli(cliPath: string, dshHome: string, profile: string): Promise<CommandResult> {
  const args = ["plugin", "--profile", profile, "add", MCP_CLIENT_PACKAGE];
  const env = { ...process.env, DSH_HOME: dshHome };
  try {
    if (process.platform === "win32") {
      const systemRoot = process.env.SystemRoot || "C:\\Windows";
      const powershell = path.join(systemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
      return await spawnCaptured(
        powershell,
        ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", powershellEncodedCommand(cliPath, args)],
        os.homedir(),
        env,
      );
    }
    return await spawnCaptured(cliPath, args, os.homedir(), env);
  } catch (error) {
    throw new Error(
      `无法运行 DeepSeek Harness CLI“${cliPath}”：${errorMessage(error)}。` +
        "请安装 DSH CLI，或在设置 sharecore.deepSeekHarnessPath 中填写其命令或完整路径。",
    );
  }
}

function commandFailure(result: CommandResult): Error {
  const detail = [result.stderr.trim(), result.stdout.trim()].filter(Boolean).join("\n");
  return new Error(
    `安装 DeepSeek Harness MCP 客户端失败（退出码 ${result.code ?? "未知"}）${detail ? `：\n${detail}` : "。"}`,
  );
}

function yamlString(value: string): string {
  return JSON.stringify(value);
}

function createManagedBlock(launcher: { command: string; args: string[] }, sharecoreHome: string, appendEnter: boolean, newline: string): string {
  const lines = [
    START_MARKER,
    "- insert:",
    "    - id: sharecore-vscode-mcp",
    `      name: ${yamlString(MCP_CLIENT_PACKAGE)}`,
    "      config:",
    "        serverName: sharecore",
    "        transport: stdio",
    `        command: ${yamlString(launcher.command)}`,
    "        args:",
    ...launcher.args.map((argument) => `          - ${yamlString(argument)}`),
    "        env:",
    `          SHARECORE_HOME: ${yamlString(sharecoreHome)}`,
    `          SHARECORE_SERIAL_APPEND_ENTER: ${yamlString(String(appendEnter))}`,
    END_MARKER,
  ];
  return lines.join(newline);
}

function countOccurrences(value: string, needle: string): number {
  return value.split(needle).length - 1;
}

function parsePatchYaml(contents: string): { emptySequence: boolean } {
  const document = parseDocument(contents);
  if (document.errors.length > 0) {
    throw new Error("所选 profile 的 cordis.patch.yml 不是有效 YAML；为避免损坏配置，文件未修改。请先修复该文件后重试。");
  }
  if (document.contents && !isSeq(document.contents)) {
    throw new Error("所选 profile 的 cordis.patch.yml 根节点不是 Cordis 所需的 YAML 列表；为避免损坏配置，文件未修改。");
  }
  return { emptySequence: Boolean(document.contents && isSeq(document.contents) && document.contents.items.length === 0) };
}

function removeEmptyRootSequence(contents: string, newline: string): string {
  const lines = contents.split(/(?<=\n)/);
  let removed = false;
  const updated = lines.map((line) => {
    const lineEnding = line.endsWith("\r\n") ? "\r\n" : line.endsWith("\n") ? "\n" : "";
    const body = lineEnding ? line.slice(0, -lineEnding.length) : line;
    const match = /^([\t ]*)\[\s*\]([\t ]*#.*)?$/.exec(body);
    if (!match) {
      return line;
    }
    if (removed) {
      throw new Error("空 YAML 列表格式不受支持；为避免损坏配置，profile 文件未修改。");
    }
    removed = true;
    const comment = match[2]?.trimStart() ?? "";
    return `${match[1]}${comment}${lineEnding || newline}`;
  });
  if (!removed) {
    throw new Error("无法安全更新该空 YAML 列表；为避免损坏配置，profile 文件未修改。");
  }
  return updated.join("");
}

function replaceOrAppendManagedBlock(contents: string, block: string, newline: string): string {
  const bom = contents.startsWith("\uFEFF") ? "\uFEFF" : "";
  const body = bom ? contents.slice(1) : contents;
  const startCount = countOccurrences(body, START_MARKER);
  const endCount = countOccurrences(body, END_MARKER);
  if (startCount !== endCount || startCount > 1) {
    throw new Error("profile patch 中 ShareCore 管理区块标记不完整或重复；文件未修改。请检查该文件后重试。");
  }

  if (startCount === 1) {
    const startIndex = body.indexOf(START_MARKER);
    const endIndex = body.indexOf(END_MARKER);
    if (endIndex < startIndex) {
      throw new Error("profile patch 中 ShareCore 管理区块顺序错误；文件未修改。请检查该文件后重试。");
    }
    const updated = bom + body.slice(0, startIndex) + block + body.slice(endIndex + END_MARKER.length);
    parsePatchYaml(updated.startsWith("\uFEFF") ? updated.slice(1) : updated);
    return updated;
  }

  const unmanagedBlock = body
    .split(/\r?\n/)
    .some((line) => /^\s*(?:id:\s*["']?sharecore-vscode-mcp["']?|serverName:\s*["']?sharecore["']?)\s*(?:#.*)?$/.test(line));
  if (unmanagedBlock) {
    throw new Error("所选 profile 已有未由 ShareCore 管理的 sharecore MCP 配置；为避免覆盖它，profile 文件未修改。");
  }

  const { emptySequence } = parsePatchYaml(body);
  const appendBody = emptySequence ? removeEmptyRootSequence(body, newline) : body;
  if (!appendBody.trim()) {
    const updated = bom + block + newline;
    parsePatchYaml(updated.slice(bom.length));
    return updated;
  }
  const separator = appendBody.endsWith("\n") ? newline : newline + newline;
  const updated = bom + appendBody + separator + block + newline;
  parsePatchYaml(updated.startsWith("\uFEFF") ? updated.slice(1) : updated);
  return updated;
}

function validatePatchCanBeManaged(contents: string): void {
  const body = contents.startsWith("\uFEFF") ? contents.slice(1) : contents;
  parsePatchYaml(body);
  const startCount = countOccurrences(body, START_MARKER);
  const endCount = countOccurrences(body, END_MARKER);
  if (startCount !== endCount || startCount > 1) {
    throw new Error("profile patch 中 ShareCore 管理区块标记不完整或重复；文件未修改。请检查该文件后重试。");
  }
  if (startCount === 1 && body.indexOf(END_MARKER) < body.indexOf(START_MARKER)) {
    throw new Error("profile patch 中 ShareCore 管理区块顺序错误；文件未修改。请检查该文件后重试。");
  }
  if (startCount === 0) {
    const unmanagedBlock = body
      .split(/\r?\n/)
      .some((line) => /^\s*(?:id:\s*["']?sharecore-vscode-mcp["']?|serverName:\s*["']?sharecore["']?)\s*(?:#.*)?$/.test(line));
    if (unmanagedBlock) {
      throw new Error("所选 profile 已有未由 ShareCore 管理的 sharecore MCP 配置；为避免覆盖它，profile 文件未修改。");
    }
  }
}

async function readPatch(patchPath: string): Promise<{ contents: string; existed: boolean; mode?: number }> {
  try {
    const [contents, stat] = await Promise.all([fs.readFile(patchPath, "utf8"), fs.stat(patchPath)]);
    return { contents, existed: true, mode: stat.mode & 0o777 };
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code === "ENOENT") {
      return { contents: "", existed: false };
    }
    throw new Error(`无法读取 DeepSeek Harness profile patch“${patchPath}”：${errorMessage(error)}`);
  }
}

async function backupPatch(context: vscode.ExtensionContext, profile: string, patchPath: string): Promise<string | undefined> {
  try {
    await fs.access(patchPath);
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code === "ENOENT") {
      return undefined;
    }
    throw error;
  }

  const directory = path.join(context.globalStorageUri.fsPath, "dsh-profile-backups", profile);
  await fs.mkdir(directory, { recursive: true });
  const timestamp = new Date().toISOString().replace(/[:.]/g, "-");
  const backupPath = path.join(directory, `cordis.patch.yml.${timestamp}.bak`);
  await fs.copyFile(patchPath, backupPath, constants.COPYFILE_EXCL);
  return backupPath;
}

async function writePatchAtomically(patchPath: string, contents: string, mode?: number): Promise<void> {
  await fs.mkdir(path.dirname(patchPath), { recursive: true });
  const temporaryPath = `${patchPath}.${process.pid}.${randomUUID()}.new`;
  try {
    await fs.writeFile(temporaryPath, contents, { encoding: "utf8", mode: mode ?? 0o600 });
    if (mode !== undefined && process.platform !== "win32") {
      await fs.chmod(temporaryPath, mode);
    }
    await fs.rename(temporaryPath, patchPath);
  } catch (error) {
    await fs.rm(temporaryPath, { force: true }).catch(() => undefined);
    throw error;
  }
}

/** 安装官方 DSH MCP 客户端，并只更新用户选中的 profile。 */
export async function connectDeepSeekHarnessMcp(
  context: vscode.ExtensionContext,
  output: vscode.OutputChannel,
): Promise<void> {
  const dshHome = resolveDshHome();
  const profiles = await listProfiles(dshHome);
  if (profiles.length === 0) {
    throw new Error(`在“${path.join(dshHome, "profiles")}”中没有找到已初始化的 profile。请先启动 DeepSeek Harness 初始化 profile，再重试。`);
  }

  const profile = await vscode.window.showQuickPick(profiles, {
    placeHolder: "选择要接入 ShareCore MCP 的 DeepSeek Harness profile",
    ignoreFocusOut: true,
  });
  if (!profile) {
    return;
  }

  const profilePath = path.join(dshHome, "profiles", profile);
  const manifest = await readProfileManifest(profilePath);
  const patchPath = path.join(profilePath, "cordis.patch.yml");
  const initialPatch = await readPatch(patchPath);
  const cliPath = vscode.workspace.getConfiguration("sharecore").get<string>("deepSeekHarnessPath", "dsh").trim() || "dsh";
  let clientInstalled = hasMcpClientDependency(manifest);
  let patchWritten = false;

  validatePatchCanBeManaged(initialPatch.contents);
  const launcher = await ensureDeepSeekHarnessMcpLauncher(context);
  const appendEnter = vscode.workspace.getConfiguration("sharecore.serialDefaults").get<boolean>("appendEnter", true);
  const sharecoreHome = resolveShareCoreHome();

  try {
    await vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: `正在配置 DeepSeek Harness profile“${profile}”的 ShareCore MCP…`,
        cancellable: false,
      },
      async () => {
        if (!clientInstalled) {
          const result = await runDshCli(cliPath, dshHome, profile);
          if (result.code !== 0) {
            throw commandFailure(result);
          }
          clientInstalled = true;
          output.appendLine(`已为 DeepSeek Harness profile“${profile}”安装 ${MCP_CLIENT_PACKAGE}。`);
        }

        /* 安装 CLI 可能耗时较久；完成后重读 patch，避免覆盖期间发生的用户修改。 */
        const currentPatch = await readPatch(patchPath);
        validatePatchCanBeManaged(currentPatch.contents);
        const newline = currentPatch.contents.includes("\r\n") ? "\r\n" : "\n";
        const block = createManagedBlock(launcher, sharecoreHome, appendEnter, newline);
        const updated = replaceOrAppendManagedBlock(currentPatch.contents, block, newline);
        if (updated === currentPatch.contents) {
          patchWritten = true;
          return;
        }

        const backupPath = await backupPatch(context, profile, patchPath);
        await writePatchAtomically(patchPath, updated, currentPatch.mode);
        patchWritten = true;
        output.appendLine(
          `已更新 DeepSeek Harness profile“${profile}”的 ShareCore MCP 配置。${backupPath ? ` 备份：${backupPath}` : ""}`,
        );
      },
    );
  } catch (error) {
    const detail = errorMessage(error);
    if (clientInstalled && !patchWritten) {
      throw new Error(`官方 MCP 客户端已就绪，但 ShareCore profile 配置尚未写入：${detail}。请重新运行接入命令。`);
    }
    throw error;
  }

  await context.globalState.update("sharecore.deepSeekHarnessProfile", profile);
  await vscode.window.showInformationMessage(
    `已配置 DeepSeek Harness profile“${profile}”使用 ShareCore MCP。请重启该 Harness profile 以载入配置。`,
  );
}
