/* 新建终端和串口会话所需的中文输入流程。 */

import * as vscode from "vscode";

import { CoreClient, CoreClientError } from "./coreClient";
import { CoreSession, SessionKind } from "./protocol";

interface SerialPortInfo {
  name: string;
  description: string;
}

interface ValuePick<T> extends vscode.QuickPickItem {
  value: T;
}

interface SerialDefaults {
  port: string;
  baudRate: number;
  dataBits: number;
  parity: string;
  stopBits: number;
  flow: string;
  reconnect: boolean;
}

export async function createTerminalSession(
  client: CoreClient,
  workspaceFolder?: vscode.WorkspaceFolder,
): Promise<CoreSession | undefined> {
  const name = await promptSessionName("为新终端会话设置名称（可留空）");
  if (name === null) {
    return undefined;
  }

  const folder = workspaceFolder ?? vscode.workspace.workspaceFolders?.[0];
  const params: Record<string, unknown> = {};
  if (folder) {
    params.cwd = folder.uri.fsPath;
  }
  return createSession(client, "terminal", name || undefined, params);
}

export async function createSerialSession(client: CoreClient): Promise<CoreSession | undefined> {
  const defaults = vscode.workspace.getConfiguration("sharecore.serialDefaults");
  const configuredBaud = defaults.get<number>("baudRate", 115200);
  const serialDefaults: SerialDefaults = {
    port: defaults.get<string>("port", "").trim(),
    baudRate: Number.isSafeInteger(configuredBaud) && configuredBaud > 0 ? configuredBaud : 115200,
    dataBits: defaults.get<number>("dataBits", 8),
    parity: defaults.get<string>("parity", "none"),
    stopBits: defaults.get<number>("stopBits", 1),
    flow: defaults.get<string>("flow", "none"),
    reconnect: defaults.get<boolean>("reconnect", true),
  };
  const result = await client.request<{ ports: SerialPortInfo[] }>({ type: "list_serial_ports" });
  if (result.ports.length === 0) {
    await vscode.window.showWarningMessage("没有找到可用的串口设备，请检查连接后再刷新。");
    return undefined;
  }

  const defaultPort = result.ports.find((port) => port.name === serialDefaults.port);
  const selectedPort = await chooseValue(
    result.ports.map((port) => ({
      label: port.name,
      description: port.description,
      value: port,
    })),
    defaultPort ? `选择要打开的串口（默认 ${defaultPort.name}）` : "选择要打开的串口",
    defaultPort,
  );
  if (!selectedPort) {
    return undefined;
  }

  const baud = await promptBaudRate(serialDefaults.baudRate);
  if (baud === undefined) {
    return undefined;
  }
  const dataBits = await chooseValue<number>(
    [5, 6, 7, 8].map((value) => ({ label: `${value} 位`, value })),
    "选择数据位",
    serialDefaults.dataBits,
  );
  if (dataBits === undefined) {
    return undefined;
  }
  const parity = await chooseValue(
    [
      { label: "无校验", value: "none" },
      { label: "奇校验", value: "odd" },
      { label: "偶校验", value: "even" },
    ],
    "选择校验位",
    serialDefaults.parity,
  );
  if (parity === undefined) {
    return undefined;
  }
  const stopBits = await chooseValue<number>(
    [1, 2].map((value) => ({ label: `${value} 位`, value })),
    "选择停止位",
    serialDefaults.stopBits,
  );
  if (stopBits === undefined) {
    return undefined;
  }
  const flow = await chooseValue(
    [
      { label: "无流控", value: "none" },
      { label: "软件流控（XON/XOFF）", value: "software" },
      { label: "硬件流控（RTS/CTS）", value: "hardware" },
    ],
    "选择流控方式",
    serialDefaults.flow,
  );
  if (flow === undefined) {
    return undefined;
  }
  const reconnect = await chooseValue<boolean>(
    [
      { label: "自动重连", description: "串口短暂断开后继续尝试连接", value: true },
      { label: "不自动重连", value: false },
    ],
    "选择串口断开后的处理方式",
    serialDefaults.reconnect,
  );
  if (reconnect === undefined) {
    return undefined;
  }

  const name = await promptSessionName("为新串口会话设置名称（可留空）");
  if (name === null) {
    return undefined;
  }

  const params = {
    port: selectedPort.name,
    baud,
    data_bits: dataBits,
    parity,
    stop_bits: stopBits,
    flow,
    reconnect,
  };
  return createSession(client, "serial", name || undefined, params);
}

async function createSession(
  client: CoreClient,
  kind: SessionKind,
  name: string | undefined,
  params: Record<string, unknown>,
): Promise<CoreSession> {
  const body: {
    type: "create_session";
    kind: SessionKind;
    name?: string;
    params: Record<string, unknown>;
  } = { type: "create_session", kind, params };
  if (name) {
    body.name = name;
  }
  const result = await client.request<{ session: CoreSession; existing: boolean }>(body);
  return result.session;
}

async function promptSessionName(placeHolder: string): Promise<string | null> {
  const name = await vscode.window.showInputBox({
    prompt: "会话名称",
    placeHolder,
    ignoreFocusOut: true,
  });
  return name === undefined ? null : name.trim();
}

async function promptBaudRate(defaultBaud: number): Promise<number | undefined> {
  const value = await vscode.window.showInputBox({
    prompt: "输入串口波特率",
    value: String(defaultBaud),
    ignoreFocusOut: true,
    validateInput: (input) => {
      if (!/^\d+$/.test(input)) {
        return "请输入正整数波特率。";
      }
      const baud = Number(input);
      return Number.isSafeInteger(baud) && baud > 0 && baud <= 4_294_967_295
        ? undefined
        : "波特率范围为 1 到 4294967295。";
    },
  });
  if (value === undefined) {
    return undefined;
  }
  return Number(value);
}

async function chooseValue<T>(
  values: readonly ValuePick<T>[],
  placeHolder: string,
  defaultValue: T | undefined,
): Promise<T | undefined> {
  const picker = vscode.window.createQuickPick<ValuePick<T>>();
  picker.items = values;
  picker.placeholder = placeHolder;
  picker.ignoreFocusOut = true;
  picker.activeItems = defaultValue === undefined ? [] : values.filter((item) => item.value === defaultValue);

  return new Promise<T | undefined>((resolve) => {
    let completed = false;
    const finish = (value: T | undefined): void => {
      if (completed) {
        return;
      }
      completed = true;
      picker.dispose();
      resolve(value);
    };
    picker.onDidAccept(() => {
      const selected = picker.selectedItems[0] ?? picker.activeItems[0];
      finish(selected?.value);
    });
    picker.onDidHide(() => finish(undefined));
    picker.show();
  });
}

export function sessionCreationError(error: unknown): string {
  if (!(error instanceof CoreClientError)) {
    return error instanceof Error ? error.message : String(error);
  }
  switch (error.code) {
    case "busy":
      return `串口端口可能正被其他程序占用：${error.message}（错误码：${error.code}）`;
    case "invalid_params":
      return `会话参数无效：${error.message}（错误码：${error.code}）`;
    default:
      return `ShareCore 创建会话失败：${error.message}（错误码：${error.code}）`;
  }
}
