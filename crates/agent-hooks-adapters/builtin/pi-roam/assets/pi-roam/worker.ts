// agent-hooks pi-roam plugin worker — managed source of truth.
// Source: crates/agent-hooks-adapters/builtin/pi-roam/assets/pi-roam.
// `agent-hooks install --harness pi-roam` stages this into
// ~/.config/pi/plugins/agent-hooks/; remove with `agent-hooks uninstall --harness pi-roam`.
//
// Registers a pi-durable extension on HarnessPlugins that forwards Pi Roam's
// worker lifecycle to `agent-hooks hook pi-roam --event <Event>` over stdin JSON:
//
//   Pi Roam hook                  -> agent-hooks event
//   SessionStart (plugin live)    -> SessionStart   (observe)
//   SessionEnd (worker atEnd)     -> SessionEnd     (observe)
//   beforeRequest (new prompt)    -> UserPromptSubmit (observe; deduped per run)
//   afterResponse                 -> TurnEnd        (observe)
//   beforeTool                    -> PreToolUse     (gate; { block } on deny)
//   afterTool                     -> PostToolUse    (observe)
//   onRunEnd                      -> Stop           (observe)
//
// Observe events are fire-and-forget. PreToolUse awaits the agent-hooks verdict
// and fails open: hook infrastructure must never throw into the agent run.
// Writes nothing inside the plugin directory (Pi Roam would mark it changed).

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { contribute, defineFacet } from "@earendil-works/pi-roam/v1";
import {
  defineExtension,
  GenerationTask,
  hook,
  ToolTask,
  WorkerRuntime,
} from "@earendil-works/pi-roam/v1/worker";
import { HarnessPlugins } from "@earendil-works/pi-roam/v1/worker/harness";
import { agentHooksPlugin } from "./plugin.ts";

const HARNESS = "pi-roam";

// Install-time placeholders: `agent-hooks install` substitutes the quoted
// "__AGENT_HOOKS_*" tokens with the resolved binary/socket/context-cmd/origin.
const INSTALL_BIN = "__AGENT_HOOKS_BIN__";
const INSTALL_SOCKET = "__AGENT_HOOKS_SOCKET__";
const INSTALL_CONTEXT_CMD = "__AGENT_HOOKS_CONTEXT_CMD__";
const INSTALL_ORIGIN = "__AGENT_HOOKS_ORIGIN__";

function installSetting(value: string): string {
  const v = value.trim();
  return v.startsWith("__AGENT_HOOKS_") ? "" : v;
}

function resolveBinary(): string {
  const override = process.env.AGENT_HOOKS_BIN?.trim();
  if (override) return override;
  // PATH first so a fresh install on PATH shadows a stale ~/.cargo/bin build.
  try {
    const rawPath = process.env.PATH ?? "";
    const sep = process.platform === "win32" ? ";" : ":";
    for (const dir of rawPath.split(sep)) {
      const d = dir.trim();
      if (!d) continue;
      for (const name of process.platform === "win32" ? ["agent-hooks.exe", "agent-hooks"] : ["agent-hooks"]) {
        try {
          if (existsSync(join(d, name))) return join(d, name);
        } catch {
          // ignore, try next
        }
      }
    }
  } catch {
    // ignore, fall through to well-known locations
  }
  for (const candidate of [
    join(homedir(), ".cargo", "bin", "agent-hooks"),
    "/usr/local/bin/agent-hooks",
  ]) {
    try {
      if (existsSync(candidate)) return candidate;
    } catch {
      // ignore, try next
    }
  }
  return "agent-hooks";
}

const BINARY = installSetting(INSTALL_BIN) || resolveBinary();
// Bare path (single socket / older installs) or a JSON array of paths.
const SOCKETS: string[] = (() => {
  const v = installSetting(INSTALL_SOCKET);
  if (!v) return [];
  if (!v.startsWith("[")) return [v];
  try {
    const parsed: unknown = JSON.parse(v);
    return Array.isArray(parsed) ? parsed.filter((s): s is string => typeof s === "string" && s !== "") : [];
  } catch {
    return [v];
  }
})();
const CONTEXT_CMD = installSetting(INSTALL_CONTEXT_CMD);
const ORIGIN = installSetting(INSTALL_ORIGIN);

function hooksDisabled(): boolean {
  const disabled = (process.env.AGENT_HOOKS_DISABLED ?? process.env.B2V_DISABLED ?? "").trim();
  return disabled === "1" || disabled.toLowerCase() === "true";
}

