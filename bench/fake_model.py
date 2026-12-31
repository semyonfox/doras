"""a local stand-in for the Claude API that streams filler text slowly, so typing can be recorded while an agent is busy"""
import http.server, json, time
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_HEAD(self): self.send_response(200); self.end_headers()
    do_GET = do_HEAD
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        self.send_response(200); self.send_header("content-type", "text/event-stream" if body.get("stream") else "application/json"); self.end_headers()
        msg = {"id": "msg_1", "type": "message", "role": "assistant", "model": body.get("model", "x"), "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 5, "output_tokens": 1}}
        if not body.get("stream"):
            self.wfile.write(json.dumps({**msg, "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "input_tokens": 5}).encode()); return
        def ev(t, **k): self.wfile.write(f"event: {t}\ndata: {json.dumps({'type': t, **k})}\n\n".encode()); self.wfile.flush()
        try:
            ev("message_start", message=msg); ev("content_block_start", index=0, content_block={"type": "text", "text": ""})
            for i in range(900):
                ev("content_block_delta", index=0, delta={"type": "text_delta", "text": f"word{i} " + ("\n\n" if i % 23 == 22 else "")}); time.sleep(0.05)
            ev("content_block_stop", index=0); ev("message_delta", delta={"stop_reason": "end_turn", "stop_sequence": None}, usage={"output_tokens": 900}); ev("message_stop")
        except BrokenPipeError: pass
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H); print(s.server_port, flush=True); s.serve_forever()
