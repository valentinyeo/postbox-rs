#!/usr/bin/env python3
"""Measure live end-to-end message arrival latency across Postbox's Hub path.

Sends timestamped probes to Valentin's private self-DM targets only:
  - WhatsApp: personal -> business (cross-account real WA network delivery)
  - Slack: private self-DM on hypertasks.slack.com via triage-cli

Measures exact wall-clock milliseconds over HTTPS for each hop:
  t0            -> external send triggered (in a background thread)
  t_sse_event   -> Hub /v1/wazig/events SSE emitted event for target chat
  t_msg_visible -> Hub /v1/wazig/messages?chat=...&limit=80 returned the probe
  t_send_ack    -> upstream send API returned (informational; does not block SSE)

Optionally checks /v1/wazig/chats?archived=false&limit=500&provider=<p> health
and deletes every probe message via /v1/wazig/delete unless --keep is passed.
"""

import argparse
import http.client
import json
import os
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

USER_AGENT = "Postbox/1.0"
DEFAULT_WA_SEND_CHAT = "personal:447457416764@s.whatsapp.net"
DEFAULT_WA_RECV_CHAT = "business:447771888904@s.whatsapp.net"
DEFAULT_SLACK_CLI_TARGET = "T05GVE0N9FX/D05RRSWQ3PE"
DEFAULT_SLACK_HUB_CHAT = "slack:T05GVE0N9FX:D05RRSWQ3PE"


def load_hub_key(key_file: str | None, ssh_host: str) -> str:
    env_tok = os.environ.get("POSTBOX_HUB_TOKEN", "").strip()
    if env_tok:
        return env_tok
    if key_file:
        with open(key_file, "r", encoding="utf-8") as f:
            return f.read().strip()
    return subprocess.check_output(
        ["ssh", "-o", "ConnectTimeout=10", ssh_host, "cat ~/.config/triage-hub/key"],
        text=True,
    ).strip()


def hub_request(hub_url: str, key: str, method: str, path: str, body: dict | None = None, timeout: float = 30.0):
    url = hub_url.rstrip("/") + path
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Authorization": f"Bearer {key}", "User-Agent": USER_AGENT}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, raw, (time.monotonic() - t0) * 1000.0
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        return e.code, raw, (time.monotonic() - t0) * 1000.0


class SseWatcher:
    def __init__(self, hub_url: str, key: str):
        self.hub_url = hub_url.rstrip("/")
        self.key = key
        self.events: list[tuple[float, dict]] = []
        self.connected = threading.Event()
        self.stop_ev = threading.Event()
        self.error: str | None = None
        self.lock = threading.Lock()
        self._conn = None
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self._thread.start()
        if not self.connected.wait(timeout=15.0):
            raise RuntimeError(f"SSE did not connect within 15s (err={self.error})")

    def stop(self):
        self.stop_ev.set()
        try:
            if self._conn is not None:
                self._conn.close()
        except Exception:
            pass

    def _run(self):
        parsed = urllib.parse.urlparse(self.hub_url)
        try:
            if parsed.scheme == "https":
                ctx = ssl.create_default_context()
                conn = http.client.HTTPSConnection(parsed.hostname, parsed.port or 443, timeout=90, context=ctx)
            else:
                conn = http.client.HTTPConnection(parsed.hostname, parsed.port or 80, timeout=90)
            self._conn = conn
            conn.request(
                "GET",
                "/v1/wazig/events",
                headers={
                    "Authorization": f"Bearer {self.key}",
                    "Accept": "text/event-stream",
                    "User-Agent": USER_AGENT,
                },
            )
            resp = conn.getresponse()
            if resp.status != 200:
                self.error = f"HTTP {resp.status}: {resp.read(200)!r}"
                return
            self.connected.set()
            data_lines = []
            while not self.stop_ev.is_set():
                line_b = resp.readline()
                if not line_b:
                    break
                line = line_b.decode("utf-8", errors="replace").rstrip("\r\n")
                if line == "":
                    if data_lines:
                        payload = "\n".join(data_lines)
                        data_lines.clear()
                        try:
                            obj = json.loads(payload)
                        except Exception:
                            obj = {"raw": payload}
                        with self.lock:
                            self.events.append((time.monotonic(), obj))
                elif line.startswith("data:"):
                    data_lines.append(line[5:].lstrip(" "))
        except Exception as e:
            if not self.stop_ev.is_set():
                self.error = str(e)

    def wait_for_chat(self, target_chat: str, since_t: float, timeout_s: float = 35.0):
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            with self.lock:
                for ts, ev in self.events:
                    if ts < since_t:
                        continue
                    chat = str(ev.get("chat") or "")
                    if chat and (chat == target_chat or target_chat in chat or chat in target_chat):
                        return ts, ev
            time.sleep(0.03)
        return None, None