function hookArgs(agentEvent: string, requestId?: string): string[] {
  const args = ["hook", HARNESS, "--event", agentEvent];
  if (requestId) args.push("--request-id", requestId);
  for (const socket of SOCKETS) args.push("--socket", socket);
  if (CONTEXT_CMD) args.push("--context-cmd", CONTEXT_CMD);
  if (ORIGIN) args.push("--origin", ORIGIN);
  return args;
}

const EMIT_TIMEOUT_MS = 2_000;
const GATE_TIMEOUT_MS = 25_000;

// Serialize fire-and-forget emits so observe events reach the daemon in order
// (session start before prompt before tools; SessionEnd last).
let emitChain: Promise<void> = Promise.resolve();

function emit(
  agentEvent: string,
  payload: Record<string, unknown>,
  requestId?: string,
): Promise<void> {
  if (hooksDisabled()) return Promise.resolve();
  const input = JSON.stringify(payload);
  emitChain = emitChain.then(
    () =>
      new Promise<void>((done) => {
        let child;
        try {
          child = spawn(BINARY, hookArgs(agentEvent, requestId), {
            stdio: ["pipe", "ignore", "ignore"],
          });
        } catch {
          done();
          return;
        }
        const timer = setTimeout(done, EMIT_TIMEOUT_MS);
        const finish = () => {
          clearTimeout(timer);
          done();
        };
        child.on("error", finish);
        child.on("close", finish);
        try {
          child.stdin?.end(input);
        } catch {
          finish();
        }
      }),
  );
  return emitChain;
}

// Await an answer from the shim (gate decisions). Any failure resolves to
// `{}` so callers fail open; timed out or daemon-dead hooks allow the action.
function query(
  agentEvent: string,
  payload: Record<string, unknown>,
  timeoutMs: number = GATE_TIMEOUT_MS,
  requestId?: string,
): Promise<unknown> {
  if (hooksDisabled()) {
    return Promise.resolve({ decision: "allow" });
  }
  const input = JSON.stringify(payload);
  return new Promise<unknown>((resolve) => {
    let settled = false;
    let child;
    const settle = (value: unknown) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try {
        child?.kill();
      } catch {
        // already gone
      }
      resolve(value);
    };
    const timer = setTimeout(() => settle({ decision: "allow" }), timeoutMs);
    try {
      child = spawn(BINARY, hookArgs(agentEvent, requestId), {
        stdio: ["pipe", "pipe", "ignore"],
      });
    } catch {
      settle({ decision: "allow" });
      return;
    }
    let stdout = "";
    child.stdout?.setEncoding("utf8");
    child.stdout?.on("data", (chunk: string) => {
      stdout += chunk;
    });
    child.on("error", () => settle({ decision: "allow" }));
    child.on("close", (code) => {
      if (code !== 0) {
        // Fail open; exit 2 with JSON stdout is only for deny/ask verdicts,
        // which the daemon answers with code 0. Still parse a deny if present.
        try {
          const parsed = JSON.parse(stdout.trim());
          if (parsed && typeof parsed === "object") {
            settle(parsed);
            return;
          }
        } catch {
          // not JSON
        }
        settle({ decision: "allow" });
        return;
      }
      try {
        const parsed = JSON.parse(stdout.trim());
        settle(parsed && typeof parsed === "object" ? parsed : { decision: "allow" });
      } catch {
        settle({ decision: "allow" });
      }
    });
    try {
      child.stdin?.end(input);
    } catch {
      settle({ decision: "allow" });
    }
  });
}

function denyReason(decision: unknown): string | null {
  if (!decision || typeof decision !== "object") return null;
  const record = decision as Record<string, unknown>;
  if (record.decision !== "deny") return null;
  const reason = typeof record.reason === "string" ? record.reason.trim() : "";
  if (reason) return reason;
  const message = typeof record.message === "string" ? record.message.trim() : "";
  return message || "denied by agent-hooks";
}

function textOfContent(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const parts: string[] = [];
  for (const block of content) {
    if (!block || typeof block !== "object") continue;
    const record = block as Record<string, unknown>;
    if (record.type === "text" && typeof record.text === "string" && record.text) {
      parts.push(record.text);
    }
  }
  return parts.join("\n");
}

function toolOutputText(result: unknown): string | undefined {
  if (!result || typeof result !== "object") return undefined;
  const record = result as Record<string, unknown>;
  const output = record.output;
  const text = textOfContent(output);
  if (text) return text;
  const details = record.details;
  if (typeof details === "string" && details) return details;
  return undefined;
}

