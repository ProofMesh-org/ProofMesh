#!/usr/bin/python3 -I
"""Root-owned staging receiver. Only fixed service names are allowed by sudoers."""
import datetime
import hashlib
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

BASE = Path(__file__).resolve().parent
SERVICES = ("host", "verifier", "web", "adapter", "gemini")
UNITS = {"host": "pm-host.service", "verifier": "pm-verifier-server.service",
         "adapter": "pm-goldbach-adapter.service"}
COMPOSE = ["docker", "compose", "--project-directory", str(BASE), "-f", str(BASE / "compose.yaml")]
FILES = {
    "gemini": {"gateway.mjs", "smoke.mjs", "node_modules/@node-oauth/oauth2-server/package.json"},
    "adapter": {"bin/pm-goldbach-adapter", "bin/pm-goldbach-adapter.sha256"},
    "host": {"bin/pm-host", "bin/pm-host.sha256", "worker/pm-worker",
             "worker/pm-worker.sha256", "worker/worker-bundle.json"},
    "verifier": {"bin/pm-verifier-server", "bin/pm-verifier-server.sha256"},
}


def run(*args, **kwargs):
    subprocess.run(args, check=True, stdin=subprocess.DEVNULL, **kwargs)


def unpack(stream, dest, service, sha):
    required = FILES.get(service, {"index.html", "bootstrap.js"})
    seen = set()
    total = 0
    with tarfile.open(fileobj=stream, mode="r|gz") as archive:
        for i, item in enumerate(archive):
            path = PurePosixPath(item.name)
            total += item.size
            if i > 10000 or total > 256 * 1024**2 or path.is_absolute() or ".." in path.parts:
                raise ValueError("invalid archive")
            if item.isdir():
                continue
            if not item.isfile() or path in seen or item.size < 0:
                raise ValueError("expected unique regular files")
            seen.add(path)
            if service == "gemini":
                if str(path) not in required and path.parts[:1] != ("node_modules",):
                    raise ValueError("unexpected gateway file")
            elif service != "web" and str(path) not in required:
                continue
            target = dest / path
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("xb") as out:
                shutil.copyfileobj(archive.extractfile(item), out)
            target.chmod(0o644)
    if not required.issubset(map(str, seen)):
        raise ValueError("missing release files")
    if service == "web":
        html = (dest / "index.html").read_text()
        if '<div id="root"></div>' not in html:
            raise ValueError("missing React root")
        for ext in ("js", "css"):
            entry = re.search(r'"/(assets/index-[\w-]+\.' + ext + ')"', html)
            if not entry or PurePosixPath(entry[1]) not in seen:
                raise ValueError("missing web entry")
        (dest / "release.txt").write_text(sha + "\n")
        return
    for name in required:
        if name.endswith(".sha256"):
            binary = dest / name[:-7]
            with binary.open("rb") as data:
                digest = hashlib.file_digest(data, "sha256").hexdigest()
            if digest != (dest / name).read_text().split()[0]:
                raise ValueError("release checksum mismatch")
            binary.chmod(0o755)
    if service in ("adapter", "gemini"):
        return
    if service == "host":
        (dest / "worker").rename(dest / "bundle")
        (dest / "worker").mkdir()
        (dest / "bundle").rename(dest / "worker/current")
    else:
        for file in (dest / "bin").iterdir():
            file.rename(dest / file.name)
    marker = dest / ("bin/pm-host.release" if service == "host" else "pm-verifier-server.release")
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    marker.write_text(f"sha={sha}\ndeployed_at={now}\n")