def find_probe_in_messages(hub_url: str, key: str, chat: str, nonce: str):
    q = urllib.parse.urlencode({"chat": chat, "limit": 80})
    status, raw, fetch_ms = hub_request(hub_url, key, "GET", f"/v1/wazig/messages?{q}")
    if status != 200:
        return False, None, fetch_ms, f"HTTP {status}: {raw[:120]}"
    data = json.loads(raw)
    msgs = data if isinstance(data, list) else data.get("messages", [])
    for m in msgs:
        text = str(m.get("Text") or m.get("DisplayText") or m.get("text") or m.get("body") or "")
        if nonce in text:
            mid = m.get("MsgID") or m.get("id") or m.get("ts")
            return True, mid, fetch_ms, None
    return False, None, fetch_ms, None


def check_chats_endpoint(hub_url: str, key: str, provider: str):
    q = urllib.parse.urlencode({"archived": "false", "limit": 500, "provider": provider})
    status, raw, elapsed_ms = hub_request(hub_url, key, "GET", f"/v1/wazig/chats?{q}", timeout=25.0)
    out = {"provider": provider, "status": status, "elapsed_ms": round(elapsed_ms)}
    if status == 200:
        try:
            data = json.loads(raw)
            chats = data if isinstance(data, list) else data.get("chats", [])
            out["chat_count"] = len(chats)
        except Exception as e:
            out["parse_error"] = str(e)
    else:
        out["error"] = raw.strip()[:200]
    return out


def run_whatsapp_probe(hub_url: str, key: str, watcher: SseWatcher, send_chat: str, recv_chat: str, keep: bool):
    nonce = f"pb-wa-{uuid.uuid4().hex[:8]}"
    text = f"[postbox-latency-probe {nonce}]"
    send_state: dict = {}

    def _do_send():
        st, raw, ms = hub_request(
            hub_url,
            key,
            "POST",
            "/v1/wazig/send",
            {"chat": send_chat, "text": text, "client_id": f"send-{nonce}"},
            timeout=35.0,
        )
        send_state["status"] = st
        send_state["raw"] = raw
        send_state["done_t"] = time.monotonic()

    t0 = time.monotonic()
    sender = threading.Thread(target=_do_send, daemon=True)
    sender.start()

    t_sse, sse_ev = watcher.wait_for_chat(recv_chat, t0, timeout_s=35.0)
    t_visible = None
    recv_id = None
    fetch_attempts = 0
    first_fetch_ms = None

    if t_sse is not None:
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            fetch_attempts += 1
            found, mid, fms, _ = find_probe_in_messages(hub_url, key, recv_chat, nonce)
            if first_fetch_ms is None:
                first_fetch_ms = fms
            if found:
                t_visible = time.monotonic()
                recv_id = mid
                break
            time.sleep(0.3)
    else:
        fetch_attempts = 1
        found, mid, fms, _ = find_probe_in_messages(hub_url, key, recv_chat, nonce)
        first_fetch_ms = fms
        if found:
            t_visible = time.monotonic()
            recv_id = mid

    sender.join(timeout=35.0)
    sent_id = None
    if send_state.get("status") in (200, 201):
        try:
            obj = json.loads(send_state["raw"])
            sent_id = obj.get("id") or obj.get("msg_id") or obj.get("MsgID")
        except Exception:
            pass
    elif send_state.get("status") is not None:
        return {
            "channel": "whatsapp",
            "error": f"send failed HTTP {send_state['status']}: {send_state.get('raw', '')[:200]}",
        }

    cleanup_status = "skipped"
    if not keep and sent_id:
        c_st, _, c_ms = hub_request(
            hub_url,
            key,
            "POST",
            "/v1/wazig/delete",
            {"chat": send_chat, "msg": str(sent_id), "client_id": f"del-{nonce}"},
            timeout=25.0,
        )
        cleanup_status = f"HTTP {c_st} ({c_ms:.0f}ms)"

    return {
        "channel": "whatsapp",
        "send_chat": send_chat,
        "recv_chat": recv_chat,
        "nonce": nonce,
        "send_ack_ms": round((send_state["done_t"] - t0) * 1000) if "done_t" in send_state else None,
        "sse_arrival_ms": round((t_sse - t0) * 1000) if t_sse else None,
        "first_messages_fetch_ms": round(first_fetch_ms) if first_fetch_ms is not None else None,
        "fetch_attempts": fetch_attempts,
        "total_to_visible_ms": round((t_visible - t0) * 1000) if t_visible else None,
        "sse_event": sse_ev,
        "cleanup": cleanup_status,
    }


