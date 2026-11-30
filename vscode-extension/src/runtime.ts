/* VSIX 内置 core 的目标平台选择与稳定路径提取。 */

import * as fs from "node:fs/promises";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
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

export async function ensureBundledCore(
  context: vscode.ExtensionContext,
  target = getRuntimeTarget(),
): Promise<string> {
  const fileName = target.startsWith("win32-") ? "sharecore.exe" : "sharecore";
  const sourcePath = path.join(context.extensionPath, "bin", target, fileName);
  const version = String(context.extension.packageJSON.version ?? "0.0.0");
  const storagePath = path.join(context.globalStorageUri.fsPath, "core", target, version);
  const executablePath = path.join(storagePath, fileName);

  try {
    await fs.access(sourcePath);
  } catch {
    throw new Error(`VSIX 内没有找到 ${target} 平台的 sharecore 二进制：${sourcePath}`);
  }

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
