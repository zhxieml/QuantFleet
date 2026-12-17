#!/usr/bin/env python3
"""OpenAI-compatible `/v1/chat/completions` loopback bridge backed by `antigravity --print`.

Runs on the QuantFleet control plane (`127.0.0.1:8000`) so Pumpkin's model route proxy can
forward sandboxed agent requests over loopback without exposing credentials inside containers.
Includes structured tool-call translation, request logging, and automatic prompt compaction.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

KEY_PATH = Path("/opt/agy_bridge/bridge.key")
SCHEMA_PATH = Path("/opt/agy_bridge/tool_call_schema.json")
EMPTY_DIR = Path("/tmp/agy_empty")
LOG_PATH = Path("/var/log/agy_bridge/requests.jsonl")
DEFAULT_MODEL = "gemini-4-neon-xhigh"
SUPPORTED_MODELS = ["gemini-4-neon-high", "gemini-4-neon-xhigh"]
MAX_PROMPT_CHARS = 115000

_LOG_LOCK = threading.Lock()
_SEM = threading.Semaphore(4)


def _log_event(rec: dict[str, Any]) -> None:
    with _LOG_LOCK:
        LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
        with LOG_PATH.open("a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")


def _format_prompt(messages: list[dict[str, Any]], tools: list[dict[str, Any]]) -> str:
    parts: list[str] = [
        "=== BRIDGE EXECUTION CONTRACT ===",
        "You are serving as the reasoning and coding model for an isolated QuantFleet agent container.",
        "CRITICAL RULES:",
        "1. NEVER call any local host CLI/shell/filesystem/web/MCP tools. Do not attempt to read host files.",
        "2. Respond STRICTLY with the required JSON object (`thought`, `content`, `tool_calls`).",
        "3. To invoke a sandbox tool from the list below, add an entry to `tool_calls` with exact `name` "
        "and a valid JSON string `arguments_json` matching that tool's parameter schema.",
        "",
    ]

    if tools:
        parts.append("=== AVAILABLE SANDBOX TOOLS ===")
        for t in tools:
            fn = t.get("function", t)
            parts.append(
                f"- Tool `{fn.get('name')}`: {fn.get('description', '')}\n"
                f"  Parameters JSON Schema: {json.dumps(fn.get('parameters', {}), ensure_ascii=False)}"
            )
        parts.append("")

    parts.append("=== CONVERSATION TRANSCRIPT ===")
    rendered_msgs: list[str] = []
    for idx, m in enumerate(messages):
        role = str(m.get("role", "user")).upper()
        content = m.get("content")
        if isinstance(content, list):
            content_str = "\n".join(str(x.get("text", x)) if isinstance(x, dict) else str(x) for x in content)
        elif content is None:
            content_str = ""
        else:
            content_str = str(content)

        chunk = [f"[{idx}] {role}:"]
        if role == "TOOL":
            tc_id = m.get("tool_call_id", "")
            chunk[0] = f"[{idx}] TOOL_RESULT (call_id={tc_id}):"
        if content_str:
            chunk.append(content_str)
        tcs = m.get("tool_calls") or []
        if tcs:
            for tc in tcs:
                fn = tc.get("function", {})
                chunk.append(
                    f"  -> CALLED {fn.get('name')} (id={tc.get('id', '')}) args={fn.get('arguments', '{}')}"
                )
        rendered_msgs.append("\n".join(chunk))

    header = "\n".join(parts) + "\n"
    footer = "\n=== YOUR NEXT TURN ===\nRespond ONLY with the JSON matching the required schema."
    body = "\n\n".join(rendered_msgs)

    if len(header) + len(body) + len(footer) > MAX_PROMPT_CHARS:
        pruned = []
        cutoff_idx = max(2, len(rendered_msgs) - 6)
        for i, s in enumerate(rendered_msgs):
            if i >= 2 and i < cutoff_idx and "TOOL_RESULT" in s[:40] and "--- " in s[:120] and len(s) > 500:
                first_line = s.splitlines()[1] if len(s.splitlines()) > 1 else ""
                pruned.append(s.splitlines()[0] + "\n" + first_line + "\n...[older tool snippet compacted]...")
            else:
                pruned.append(s)
        body = "\n\n".join(pruned)
    if len(header) + len(body) + len(footer) > MAX_PROMPT_CHARS:
        keep_head = rendered_msgs[:2]
        keep_tail = rendered_msgs[-10:] if len(rendered_msgs) > 12 else rendered_msgs[2:]
        mid = rendered_msgs[2 : max(2, len(rendered_msgs) - 10)]
        trimmed_mid = [s[:1200] + "\n...[trimmed older turn]..." if len(s) > 1200 else s for s in mid]
        body = "\n\n".join(keep_head + trimmed_mid + keep_tail)
        if len(header) + len(body) + len(footer) > MAX_PROMPT_CHARS:
            budget = MAX_PROMPT_CHARS - len(header) - len(footer) - 200
            body = keep_head[0] + "\n\n...[earlier context truncated]...\n\n" + body[-max(1000, budget - len(keep_head[0])) :]

    return header + body + footer


def _call_antigravity(model: str, prompt: str) -> dict[str, Any]:
    EMPTY_DIR.mkdir(parents=True, exist_ok=True)
    cmd = [
        "antigravity",
        "--model",
        model,
        "--disable-slash-commands",
        "--output-format",
        "json",
        "--json-schema",
        str(SCHEMA_PATH),
        "--print-timeout",
        "560s",
        f"--print={prompt}",
    ]
    with _SEM:
        proc = subprocess.run(
            cmd,
            cwd=str(EMPTY_DIR),
            capture_output=True,
            text=True,
            timeout=580,
        )
    if proc.returncode != 0:
        raise RuntimeError(f"antigravity exit={proc.returncode}: {(proc.stderr or proc.stdout)[:800]}")
    raw_out = proc.stdout.strip()
    try:
        data = json.loads(raw_out)
    except json.JSONDecodeError:
        lines = [ln.strip() for ln in raw_out.splitlines() if ln.strip().startswith("{")]
        if not lines:
            raise RuntimeError(f"Non-JSON output from antigravity: {raw_out[:500]}")
        data = json.loads(lines[-1])
    if data.get("status") != "SUCCESS":
        raise RuntimeError(f"antigravity non-SUCCESS: {str(data)[:600]}")
    return data


class BridgeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: Any) -> None:
        pass

    def _send_json(self, code: int, obj: dict[str, Any]) -> None:
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path in ("/health", "/v1/health"):
            self._send_json(200, {"status": "ok", "default_model": DEFAULT_MODEL, "models": SUPPORTED_MODELS})
            return
        self._send_json(404, {"error": {"message": f"unknown path {self.path}"}})

    def do_POST(self) -> None:
        if self.path not in ("/v1/chat/completions", "/chat/completions"):
            self._send_json(404, {"error": {"message": f"unsupported path {self.path}"}})
            return

        expected_key = KEY_PATH.read_text(encoding="utf-8").strip()
        auth = self.headers.get("Authorization", "")
        if auth != f"Bearer {expected_key}":
            self._send_json(401, {"error": {"message": "invalid bearer token", "type": "authentication_error"}})
            return

        t0 = time.perf_counter()
        try:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            req = json.loads(raw.decode("utf-8"))
        except Exception as e:
            self._send_json(400, {"error": {"message": f"bad json: {e}"}})
            return

        req_model = str(req.get("model") or DEFAULT_MODEL)
        messages = req.get("messages") or []
        tools = req.get("tools") or []

        prompt = _format_prompt(messages, tools)
        try:
            res = _call_antigravity(req_model, prompt)
            struct = res.get("structured_output")
            if not isinstance(struct, dict):
                struct = json.loads(res.get("response", "{}"))

            content = str(struct.get("content") or "")
            thought = str(struct.get("thought") or "")
            raw_tcs = struct.get("tool_calls") or []
            oai_tcs: list[dict[str, Any]] = []
            for i, tc in enumerate(raw_tcs):
                if not isinstance(tc, dict) or not tc.get("name"):
                    continue
                args_raw = tc.get("arguments_json", "{}")
                if isinstance(args_raw, dict):
                    args_str = json.dumps(args_raw, ensure_ascii=False)
                else:
                    args_str = str(args_raw)
                    try:
                        parsed = json.loads(args_str)
                        args_str = json.dumps(parsed, ensure_ascii=False)
                    except json.JSONDecodeError:
                        pass
                oai_tcs.append(
                    {
                        "id": f"call_{uuid.uuid4().hex[:12]}_{i}",
                        "type": "function",
                        "function": {"name": str(tc["name"]), "arguments": args_str},
                    }
                )

            usage = res.get("usage") or {}
            in_tok = int(usage.get("input_tokens") or 0)
            out_tok = int(usage.get("output_tokens") or 0)
            think_tok = int(usage.get("thinking_tokens") or 0)

            msg_obj: dict[str, Any] = {"role": "assistant", "content": content or (thought if not oai_tcs else "")}
            if oai_tcs:
                msg_obj["tool_calls"] = oai_tcs

            oai_resp = {
                "id": f"chatcmpl-agy-{uuid.uuid4().hex[:16]}",
                "object": "chat.completion",
                "created": int(time.time()),
                "model": req_model,
                "choices": [
                    {
                        "index": 0,
                        "message": msg_obj,
                        "finish_reason": "tool_calls" if oai_tcs else "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": in_tok,
                    "completion_tokens": out_tok,
                    "total_tokens": in_tok + out_tok,
                    "completion_tokens_details": {"reasoning_tokens": think_tok},
                },
            }
            _log_event(
                {
                    "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                    "model": req_model,
                    "n_messages": len(messages),
                    "prompt_chars": len(prompt),
                    "conversation_id": res.get("conversation_id"),
                    "duration_sec": round(time.perf_counter() - t0, 2),
                    "usage": usage,
                    "tool_names": [x["function"]["name"] for x in oai_tcs],
                    "status": 200,
                }
            )
            self._send_json(200, oai_resp)
        except Exception as e:
            _log_event(
                {
                    "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                    "model": req_model,
                    "n_messages": len(messages),
                    "prompt_chars": len(prompt),
                    "duration_sec": round(time.perf_counter() - t0, 2),
                    "error": str(e)[:600],
                    "status": 502,
                }
            )
            self._send_json(502, {"error": {"message": str(e)[:600], "type": "upstream_error"}})


def main() -> None:
    global KEY_PATH, SCHEMA_PATH
    ap = argparse.ArgumentParser(description="Loopback OpenAI-compatible bridge for antigravity --print")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8000)
    ap.add_argument("--key-file", type=Path, default=KEY_PATH)
    ap.add_argument("--schema-file", type=Path, default=SCHEMA_PATH)
    args = ap.parse_args()
    KEY_PATH = args.key_file
    SCHEMA_PATH = args.schema_file

    server = ThreadingHTTPServer((args.host, args.port), BridgeHandler)
    server.daemon_threads = True
    print(f"AGY_CHAT_BRIDGE_LISTENING {args.host}:{args.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
