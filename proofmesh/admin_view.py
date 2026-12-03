"""Administrator tab for the shared Host console."""

PANEL = """
<div id="admin" hidden>
<div class="row heading"><h2>管理员控制台</h2><div class="row">
<small class="note" id="admin-asof"></small><button type="button" id="admin-logout" hidden>退出管理</button></div></div>
<p id="admin-access" role="status">请在上方连接管理员或 Host 令牌。</p>
<div id="admin-content" hidden>
<div class="kpis" id="admin-metrics"></div>
<section><div class="row heading"><h2>需要关注</h2><a href="#live">查看集群明细</a></div>
<div id="admin-alerts"></div></section>
<section id="admin-pool" hidden><h2>远程验证节点</h2><p id="admin-jobs" class="note"></p>
<div id="admin-workers" class="table-wrap"></div></section>
<section><h2>在线配置</h2><p id="admin-persistence" class="note"></p>
<div class="task-grid" id="admin-controls"></div><output id="admin-feedback" aria-live="polite"></output></section>
<section><details><summary><strong>部署配置与生效值</strong></summary>
<p class="note">修改启动参数或服务环境后重启 Host。工具链目录、镜像和身份凭据仅显示配置状态。</p>
<div class="table-wrap" id="admin-deployment"></div></details></section>
<section><h2>协作管理</h2><div class="row toolbar"><a href="#invite">管理邀请码与成员信任</a>
<a href="#workbench">管理任务策略与节点</a></div>
<details><summary>Worker 和客户端的配置位置</summary>
<p>在 Worker 的 verifier.json 或 verifier-worker 启动参数中设置身份、后端、并发、只验证本人草稿、心跳、长轮询、沙箱及自动升级。在成员的 MCP 客户端设置模型、接入地址、令牌环境变量和调用预算。</p></details></section>
</div></div>
"""

SCRIPT = r"""
el('admin-logout').onclick = () => {
  el('token').value = '';
  el('auth').requestSubmit();
};
function clearAdminSettings() {
  el('admin-logout').hidden = true;
  el('admin-content').hidden = true;
  for (const id of ['admin-asof','admin-metrics','admin-alerts','admin-controls','admin-deployment','admin-workers','admin-jobs','admin-feedback','admin-persistence'])
    el(id).replaceChildren();
  el('admin-access').hidden = false;
  el('admin-access').textContent = '请在上方连接管理员或 Host 令牌。';
}
function settingEditor(c) {
  const card = element('article'), form = element('form'), input = element('input');
  card.dataset.key = c.key;
  const label = element('label', c.label), current = element('small'), save = element('button', '应用');
  input.id = 'setting-' + c.key;
  label.htmlFor = input.id;
  input.type = 'number';
  input.required = true;
  input.min = c.min;
  input.max = c.max;
  input.step = c.integer ? '1' : 'any';
  const reset = element('button', '恢复启动值');
  reset.type = 'button';
  form.append(input, save, reset);
  card.append(label, element('small', c.help), current, form);
  let expected = c.value, dirty = false, busy = false;
  input.oninput = () => { dirty = true; };
  card.sync = next => {
    current.textContent = '当前 ' + next.value + ' · 启动值 ' + next.startup;
    if (!dirty && !busy) {
      input.value = next.value;
      expected = next.value;
    }
    reset.disabled = busy || !next.overridden;
  };
  async function write(value) {
    if (busy) return;
    busy = input.disabled = save.disabled = reset.disabled = true;
    try {
      await api('/api/admin/settings', {key:c.key, expected, value});
      if (!card.isConnected) return;
      dirty = false;
      el('admin-feedback').textContent = c.label + '已更新。';
    } catch (error) {
      if (!card.isConnected) return;
      // A conflict requires a fresh baseline and an explicit new edit.
      if (error.status === 409) dirty = false;
      el('admin-feedback').textContent = error.message;
    } finally {
      busy = input.disabled = save.disabled = false;
      if (card.isConnected) await update();
    }
  }
  form.onsubmit = event => { event.preventDefault(); write(input.valueAsNumber); };
  reset.onclick = () => write(null);
  return card;
}
function renderAdminSettings(config, live) {
  const {runtime:r, online, outcomes:o} = live, v = online.verifiers;
  el('admin-logout').hidden = false;
  el('admin-access').hidden = true;
  el('admin-content').hidden = false;
  el('admin-asof').textContent = '更新于 ' + new Date(r.server_time * 1000).toLocaleTimeString();
  const metrics = [
    ['在线节点', online.total_nodes, 'Planner ' + online.planners + ' · Prover ' + online.provers + ' · Verifier ' + v.online_workers],
    v.verifier_mode === 'remote' ? ['等待验证', v.jobs.QUEUED, '占用槽位 ' + v.busy_slots + ' / ' + v.total_slots] :
      ['本机编译并发', live.local_concurrency, 'Host 配置的最大并发数'],
    ['验证通过率', r.verify_runs_total ? r.verify_pass_rate_pct + '%' : '—', r.verify_runs_passed + ' / ' + r.verify_runs_total + ' 次通过 · ' + v.backend],
    ['活跃任务', o.tasks_active, '已合并 ' + o.tasks_merged + ' / ' + o.tasks_total],
    ['活跃租约', o.leased_nodes, '开放节点 ' + o.open_nodes + ' · 待重拆 ' + o.needs_replan_nodes],
    ['待审批提案', o.pending_replan_proposals, '已采纳拆分 ' + o.accepted_decompositions],
  ];
  el('admin-metrics').replaceChildren(...metrics.map(([name, value, note]) => {
    const card = element('article');
    card.append(element('h3', name), element('strong', value), element('small', note));
    return card;
  }));
  el('admin-alerts').replaceChildren(...(live.alerts.length ? live.alerts.map(a => element('p', a.message)) :
    [element('p', '当前没有集群告警。', 'note')]));
  el('admin-pool').hidden = !live.workers;
  if (live.workers) {
    el('admin-jobs').textContent = '排队 ' + v.jobs.QUEUED + ' · 已认领 ' + v.jobs.CLAIMED +
      ' · 已完成 ' + v.jobs.DONE + ' · 失败 ' + v.jobs.FAILED + ' · 过期 ' + v.jobs.EXPIRED;
    drawTable('admin-workers', ['节点','心跳','信任','占用 / 容量','版本'], live.workers.map(w =>
      [w.worker_id, w.status === 'ONLINE' ? '在线' : '已过期', w.trusted ? '可信' : '草稿',
       w.active_jobs + ' / ' + w.max_concurrency, w.worker_version || '未知']));
  }
  el('admin-persistence').textContent = config.persistent ? '更改立即生效，并在 Host 重启后载入。' :
    '更改仅在本次 Host 运行期间生效。启动时指定 --admin-settings-file 可保存更改。';
  const controls = el('admin-controls');
  const keys = new Set(config.controls.map(setting => setting.key));
  for (const card of Array.from(controls.children)) {
    if (!keys.has(card.dataset.key)) card.remove();
  }
  for (const setting of config.controls) {
    const card = el('setting-' + setting.key)?.closest('article') || controls.appendChild(settingEditor(setting));
    card.sync(setting);
  }
  drawTable('admin-deployment', ['配置项','生效值','修改入口'], config.deployment.map(([label,value,source]) =>
    [label, typeof value === 'boolean' ? (value ? '是' : '否') : value, source]));
}
"""
