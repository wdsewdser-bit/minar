import type { Setter } from "solid-js";
import type { SafeRpc } from "./appRpc.ts";
import { type HarnessRpcClient, readToolContent } from "./rpc.tsx";
import type { StateAction } from "./stateCore.ts";
import { applyChildMessageContent, applyChildToolContent, type ChildViewState } from "./subagentCore.ts";
import type { AppState } from "./types.ts";

export function createContentReaders({
  client,
  safeRpc,
  state,
  dispatch,
  setChildView,
}: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  setChildView: Setter<ChildViewState | undefined>;
}) {
  const toolReads = new Map<string, Promise<void>>();
  const loadToolContent = (sessionId: string, seq: string): Promise<void> => {
    const key = JSON.stringify([sessionId, seq]);
    const existing = toolReads.get(key);
    if (existing) return existing;
    const connection = client.initResult;
    const request = readToolContent(client, sessionId, seq)
      .then((fields) => {
        if (connection === client.initResult) dispatch({ type: "tool.content.loaded", sessionId, seq, fields });
      })
      .finally(() => toolReads.delete(key));
    toolReads.set(key, request);
    return request;
  };

  // 子会话的事件不在主状态里，点开工具时把完整内容合回子会话视图 / Child events live in childView, so merge loaded tool content there.
  const loadChildToolContent = (sessionId: string, seq: string): Promise<void> => {
    const key = JSON.stringify(["child", sessionId, seq]);
    const existing = toolReads.get(key);
    if (existing) return existing;
    const request = readToolContent(client, sessionId, seq)
      .then((fields) => {
        setChildView((prev) =>
          prev && prev.id === sessionId ? { ...prev, events: applyChildToolContent(prev.events, seq, fields) } : prev,
        );
      })
      .finally(() => toolReads.delete(key));
    toolReads.set(key, request);
    return request;
  };

  let messageReads = new Map<string, Promise<string>>();
  let messageReadConnection = client.initResult;
  const readMessageContent = (sessionId: string, messageId: string, field: "text" | "reasoning" = "text") => {
    if (messageReadConnection !== client.initResult) {
      messageReadConnection = client.initResult;
      messageReads = new Map();
    }
    const reads = messageReads;
    const key = JSON.stringify([sessionId, messageId, field]);
    const existing = reads.get(key);
    if (existing) return existing;
    const request = readMessageChunks(sessionId, messageId, field).finally(() => reads.delete(key));
    reads.set(key, request);
    return request;
  };
  const readMessageChunks = async (sessionId: string, messageId: string, field: "text" | "reasoning") => {
    let offset: number | null = 0;
    let text = "";
    while (offset !== null) {
      const params =
        field === "reasoning"
          ? { session_id: sessionId, message_id: messageId, offset, field: "reasoning" }
          : { session_id: sessionId, message_id: messageId, offset };
      const chunk: { text: string; next_offset: number | null } = await client.call("message.content", params);
      text += chunk.text;
      offset = chunk.next_offset;
    }
    return text;
  };
  const loadMessageContent = (sessionId: string, messageId: string, field: "text" | "reasoning" = "text") =>
    safeRpc(async () => {
      const connection = client.initResult;
      const text = await readMessageContent(sessionId, messageId, field);
      if (connection === client.initResult)
        dispatch({ type: "message.content.loaded", sessionId, messageId, text, field });
    });
  const loadChildMessageContent = async (sessionId: string, messageId: string) => {
    const connection = client.initResult;
    const text = await readMessageContent(sessionId, messageId);
    if (connection !== client.initResult) throw new Error("连接已变更，请重试。");
    setChildView((prev) =>
      prev?.id === sessionId ? { ...prev, events: applyChildMessageContent(prev.events, messageId, text) } : prev,
    );
  };

  const fullMessageText = async (sessionId: string, messageId: string) => {
    const find = () => state().sessions[sessionId]?.messages.find((m) => m.message_id === messageId);
    if (find()?.contentDeferred) await loadMessageContent(sessionId, messageId);
    const message = find();
    return message?.contentDeferred ? undefined : message?.text;
  };

  return { loadToolContent, loadChildToolContent, loadMessageContent, loadChildMessageContent, fullMessageText };
}
