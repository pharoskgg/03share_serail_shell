import { spawnSync } from "node:child_process";
import { constants } from "node:fs";
import { access, copyFile, mkdir, readFile, rm, stat } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const extensionRoot = path.join(root, "vscode-extension");
const targets = {
  "win32-x64": {
    rustTarget: "x86_64-pc-windows-gnu",
    binaryName: "sharecore.exe",
  },
  "linux-x64": {
    rustTarget: "x86_64-unknown-linux-gnu",
    binaryName: "sharecore",
  },
  "darwin-x64": {
    rustTarget: "x86_64-apple-darwin",
    binaryName: "sharecore",
  },
  "darwin-arm64": {
    rustTarget: "aarch64-apple-darwin",
    binaryName: "sharecore",
  },
};

function fail(message) {
  console.error(`VSIX 打包失败：${message}`);
  process.exit(1);
}

function parseTarget(args) {
  if (args.length !== 2 || args[0] !== "--target") {
    fail("用法：node scripts/package-vsix.mjs --target <win32-x64|linux-x64|darwin-x64|darwin-arm64>");
  }

  const target = args[1];
  if (!Object.hasOwn(targets, target)) {
    fail(`未知目标平台“${target}”。支持：${Object.keys(targets).join("、")}`);
  }
  return target;
}

function command(executable, args, options = {}) {
  console.log(`> ${executable} ${args.join(" ")}`);
  const result = spawnSync(executable, args, {
    cwd: options.cwd ?? root,
    env: options.env ?? process.env,
    stdio: "inherit",
    windowsHide: true,
  });
  if (result.error) {
    fail(`无法运行 ${executable}：${result.error.message}`);
  }
  if (result.status !== 0) {
    fail(`${executable} 退出，状态码 ${result.status ?? "未知"}`);
  }
}

function cargoEnvironment() {
  const cargoHome = path.join(os.homedir(), ".cargo", "bin");
  const pathEntries = (process.env.PATH ?? "").split(path.delimiter);
  const env = { ...process.env };
  if (!pathEntries.some((entry) => path.resolve(entry) === path.resolve(cargoHome))) {
    env.PATH = [cargoHome, ...pathEntries].join(path.delimiter);
  }

  const cargo = process.env.CARGO ||
    (process.platform === "win32" ? "cargo.exe" : "cargo");
  return { cargo, env };
}

async function assertFile(filePath, description) {
  try {
    await access(filePath, constants.R_OK);
    const details = await stat(filePath);
    if (!details.isFile() || details.size === 0) {
      fail(`${description} 不是非空普通文件：${filePath}`);
    }
  } catch (error) {
    if (error?.code === "ENOENT") {
      fail(`${description} 不存在：${filePath}`);
    }
    throw error;
  }
}

async function main() {
  const target = parseTarget(process.argv.slice(2));
  const mapping = targets[target];
  const rustBinary = path.join(root, "target", mapping.rustTarget, "release", mapping.binaryName);
  const stageRoot = path.join(extensionRoot, "bin");
  const stagedTarget = path.join(stageRoot, target);

  const { cargo, env } = cargoEnvironment();
  command(cargo, ["build", "--release", "--locked", "--target", mapping.rustTarget], { env });

  await assertFile(rustBinary, "Rust release 二进制");
  try {
    await rm(stageRoot, { recursive: true, force: true });
    await mkdir(stagedTarget, { recursive: true });
    await copyFile(rustBinary, path.join(stagedTarget, mapping.binaryName));
  } catch (error) {
    fail(`暂存二进制失败：${error.message}`);
  }

  const extensionPackage = JSON.parse(
    await readFile(path.join(extensionRoot, "package.json"), "utf8"),
  );
  const version = extensionPackage.version;
  if (typeof version !== "string" || !/^\d+\.\d+\.\d+/.test(version)) {
    fail("扩展清单缺少有效版本号");
  }

  const compiler = path.join(extensionRoot, "node_modules", "typescript", "bin", "tsc");
  const vsce = path.join(extensionRoot, "node_modules", "@vscode", "vsce", "vsce");
  await assertFile(compiler, "TypeScript 编译器（请先运行 npm ci）");
  await assertFile(vsce, "VSIX 打包工具（请先运行 npm ci）");

  command(process.execPath, [compiler, "-p", "./"], { cwd: extensionRoot });

  const artifactRoot = path.join(root, "artifacts");
  await mkdir(artifactRoot, { recursive: true });
  const artifact = path.join(artifactRoot, `sharecore-vscode-${target}-${version}.vsix`);
  await rm(artifact, { force: true });
  command(process.execPath, [vsce, "package", "--target", target, "--out", artifact], {
    cwd: extensionRoot,
  });
  await assertFile(artifact, "生成的 VSIX");

  console.log(`已生成：${artifact}`);
}

await main();