def run_slack_probe(hub_url: str, key: str, watcher: SseWatcher, cli_target: str, hub_chat: str, keep: bool):
    nonce = f"pb-sl-{uuid.uuid4().hex[:8]}"
    text = f"[postbox-latency-probe {nonce}]"
    send_state: dict = {}

    def _do_send():
        proc = subprocess.run(
            ["/home/valentin/.local/bin/triage-cli", "slack", "post", cli_target, text],
            capture_output=True,
            text=True,
            timeout=30,
        )
        send_state["rc"] = proc.returncode
        send_state["stderr"] = proc.stderr
        send_state["done_t"] = time.monotonic()

    t0 = time.monotonic()
    sender = threading.Thread(target=_do_send, daemon=True)
    sender.start()

    t_sse, sse_ev = watcher.wait_for_chat(hub_chat, t0, timeout_s=35.0)
    t_visible = None
    msg_id = None
    fetch_attempts = 0
    first_fetch_ms = None

    if t_sse is not None:
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            fetch_attempts += 1
            found, mid, fms, _ = find_probe_in_messages(hub_url, key, hub_chat, nonce)
            if first_fetch_ms is None:
                first_fetch_ms = fms
            if found:
                t_visible = time.monotonic()
                msg_id = mid
                break
            time.sleep(0.3)
    else:
        fetch_attempts = 1
        found, mid, fms, _ = find_probe_in_messages(hub_url, key, hub_chat, nonce)
        first_fetch_ms = fms
        if found:
            t_visible = time.monotonic()
            msg_id = mid

    sender.join(timeout=35.0)
    if send_state.get("rc", 0) != 0:
        return {"channel": "slack", "error": f"triage-cli failed: {send_state.get('stderr', '')[:200]}"}

    cleanup_status = "skipped"
    if not keep and msg_id:
        c_st, _, c_ms = hub_request(
            hub_url,
            key,
            "POST",
            "/v1/wazig/delete",
            {"chat": hub_chat, "msg": str(msg_id), "client_id": f"del-{nonce}"},
            timeout=20.0,
        )
        cleanup_status = f"HTTP {c_st} ({c_ms:.0f}ms)"

    done_t = send_state.get("done_t")
    return {
        "channel": "slack",
        "target_chat": hub_chat,
        "nonce": nonce,
        "send_ack_ms": round((done_t - t0) * 1000) if done_t else None,
        "sse_arrival_ms": round((t_sse - t0) * 1000) if t_sse else None,
        "sse_after_send_ms": round((t_sse - done_t) * 1000) if (t_sse and done_t) else None,
        "first_messages_fetch_ms": round(first_fetch_ms) if first_fetch_ms is not None else None,
        "fetch_attempts": fetch_attempts,
        "total_to_visible_ms": round((t_visible - t0) * 1000) if t_visible else None,
        "sse_event": sse_ev,
        "cleanup": cleanup_status,
    }


def main():
    p = argparse.ArgumentParser(description="Measure live Postbox message arrival latency on private self-DMs.")
    p.add_argument("--hub-url", default="https://triage-hub.crolab.org")
    p.add_argument("--key-file", default=None)
    p.add_argument("--ssh-host", default="hetzner")
    p.add_argument("--channels", default="whatsapp,slack")
    p.add_argument("--wa-send-chat", default=DEFAULT_WA_SEND_CHAT)
    p.add_argument("--wa-recv-chat", default=DEFAULT_WA_RECV_CHAT)
    p.add_argument("--slack-cli-target", default=DEFAULT_SLACK_CLI_TARGET)
    p.add_argument("--slack-hub-chat", default=DEFAULT_SLACK_HUB_CHAT)
    p.add_argument("--skip-chats-check", action="store_true")
    p.add_argument("--max-wa-ms", type=int, default=None, help="Fail if WhatsApp total_to_visible_ms exceeds this budget.")
    p.add_argument("--max-slack-ms", type=int, default=None, help="Fail if Slack total_to_visible_ms exceeds this budget.")
    p.add_argument("--keep", action="store_true", help="Do not delete probe messages after measurement.")
    args = p.parse_args()

    key = load_hub_key(args.key_file, args.ssh_host)
    report: dict = {"hub_url": args.hub_url, "chats_checks": [], "probes": [], "budget_failures": []}
    chans = [c.strip() for c in args.channels.split(",") if c.strip()]

    if not args.skip_chats_check:
        for prov in chans:
            report["chats_checks"].append(check_chats_endpoint(args.hub_url, key, prov))

    watcher = SseWatcher(args.hub_url, key)
    watcher.start()
    try:
        if "whatsapp" in chans:
            res = run_whatsapp_probe(args.hub_url, key, watcher, args.wa_send_chat, args.wa_recv_chat, args.keep)
            report["probes"].append(res)
            if res.get("error") or res.get("total_to_visible_ms") is None:
                report["budget_failures"].append(f"whatsapp failed: {res.get('error') or 'message not visible'}")
            elif args.max_wa_ms is not None and res["total_to_visible_ms"] > args.max_wa_ms:
                report["budget_failures"].append(
                    f"whatsapp {res['total_to_visible_ms']}ms > budget {args.max_wa_ms}ms"
                )
        if "slack" in chans:
            res = run_slack_probe(args.hub_url, key, watcher, args.slack_cli_target, args.slack_hub_chat, args.keep)
            report["probes"].append(res)
            if res.get("error") or res.get("total_to_visible_ms") is None:
                report["budget_failures"].append(f"slack failed: {res.get('error') or 'message not visible'}")
            elif args.max_slack_ms is not None and res["total_to_visible_ms"] > args.max_slack_ms:
                report["budget_failures"].append(
                    f"slack {res['total_to_visible_ms']}ms > budget {args.max_slack_ms}ms"
                )
    finally:
        watcher.stop()

    print(json.dumps(report, indent=2))
    if report["budget_failures"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
