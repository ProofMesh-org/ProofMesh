use super::Options;
use std::path::PathBuf;

pub(super) const USAGE: &str = "\
local-up — ProofMesh 本地一键跑通（临时 PostgreSQL schema + pm-host + 合成研究台流程）

用法：
  local-up [选项]                               运行完整流程（默认结束时清理）
  local-up --cleanup --state-file <state.json>  清理 --keep 留下的资源

选项：
  --host <PATH>          pm-host 二进制（默认在构建输出目录查找，缺失时自动构建）
  --no-build             缺少 pm-host 时不自动 cargo build
  --dsn <URL>            外部 PostgreSQL 16 DSN（也可用环境变量 PROOFMESH_DATABASE_URL）
  --docker               总是用 docker 启动一次性 PostgreSQL 16 容器（忽略环境变量 PROOFMESH_DATABASE_URL）
  --container <NAME>     复用的本地容器名（默认 pm-pg16）
  --image <IMAGE>        --docker 使用的镜像（默认 postgres:16-alpine）
  --port <N>             Host 监听端口（默认 0 = 自动选空闲端口）
  --project <ID>         合成项目 ID（默认 local-demo）
  --bench <ID>           合成研究台 ID（默认 local-demo）
  --keep                 成功后保留 Host 进程、schema（及容器）；状态写入私有临时目录并输出 state 文件路径
  --cleanup              读取 --state-file，清理之前 --keep 留下的资源后退出
  --state-file <PATH>    state 文件路径（仅与 --cleanup 同用；--keep 的 state 路径自动生成并输出）
  --timeout <SECS>       单个 HTTP 请求超时（默认 10）
  --json                 stdout 只输出一个 JSON 对象（进度与错误写 stderr）
  -h, --help             显示本帮助

安全边界：
  - 临时 schema 名只使用系统随机数生成的 pm_localup_<32 位小写十六进制>，以 CREATE SCHEMA
    原子创建（遇 42P06 重试，不提供 --schema 覆盖）；返回前即登记为本进程 owned，清理只
    DROP 本次 schema。
  - 一次性容器显式命名为 pm-localup-<16 位小写十六进制>；删除前强制校验该前缀与字符集，
    拒绝任意容器名/ID/以 - 开头的参数。
  - --keep 的状态目录建在系统临时目录下的 proofmesh-local-up-<随机数>（Unix 0700），
    state.json 含本次随机本地令牌与 DSN（Unix 0600）；--cleanup 先确认匿名 /api/health
    符合 ProofMesh 401 契约、再用本会话令牌探活并核对进程启动身份，才决定是否结束进程，
    绝不单凭 PID 杀进程。

退出码：0 成功；2 前置/参数错误；3 构建失败；4 迁移失败；5 Host 启动失败；
6 HTTP/回读断言失败或中断；7 清理失败（残留资源会打印并可用 --cleanup 重试）。
";

fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

fn validate_options(opts: &Options) -> std::result::Result<(), String> {
    if opts.keep && opts.cleanup {
        return Err("--keep 与 --cleanup 互斥".into());
    }
    if opts.cleanup && opts.state_file.is_none() {
        return Err("--cleanup 需要 --state-file <state.json>（--keep 成功时会输出该路径）".into());
    }
    if opts.keep && opts.state_file.is_some() {
        return Err("--state-file 仅用于 --cleanup；--keep 的 state 路径自动生成并输出".into());
    }
    if opts.docker && opts.dsn.is_some() {
        return Err("--docker 与 --dsn 不能同时使用".into());
    }
    if opts.container.is_empty() {
        return Err("--container 不能为空".into());
    }
    if opts.image.is_empty() {
        return Err("--image 不能为空".into());
    }
    if !valid_id(&opts.project) {
        return Err("--project 只能包含字母/数字/-_:. 且长度不超过 128（不能是 . 或 ..）".into());
    }
    if !valid_id(&opts.bench) {
        return Err("--bench 只能包含字母/数字/-_:. 且长度不超过 128（不能是 . 或 ..）".into());
    }
    Ok(())
}

/// Parse CLI arguments. `Ok(None)` means help was requested.
pub fn parse_args(args: &[String]) -> std::result::Result<Option<Options>, String> {
    let mut opts = Options::default();
    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        let (name, inline): (&str, Option<String>) = match raw.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (raw.as_str(), None),
        };
        let take = |i: &mut usize,
                    inline: Option<String>,
                    name: &str|
         -> std::result::Result<String, String> {
            if let Some(value) = inline {
                if value.is_empty() {
                    return Err(format!("{name} 需要一个非空值"));
                }
                return Ok(value);
            }
            *i += 1;
            match args.get(*i) {
                Some(value) if !value.is_empty() && !value.starts_with("--") => Ok(value.clone()),
                _ => Err(format!("{name} 需要一个值")),
            }
        };
        let reject_inline =
            |inline: &Option<String>, name: &str| -> std::result::Result<(), String> {
                if inline.is_some() {
                    Err(format!("{name} 不接受值"))
                } else {
                    Ok(())
                }
            };
        match name {
            "--help" | "-h" => {
                reject_inline(&inline, name)?;
                return Ok(None);
            }
            "--keep" => {
                reject_inline(&inline, name)?;
                opts.keep = true;
            }
            "--cleanup" => {
                reject_inline(&inline, name)?;
                opts.cleanup = true;
            }
            "--docker" => {
                reject_inline(&inline, name)?;
                opts.docker = true;
            }
            "--no-build" => {
                reject_inline(&inline, name)?;
                opts.no_build = true;
            }
            "--json" => {
                reject_inline(&inline, name)?;
                opts.json = true;
            }
            "--host" => opts.host = Some(PathBuf::from(take(&mut i, inline, name)?)),
            "--dsn" => opts.dsn = Some(take(&mut i, inline, name)?),
            "--container" => opts.container = take(&mut i, inline, name)?,
            "--image" => opts.image = take(&mut i, inline, name)?,
            "--port" => {
                let value = take(&mut i, inline, name)?;
                opts.port = value
                    .parse::<u16>()
                    .map_err(|_| "--port 必须是 0..65535 的整数".to_string())?;
            }
            "--project" => opts.project = take(&mut i, inline, name)?,
            "--bench" => opts.bench = take(&mut i, inline, name)?,
            "--state-file" => opts.state_file = Some(PathBuf::from(take(&mut i, inline, name)?)),
            "--timeout" => {
                let value = take(&mut i, inline, name)?;
                let seconds = value
                    .parse::<f64>()
                    .map_err(|_| "--timeout 必须是正数".to_string())?;
                if !seconds.is_finite() || seconds <= 0.0 || seconds > 600.0 {
                    return Err("--timeout 必须在 (0, 600] 秒之间".into());
                }
                opts.timeout = seconds;
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    validate_options(&opts)?;
    Ok(Some(opts))
}
