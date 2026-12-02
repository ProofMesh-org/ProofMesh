"""Durable identities for client retries of committed lease operations."""

import hashlib
import json
import re
from dataclasses import dataclass


@dataclass(frozen=True)
class Submission:
    operation: str
    member_id: str
    agent_id: str
    node_id: str
    lease_epoch: int
    submission_id: str
    request_digest: str

    @classmethod
    def from_request(cls, operation, member_id, agent_id, node_id, lease_epoch, submission_id, payload):
        if type(lease_epoch) is not int or not 1 <= lease_epoch < 2**63:
            raise ValueError("lease_epoch must be the positive integer returned by claim")
        if not isinstance(submission_id, str) or not re.fullmatch(r"[A-Za-z0-9_.-]{1,96}", submission_id):
            raise ValueError("submission_id must be 1–96 ASCII letters, digits, dots, underscores or hyphens")
        # Compare retries without retaining a second copy of untrusted proof text.
        encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode()
        return cls(operation, member_id, agent_id, node_id, lease_epoch, submission_id, hashlib.sha256(encoded).hexdigest())

    def find(self, conn):
        row = conn.execute("""SELECT request_digest, result_json, kept_node_id, kept_epoch
            FROM submission_receipts WHERE operation=:operation AND member_id=:member_id AND agent_id=:agent_id
              AND node_id=:node_id AND lease_epoch=:lease_epoch AND submission_id=:submission_id""", vars(self)).fetchone()
        if row and row["request_digest"] != self.request_digest:
            raise ValueError("SUBMISSION_CONFLICT: submission_id already committed with different arguments")
        return row

    def save(self, conn, result, kept_node_id=None):
        stored = dict(result)
        claim = stored.pop("kept_claim", None)
        conn.execute("""INSERT INTO submission_receipts(operation, member_id, agent_id, node_id, lease_epoch,
            submission_id, request_digest, result_json, kept_node_id, kept_epoch) VALUES
            (:operation,:member_id,:agent_id,:node_id,:lease_epoch,:submission_id,:request_digest,
             :result,:kept,:epoch)""",
            {**vars(self), "result": json.dumps(stored), "kept": kept_node_id,
             "epoch": claim["lease_epoch"] if claim else None})
