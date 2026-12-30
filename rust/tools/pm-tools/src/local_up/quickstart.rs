use super::flow::{run_demo, validate_demo_manifest};
use super::host::{host_env, make_tokens, resolve_host, run_migrate, shutdown_signal, start_host};
use super::http::request;
use super::pg::{choose_pg, reserve_schema};
use super::render::{print_summary, render_cleanup_summary, report_failure};
use super::state::{cleanup_resources, cleanup_state, write_keep_state, Resources};
use super::util::{create_private_dir, free_port, random_hex, truncate_tail};
use super::{
    require, Failure, Options, Result, EXIT_API, EXIT_CLEANUP, EXIT_HOST, EXIT_MIGRATE, EXIT_OK,
    EXIT_PREREQ,
};
use reqwest::{redirect::Policy, Client, Method};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Child;

pub(super) async fn run_cleanup(opts: &Options) -> u8 {
    let Some(state_path) = opts.state_file.clone() else {
        let failure = Failure::new(EXIT_PREREQ, "--cleanup 需要 --state-file <state.json>");
        report_failure(opts, &failure);
        return failure.code;
    };
    match cleanup_state(&state_path, opts.timeout).await {
        Ok(summary) => {
            if opts.json {
                print_summary(opts, &summary);
            } else {
                render_cleanup_summary(&summary);
            }
            EXIT_OK
        }
        Err(failure) => {
            report_failure(opts, &failure);
            failure.code
        }
    }
}

