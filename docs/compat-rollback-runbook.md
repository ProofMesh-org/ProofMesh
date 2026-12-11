# 跨仓独立回滚手册骨架（#277）

回滚路径与留痕格式。部署侧模板（systemd / Caddy / 双上游切换）以 #287 的
deploy/ 文档为准；本手册只承载验收级回滚步骤与留痕。

## 路径一：仅回退 web 静态制品

1. 记录当前组合 id 与 manifest 条目（`docs/compat-manifest.json`）。
2. 将 `proofmesh-web` 静态制品切到上一受支持版本（部署操作走 #287 模板）。
3. 验证：登录页与公开大屏可达、鉴权查询正常、Engine 与数据库未动。
4. 确认在途租约不失效（#277 正文要求：跨版本升级后在途租约保持有效）。
5. 留痕：日期、组合 id、操作、结果、验证命令输出。

## 路径二：仅回退 client 版本

1. 记录当前组合 id。
2. 将成员客户端切到上一版本（旧安装 URL 入口保留）。
3. 验证：旧安装 URL 可拉取、旧命令可用、登录与认领链路正常。
4. 留痕格式同路径一。

## 留痕格式

```text
date: <ISO8601>
combination: <manifest id>
path: web-static | client | engine
action: <一句话操作>
result: pass | fail
evidence: <验证命令与输出所在路径或链接>
```

## 与 #317 的关系

#317 DoD4 的「<10s 一键回滚演练」是 Engine 侧灰度回滚（Nginx upstream /
环境变量开关），与本手册的跨仓制品回滚是两条独立路径；演练留痕各自记录，
不互相替代。