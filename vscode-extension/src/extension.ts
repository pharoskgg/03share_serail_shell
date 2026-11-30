import * as vscode from "vscode";

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel("ShareCore");
  const refreshCommand = vscode.commands.registerCommand("sharecore.refreshSessions", async () => {
    output.appendLine("会话视图已就绪，正在等待会话客户端初始化。");
    await vscode.window.showInformationMessage("ShareCore 会话视图已就绪。");
  });

  context.subscriptions.push(output, refreshCommand);
}

export async function deactivate(): Promise<void> {
  return Promise.resolve();
}
