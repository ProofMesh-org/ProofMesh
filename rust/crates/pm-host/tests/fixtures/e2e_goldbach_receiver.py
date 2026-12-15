"""Local cross-repo fixture: real goldbach-web receiver over HTTP + sqlite."""
import json, sqlite3, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

repo = Path(sys.argv[1])
db_path = sys.argv[2]
port_file = sys.argv[3]
secret = sys.argv[4]
sys.path.insert(0, str(repo))
sys.path.insert(0, str(repo / "deploy"))
from deploy import credit_points, proofmesh_receiver as receiver  # noqa: E402

conn = credit_points.open_verdicts(db_path)
conn.executescript(
    """
    CREATE TABLE IF NOT EXISTS goldbach_leases (
        run_id INTEGER, gap TEXT, target TEXT, kernel_verified_at INTEGER,
        finished_at INTEGER, kind TEXT, verdict TEXT, reward_pool_id INTEGER,
        github_uid INTEGER, points INTEGER, receipt_id TEXT
    );
    CREATE TABLE IF NOT EXISTS goldbach_resolution_targets (gap TEXT);
    """
)
conn.execute(
    "INSERT INTO goldbach_leases (run_id, gap, kind, verdict, github_uid, points, receipt_id)"
    " VALUES (42, 'L-g1', 'proof', 'ACCEPTED', 101, 100, 'sub-1')"
)
conn.commit()
receiver.provision_signing_key(conn, 101, int(time.time()), secret=secret)
conn.close()

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def _reply(self, code, payload):
        raw = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def do_POST(self):
        size = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(size)
        if self.path != "/api/internal/proofmesh/distributions":
            return self._reply(404, {"error": "not_found"})
        db = credit_points.open_verdicts(db_path)
        db.row_factory = sqlite3.Row
        try:
            uid = int(self.headers.get("X-PM-Uid", ""))
            key = receiver.lookup_signing_secret(db, uid)
            if key is None or not receiver.verify_signature(
                key, "POST", "/api/internal/proofmesh/distributions",
                self.headers.get("X-PM-Time", ""), raw,
                self.headers.get("X-PM-Signature", ""),
            ):
                return self._reply(401, {"error": "bad_signature"})
            batch = receiver.parse_batch(json.loads(raw.decode("utf-8")))
            status, awards = receiver.claim_batch(db, batch, raw, int(time.time()), uid)
            if status == "posted":
                return self._reply(200, {"status": "posted",
                    "awards": [{"uid": u, "points": p} for u, p in awards]})
            return self._reply(200, {"status": status, "awards": []})
        except Exception as exc:  # noqa: BLE001
            return self._reply(500, {"error": str(exc)})
        finally:
            db.close()

server = HTTPServer(("127.0.0.1", 0), Handler)
Path(port_file).write_text(str(server.server_port))
server.serve_forever()
