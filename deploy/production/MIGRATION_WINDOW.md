# 单槽生产停写窗口

这个入口仅用于经过单独授权的数据库升级。默认不启用。没有配置 `PRODUCTION_MIGRATION_SHA` 时保持原发布路径。例行发布和窗口发布共用 Production 的 main 推送、已验证制品、受保护的 production 环境和发布回执。

**首次启用需要过渡版本。** 旧 Host 须已支持停派并配置标志。4.3.1 和最初的 4.4.0 制品都没有这项能力。第一次上线该功能仍按[原有操作单](../../docs/host-rollback.md)停派和验证，不能用本流程直接升级上述版本。双槽、多个写服务、多主库和无人管理的旁路写入均不得直接启用。

## 安装与授权

1. 独立审查并固定安装 `receive.py`。另将 `window.py`（0755）、`verify-window-backup.sh`、`drain-readonly.sql`、本站的 `write-fence` 可执行文件安装到 `/usr/local/libexec/proofmesh-window/`。文件和目录链归 root 所有，组与其他用户不可写。部署包不得提供或替换这些程序。两条命令均在 `/opt/proofmesh/production/lock` 上互斥。
2. 采用独立的受限 SSH 公钥，指向相同生产机和专用部署账户，使用 restrict 和固定强制命令，sudo 只允许无参数执行已安装的 `window.py` 并仅保留 `SSH_ORIGINAL_COMMAND`。只接受 `prepare OLD_SHA NEW_SHA` 和 `finish OLD_SHA NEW_SHA`。原接收器的密钥只允许 status、host、assets。禁止交互 shell、任意环境变量与转发。只有 production 环境可以持有独立 secret `PRODUCTION_WINDOW_KEY`。
3. 旧、新 Host 均由单槽 `pm-host.service` 启动。安装下列 systemd drop-in，并验证正常启动、重启、磁盘故障和旧版回滚被拒绝的行为。条件命令要读取 root 专属状态，用前缀 `+` 单独执行，Host 继续以 proofmesh 用户运行。停派文件路径必须与实际进程相同，不能被其他 EnvironmentFile 覆盖。演练前应核对运行时 `production_drain_enabled=true` 和 `production_drain_active=false`。

```ini
[Service]
Environment=PROOFMESH_DRAIN_FILE=/opt/proofmesh/production/production-drain
ExecCondition=+/usr/local/libexec/proofmesh-window/window.py --can-start
```

4. 主机安装 PG16 客户端、Python 3.11+、systemd-run、findmnt、iproute2。配置 root 管理的本地和异机独立目录，权限 0700，不得有软链。异机目录必须是独立 NFS/NFS4/CIFS 挂载点，使用已授权的受控存储并启用传输和静态加密。脚本写入原生 PG 归档，本身不负责加密。备份和恢复各保留现场，不覆盖旧窗口，也不上传到 GitHub。
5. 用 root 的 libpq service `proofmesh-production` 和独立恢复 service 指向固定 PG16 实例，禁用连接漂移。前者须可读取全库，二者能查询 `pg_control_system()`。恢复库应由 template0 新建，与生产集群 ID 和库名均不同，预配所有角色、表空间和授权，隔离其他用户与网络。确认恢复环境、WAL 和两处分区余量。恢复失败后不可复用有内容的数据库。
6. 本机管理员在 `/etc/proofmesh/production-window.json` 写入单次计划，root 所有、0600。时间使用 Unix 秒，区间最多 4 小时。由独立审核记录确认两个完整 SHA、最终制品中 `bin/pm-host` 的 SHA-256 和同一提交 `proofmesh/schema/sql/manifest.json` 的 SHA-256，禁止把 SSH 上传内容作为授权来源。下列占位值无法通过校验。

