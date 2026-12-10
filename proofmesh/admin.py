"""Operator-owned settings exposed through the administrator console."""

import json
import logging
import os
import re
from pathlib import Path
from threading import Lock

from .verifier_health import COOLDOWN_FIELDS
from . import goldbach_policy
from .admission import MEMBER, WORKER
from .pg import DBError
from .local_config import StaleSetting, write_private_json
from .model_tiers import validate_tier_overrides, validate_member_tier_overrides


# Web limits bound live adjustments. Startup flags retain their existing ranges.
GOLDBACH_MODES = {"disabled": "关闭自动认领和提交", "before_submit": "提交前再认领租约",
                  "on_progress": "拆题通过或叶子被证明时认领"}
GOLDBACH_FORMATS = {"source": "仅 Lean 源码", "kproof": "Lean 源码 + KProof（等待证书）"}
CHOICES = {"goldbach_claim_mode": GOLDBACH_MODES, "goldbach_submit_format": GOLDBACH_FORMATS}
GITHUB_LOGIN = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?")
APPROVAL_KEYS = ("replan_approval", "exploration_approval", "exploration_access")
APPROVAL_CHOICES = {"host": "Host / 管理员审批", "planner": "任务 Planner 可审批", "none": "无需审批"}


CONTROLS = {
    "max_connections": ("HTTP 客户端连接上限", "调整新连接的准入，已有连接继续执行", 1, 65536, int),
    "max_concurrency": ("本机编译并发", "调整等待中的编译任务，已开始的编译继续执行", 1, 1024, int),
    "tier_overrides": ("模型分级覆盖", "JSON 对象，键为模型名或匹配模式，值为 S、A、B 或 C", None, None, dict),
    "member_tier_overrides": ("成员模型分级覆盖", "JSON 对象：成员 ID -> {规范模型名: 档位}，下一次认领生效", None, None, dict),
    "lease_ttl": ("节点租约（秒）", "下一次领取或续租时生效", 1, 604800, int),
    "initial_activity_ttl": ("首次活动期限（秒）", "用于新领取的节点", 1, 604800, int),
    "job_lease_ttl": ("验证作业租约（秒）", "下一次领取或续租时生效", 1, 86400, int),
    "l1_timeout": ("L1 验证超时（秒）", "用于新的验证", 1, 86400, int),
    "l2_timeout": ("L2 验证超时（秒）", "用于新的验证", 1, 86400, int),
    "l1_cpus": ("L1 CPU 上限", "用于新的沙箱进程", 1, 1024, int),
    "l1_pids_limit": ("L1 PID 上限", "用于新的沙箱进程", 1, 65536, int),
    "metacognition_enabled": ("Planner 元认知监控", "下一次读取监控时生效", None, None, bool),
    "planner_can_create_tasks": ("Planner 建题权限", "用于成员 Planner，Host 与管理员始终可以建题", None, None, bool),
    "replan_approval": ("重拆提案审批", "无需审批时，新提案通过校验后直接应用", None, None, str),
    "exploration_by_default": ("新课题默认开启协同探索", "用于后续创建的具名课题", None, None, bool),
    "exploration_access": ("协同探索启用权限", "Planner 可为自己的课题开启探索；无需审批还会为具名新课题自动开启", None, None, str),
    "exploration_approval": ("探索候选采用审批", "无需审批时，新候选提交后自动核验并采用", None, None, str),
    "goldbach_account": ("Goldbach 提交账号", "网关上已授权的 GitHub 用户名。留空暂停自动操作。", None, None, str),
    "goldbach_claim_mode": ("Goldbach 自动认领与提交", "仅对网关已导入的主站题目生效。提交需通过整题核验。", None, None, str),
    "goldbach_submit_format": ("Goldbach 提交格式", "要求 KProof 时等待当前合并版本的证书。", None, None, str),
    "advanced_worker_overrides": ("高级 Verifier 授权", "", None, None, dict),
    "planner_priority_cap": ("Planner 优先级上限", "新建任务和调整优先级时生效", 1, 100, int),
    "max_active_leases_per_member": ("每位成员的活跃租约上限", "限制新认领，已有租约继续有效", 1, 256, int),
    "affinity_grace_seconds": ("本机验证优先窗口（秒）", "提交新草稿时为成员自己的 Worker 保留的时间", 0, 300, float),
    "max_in_flight_jobs_per_member": ("每位成员的在途作业上限", "限制新提交的远程验证作业", 1, 256, int),
    "public_live_cache_seconds": ("公开大屏缓存（秒）", "仅影响匿名快照，0 表示每次重新读取", 0, 3600, float),
}


