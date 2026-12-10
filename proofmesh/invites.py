"""Durable invite issuance, redemption and bearer identities."""

import hashlib
import hmac
import json
import os
import re
import secrets
import sys
import time
import unicodedata
from pathlib import Path


def clean_peer_text(value):
    return "".join(c for c in value if c in "\n\t" or unicodedata.category(c) not in ("Cc", "Cf"))


def string(value, name, limit=160, *, empty=False):
    if not isinstance(value, str) or (not empty and not value.strip()) or len(value.encode()) > limit:
        raise ValueError(f"invalid {name} (maximum {limit} bytes)")
    return value


def member_identifier(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,31}", value.strip(), re.ASCII):
        raise ValueError("invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)")
    return value.strip()


VERIFIER_ROLES = {"verifier", "trusted_verifier", "draft_verifier"}
INVITE_ROLES = {"prover", "planner"}


def resolve_redeemed_roles(invite_role, requested_roles=None):
    if requested_roles is None:
        return invite_role, [invite_role]
    if not isinstance(requested_roles, (list, tuple)) or not requested_roles or any(
            not isinstance(r, str) for r in requested_roles):
        raise ValueError("roles must be a non-empty list of role names")
    picked = set(requested_roles)
    if invite_role == "planner":
        # trusted_verifier is an explicit admin grant, so an invite can only mint a draft verifier.
        allowed = {"planner", "prover", "verifier"}
        unknown = picked - allowed
        if unknown:
            if unknown & {"admin", "draft_verifier", "trusted_verifier"}:
                raise PermissionError("invite does not grant requested role")
            raise ValueError("invalid requested role")
        primary = "planner" if "planner" in picked else ("prover" if "prover" in picked else None)
        verifier = "draft_verifier" if "verifier" in picked else None
    else:
        allowed = {"prover", "verifier", "draft_verifier"}
        unknown = picked - allowed
        if unknown:
            if unknown & {"planner", "admin", "trusted_verifier"}:
                raise PermissionError("invite does not grant requested role")
            raise ValueError("invalid requested role")
        primary = "prover" if "prover" in picked else None
        verifier = "draft_verifier" if (picked & {"verifier", "draft_verifier"}) else None
    issued = [r for r in (primary, verifier) if r]
    if not issued:
        raise ValueError("select at least one role")
    return issued[0], sorted(issued)


def member_roles(identity):
    roles = identity.get("roles", [identity.get("role")])
    if (not isinstance(roles, list) or not roles
            or any(role not in {"prover", "planner", "admin", *VERIFIER_ROLES} for role in roles)):
        raise ValueError("invalid member roles")
    roles = frozenset(roles)
    primary = roles - VERIFIER_ROLES
    if len(roles & VERIFIER_ROLES) > 1:
        raise ValueError("conflicting verifier roles")
    if len(primary) > 1:
        raise ValueError("conflicting primary roles")
    role = next(iter(primary or roles))
    if "role" in identity and identity["role"] != role:
        raise ValueError("role must match the primary role")
    return role, roles


# Public snapshots can contain user-supplied labels. Both formats have fixed lengths.
SECRET_PATTERN = re.compile(r"pmi_[A-Za-z0-9_-]{24}|(?:pm_device_|pm_setup_|pm_recovery_|pm_web_|pm_agent_|pmx?_)[A-Za-z0-9_-]{43}")


def static_token_map(path):
    if not path:
        raw = os.getenv("PROOFMESH_TOKENS")
    else:
        candidate = Path(path)
        with candidate.open("rb") as stream:
            if sys.platform != "win32" and os.fstat(stream.fileno()).st_mode & 0o077:
                raise ValueError(f"token file is group/world accessible; run chmod 600 {candidate}")
            raw = stream.read().decode("utf-8")
    if raw is None:
        return None
    tokens = json.loads(raw)
    if not isinstance(tokens, dict):
        raise ValueError("expected token map")
    return tokens


def credential_pattern(static_keys):
    literals = [re.escape(key) for key in sorted(filter(None, static_keys), key=len, reverse=True)]
    return re.compile("|".join([*literals, SECRET_PATTERN.pattern]))


INVITE_FIELDS = ("invite_id, code_hint, role, roles, max_uses, uses_count, expires_at, "
                 "created_by, created_at, revoked_at, note")
TOKEN_FIELDS = ("token_id, token_hint, member_id, role, roles, invite_id, "
                "created_at, revoked_at, last_used_at")


def digest(secret):
    return hashlib.sha256(secret.encode("utf-8")).hexdigest()


def hint(secret):
    return secret[:6] + "…" + secret[-4:]


def metadata(row, now):
    item = dict(row)
    item["roles"] = json.loads(item["roles"])
    item["active"] = item["revoked_at"] is None
    if "max_uses" in item:
        item["active"] &= (item["uses_count"] < item["max_uses"]
                           and (item["expires_at"] is None or item["expires_at"] > now))
    else:
        item["source"] = "dynamic"
    return item


