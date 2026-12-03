"""Operator-owned host settings. Only explicitly listed numeric controls are writable."""

import json
import logging
import os
from pathlib import Path
from tempfile import NamedTemporaryFile
from threading import Lock


# Web limits bound live adjustments. Startup flags retain their existing ranges.
CONTROLS = {
    "planner_priority_cap": ("Planner 优先级上限", "新建任务和调整优先级时生效", 1, 100, int),
    "max_active_leases_per_member": ("每位成员的活跃租约上限", "限制新认领，已有租约继续有效", 1, 256, int),
    "affinity_grace_seconds": ("本机验证优先窗口（秒）", "提交新草稿时为成员自己的 Worker 保留的时间", 0, 300, float),
    "max_in_flight_jobs_per_member": ("每位成员的在途作业上限", "限制新提交的远程验证作业", 1, 256, int),
    "public_live_cache_seconds": ("公开大屏缓存（秒）", "仅影响匿名快照，0 表示每次重新读取", 0, 3600, float),
}


class StaleSetting(ValueError):
    pass


def validate_value(key, value):
    if not isinstance(key, str) or key not in CONTROLS:
        raise ValueError("未知配置项")
    _, _, lower, upper, kind = CONTROLS[key]
    if (type(value) not in (int, float) or (kind is int and type(value) is not int)
            or not lower <= value <= upper):
        raise ValueError(f"请输入 {lower} 到 {upper} 之间的" + ("整数" if kind is int else "数值"))


class AdminSettings:
    def __init__(self, server, service, path=None):
        self.server = server
        self.service = service
        self.path = Path(path) if path is not None else None
        self.lock = Lock()
        self.owners = {"planner_priority_cap": service, "max_active_leases_per_member": service,
                       "public_live_cache_seconds": server}
        if service.verifier.mode == "remote":
            self.owners.update(affinity_grace_seconds=service.verifier, max_in_flight_jobs_per_member=service.verifier)
        self.startup = {key: self.current(key) for key in self.owners}
        self.overrides = {}
        if self.path is not None:
            try:
                values = json.loads(self.path.read_text(encoding="utf-8"))
            except FileNotFoundError:
                return
            if not isinstance(values, dict):
                raise ValueError("expected a JSON object in admin settings file")
            for key, value in values.items():
                validate_value(key, value)
            for key, value in values.items():
                if key in self.owners:
                    self.apply(key, value)
            self.overrides = values

    def current(self, key):
        return getattr(self.owners[key], key)

    def apply(self, key, value):
        if key == "public_live_cache_seconds":
            with self.server._public_live_lock:
                self.server.public_live_cache_seconds = value
                self.server._public_live_expires = 0
        else:
            setattr(self.owners[key], key, value)

    def snapshot(self):
        with self.lock:
            return {
                "metacognition": self.service.metacognition_enabled,
                "persistent": self.path is not None,
                "controls": [dict(key=key, label=label, help=help_text, min=lower, max=upper,
                                  integer=kind is int, value=self.current(key), startup=self.startup[key],
                                  overridden=key in self.overrides)
                             for key, (label, help_text, lower, upper, kind) in CONTROLS.items() if key in self.owners],
                "deployment": self.deployment(),
            }

    def overview(self):
        live = self.service.get_cluster_live(host_started_at=self.server.started_at, public=True)
        online = live["online"]
        metrics = {
            "runtime": live["runtime"], "outcomes": live["outcomes"], "alerts": live["alerts"],
            "online": {"total_nodes": online["total_nodes"], "planners": online["planners"]["count"],
                       "provers": online["provers"]["count"], "verifiers": online["verifiers"]},
        }
        if self.service.verifier.mode == "remote":
            fields = ("worker_id", "status", "trusted", "active_jobs", "max_concurrency", "worker_version")
            metrics["workers"] = [
                {key: worker[key] for key in fields}
                for worker in live["leaderboards"]["verifiers"]
            ]
        else:
            metrics["local_concurrency"] = self.service.verifier.max_concurrency
        return {"config": self.snapshot(), "live": self.server.redact_public_metadata(metrics)}

    def deployment(self):
        s, service = self.server, self.service
        v = service.verifier
        raw_attempts = os.getenv("PROOFMESH_DEFAULT_MAX_VERIFY_ATTEMPTS")
        try:
            attempts = int(raw_attempts) if raw_attempts is not None else None
        except ValueError:
            attempts = 0
        attempts = "未设置" if attempts is None else attempts if 1 <= attempts <= 10000 else "无效"
        rows = [
            ("监听地址", s.server_address[0], "--host"),
            ("监听端口", s.server_port, "--port"),
            ("可信代理层数", s.trust_proxy_hops, "--trust-proxy-hops"),
            ("可信浏览器来源数", len(s.origins), "PROOFMESH_ORIGIN"),
            ("静态身份数（含 Host 令牌）", len(s.credentials), "--tokens-file / --token"),
            ("匿名大屏", s.public_dashboard, "--public-dashboard"),
            ("Agent 审批重拆", s.allow_agent_approve_replan, "--allow-agent-approve-replan"),
            ("Planner 元认知监控", service.metacognition_enabled, "--metacognition"),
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
        if not isinstance(data, dict) or set(data) != {"key", "value", "expected"}:
            raise ValueError("需要配置项、目标值与读取时的值")
        key, value, expected = data["key"], data["value"], data["expected"]
        if not isinstance(key, str) or key not in self.owners or type(expected) not in (float, int):
            raise ValueError("无效配置项或原值")
        if value is not None:
            validate_value(key, value)
        with self.lock:
            if self.current(key) != expected:
                raise StaleSetting("配置已由其他管理员更新，请重新载入后再保存")
            changes = self.overrides.copy()
            if value is None or value == self.startup[key]:
                changes.pop(key, None)
            else:
                changes[key] = value
            if self.path is not None:
                self.persist(changes)
            effective = changes.get(key, self.startup[key])
            self.apply(key, effective)
            self.overrides = changes
            logging.getLogger(__name__).info("Admin %s set %s from %s to %s",
                                             self.server.redact_public_metadata(actor), key, expected, effective)
            return {"key": key, "value": effective}

    def persist(self, changes):
        # The operator chooses the private destination at startup. Publish a complete file or keep the old one.
        temp = None
        try:
            with NamedTemporaryFile(mode="w", encoding="utf-8", dir=self.path.parent, delete=False) as stream:
                temp = Path(stream.name)
                json.dump(changes, stream, indent=2)
                stream.write("\n")
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temp, self.path)
        finally:
            if temp is not None:
                temp.unlink(missing_ok=True)
