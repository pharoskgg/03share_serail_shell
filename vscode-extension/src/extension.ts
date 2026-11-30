import * as vscode from "vscode";
import { CoreClient } from "./coreClient";
import { CoreSession } from "./protocol";

let sharedClient: CoreClient | undefined;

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
  const refreshCommand = vscode.commands.registerCommand("sharecore.refreshSessions", async () => {
    try {
      await client.connect();
      const result = await client.request<{ sessions: CoreSession[] }>({ type: "list_sessions" });
      await vscode.window.showInformationMessage(`已连接 sharecore，当前有 ${result.sessions.length} 个会话。`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      output.appendLine(`连接失败：${message}`);
      await vscode.window.showErrorMessage(`无法连接 sharecore：${message}`);
    }
  });

  context.subscriptions.push(output, refreshCommand, new vscode.Disposable(() => void client.dispose()));
}

export async function deactivate(): Promise<void> {
  const client = sharedClient;
  sharedClient = undefined;
  await client?.dispose();
}
