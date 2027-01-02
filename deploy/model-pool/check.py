"""Exercise the deployed Caddy rules with loopback-only synthetic model replicas."""
import concurrent.futures
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

HERE = Path(__file__).resolve().parent
COMPOSE = (HERE.parents[1] / "docker-compose.model-pool.yml").read_text()
IMAGE = re.search(r"image: (\S+)", COMPOSE)[1]
RULES = (HERE / "Caddyfile").read_text()
ROLES = re.findall(r":(91\d\d) \{\s+import pool \{\$(\w+)_UPSTREAMS:", RULES)


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True).strip()


def check():
    assert len(ROLES) == (5 if "EMBEDDING_UPSTREAMS" in COMPOSE else 2)
    args = []
    config = RULES
    for port, role in ROLES:
        a, b = int(port) + 100, int(port) + 200
        args += ["-p", "127.0.0.1::" + port, "-e",
                 f"{role}_UPSTREAMS=http://127.0.0.1:{a} http://127.0.0.1:{b}"]
        for replica, addr in [("A", a), ("B", b)]:
            config += f"""
:{addr} {{
    @denied not header Authorization "Bearer synthetic"
    respond @denied "missing auth" 401
    respond /overload "{role}-{replica}" 429
    respond /v1/test "{role}-{replica}" 200
    respond "wrong path" 404
}}
"""
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "Caddyfile"
        path.write_text(config)
        cid = docker("run", "-d", "--rm", "--read-only", "--cap-drop=ALL",
                     "--tmpfs", "/config", "--tmpfs", "/data", "--tmpfs", "/tmp",
                     "-v", f"{path}:/etc/caddy/Caddyfile:ro", *args, IMAGE)
        try:
            ports = json.loads(docker("inspect", "-f", "{{json .NetworkSettings.Ports}}", cid))
            for port, role in ROLES:
                base = "http://127.0.0.1:" + ports[port + "/tcp"][0]["HostPort"]

                def request(path="/v1/test"):
                    req = urllib.request.Request(base + path, data=b"{}", headers={
                        "Authorization": "Bearer synthetic", "Content-Type": "application/json"})
                    try:
                        with urllib.request.urlopen(req, timeout=5) as response:
                            return response.status, response.read().decode()
                    except urllib.error.HTTPError as exc:
                        return exc.code, exc.read().decode()

                for attempt in range(30):
                    try:
                        first = request()
                        break
                    except (OSError, urllib.error.URLError):
                        if attempt == 29:
                            raise
                        time.sleep(0.1)
                second = request()
                assert {first, second} == {(200, role + "-A"), (200, role + "-B")}
                assert request() == first and request() == second
                with concurrent.futures.ThreadPoolExecutor(8) as executor:
                    results = list(executor.map(request, ["/v1/test"] * 24))
                assert results.count(first) == results.count(second) == 12, results
                assert request("/overload") == (429, first[1])
                assert all(request() == second for _ in range(4))
                print(role, "round robin, parallel 12+12, 429 isolation OK")
        finally:
            docker("stop", "-t", "1", cid)


if __name__ == "__main__":
    check()
