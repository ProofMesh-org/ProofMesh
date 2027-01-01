import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import subprocess

if __package__:
    from . import receive
else:
    import receive


def archive(files):
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as tar:
        for path, data in files.items():
            item = tarfile.TarInfo(path)
            item.size = len(data)
            tar.addfile(item, io.BytesIO(data))
    stream.seek(0)
    return stream


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dest = Path(tmp.name)

    def test_host_bundle(self):
        files = {"worker/worker-bundle.json": b"{}"}
        for name in ["bin/pm-host", "worker/pm-worker"]:
            files[name] = b"exe"
            files[name + ".sha256"] = hashlib.sha256(b"exe").hexdigest().encode()
        receive.unpack(archive(files), self.dest, "host", "a" * 40)
        self.assertTrue((self.dest / "worker/current/pm-worker").is_file())
        self.assertIn("a" * 40, (self.dest / "bin/pm-host.release").read_text())

    def test_checksum(self):
        files = {"bin/pm-verifier-server": b"x", "bin/pm-verifier-server.sha256": b"wrong"}
        with self.assertRaisesRegex(ValueError, "checksum"):
            receive.unpack(archive(files), self.dest, "verifier", "a" * 40)

    def test_adapter_only_installs_checked_binary(self):
        binary = "bin/pm-goldbach-adapter"
        files = {binary: b"adapter",
                 binary + ".sha256": hashlib.sha256(b"adapter").hexdigest().encode(),
                 "goldbach-staging-cli": b"ignored"}
        receive.unpack(archive(files), self.dest, "adapter", "d" * 40)
        self.assertEqual((self.dest / binary).read_bytes(), b"adapter")
        self.assertFalse((self.dest / "goldbach-staging-cli").exists())
        self.assertFalse((self.dest / "pm-verifier-server.release").exists())

    def test_gateway_accepts_runtime_only(self):
        files = {path: b"test" for path in receive.FILES["gemini"]}
        files["node_modules/example/index.js"] = b"test"
        receive.unpack(archive(files), self.dest, "gemini", "a" * 40)
        self.assertTrue((self.dest / "node_modules/example/index.js").is_file())
        with self.assertRaisesRegex(ValueError, "unexpected gateway file"):
            receive.unpack(archive({"Dockerfile": b"FROM scratch"}), self.dest, "gemini", "a" * 40)

    def test_web(self):
        files = {"index.html": b'<div id="root"></div>"/assets/index-X.js" "/assets/index-Y.css"',
                 "bootstrap.js": b"", "assets/index-X.js": b"", "assets/index-Y.css": b""}
        receive.unpack(archive(files), self.dest, "web", "b" * 40)
        self.assertEqual((self.dest / "release.txt").read_text().strip(), "b" * 40)

    def test_failed_switch_reapplies_old_image(self):
        state = self.dest / ".env"
        state.write_text("VERIFIER_IMAGE=old\n")
        failure = subprocess.CalledProcessError(1, "compose")
        with patch.object(receive, "BASE", self.dest), patch.object(receive, "unpack"), \
                patch.object(receive, "run", side_effect=[None, failure, None]) as run, \
                patch.object(receive.sys, "stdin"):
            with self.assertRaises(subprocess.CalledProcessError):
                receive.deploy("verifier", "c" * 40)
            self.assertEqual(run.call_args_list[1].args, run.call_args_list[2].args)
            self.assertNotIn("env", run.call_args_list[2].kwargs)
            self.assertEqual(state.read_text(), "VERIFIER_IMAGE=old\n")


if __name__ == "__main__":
    unittest.main()