```json
{
  "previous": "CURRENT_FULL_SHA",
  "target": "NEXT_FULL_SHA",
  "host_sha256": "APPROVED_HOST_DIGEST",
  "manifest_sha256": "APPROVED_MANIFEST_DIGEST",
  "not_before": 0,
  "expires_at": 0,
  "backup_root": "/var/backups/proofmesh",
  "offsite_root": "/mnt/proofmesh-backups",
  "restore_service": "proofmesh-restore"
}
```

7. 先用预发或独立副本完成全程演练。只有当人工核实账本、对象、授权、真实业务恢复样本和维护预算后，才把环境变量 `PRODUCTION_MIGRATION_SHA` 设置为本次 main 的完整目标 SHA，再批准对应的 Production 作业。成功或转入人工恢复后清除该变量，避免影响后续批次。原作业若在合入前已创建，工作流内容不会随分支变化自动更新。

## 站点隔离契约

`write-fence ACTION OLD_SHA NEW_SHA` 必须由站点提供并在受控环境实测。本仓没有生产拓扑和所有外部写入者清单，未提供默认放行实现。任一步异常须非零退出，不可把密钥或连接串写入日志。

- `check` 只读确认独占维护能力、备份设施、旧新 Host 配置、代理状态和重启计数、恢复角色与写入者范围。核对 Host 的实际配置、`/etc/proofmesh/v3-db.env` 和 libpq service 均指向同一固定主库、端口、角色与 schema。确认启动条件已加载，站点可在进程或机器重启时保持隔离。
- `close` 幂等隔离入口与独立写入服务，包括适配器、桥接和定时任务。新 Host 在围挡期间不能运行后台写任务。保留接收器和 runner 的受控登录、API、安装包、Web、MCP 及验收通路，禁止统一拦截全部 POST 或依赖数据库全局只读。必须等在途请求完全处理后返回。
- `verify` 核实仍在隔离、数据库身份及守护服务没有漂移。旧 Host 停止和候选 Host 已启动两个阶段都要支持。
- `open` 仅在最终回执和公网资源通过后恢复后台、受控写验收和业务流量。仅恢复本窗口改动，失败时保持或重新建立隔离。若解除围挡需要重启 Host，须独立编排并核验，不能在 `reopening` 阶段直接重启。

## 顺序与失败恢复

旧 Host 先拒绝新认领，现有租约可续租、提交、保存、归还，回执可重放。拆解要求保留子节点时遵循原有 fallback，禁止新增租约。调度标志不会改写任务策略，也不会缩短租期。

工作流在镜像检查后发送候选 Host 字节。窗口程序以服务身份检查迁移，按 5 秒间隔等待两次静默样本，最多等待 30 分钟。过期租约、未知状态、权限不足和查询错误会阻止继续。待派发、活跃任务或未完成验证不会被强行清除。停止旧 Host 后及恢复验证后均重查。备份使用同一只读快照，复核异机摘要，向空库单事务还原，比较账本和 12 张表计数。该检查仍需配合业务演练。验证完成才运行候选迁移、复查，随后由原接收器核对实际生产账本并切换。

窗口模式会在 Host 切换后刷新 Client App 令牌，按相同源码和分发父提交重建回执，摘要不同则停止。只有分发、资源验收、标签、Latest 和回执下载比对均通过才执行 finish。任务超时、取消、SSH 断开都不会自动解除停写。常规模式继续走单阶段发布。

- `draining` 或 `backup` 中止时，先核实旧 Host 状态、账本与写入者，保存失败快照。确认未执行 DDL 且旧版仍兼容，按站点流程归档状态、恢复旧版并验证后开放。禁止为通过检查直接清空队列。
- `migrating` 阶段结果不明时保持隔离，核查提交结果及对象，按[恢复操作单](../../docs/host-rollback.md)在另一空库恢复。禁止覆盖生产或直接回切旧二进制。
- `ready` 或 `reopening` 中止时，核对 Host、资产链接、分发分支、外部回执及代理，确认已执行到哪一步。保留 `.migration-pending`、停派标志及备份。不能回跑整个窗口。若已提交新结构，优先按核准的同一制品向前修复。恢复需要人工复核和新的精确授权。
