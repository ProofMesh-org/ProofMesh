"""External Web and Client releases use an API-only Host on the same origin."""

import pytest

from suite_helpers import mock_service
from test_v02_ops import team_server
from test_v23_invites_and_hot_tokens import request


@pytest.mark.parametrize("protected", [False, True])
def test_web_bootstrap_and_external_routes(tmp_path, monkeypatch, protected):
    for name in ("PROOFMESH_GITHUB_CLIENT_ID", "PROOFMESH_GITHUB_CLIENT_SECRET",
                 "PROOFMESH_ORIGIN", "PROOFMESH_PUBLIC_DASHBOARD"):
        monkeypatch.delenv(name, raising=False)
    with mock_service(tmp_path / "host.db") as service, team_server(
            service, token="test-operator" if protected else None) as base:
        status, config = request(base, "/api/web/bootstrap")
        assert status == 200
        assert config == {
            "github_login": False, "installer_origin": None,
            "remote_verifier": False, "public_dashboard": True, "public_metacognition": False,
            "tokenless_workbench": not protected, "admin_credential_configured": protected,
        }
        assert request(base, "/api/tasks")[0] == (401 if protected else 200)
        for path in ("/", "/live", "/status", "/admin", "/join", "/join/form",
                     "/auth/github/account", "/static/workbench/katex.min.js",
                     "/install.sh", "/install.ps1", "/client.pyz", "/client.pyz.sha256"):
            assert request(base, path) == (404, {"error": "not found"})

def test_private_site_can_bootstrap_github_login(tmp_path, monkeypatch):
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_ID", "test-id")
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_SECRET", "test-secret")
    monkeypatch.setenv("PROOFMESH_ORIGIN", "https://proofmesh.example")
    with mock_service(tmp_path / "host.db") as service, team_server(
            service, public_dashboard=False, token="test-admin") as base:
        status, data = request(base, "/api/web/bootstrap")
        assert status == 200 and data["github_login"]
        assert data["installer_origin"] == "https://proofmesh.example"
        assert not data["public_dashboard"] and not data["tokenless_workbench"]
        assert request(base, "/auth/github/session") == (200, {"login": None, "bound": False})
        assert request(base, "/auth/github/account")[0] == 404
        assert request(base, "/api/cluster/live")[0] == 401