def validate_value(key, value):
    if not isinstance(key, str) or key not in CONTROLS:
        raise ValueError("未知配置项")
    _, _, lower, upper, kind = CONTROLS[key]
    if kind is str:
        if not isinstance(value, str):
            raise ValueError("请输入文本")
        if key == "goldbach_account" and value and not GITHUB_LOGIN.fullmatch(value):
            raise ValueError("请输入有效的 GitHub 用户名")
        if key in CHOICES and value not in CHOICES[key]:
            raise ValueError("无效的 Goldbach 设置")
        if key in APPROVAL_KEYS and value not in APPROVAL_CHOICES:
            raise ValueError("审批方式应为 host、planner 或 none")
        return
    if kind is dict:
        if key == "advanced_worker_overrides":
            if not isinstance(value, dict) or any(
                not isinstance(pair, str) or not MEMBER.fullmatch(pair.partition(":")[0])
                or not WORKER.fullmatch(pair.partition(":")[2]) or type(enabled) is not bool
                for pair, enabled in value.items()
            ):
                raise ValueError("无效的高级 Verifier 授权")
        elif key == "member_tier_overrides":
            return validate_member_tier_overrides(value)
        else:
            return validate_tier_overrides(value)
        return
    if kind is bool:
        if type(value) is not bool:
            raise ValueError("请输入布尔值")
        return
    if (type(value) not in (int, float) or (kind is int and type(value) is not int)
            or not lower <= value <= upper):
        raise ValueError(f"请输入 {lower} 到 {upper} 之间的" + ("整数" if kind is int else "数值"))


