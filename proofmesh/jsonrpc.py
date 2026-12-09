"""Stdlib-only JSON-RPC primitives shared by remote and local transports.

Kept free of business imports so the stdio proxy can build remote replies
without loading the database, service, verifier or Host runtime.
"""

from urllib.request import HTTPRedirectHandler

HOST_UPGRADE_MESSAGE = "Host upgrade in progress"
MAINTENANCE_ERROR = "host_maintenance"
MAINTENANCE_MESSAGE = "Host is under maintenance."


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def error(rpc_id, code, message):
    return {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": code, "message": message}}
