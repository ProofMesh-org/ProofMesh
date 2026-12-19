"""Tests for the E3 pinned VaughanHeathBrownKitCore consumer evidence harness."""

from __future__ import annotations

import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]


def _load_harness():
    spec = importlib.util.spec_from_file_location(
        "e3_vaughan_consumer_under_test", ROOT / "scripts" / "e3_vaughan_consumer.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


e3 = _load_harness()


class TestE3VaughanManifest(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = e3.load_manifest()

    def test_manifest_pins_one_importable_snapshot_entry(self) -> None:
        entry = e3.snapshot_entry(self.manifest)
        self.assertEqual(entry["id"], self.manifest["entry_id"])
        self.assertEqual(entry["import"], self.manifest["module"])
        self.assertEqual(entry["path"], self.manifest["source_path"])
        self.assertTrue(entry["unconditional"])
        self.assertFalse(entry["assumes_grh"])
        self.assertEqual(entry["kind"], "kit")

    def test_snapshot_binding_rejects_other_mathlib_revision(self) -> None:
        changed = copy.deepcopy(self.manifest)
        changed["mathlib_revision"] = "0" * 40
        with self.assertRaises(e3.E3VerificationError):
            e3.snapshot_entry(changed)

    def test_consumer_fixture_matches_hash_and_site_guard(self) -> None:
        rel, source = e3.consumer_source(self.manifest)
        self.assertEqual(rel, "tests/fixtures/e3/VaughanConsumer.lean")
        report = e3.main_site_format_report(self.manifest, source)
        self.assertTrue(report["accepted"], report["errors"])
        self.assertEqual(report["theorem_count"], 2)
        self.assertEqual(report["imports"], self.manifest["consumer"]["allowed_imports"])

    def test_site_guard_rejects_an_unsafe_consumer(self) -> None:
        _, source = e3.consumer_source(self.manifest)
        report = e3.main_site_format_report(
            self.manifest, source.replace("vaughan_identity U V", "sorry")
        )
        self.assertFalse(report["accepted"])


class TestE3AxiomAudit(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = e3.load_manifest()
        self.standard = self.manifest["allowed_axioms"]

    def test_parse_two_axiom_lines_and_reject_duplicates(self) -> None:
        output = (
            "'A.one' depends on axioms: [propext, Classical.choice, Quot.sound]\n"
            "A.two depends on axioms: [propext]\n"
        )
        parsed = e3.parse_axiom_output(output)
        self.assertEqual(parsed["A.one"], self.standard)
        self.assertEqual(parsed["A.two"], ["propext"])
        with self.assertRaises(e3.E3VerificationError):
            e3.parse_axiom_output(output + "A.two depends on axioms: []\n")

    def test_validate_axioms_rejects_extra_axiom_and_missing_name(self) -> None:
        names = self.manifest["consumer"]["theorems"]
        good = {name: list(self.standard) for name in names}
        self.assertEqual(e3.validate_axioms(good, names, self.standard), good)

        with_extra = copy.deepcopy(good)
        with_extra[names[0]].append("sorryAx")
        with self.assertRaises(e3.E3VerificationError):
            e3.validate_axioms(with_extra, names, self.standard)

        with self.assertRaises(e3.E3VerificationError):
            e3.validate_axioms({names[0]: list(self.standard)}, names, self.standard)

    def test_audit_source_only_appends_print_commands(self) -> None:
        source = "theorem sample : True := by trivial\n"
        audited = e3.audit_source(source, ["A.one", "A.two"])
        self.assertTrue(audited.startswith(source + "\n"))
        self.assertTrue(audited.endswith("#print axioms A.one\n#print axioms A.two\n"))

    @unittest.skipUnless(
        os.environ.get("PROOFMESH_E3_MATHLIB_PROJECT"),
        "set PROOFMESH_E3_MATHLIB_PROJECT to a built Lean 4.36.0 checkout for the real audit",
    )
    def test_real_pinned_lean_consumer(self) -> None:
        project = Path(os.environ["PROOFMESH_E3_MATHLIB_PROJECT"])
        source_file = os.environ.get("PROOFMESH_E3_TOOLKIT_SOURCE")
        main_site = os.environ.get("PROOFMESH_E3_MAIN_SITE_REPO")
        receipt = e3.verify(
            self.manifest,
            project,
            source_file=Path(source_file) if source_file else None,
            main_site_repo=Path(main_site) if main_site else None,
            timeout_seconds=int(os.environ.get("PROOFMESH_E3_LEAN_TIMEOUT", "1800")),
        )
        self.assertEqual(receipt["status"], "passed")
        self.assertEqual(receipt["toolchain"]["observed_version"], self.manifest["lean_version"])
        for name in self.manifest["consumer"]["theorems"]:
            self.assertLessEqual(
                set(receipt["axioms"][name]), set(self.manifest["allowed_axioms"])
            )


class TestE3Receipt(unittest.TestCase):
    def test_verify_with_fake_lake_produces_sanitized_receipt(self) -> None:
        manifest = e3.load_manifest()
        names = manifest["consumer"]["theorems"]
        calls: list[list[str]] = []

        def fake_run(argv, **kwargs):
            calls.append(list(argv))
            stdout = ""
            if "--version" in argv:
                stdout = (
                    f"Lean (version {manifest['lean_version']}, "
                    f"x86_64-test, commit {manifest['lean_commit']}, Release)\n"
                )
            elif "-o" in argv:
                Path(argv[argv.index("-o") + 1]).write_bytes(b"not-a-real-olean")
            elif str(argv[-1]).endswith("E3VaughanConsumerAudit.lean"):
                stdout = "".join(
                    f"'{name}' depends on axioms: [propext, Classical.choice, Quot.sound]\n"
                    for name in names
                )
            return subprocess.CompletedProcess(argv, 0, stdout, "")

        with tempfile.TemporaryDirectory() as tmp:
            project = Path(tmp) / "mathlib-project"
            project.mkdir()
            (project / "lean-toolchain").write_text(manifest["toolchain"] + "\n", encoding="utf-8")
            (project / "lake-manifest.json").write_text(
                json.dumps(
                    {"packages": [{"name": "mathlib", "rev": manifest["mathlib_revision"]}]}
                ),
                encoding="utf-8",
            )
            provider_bytes = b"-- synthetic offline provider\n"
            provider_file = Path(tmp) / "VaughanHeathBrownKitCore.lean"
            provider_file.write_bytes(provider_bytes)
            offline_manifest = copy.deepcopy(manifest)
            offline_manifest["source_sha256"] = hashlib.sha256(provider_bytes).hexdigest()
            with (
                mock.patch.object(e3.shutil, "which", return_value="/fake/lake"),
                mock.patch.object(
                    e3,
                    "_download_source",
                    side_effect=AssertionError("offline test must not download"),
                ),
            ):
                receipt = e3.verify(
                    offline_manifest,
                    project,
                    source_file=provider_file,
                    runner=fake_run,
                )
            serialized = json.dumps(receipt, ensure_ascii=False)
            self.assertEqual(receipt["status"], "passed")
            self.assertEqual(len(calls), 4)
            self.assertEqual(receipt["commands"][0]["argv"][0], "lake")
            self.assertIn("-DwarningAsError=true", calls[3])
            self.assertTrue(calls[1][calls[1].index("-R") + 1].endswith("lean"))
            self.assertNotIn(str(project), serialized)
            self.assertNotIn(str(ROOT), serialized)
            self.assertEqual(receipt["axioms"], {name: manifest["allowed_axioms"] for name in names})
            self.assertTrue(receipt["main_site_format"]["local_guard"]["accepted"])

    def test_hardening_rejects_traversal_bad_module_and_unexpected_audit_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for bad in ("../escape", "/etc/passwd", "a/../../b", ""):
                with self.assertRaises(e3.E3VerificationError):
                    e3._safe_rel_path(root, bad, "test")
        bad_manifest = copy.deepcopy(e3.load_manifest())
        bad_manifest["module"] = "Bad;Module"
        with self.assertRaises(e3.E3VerificationError):
            e3.snapshot_entry(bad_manifest)
        empty_thms = copy.deepcopy(e3.load_manifest())
        empty_thms["consumer"]["theorems"] = []
        with self.assertRaises(e3.E3VerificationError):
            e3.snapshot_entry(empty_thms)
        with self.assertRaises(e3.E3VerificationError):
            e3.validate_axioms({}, [], ["propext"])
        wrapped = (
            "'_root_.A.one' depends on axioms: [\n"
            "  propext,\n"
            "  Classical.choice\n"
            "]\n"
            "A.two does not depend on any axioms\n"
        )
        self.assertEqual(
            e3.parse_axiom_output(wrapped),
            {"A.one": ["propext", "Classical.choice"], "A.two": []},
        )
        with self.assertRaises(e3.E3VerificationError):
            e3.parse_axiom_output(wrapped + "warning: stray output\n")


if __name__ == "__main__":
    unittest.main()