async fn quickstart_impl(
    opts: &Options,
    summary: &mut Value,
    child: &mut Option<Child>,
    resources: &mut Resources,
) -> Result<()> {
    eprintln!("ProofMesh 本地一键跑通：开始");
    validate_demo_manifest(&opts.bench)?;

    // Explicit --port: fail fast if something already listens there, before any
    // resource is created (reduces the chance of sending a token to a foreign service).
    let requested_port = if opts.port == 0 {
        0
    } else {
        let listener = std::net::TcpListener::bind(("127.0.0.1", opts.port)).map_err(|error| {
            Failure::new(
                EXIT_HOST,
                format!(
                    "显式 --port {} 无法在 127.0.0.1 上绑定（可能已被占用）：{error}",
                    opts.port
                ),
            )
        })?;
        drop(listener);
        opts.port
    };

    let host = resolve_host(opts).await?;
    summary["host_binary"] = json!(host.display().to_string());

    let pg = choose_pg(opts, &mut resources.pg_cleanup).await?;
    let dsn = pg.dsn.clone();
    eprintln!("[pg] {}", pg.desc);
    summary["postgres_desc"] = json!(pg.desc);
    resources.pg_cleanup = Some(pg.cleanup.clone());
    resources.dsn = Some(dsn.clone());

    // Atomically CREATE the random schema; reserve_schema records the candidate
    // and marks it owned before awaiting, so cancellation/failure always cleans
    // up whatever this run may have created.
    let schema = reserve_schema(&dsn, resources).await?;
    eprintln!("[pg] 临时 schema：{schema}");
    summary["schema"] = json!(schema);
    if !resources.schema_owned || resources.schema.as_deref() != Some(schema.as_str()) {
        return Err(Failure::new(
            EXIT_MIGRATE,
            "临时 schema 所有权登记不一致，拒绝继续",
        ));
    }

    eprintln!("[migrate] pm-host --migrate …");
    let migrate_stdout = run_migrate(&host, &dsn, &schema).await?;
    let migrate_line = migrate_stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .unwrap_or_else(|| "(migrate 无输出)".to_string());
    summary["migrate"] = json!(migrate_line);
    eprintln!("[migrate] {migrate_line}");

    // Host.
    let port = if requested_port == 0 {
        free_port()?
    } else {
        requested_port
    };
    let secret = random_hex(16)?;
    let tokens = make_tokens(&secret);
    resources.tokens = Some(tokens.clone());
    resources.port = port;

    let run_dir = create_private_dir()?;
    let log_path = run_dir.join("host.log");
    resources.run_dir = Some(run_dir);
    resources.log_path = Some(log_path.clone());
    let envs = host_env(&dsn, &schema, port, &tokens);
    eprintln!("[host] 启动 pm-host（127.0.0.1:{port}，capabilities=health,projects）…");
    let plan_token = tokens
        .get("Plan")
        .ok_or_else(|| Failure::new(EXIT_HOST, "缺少 Plan 令牌"))?;
    let pid = start_host(&host, &envs, port, &log_path, opts.keep, plan_token, child).await?;
    let base = format!("http://127.0.0.1:{port}/api/v4/projects");
    summary["host"] = json!({
        "pid": pid,
        "port": port,
        "base_url": base,
        "capabilities": "health,projects",
        "log": log_path.display().to_string(),
    });
    eprintln!("[host] pm-host 已启动：pid={pid}  {base}");

    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs_f64(opts.timeout))
        .build()
        .map_err(|error| Failure::new(EXIT_API, format!("无法构造 HTTP 客户端：{error}")))?;

    // Liveness/authorization probe: /api/health is 401 anonymously and 200 for a
    // named member token. This is the real protected-route contract (no fallback
    // upstream is configured or consulted).
    let health_url = format!("http://127.0.0.1:{port}/api/health");
    let (anonymous_status, _) = request(&client, &Method::GET, &health_url, None, None).await?;
    require(
        anonymous_status == 401,
        format!("/api/health 匿名请求期望 401，实际 {anonymous_status}"),
    )?;
    let (health_status, _) = request(
        &client,
        &Method::GET,
        &health_url,
        tokens.get("Plan").map(String::as_str),
        None,
    )
    .await?;
    require(
        health_status == 200,
        format!("/api/health 带成员令牌期望 200，实际 {health_status}"),
    )?;
    summary["checks"]["anonymous_health_401"] = json!(true);
    summary["checks"]["plan_health_200"] = json!(true);

    run_demo(&client, &base, &tokens, opts, summary).await?;
    summary["project_owner"] = summary
        .get("project")
        .and_then(|project| project.get("owner_id"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(())
}

pub(super) async fn run_quickstart(opts: Options) -> u8 {
    let mut summary = json!({
        "ok": true,
        "checks": {},
        "project_id": opts.project,
        "bench_id": opts.bench,
    });
    let mut child: Option<Child> = None;
    let mut resources = Resources::default();

    let outcome = {
        let run = quickstart_impl(&opts, &mut summary, &mut child, &mut resources);
        tokio::select! {
            result = run => result,
            _ = shutdown_signal() => Err(Failure::new(EXIT_API, "收到终止信号（Ctrl-C/SIGTERM），已中断并清理")),
        }
    };

    match outcome {
        Ok(()) if opts.keep => {
            match write_keep_state(&opts, &summary, &resources, child.as_ref()).await {
                Ok(state_path) => {
                    summary["state_file"] = json!(state_path.display().to_string());
                    summary["cleanup"] = json!(format!(
                        "保留（--keep）；state 文件：{}",
                        state_path.display()
                    ));
                    eprintln!("[keep] 资源已保留；状态文件：{}", state_path.display());
                    eprintln!(
                        "[keep] Host：{}（tokens 见 state 文件，不要提交或分享）",
                        summary["host"]["base_url"].as_str().unwrap_or("")
                    );
                    eprintln!(
                        "[keep] 清理：local-up --cleanup --state-file \"{}\"",
                        state_path.display()
                    );
                    // Keep the child and run directory alive: kill_on_drop was
                    // disabled for --keep, so dropping `child` does not stop it.
                    print_summary(&opts, &summary);
                    EXIT_OK
                }
                Err(failure) => {
                    let errors = cleanup_resources(&mut resources, &mut child).await;
                    let failure = merge_cleanup_errors(failure, &errors);
                    report_failure(&opts, &failure);
                    failure.code
                }
            }
        }
        Ok(()) => {
            let errors = cleanup_resources(&mut resources, &mut child).await;
            if errors.is_empty() {
                summary["cleanup"] = json!("已清理（host 进程停止，临时 schema/容器已删除）");
                print_summary(&opts, &summary);
                EXIT_OK
            } else {
                let message = format!(
                    "流程成功，但清理失败：{}；残留 schema={:?}。",
                    errors.join("；"),
                    resources.schema
                );
                summary["cleanup"] = json!(format!("失败：{}", errors.join("；")));
                let failure = Failure::new(EXIT_CLEANUP, message);
                report_failure(&opts, &failure);
                EXIT_CLEANUP
            }
        }
        Err(failure) => {
            let log_tail = resources
                .log_path
                .as_ref()
                .map(|path| (path.display().to_string(), truncate_tail(path, 40)));
            let errors = cleanup_resources(&mut resources, &mut child).await;
            let mut failure = merge_cleanup_errors(failure, &errors);
            if let Some((path, tail)) = log_tail {
                if tail != "(日志为空)" && tail != "(日志不可读)" {
                    failure.message =
                        format!("{}\nhost 日志尾部（{path}）：\n{tail}", failure.message);
                }
            }
            report_failure(&opts, &failure);
            failure.code
        }
    }
}

fn merge_cleanup_errors(mut failure: Failure, errors: &[String]) -> Failure {
    if !errors.is_empty() {
        failure.message = format!("{}；另外清理失败：{}", failure.message, errors.join("；"));
        if failure.code == EXIT_OK {
            failure.code = EXIT_CLEANUP;
        }
    }
    failure
}