class InviteService:
    def check_submission_credentials(self, payload):
        """Keep credentials accidentally pasted into proof text or worker metadata out of the blackboard."""
        values = [payload]
        while values:
            value = values.pop()
            if isinstance(value, dict):
                values.extend(value.keys())
                values.extend(value.values())
            elif isinstance(value, (list, tuple)):
                values.extend(value)
            elif isinstance(value, str) and (SECRET_PATTERN.search(value) or
                    (self.host_credential_pattern and self.host_credential_pattern.search(value))):
                raise ValueError("submitted data contains a ProofMesh credential")

    def create_invite(self, *, role="prover", roles=None, max_uses=1, expires_hours=48, note="", created_by=None):
        identity = {"role": role}
        if roles is not None:
            identity["roles"] = roles
        role, roles = member_roles(identity)
        if role not in INVITE_ROLES or roles != {role} or len(identity.get("roles", [role])) != 1:
            raise ValueError("invites require a single prover or planner role")
        if type(max_uses) is not int or not 1 <= max_uses <= 1000:
            raise ValueError("max_uses must be an integer from 1 to 1000")
        if expires_hours is not None and (type(expires_hours) not in (int, float) or not 0.01 <= expires_hours <= 720):
            raise ValueError("expires_hours must be between 0.01 and 720")
        note = clean_peer_text(string(note, "note", 240, empty=True))
        if SECRET_PATTERN.search(note) or (created_by and SECRET_PATTERN.search(created_by)):
            raise ValueError("invite metadata cannot contain credentials")
        code = "pmi_" + secrets.token_urlsafe(18)
        invite_id = "inv_" + secrets.token_hex(6)
        now = time.time()
        expiry = None if expires_hours is None else now + expires_hours * 3600
        with self.db.transaction() as conn:
            conn.execute("""INSERT INTO invite_codes
                (invite_id,code_hash,code_hint,role,roles,max_uses,expires_at,created_by,created_at,note)
                VALUES(?,?,?,?,?,?,?,?,?,?)""", (invite_id, digest(code), hint(code), role, json.dumps(sorted(roles)),
                                                 max_uses, expiry, created_by, now, note))
            row = conn.execute(f"SELECT {INVITE_FIELDS} FROM invite_codes WHERE invite_id=?", (invite_id,)).fetchone()
            return dict(metadata(row, now), code=code)

    def list_invites(self):
        with self.db.transaction(write=False) as conn:
            now = time.time()
            return [metadata(row, now) for row in conn.execute(
                f"SELECT {INVITE_FIELDS} FROM invite_codes ORDER BY created_at DESC, invite_id")]

    def _revoke(self, table, fields, id_column, identifier):
        with self.db.transaction() as conn:
            now = time.time()
            conn.execute(f"UPDATE {table} SET revoked_at=COALESCE(revoked_at,?) WHERE {id_column}=?", (now, identifier))
            row = conn.execute(f"SELECT {fields} FROM {table} WHERE {id_column}=?", (identifier,)).fetchone()
            if row is None:
                raise KeyError(identifier)
            return metadata(row, now)

    def revoke_invite(self, invite_id):
        return self._revoke("invite_codes", INVITE_FIELDS, "invite_id", invite_id)

    def _consume_invite(self, conn, code, member_id, roles, reserved_members):
        if not isinstance(code, str) or not code.strip():
            raise ValueError("a non-empty invite code is required")
        member_id = member_identifier(member_id)
        if SECRET_PATTERN.search(member_id):
            raise ValueError("member_id cannot contain credentials")
        now = time.time()
        row = conn.execute("""SELECT invite_id,role,roles,created_by FROM invite_codes WHERE code_hash=?
            AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?) AND uses_count<max_uses""",
                           (digest(code.strip()), now)).fetchone()
        if row is None:
            raise PermissionError("invalid, expired, or exhausted invite code")
        if row["role"] not in INVITE_ROLES or json.loads(row["roles"]) != [row["role"]]:
            raise PermissionError("invite role is no longer available")
        issued_role, issued_roles = resolve_redeemed_roles(row["role"], roles)
        if member_id.lower() in {m.lower() for m in reserved_members} or conn.execute(
                """SELECT 1 FROM member_tokens WHERE LOWER(member_id)=LOWER(?)
                   UNION ALL SELECT 1 FROM github_members WHERE LOWER(member_id)=LOWER(?)
                   UNION ALL SELECT 1 FROM tasks WHERE LOWER(owner_planner)=LOWER(?)
                   UNION ALL SELECT 1 FROM tasks, pm_json_each(tasks.co_planners) AS co
                             WHERE LOWER(co.value)=LOWER(?) LIMIT 1""", (member_id, member_id, member_id, member_id)).fetchone():
            raise FileExistsError("member_id is already registered")
        conn.execute("UPDATE invite_codes SET uses_count=uses_count+1 WHERE invite_id=? AND uses_count<max_uses",
                     (row["invite_id"],))
        return member_id, row, issued_role, issued_roles

    def redeem_invite(self, code, member_id, *, roles=None, reserved_members=()):
        with self.db.transaction() as conn:
            if conn.execute("SELECT 1 FROM github_policy WHERE legacy_deadline IS NOT NULL").fetchone():
                raise PermissionError("use GitHub login to redeem this invitation")
            member_id, row, issued_role, issued_roles = self._consume_invite(conn, code, member_id, roles, reserved_members)
            now = time.time()
            token_id = "tok_" + secrets.token_hex(6)
            token = "pm_" + secrets.token_urlsafe(32)
            token_hint = hint(token)
            conn.execute("""INSERT INTO member_tokens
                (token_id,token_hash,token_hint,member_id,role,roles,invite_id,created_by,created_at)
                VALUES(?,?,?,?,?,?,?,?,?)""", (token_id, digest(token), token_hint, member_id, issued_role,
                                              json.dumps(issued_roles), row["invite_id"], row["created_by"], now))
            return dict(ok=True, token=token, token_id=token_id, token_hint=token_hint, member_id=member_id,
                        role=issued_role, roles=issued_roles, invite_id=row["invite_id"],
                        trusted_verifier="trusted_verifier" in issued_roles,
                        notice="This token is shown only once. Save it in PROOFMESH_TOKEN.")

    def authenticate_dynamic_token(self, secret, *, touch=True):
        hashed = digest(secret)
        with self.db.transaction(write=False) as conn:
            row = conn.execute("""SELECT token_hash,member_id,role,roles,last_used_at FROM member_tokens
                               WHERE token_hash=? AND revoked_at IS NULL""", (hashed,)).fetchone()
        if row is None or not hmac.compare_digest(row["token_hash"], hashed):
            return None
        now = time.time()
        if touch and (row["last_used_at"] is None or now - row["last_used_at"] >= 30):
            with self.db.transaction() as conn:
                conn.execute("""UPDATE member_tokens SET last_used_at=? WHERE token_hash=? AND revoked_at IS NULL
                                AND (last_used_at IS NULL OR last_used_at<=?)""", (now, hashed, now - 30))
        stored_roles = json.loads(row["roles"])
        normalized = ["trusted_verifier" if r == "trusted_verifier"
                      else ("draft_verifier" if r in VERIFIER_ROLES else r) for r in stored_roles]
        role, roles = member_roles({"roles": normalized})
        return role, roles, row["member_id"]

    def set_member_token_trusted(self, token_id, trusted):
        if type(trusted) is not bool:
            raise ValueError("trusted must be boolean")
        with self.db.transaction() as conn:
            now = time.time()
            row = conn.execute(f"SELECT {TOKEN_FIELDS} FROM member_tokens WHERE token_id=?", (token_id,)).fetchone()
            if row is None:
                raise KeyError(token_id)
            if row["revoked_at"] is not None:
                raise ValueError("cannot change trust of a revoked token")
            current = json.loads(row["roles"])
            if not (set(current) & VERIFIER_ROLES):
                raise ValueError("token does not include a verifier role")
            target = "trusted_verifier" if trusted else "draft_verifier"
            updated = sorted({target if r in VERIFIER_ROLES else r for r in current})
            new_role, _ = member_roles({"roles": updated})
            row = conn.execute(f"""UPDATE member_tokens SET role=?, roles=? WHERE token_id=?
                                   RETURNING {TOKEN_FIELDS}""",
                               (new_role, json.dumps(updated), token_id)).fetchone()
            conn.execute("UPDATE verifier_workers SET trusted=? WHERE member_id=?", (int(trusted), row["member_id"]))
            return metadata(row, now)

    def list_member_tokens(self, *, static_identities=()):
        with self.db.transaction(write=False) as conn:
            now = time.time()
            items = [metadata(row, now) for row in conn.execute(
                f"SELECT {TOKEN_FIELDS} FROM member_tokens ORDER BY created_at DESC, token_id")]
        for role, roles, member in static_identities:
            items.append(dict(source="static", member_id=member, role=role, roles=sorted(roles),
                              active=True, token_id=None, token_hint="static"))
        return items

    def revoke_member_token(self, token_id):
        from .exploration import release_revoked_grants
        with self.db.transaction() as conn:
            now = time.time()
            row = conn.execute(f"""UPDATE member_tokens SET revoked_at=coalesce(revoked_at,?)
                WHERE token_id=? RETURNING {TOKEN_FIELDS}""", (now, token_id)).fetchone()
            if row is None:
                raise KeyError(token_id)
            if row["revoked_at"] == now:
                release_revoked_grants(conn, token_id)
            member = row["member_id"]
            conn.execute("UPDATE prover_instances SET session_hash=NULL,issuer_hash=NULL WHERE member_id=?", (member,))
            conn.execute("""UPDATE contribution_sessions SET outcome='REVOKED',ended_at=?,
                            active_seconds=GREATEST(0.0,last_activity_at-started_at)
                            WHERE outcome='ACTIVE' AND member_key=?""", (now, member))
            conn.execute("""UPDATE nodes SET status='OPEN',claimed_by=NULL,lease_expires_at=NULL
                            WHERE status='LEASED' AND (claimed_by=? OR strpos(claimed_by, ? || ':')=1)""",
                         (member, member))
            return metadata(row, now)