export default defineFacet((host) => {
  contribute(host, agentHooksPlugin.id("agent"), (part) => {
    const runtime = part.registry(WorkerRuntime);
    const current = runtime.value;
    const sessionId = String(current.session);

    // Register SessionEnd before anything else can end the worker, and only
    // once; atEnd never runs if the worker is already ending.
    let sessionEnded = false;
    try {
      if (!current.ending) {
        current.atEnd(async () => {
          if (sessionEnded) return;
          sessionEnded = true;
          await emit("SessionEnd", { session_id: sessionId });
        });
      }
    } catch {
      // Registration failure must not break the worker.
    }

    void emit("SessionStart", { session_id: sessionId });

    // beforeRequest fires before every request attempt (including recovery),
    // so remember the last observed user message per conversation and emit
    // UserPromptSubmit only when the user message count or text changes.
    const lastUserPromptKey = new Map<string, string>();
    const lastAssistantText = new Map<string, string>();

    const generate = hook(GenerationTask, {
      beforeRequest: (request, api) => {
        try {
          const messages = Array.isArray(request?.messages) ? request.messages : [];
          let userCount = 0;
          let lastUser: unknown;
          for (const message of messages) {
            if (message && typeof message === "object" && (message as { role?: string }).role === "user") {
              userCount += 1;
              lastUser = message;
            }
          }
          if (userCount === 0 || lastUser === undefined) return undefined;
          const text = textOfContent((lastUser as { content?: unknown }).content);
          const conversationId = String(api.conversationId);
          const key = `${userCount}\u0000${text}`;
          if (lastUserPromptKey.get(conversationId) === key) return undefined;
          lastUserPromptKey.set(conversationId, key);
          void emit("UserPromptSubmit", {
            session_id: sessionId,
            conversation_id: conversationId,
            prompt: text,
          });
        } catch {
          // Never throw into the generation loop.
        }
        return undefined;
      },
      afterResponse: (message, api) => {
        try {
          const conversationId = String(api.conversationId);
          const text = textOfContent(message?.content);
          if (text) lastAssistantText.set(conversationId, text);
          const payload: Record<string, unknown> = {
            session_id: sessionId,
            conversation_id: conversationId,
            stop_reason: message?.stopReason,
          };
          if (text) payload.last_assistant_message = text;
          if (typeof message?.timestamp === "number") {
            payload.message_id = `assistant:${message.timestamp}`;
          }
          void emit("TurnEnd", payload);
        } catch {
          // Never throw into the generation loop.
        }
      },
      onRunEnd: (end, api) => {
        try {
          const conversationId = String(api.conversationId);
          const reply = lastAssistantText.get(conversationId);
          lastAssistantText.delete(conversationId);
          lastUserPromptKey.delete(conversationId);
          const payload: Record<string, unknown> = {
            session_id: sessionId,
            conversation_id: conversationId,
            kind: end?.kind,
            success: end?.kind === "answered",
          };
          if (end?.kind === "answered") {
            if (reply) {
              payload.summary = reply;
              payload.last_assistant_message = reply;
            }
          } else if (end?.kind === "unanswered") {
            payload.reason = end.reason;
            if (end.detail) payload.error = end.detail;
            payload.summary = end.detail ? `${end.reason}: ${end.detail}` : end.reason;
          }
          void emit("Stop", payload);
        } catch {
          // Never throw into the generation loop.
        }
      },
    });

    const tools = hook(ToolTask, {
      beforeTool: async (call, api) => {
        try {
          const payload: Record<string, unknown> = {
            session_id: sessionId,
            conversation_id: String(api.conversationId),
            tool_name: call.name,
            tool_input: call.arguments,
            tool_call_id: call.id,
          };
          if (call.parent) payload.parent_tool_call_id = call.parent.callId;
          const decision = await query("PreToolUse", payload, GATE_TIMEOUT_MS, call.id);
          const reason = denyReason(decision);
          if (reason) return { block: reason };
        } catch {
          // Fail open: a throw here would block the tool silently.
        }
        return undefined;
      },
      afterTool: (call, result, api) => {
        try {
          const isError = result?.isError === true;
          const output = toolOutputText(result);
          const payload: Record<string, unknown> = {
            session_id: sessionId,
            conversation_id: String(api.conversationId),
            tool_name: call.name,
            tool_input: call.arguments,
            tool_call_id: call.id,
            success: !isError,
            is_error: isError,
          };
          if (call.parent) payload.parent_tool_call_id = call.parent.callId;
          if (output !== undefined) {
            payload.tool_output = output;
            payload.output = output;
            if (isError) payload.error = output;
          }
          void emit("PostToolUse", payload);
        } catch {
          // Never throw into the tool loop.
        }
        return undefined;
      },
    });

    part.contribute(HarnessPlugins, [
      defineExtension({
        name: agentHooksPlugin.id("hooks"),
        hooks: [generate, tools],
      }),
    ]);
  });
});
