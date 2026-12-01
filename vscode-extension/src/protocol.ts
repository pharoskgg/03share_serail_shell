/* sharecore WebSocket v1 的 TypeScript 类型与帧编解码。 */

export const PROTOCOL_VERSION = 1;

export const FRAME_OUTPUT = 0;
export const FRAME_SNAPSHOT = 1;
export const FRAME_REPLAY = 2;

export type SessionKind = "terminal" | "serial";
export type SessionState = "running" | "disconnected" | "exited";

export interface WebClientStatus {
  enabled: boolean;
  require_authentication: boolean;
  urls: string[];
  error?: string;
}

export interface CoreSession {
  id: number;
  name: string;
  kind: SessionKind;
  creator: string;
  created_ms: number;
  clients: number;
  state: SessionState;
  input_enabled: boolean;
  size: [number, number] | null;
  log_path: string;
  summary: string;
}

export interface CoreEvent {
  type: "event";
  event: string;
  [key: string]: unknown;
}

export interface CoreFrame {
  sub: number;
  type: number;
  data: Uint8Array;
}

export type WaitCondition =
  | { type: "command_done" }
  | { type: "quiet"; ms?: number }
  | { type: "regex"; pattern: string };

export type RequestBody =
  | { type: "list_sessions" }
  | { type: "create_session"; kind: SessionKind; name?: string; params?: Record<string, unknown> }
  | { type: "close_session"; session: string }
  | { type: "subscribe"; session: string }
  | { type: "unsubscribe"; session: string }
  | { type: "continue"; session: string }
  | { type: "write"; session: string; data: string }
  | { type: "resize"; session: string; cols: number; rows: number }
  | { type: "set_input"; session: string; enabled: boolean }
  | { type: "screen"; session: string }
  | { type: "read_history"; session: string; since: number; max?: number }
  | { type: "wait"; session: string; since: number; cond: WaitCondition; timeout_ms: number; read_max?: number }
  | { type: "list_serial_ports" }
  | { type: "export_log"; session: string; format?: "text" | "raw"; include_timestamp?: boolean; include_actor?: boolean }
  | { type: "configure_web_client"; enabled: boolean; require_authentication?: boolean; token_sha256?: string }
  | { type: "web_client_status" };

export interface CoreWelcome {
  type: "welcome";
  version: number;
  conn_id: number;
  server_pid: number;
}

export interface CoreResponse<T = unknown> {
  id: number;
  type: "ok";
  result: T;
}

export interface CoreErrorResponse {
  id: number | null;
  type: "error";
  code: string;
  message: string;
}

export function encodeRequest(id: number, body: RequestBody): string {
  return JSON.stringify({ id, ...body });
}

export function decodeFrame(frame: Uint8Array): CoreFrame | undefined {
  if (frame.byteLength < 5) {
    return undefined;
  }

  const view = new DataView(frame.buffer, frame.byteOffset, frame.byteLength);
  const sub = view.getUint32(0, false);
  const type = view.getUint8(4);
  if (type !== FRAME_OUTPUT && type !== FRAME_SNAPSHOT && type !== FRAME_REPLAY) {
    return undefined;
  }

  return { sub, type, data: frame.slice(5) };
}