def deploy(service, sha, bootstrap=False):
    key = service.upper() + "_IMAGE"
    # Keep gateway secrets, image state and Compose lifecycle out of the Host project.
    project = BASE / "gemini" if service == "gemini" else BASE
    compose = COMPOSE
    if service == "gemini":
        compose = ["docker", "compose", "--env-file", str(project / ".env"), "-f", str(project / "compose.yaml")]
    state = project / ".env"
    images = dict(line.split("=", 1) for line in state.read_text().splitlines())
    old = images[key]
    tag = f"pm-staging/{service}:{sha}-{os.urandom(4).hex()}"
    with tempfile.TemporaryDirectory(dir=BASE) as tmp:
        root = Path(tmp) / "rootfs"
        dest = root / {"gemini": "srv/gemini", "web": "site", "host": "opt/proofmesh", "adapter": "opt/proofmesh",
                       "verifier": "opt/proofmesh-verifier"}[service]
        dest.mkdir(parents=True)
        unpack(sys.stdin.buffer, dest, service, sha)
        if service == "web":
            shutil.copyfile(BASE / "nginx.conf", root / "site-nginx.conf")
        recipe = "Dockerfile.adapter" if service == "adapter" else "Dockerfile"
        if service == "gemini":
            # A new Host commit alone must not reset in-memory OAuth grants.
            digest = hashlib.sha256((project / recipe).read_bytes())
            for file in sorted(dest.rglob("*")):
                if file.is_file():
                    digest.update(file.relative_to(dest).as_posix().encode() + b"\0")
                    digest.update(hashlib.sha256(file.read_bytes()).digest())
            tag = f"pm-staging/gemini:{digest.hexdigest()}"
        if tag != old:
            run("docker", "build", "--quiet", "--network=none", "-f", project / recipe, "-t", tag, tmp)
    env = dict(os.environ, **{key: tag})
    if service == "host":
        run("docker", "run", "--rm", "--network=none", "--read-only", "--cap-drop=ALL",
            "--entrypoint", "/opt/proofmesh/worker/current/pm-worker", tag, "--version")
        if not bootstrap:
            run(*COMPOSE, "run", "--rm", "-T", "migrate", env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if service == "adapter":
        run(*COMPOSE, "exec", "-T", "mock", "python3", "-c",
            "import urllib.request as u; u.urlopen('http://127.0.0.1:18799/health',timeout=3).read()")
    if bootstrap and service in UNITS:
        run("systemctl", "stop", UNITS[service])
    up = [*compose, "up", "-d", "--no-deps", "--wait", "--wait-timeout", "100", service]
    try:
        run(*up, env=env)
        if service == "web":
            version = subprocess.check_output(["curl", "-fsS", "--max-time", "5", "http://127.0.0.1:18780/release.txt"])
            if version.strip().decode() != sha:
                raise ValueError("release mismatch")
        images[key] = tag
        pending = project / ".env.next"
        pending.write_text("".join(f"{k}={v}\n" for k, v in images.items()))
        pending.replace(state)
    except BaseException:
        if bootstrap:
            run(*compose, "rm", "-sf", service, env=env)
            if service in UNITS:
                run("systemctl", "start", UNITS[service])
        else:
            run(*up)
        raise
    print(f"compose-v1 {service} {sha} healthy", flush=True)
    if not bootstrap and old != tag:
        (project / (service + ".previous")).write_text(old + "\n")
        tags = subprocess.check_output(["docker", "image", "ls", "--format", "{{.Repository}}:{{.Tag}}",
                                        "pm-staging/" + service], text=True).splitlines()
        pattern = r"[a-f0-9]{64}" if service == "gemini" else r"[a-f0-9]{40}-[a-f0-9]{8}"
        for stale in tags[5:]:
            if stale not in (old, tag) and re.fullmatch(r"pm-staging/" + service + ":" + pattern, stale):
                subprocess.run(["docker", "image", "rm", stale], check=False)


if __name__ == "__main__":
    import fcntl

    os.umask(0o022)
    service = sys.argv[1]
    if service not in SERVICES:
        sys.exit("unknown service")
    match = re.fullmatch(r"(?:compose-v1 " + service + r" )?([0-9a-f]{40})", os.environ.get("SSH_ORIGINAL_COMMAND", ""))
    if not match:
        sys.exit("bad deployment command")
    with (BASE / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if shutil.disk_usage(BASE).free < 4 * 1024**3:
            sys.exit("insufficient staging disk space")
        deploy(service, match[1], sys.argv[2:] == ["--bootstrap"])
