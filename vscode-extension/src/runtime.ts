/* VSIX 内置 core 的目标平台选择与稳定路径提取。 */

import * as fs from "node:fs/promises";
import * as path from "node:path";
import { createHash, randomUUID } from "node:crypto";
import * as vscode from "vscode";

const targets: Record<string, string> = {
  "win32:x64": "win32-x64",
  "linux:x64": "linux-x64",
  "darwin:x64": "darwin-x64",
  "darwin:arm64": "darwin-arm64",
};

export function getRuntimeTarget(platform: NodeJS.Platform = process.platform, arch = process.arch): string {
  const target = targets[`${platform}:${arch}`];
  if (!target) {
    throw new Error(`当前平台暂不支持 sharecore：${platform}-${arch}。`);
  }
  return target;
}

export interface DeepSeekHarnessMcpLauncher {
  command: string;
  args: string[];
}

function versionTuple(version: string): [number, number, number] | undefined {
  const match = /^(\d+)\.(\d+)\.(\d+)/.exec(version);
  return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : undefined;
}

function compareVersions(left: string, right: string): number | undefined {
  const a = versionTuple(left);
  const b = versionTuple(right);
  if (!a || !b) {
    return undefined;
  }
  for (let index = 0; index < a.length; index += 1) {
    if (a[index] !== b[index]) {
      return a[index] > b[index] ? 1 : -1;
    }
  }
  return 0;
}

function readLauncherVersion(contents: string): string | undefined {
  return /^\uFEFF?# ShareCore version: (.+)$/m.exec(contents)?.[1]?.trim();
}

function quotePowerShell(value: string): string {
  return `'${value.replace(/'/g, "''")}'`;
}

function quoteShell(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

async function writeLauncherAtomically(filePath: string, contents: string, executable: boolean): Promise<void> {
  await fs.mkdir(path.dirname(filePath), { recursive: true });
  const temporaryPath = `${filePath}.${process.pid}.${randomUUID()}.new`;
  try {
    await fs.writeFile(temporaryPath, contents, { encoding: "utf8", mode: executable ? 0o755 : 0o600 });
    if (executable) {
      await fs.chmod(temporaryPath, 0o755);
    }
    await fs.rename(temporaryPath, filePath);
  } catch (error) {
    await fs.rm(temporaryPath, { force: true }).catch(() => undefined);
    throw error;
  }
}

/** 为 DeepSeek Harness 提供跨扩展升级稳定的 MCP 启动命令。 */
export async function ensureDeepSeekHarnessMcpLauncher(
  context: vscode.ExtensionContext,
  target = getRuntimeTarget(),
): Promise<DeepSeekHarnessMcpLauncher> {
  const executablePath = await ensureBundledCore(context, target);
  const version = String(context.extension.packageJSON.version ?? "0.0.0");
  const windows = target.startsWith("win32-");
  const launcherPath = path.join(
    context.globalStorageUri.fsPath,
    "mcp",
    "deepseek-harness",
    windows ? "sharecore-mcp.ps1" : "sharecore-mcp.sh",
  );
  const command = windows
    ? path.join(process.env.SystemRoot || "C:\\Windows", "System32", "WindowsPowerShell", "v1.0", "powershell.exe")
    : "/bin/sh";
  const args = windows
    ? ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", launcherPath]
    : [launcherPath];

  let existing: string | undefined;
  try {
    existing = await fs.readFile(launcherPath, "utf8");
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code !== "ENOENT") {
      throw error;
    }
  }

  const existingVersion = existing && readLauncherVersion(existing);
  if (existingVersion && compareVersions(existingVersion, version) === 1) {
    return { command, args };
  }

  const scriptContents = windows
    ? [
        `# ShareCore version: ${version}`,
        "$ErrorActionPreference = 'Stop'",
        `$executable = ${quotePowerShell(executablePath)}`,
        "if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {",
        "  [Console]::Error.WriteLine('ShareCore core 文件不存在：' + $executable)",
        "  exit 1",
        "}",
        "& $executable 'mcp' '--name' 'deepseekharness'",
        "exit $LASTEXITCODE",
        "",
      ].join("\r\n")
    : [
        `# ShareCore version: ${version}`,
        "#!/bin/sh",
        `exec ${quoteShell(executablePath)} mcp --name deepseekharness`,
        "",
      ].join("\n");
  const contents = windows ? `\uFEFF${scriptContents}` : scriptContents;

  await writeLauncherAtomically(launcherPath, contents, !windows);
  return { command, args };
}

export async function ensureBundledCore(
  context: vscode.ExtensionContext,
  target = getRuntimeTarget(),
): Promise<string> {
  const fileName = target.startsWith("win32-") ? "sharecore.exe" : "sharecore";
  const sourcePath = path.join(context.extensionPath, "bin", target, fileName);
  const version = String(context.extension.packageJSON.version ?? "0.0.0");

  try {
    await fs.access(sourcePath);
  } catch {
    throw new Error(`VSIX 内没有找到 ${target} 平台的 sharecore 二进制：${sourcePath}`);
  }

  const sourceHash = createHash("sha256").update(await fs.readFile(sourcePath)).digest("hex").slice(0, 16);
  const storagePath = path.join(context.globalStorageUri.fsPath, "core", target, `${version}-${sourceHash}`);
  const executablePath = path.join(storagePath, fileName);

  await fs.mkdir(storagePath, { recursive: true });
  try {
    const stat = await fs.stat(executablePath);
    if (!stat.isFile()) {
      throw new Error(`目标路径不是普通文件：${executablePath}`);
    }
    if (process.platform !== "win32") {
      await fs.chmod(executablePath, 0o755);
    }
    return executablePath;
  } catch (error) {
    const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
    if (code !== "ENOENT") {
      const detail = error instanceof Error ? error.message : String(error);
      throw new Error(`无法检查全局存储目录中的 sharecore 文件 ${executablePath}：${detail}`);
    }
    /* 文件还未提取，下面通过临时文件原子安装。 */
  }

  const temporaryPath = `${executablePath}.${process.pid}.${randomUUID()}.new`;
  try {
    await fs.copyFile(sourcePath, temporaryPath);
    if (process.platform !== "win32") {
      await fs.chmod(temporaryPath, 0o755);
    }
    try {
      await fs.rename(temporaryPath, executablePath);
    } catch (error) {
      /* 多个 VS Code 窗口可能同时提取同一版本；已有完整目标即可复用。 */
      try {
        await fs.access(executablePath);
        await fs.rm(temporaryPath, { force: true });
      } catch {
        throw error;
      }
    }
  } catch (error) {
    await fs.rm(temporaryPath, { force: true }).catch(() => undefined);
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(
      `无法将 sharecore 复制到全局存储目录 ${storagePath}：${detail}。` +
        "如 Claude MCP 正在使用该 core，请先断开 MCP 后重试。",
    );
  }

  return executablePath;
}