class AdminSettings:
    def __init__(self, server, service, path=None):
        self.server = server
        self.service = service
        self.version = None
        self.path = Path(path) if path is not None else None
        self.lock = Lock()
        self.owners = {"planner_priority_cap": service, "max_active_leases_per_member": service,
                       "public_live_cache_seconds": server}
        self.owners.update(member_tier_overrides=service, max_connections=server, tier_overrides=service, lease_ttl=service.db, initial_activity_ttl=service.db,
                           planner_can_create_tasks=service, replan_approval=service, exploration_approval=service,
                           exploration_access=service, exploration_by_default=service, metacognition_enabled=service,
                           l1_timeout=service.verifier, l2_timeout=service.verifier)
        if service.verifier.mode == "local":
            self.owners.update(max_concurrency=service.verifier, l1_cpus=service.verifier, l1_pids_limit=service.verifier)
        if service.verifier.mode == "remote":
            self.owners["job_lease_ttl"] = service.verifier
            self.owners.update(affinity_grace_seconds=service.verifier, max_in_flight_jobs_per_member=service.verifier)
            if service.verifier.admission_policy:
                self.owners["advanced_worker_overrides"] = service.verifier
        self.goldbach_account = ""
        self.goldbach_claim_mode = "disabled"
        self.goldbach_submit_format = "source"
        self.gateway_report = None
        self.owners.update(goldbach_account=self, goldbach_claim_mode=self, goldbach_submit_format=self)
        self.startup = {key: self.current(key) for key in self.owners}
        self.overrides = {}
        if self.path is not None:
            try:
                values = json.loads(self.path.read_text(encoding="utf-8"))
            except FileNotFoundError:
                return
        else:
            with service.db.transaction(write=False) as conn:
                values, self.version = goldbach_policy.read_setting(conn, "admin", {})
        self.load_overrides(values)

    def load_overrides(self, values):
        if not isinstance(values, dict):
            raise ValueError("expected a JSON object in admin settings file")
        if "allow_agent_approve_replan" in values:
            legacy = values.pop("allow_agent_approve_replan")
            if type(legacy) is not bool:
                raise ValueError("invalid legacy approval setting")
            for key in ("replan_approval", "exploration_approval"):
                values.setdefault(key, "planner" if legacy else "host")
        for key, value in values.items():
            normalized = validate_value(key, value)
            if normalized is not None:
                values[key] = normalized
        for key, value in values.items():
            if key in self.owners:
                self.apply(key, value)
        self.overrides = values

    def refresh(self):
        if self.path is None:
            with self.service.db.transaction(write=False) as conn:
                values, version = goldbach_policy.read_setting(conn, "admin", {})
            if version != self.version:
                for key in self.overrides.keys() - values.keys():
                    if key in self.owners:
                        self.apply(key, self.startup[key])
                self.load_overrides(values)
                self.version = version

    @property
    def certificates_enabled(self):
        verifier = self.service.verifier
        if getattr(verifier, "certificates", None) is None:
            return False
        if not getattr(verifier, "admission_policy", None):
            return True
        try:
            return verifier.policy().goldbach
        except ValueError:
            return False

    def validate(self, key, value):
        normalized = validate_value(key, value)
        if key == "goldbach_submit_format" and value == "kproof" and not self.certificates_enabled:
            raise ValueError("启用验证器准入和证书队列后才能选择 KProof 提交")

        return value if normalized is None else normalized

    def current(self, key):
        return getattr(self.owners[key], key)

    def apply(self, key, value):
        if key == "public_live_cache_seconds":
            with self.server._public_live_lock:
                self.server.public_live_cache_seconds = value
                self.server._public_live_expires = 0
        elif key in ("tier_overrides", "member_tier_overrides"):
            with self.server._public_live_lock, self.service.db.lock:
                setattr(self.service, key, value)
                self.server._public_live_expires = 0
        elif key in APPROVAL_KEYS:
            with self.service.db.lock:
                setattr(self.service, key, value)
        else:
            setattr(self.owners[key], key, value)

    def set_baseline(self, key, value):
        with self.lock:
            if key not in self.overrides:
                self.apply(key, value)
            self.startup[key] = value

    def snapshot(self):
        with self.lock:
            self.refresh()
            choices = CHOICES
            certificates_enabled = self.certificates_enabled
            certificate_paused = not certificates_enabled and self.goldbach_submit_format == "kproof"
            if not certificates_enabled:
                formats = {"source": GOLDBACH_FORMATS["source"]}
                if certificate_paused:
                    formats["kproof"] = "Lean 源码 + KProof（证书队列停用，上传暂停）"
                choices = {**choices, "goldbach_submit_format": formats}
            try:
                focus = goldbach_policy.snapshot(self.service.db)
            except (DBError, PermissionError):
                focus = {"editable": False, "error": "无法读取攻关配置。请检查数据库状态及读取权限。"}
            return {
                "goldbach_focus": focus,
                "metacognition": self.service.metacognition_enabled,
                "persistent": True,
                "version": self.version,
                "advanced_worker_authorization": certificates_enabled and "advanced_worker_overrides" in self.owners,
                "controls": [dict(key=key, label=label, help=help_text, min=lower, max=upper,
                                  text=kind is str,
                                  choices=APPROVAL_CHOICES if key in APPROVAL_KEYS else choices.get(key),
                                  disabled_choices=["kproof"] if key == "goldbach_submit_format" and certificate_paused else [],
                                  integer=kind is int, boolean=kind is bool, json=kind is dict,
                                  value=self.current(key), startup=self.startup[key],
                                  overridden=key in self.overrides)
                             for key, (label, help_text, lower, upper, kind) in CONTROLS.items()
                             if key in self.owners and key != "advanced_worker_overrides"],
                "deployment": self.deployment(),
            }

    def overview(self):
        live = self.service.get_cluster_live(host_started_at=self.server.started_at, public=False)
        online = live["online"]
        metrics = {
            "runtime": live["runtime"], "outcomes": live["outcomes"], "alerts": live["alerts"],
            "online": {"total_nodes": online["total_nodes"], "role_counts": online["role_counts"], "planners": online["planners"]["count"],
                       "provers": online["provers"]["count"], "verifiers": online["verifiers"]},
        }
        if self.service.verifier.mode == "remote":
            fields = ("worker_id", "status", "trusted", "active_jobs", "max_concurrency", "worker_version", *COOLDOWN_FIELDS)
            metrics["workers"] = [
                {key: worker[key] for key in fields}
                for worker in live["leaderboards"]["verifiers"]
            ]
            if self.service.verifier.admission_policy:
                status = self.service.verifier.advanced_worker_status()
                for worker in metrics["workers"]:
                    worker.update(status.get(worker["worker_id"], {}))
        else:
            metrics["local_concurrency"] = self.service.verifier.max_concurrency
        return {"gateway": self.gateway_report, "config": self.snapshot(), "live": self.server.redact_public_metadata(metrics)}

    def deployment(self):
        s, service = self.server, self.service
        v = service.verifier
        raw_attempts = os.getenv("PROOFMESH_DEFAULT_MAX_VERIFY_ATTEMPTS")
        try:
            attempts = int(raw_attempts) if raw_attempts is not None else None
        except ValueError:
            attempts = 0
        if service.default_max_verify_attempts is not None:
            attempts = service.default_max_verify_attempts or None
        attempts = "未设置" if attempts is None else attempts if 1 <= attempts <= 10000 else "无效"
        rows = [
            ("监听地址", s.server_address[0], "--host"),
            ("监听端口", s.server_port, "--port"),
            ("可信代理层数", s.trust_proxy_hops, "--trust-proxy-hops"),
            ("可信浏览器来源数", len(s.origins), "PROOFMESH_ORIGIN"),
            ("静态身份数（含 Host 令牌）", len(s.credentials), "--tokens-file / --token"),
            ("匿名大屏", s.public_dashboard, "--public-dashboard"),
            ("Planner 元认知监控", service.metacognition_enabled, "--metacognition"),
            ("具名新课题默认开启协同探索", service.exploration_by_default, "--exploration-by-default"),
            ("模型分级覆盖条数", len(service.tier_overrides), "--model-tiers-file"),
            ("默认草稿验证次数", attempts, "PROOFMESH_DEFAULT_MAX_VERIFY_ATTEMPTS"),
            ("节点租约（秒）", service.db.lease_ttl, "--lease-ttl"),
            ("验证模式", v.mode, "--verifier-mode"),
            ("验证后端", v.backend, "--verifier-backend"),
            ("L1 超时（秒）", v.l1_timeout, "--l1-timeout"),
            ("L2 超时（秒）", v.l2_timeout, "--l2-timeout"),
            ("L2 已配置", bool(v.l2_image), "--remote-l2" if v.mode == "remote" else "--l2-image"),
        ]
        if v.mode == "remote":
            rows.extend([
                ("验证作业租约（秒）", v.job_lease_ttl, "--job-lease-ttl"),
                ("Worker 心跳过期（秒）", v.worker_stale_seconds, "RemoteVerifier.worker_stale_seconds"),
            ])
        else:
            rows.extend([
                ("本机编译并发", v.max_concurrency, "--max-concurrent-checks"),
                ("生效的 L1 沙箱", v.active_sandbox, "--l1-sandbox"),
                ("允许脱离沙箱", v.unsafe_host_l1, "--unsafe-host-l1"),
                ("L1 内存上限", v.l1_memory_limit, "--l1-memory-limit"),
                ("L1 CPU / PID 上限", f"{v.l1_cpus} / {v.l1_pids_limit}", "Verifier.l1_cpus / l1_pids_limit"),
                ("L1 镜像已配置", bool(v.l1_image), "--l1-image"),
                ("Lean 项目已指定", bool(v.project_dir), "--lean-project"),
                ("Lean 工具链目录已指定", bool(v.lean_bin), "--lean-bin"),
                ("Goldbach 仓库已指定", bool(v.goldbach_repo), "--goldbach-repo"),
                ("Toolkit 目录已指定", bool(v.toolkit_dir), "--toolkit-dir"),
            ])
        return rows

    def update(self, data, actor):
        if isinstance(data, dict) and data.get("key") == "advanced_worker_overrides":
            return self.update_worker_authorization(data, actor)
        if not isinstance(data, dict) or set(data) - {"expected_version"} != {"key", "value", "expected"}:
            raise ValueError("需要配置项、目标值与读取时的值")
        key, value, expected = data["key"], data["value"], data["expected"]
        version = data.get("expected_version")
        if version is not None and (type(version) is not int or version < 0):
            raise ValueError("无效的配置版本号")
        if key == "goldbach_focus":
            result = goldbach_policy.update(self.service.db, expected, value, expected_version=version)
            logging.getLogger(__name__).info("Admin %s updated Goldbach focus", self.server.redact_public_metadata(actor))
            return result
        if not isinstance(key, str) or key not in self.owners:
            raise ValueError("无效配置项或原值")
        kind = CONTROLS[key][-1]
        expected_types = (kind,) if kind in (bool, dict, str) else (int, float)
        if type(expected) not in expected_types:
            raise ValueError("无效原值")
        if value is not None:
            value = self.validate(key, value)
        with self.lock:
            self.refresh()
            if (version is not None and version != self.version) or not self.same_value(key, self.current(key), expected):
                raise StaleSetting("配置已由其他管理员更新，请重新载入后再保存")
            effective = self.apply_override(key, value)
            previous = len(expected) if kind is dict else expected
            applied = len(effective) if kind is dict else effective
            logging.getLogger(__name__).info("Admin %s set %s from %s to %s",
                                             self.server.redact_public_metadata(actor), key, previous, applied)
            return {"key": key, "value": effective}

    def update_worker_authorization(self, data, actor):
        key = "advanced_worker_overrides"
        if key not in self.owners:
            raise ValueError("验证器准入未启用")
        if set(data) - {"expected_version"} != {"key", "member_id", "worker_id", "expected", "value"}:
            raise ValueError("需要成员 ID、Worker ID、原授权和目标授权")
        member, worker, expected, value = (data[field] for field in ("member_id", "worker_id", "expected", "value"))
        version = data.get("expected_version")
        if version is not None and (type(version) is not int or version < 0):
            raise ValueError("无效的配置版本号")
        if (not isinstance(member, str) or not MEMBER.fullmatch(member)
                or not isinstance(worker, str) or not WORKER.fullmatch(worker)
                or type(expected) is not bool or type(value) is not bool):
            raise ValueError("无效的高级 Verifier 授权")
        with self.lock:
            self.refresh()
            policy = self.service.verifier.policy()
            if not policy.goldbach:
                raise ValueError("高级 Verifier 授权需要 Goldbach 准入策略")
            if (version is not None and version != self.version) or (worker in policy.advanced.get(member, ())) != expected:
                raise StaleSetting("授权已由其他管理员更新，请重新载入后再保存")
            self.apply_override(key, {**self.current(key), f"{member}:{worker}": value})
            who, pair = self.server.redact_public_metadata([actor, f"{member}:{worker}"])
            logging.getLogger(__name__).info("Admin %s set advanced authorization for %s to %s", who, pair, value)
        return {"key": key, "member_id": member, "worker_id": worker, "value": value}

    @staticmethod
    def same_value(key, left, right):
        if left != right:
            return False
        # Glob precedence follows declaration order.
        if key == "tier_overrides":
            left_globs = [pattern for pattern in left if "*" in pattern or "?" in pattern]
            right_globs = [pattern for pattern in right if "*" in pattern or "?" in pattern]
            return left_globs == right_globs
        return True

    def apply_override(self, key, value):
        # The caller holds the settings lock from comparison through publication.
        changes = self.overrides.copy()
        if value is None or self.same_value(key, value, self.startup[key]):
            changes.pop(key, None)
        else:
            changes[key] = value
        if self.path is not None:
            write_private_json(self.path, changes)
        else:
            try:
                with self.service.db.transaction() as conn:
                    goldbach_policy.save_setting(conn, "admin", self.version, changes)
            except StaleSetting:
                self.refresh()
                raise
            self.version += 1
        effective = changes.get(key, self.startup[key])
        self.apply(key, effective)
        self.overrides = changes
        return effective
