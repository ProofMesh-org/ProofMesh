# 跨仓兼容矩阵定义（#277）

本文档定义 #277 跨仓兼容矩阵的行、列与支持窗口；机器可读的版本清单在
`docs/compat-manifest.json`，从仓库根目录运行以下 Rust 驱动。

```sh
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-compat-matrix
```

未指定 Engine 地址或测试身份时，Engine 列显示 `skipped`。Web 和 Client 分别用 `COMPAT_WEB_ARTIFACT` 和 `COMPAT_CLIENT_ARTIFACT` 指向可信本地制品。指定 `COMPAT_WEB_BASE_URL` 后优先验证 HTTP 首页和清单。当前 Worker 构建和客户端 `.pyz` 版本探测仍需要 Python，可用 `PROOFMESH_TEST_PYTHON` 指定解释器。只有可信客户端制品可用于版本探测。

缺少必需版本列、清单格式不受支持或任一探针失败时返回 1。未配置制品会跳过对应列。子进程失败时只报告状态，避免写出可能包含凭据的诊断正文。

## 矩阵维度

- **行（Engine 形态）**：
  - `dev`：ProofMesh@dev 的 Rust `pm-host`（PG 16 无头引擎）；
  - `rust-canary`：Rust `pm-host` Phase 1 灰度形态（#316 经 #357 合入已关闭）——
    该列以 pm-host 对同库 Python fixture Host 实测（#317 报告 §4 为实测记录）；
    预发灰度切流形态另由 #317 DoD 3 覆盖；
  - `previous-release`：上一个受支持发布标签（存在发布物时入矩阵）。
- **列（配套制品）**：`proofmesh-web@<ref>` 静态制品、`ProofMesh-client@<ref>`
  安装制品、#274 产出的 `worker.pyz` 独立制品。
- **重点组合**：新版本 Engine Host 配上一版受支持 Web / Client / Worker（#277
  正文点名）；其余组合按支持窗口抽测。
- **client 列上一版依赖**：客户端制品切换 / 回滚的 Host 侧官方机制是 #367 的
  `current` 指针修复（Refs #277，只接 Host 指针项，矩阵与验收仍
  归本议题）；#367 已合入，该列上一版探测的机制阻塞解除，指针切换验证
  随切片 2 用预发制品实测。

## 支持窗口

一个组合记为「受支持」当且仅当：四侧制品都在 manifest 登记、且最近一次
测量轮全部 probe 为 measured 通过。窗口外的组合在矩阵里标 unsupported，
不做回滚承诺。

## 制品可达实测结论（12-10）

四列全 measured（组合 dev-main-main-main，`scripts/run_engine_probe.py` 喂
env 覆盖）：

- engine：fixture Host + #326 契约子集；
- web：`COMPAT_WEB_BASE_URL` 可达层——挂静态服务器后 GET index.html /
  manifest.json 实测；未设 URL 时回落 `dist/` 本地制品探测；
- client：生产安装入口的当前 client.pyz + sha256 交叉核对（只读下载，未安装）
  + 只读版本自检 `python -I client.pyz --version`（实测 2.14.0）；
- worker：本地构建 worker.pyz + zip / sha256 交叉核对。

口径说明：web 列已到可达层（HTTP GET）；client 列到只读自检层（版本命令，
不含真安装链路）；engine / worker 是契约 / 构建层。真安装链路与上一版制品
（等 #367 指针机制与 Host 制品目录状态）留切片 2。

## 测量状态机

`unmeasured` →（跑一轮验证驱动）→ `measured`（全 probe 通过）或
`skipped`（任一侧制品缺失，reason 必填）或 `failed`（probe 不通过，留痕链接必填）。
状态只由验证驱动写回或人工在留痕后改写，不凭空标 measured。

## 与相邻文档的分工

- 部署模板与切流操作（systemd、双上游灰度、回滚演练的部署侧步骤）：#287
  的 deploy/ 文档为准（zhaojianqing93 认领范围）；
- 本文档与 manifest：矩阵定义、版本登记、测量状态；
- `docs/compat-rollback-runbook.md`：验收级回滚步骤与留痕格式；
- `docs/317-parity-runbook.md`：#317 读热面切流的 Go/No-Go 判据。