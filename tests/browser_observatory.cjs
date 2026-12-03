// Optional browser acceptance check. The pytest fixture supplies a temporary Host and credentials over stdin.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {chromium} = require('playwright');
const {base, credential, member, binary, lean} = JSON.parse(fs.readFileSync(0, 'utf8'));

async function check() {
  const browser = await chromium.launch({executablePath: binary, headless: true});
  try {
    const context = await browser.newContext({viewport: {width: 390, height: 840},
      permissions: ['clipboard-read', 'clipboard-write']});
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.goto(base + '/live');
    await page.locator('#live-clock').waitFor();
    assert.equal(await page.locator('#host-version').textContent(), 'v2.11.0');
    assert(await page.locator('#update-banner').isHidden());
    const worker = page.locator('#live-workers tr').filter({hasText:'browser-worker'});
    await worker.getByText('2.6.0 · 可升级', {exact:true}).waitFor();
    const clock = await page.locator('#host-clock').textContent();
    await page.waitForFunction(previous => document.querySelector('#host-clock').textContent !== previous, clock);
    assert.equal(await page.locator('#kpis article').count(), 6);
    assert.equal(await page.locator('#live-members').getByText(member, {exact: true}).count(), 1);
    for (const table of ['#live-provers', '#live-models']) {
      await page.locator(table).getByText('[U]', {exact:true}).waitFor();
    }
    await page.getByText('数学能力分级 · FrontierMath v2 · MathArena').click();
    await page.locator('#tier-rubric').getByText(/gpt-6.2-astra/).waitFor();
    assert.equal(await page.locator('#browser-injection').count(), 0);
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
    await page.locator('#live-tasks button').last().click();
    await page.getByText('请输入有效的访问令牌以连接 Host').waitFor();
    assert(await page.locator('#workspace').isHidden());
    await page.locator('#token').fill(credential);
    await page.locator('#auth button').click();
    await page.locator('#workspace').waitFor();
    assert.equal(await page.locator('#tasks').inputValue(), 'second');
    assert.equal(await page.locator('#note-kind').inputValue(), 'planner_broadcast');
    const answers = ['hard', 'A'];
    const routingDialog = dialog => dialog.accept(answers.shift());
    page.on('dialog', routingDialog);
    await page.getByRole('button', {name:'调整分级'}).click();
    await page.locator('#nodes').getByText('≥A', {exact:true}).waitFor();
    page.off('dialog', routingDialog);
    await page.locator('#queue-model').fill('gpt-6.2-astra');
    await page.locator('#queue-model').press('Tab');
    await page.locator('#queue').getByText('攻坚 hard').waitFor();
    await page.locator('#queue').getByText('≥A').waitFor();
    await page.getByRole('link', {name:'管理员', exact:true}).click();
    const cap = page.getByLabel('Planner 优先级上限');
    await cap.fill('61');
    await cap.locator('..').getByRole('button', {name:'应用'}).click();
    await page.locator('#admin-feedback').getByText('Planner 优先级上限已更新。').waitFor();
    await page.locator('#admin-controls').getByText('当前 61 · 启动值 80').waitFor();
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
    await cap.locator('..').getByRole('button', {name:'恢复启动值'}).click();
    await page.locator('#admin-controls').getByText('当前 80 · 启动值 80').waitFor();
    await page.getByRole('button', {name:'退出管理'}).click();
    assert.equal(await page.locator('#admin-controls input').count(), 0);
    await page.locator('#token').fill(credential);
    await page.locator('#auth button').click();
    await cap.waitFor();
    const direct = await context.newPage();
    await direct.goto(base + '/admin');
    await direct.locator('#admin-access').getByText('请在上方连接管理员或 Host 令牌。').waitFor();
    assert(await direct.locator('#admin-content').isHidden());
    await direct.close();
    await page.getByRole('link', {name:'任务工作台', exact:true}).click();
    await page.locator('#tasks').selectOption('second');
    await page.locator('#workspace').waitFor();
    const visitor = await context.newPage();
    await visitor.goto(base + '/live');
    await visitor.locator('#live-notes').getByText('暂无公告').waitFor();
    const content = '<b>请核对第二个节点的假设</b>';
    await page.locator('#note-node').selectOption('secondRoot');
    await page.locator('#note-content').fill(content);
    await page.getByRole('button', {name:'发布公告'}).click();
    await page.locator('#task-notes').getByText(content, {exact:true}).waitFor();
    assert.equal(await page.locator('#task-notes b').count(), 0);
    await visitor.bringToFront();
    await visitor.locator('#live-notes').getByText('共 1 条公告', {exact:true}).waitFor();
    assert.equal(await visitor.getByText(content, {exact:true}).count(), 0);
    // Switch fields during the delay to exercise the second focus check before reload.
    let hostVersion = '2.12.0';
    await visitor.route('**/api/cluster/live', async route => {
      const response = await route.fetch();
      const body = await response.json();
      body.runtime.version = hostVersion;
      await route.fulfill({response, json:body});
    });
    await visitor.locator('#update-banner').getByText(/v2.12.0/).waitFor();
    await visitor.locator('#token').fill('draft');
    await visitor.waitForTimeout(1700);
    assert.equal(await visitor.locator('#token').inputValue(), 'draft');
    await Promise.all([visitor.waitForEvent('load'), visitor.getByRole('button', {name:'立即刷新'}).click()]);
    await visitor.locator('#host-version').getByText('v2.12.0', {exact:true}).waitFor();
    assert(await visitor.locator('#update-banner').isHidden());
    hostVersion = '2.13.0';
    await visitor.locator('#update-banner').getByText(/v2.13.0/).waitFor();
    await visitor.waitForEvent('load');
    await visitor.locator('#host-version').getByText('v2.13.0', {exact:true}).waitFor();
    assert(await visitor.locator('#update-banner').isHidden());
    await visitor.close();
    const dashboard = await (await page.request.get(base + '/live')).text();
    assert(!/innerHTML|outerHTML|insertAdjacentHTML|localStorage|sessionStorage/.test(dashboard));
    if (lean) {
      const path = base + '/api/tasks/second/proposals';
      const headers = {Authorization:'Bearer ' + credential};
      const rationale = '<b id="proposal-injection">保留已有证明</b>';
      for (const [label, status] of [['拒绝', 'REJECTED'], ['采纳重拆', 'APPROVED']]) {
        const response = await page.request.post(path, {headers, data:{
          target_node_id:'secondRoot', glue_proof:'by exact NewStep', rationale,
          child_specs:[{node_id:'NewStep', statement:'True'}]
        }});
        assert.equal(response.status(), 201);
        const {proposal} = await response.json();
        await page.locator('#refresh').click();
        await page.locator('#proposals').getByText(rationale, {exact:true}).waitFor();
        assert.equal(await page.locator('#proposal-injection').count(), 0);
        await page.locator('#proposals').getByRole('button', {name:label}).click();
        await page.locator('#proposals').getByText('暂无待审提案').waitFor();
        const listed = await (await page.request.get(path + '?status=' + status, {headers})).json();
        assert(listed.proposals.some(p => p.proposal_id === proposal.proposal_id));
      }
      await page.locator('#nodes').getByText('NewStep', {exact:true}).first().waitFor();
    }
    await page.getByRole('link', {name: '快速拉人加入'}).click();
    assert.equal(await page.locator('#invite-url').inputValue(), base);
    await page.locator('#invite-member').fill('bob');
    await page.locator('#invite-task').fill('second');
    for (const [client, command] of [['codex','codex mcp add'],['claude-code','claude mcp add-json'],['cursor',null],['continue',null]]) {
      await page.locator('#invite-client').selectOption(client);
      const setup = await page.locator('#join-command').textContent();
      const config = await page.locator('#client-config').textContent();
      const configSection = page.locator('#client-config-section');
      assert(setup.includes('/tmp/proofmesh-sandbox'));
      if (command) {
        assert(setup.includes(command));
        assert(await configSection.isHidden());
        assert.equal(config, '');
      } else {
        assert(!setup.includes('mcpServers') && !setup.includes('- name: proofmesh'));
        assert(await configSection.isVisible());
        assert(config.includes(client === 'continue' ? 'mcpServers:' : '"mcpServers"'));
        assert((await page.locator('#client-config-path').textContent()).includes(client === 'continue' ? '.continue/config.yaml' : '.cursor/mcp.json'));
      }
      const promptText = await page.locator('#agent-prompt').textContent();
      assert(!/pip install|codex mcp add|claude mcp add-json/.test(promptText));
      if (client === 'claude-code') assert(setup.includes('--disallowedTools') && setup.includes('mcp__proofmesh__*'));
      if (client === 'codex') assert(setup.includes('--sandbox read-only') && setup.includes('--disable shell_tool'));
      if (client === 'cursor') assert(setup.includes('ProofMesh.git@v2.11.0'));
      assert(promptText.includes('task_ids=["second"]'));
      assert(promptText.includes('https://github.com/zhu-chen/ProofMesh'));
      assert(promptText.includes('UNTRUSTED_PEER_DATA'));
      for (const field of ['task_bulletin', 'list_notes', 'post_note', 'untrusted_peer']) assert(promptText.includes(field));
      assert(promptText.includes('propose_replan'));
      assert(promptText.includes('PROOFMESH_TOKEN') && promptText.includes('get_model_tiers'));
    }
    await page.locator('#invite-client').selectOption('codex');
    await page.locator('#invite-url').fill('https://team.example.org/proofmesh');
    const windowsCommand = await page.locator('#windows-command').textContent();
    assert(windowsCommand.startsWith('codex mcp add proofmesh --url https://team.example.org/proofmesh/mcp'));
    assert(!windowsCommand.includes("'"));
    assert(await page.locator('#windows-command-section').isVisible());
    await page.locator('#invite-client').selectOption('claude-code');
    assert((await page.locator('#windows-command').textContent()).includes('scope user proofmesh "'));
    await page.locator('#invite-role').selectOption('prover');
    await page.locator('#invite-client').selectOption('cursor');
    assert(await page.locator('#windows-command-section').isHidden());
    await page.locator('#invite-url').fill(base);
    for (const role of ['planner', 'planner+verifier', 'prover+verifier', 'verifier']) {
      await page.locator('#invite-role').selectOption(role);
      if (role.startsWith('planner')) {
        const prompt = await page.locator('#agent-prompt').textContent();
        assert(prompt.includes('元认知层') && prompt.includes('[meta]'));
        assert(prompt.includes('get_metacognition_report') && prompt.includes('预测覆盖率'));
        assert(prompt.includes('set_node_routing') && prompt.includes('difficulty="chore"'));
        assert(prompt.includes('keep_children') && prompt.includes('Web Console'));
        assert(prompt.includes('recent_notes') && prompt.includes('post_note(kind="planner_broadcast")'));
      }
      if (role.includes('verifier')) {
        await page.locator('#invite-own').check();
        assert((await page.locator('#join-command').textContent()).includes('--only-own'));
      }
      const admin = await page.locator('#admin-command').textContent();
      assert(admin.includes("'bob'") && admin.includes('proofmesh init-tokens'));
      assert(!(await page.locator('#invite').textContent()).includes(credential));
    }
    await page.locator('#invite-role').selectOption('prover');
    await page.locator('#invite-client').selectOption('cursor');
    await page.locator('[data-copy="join-command"]').click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), await page.locator('#join-command').textContent());
    await page.locator('[data-copy="client-config"]').click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), await page.locator('#client-config').textContent());
    await page.locator('#invite-client').selectOption('codex');
    await page.locator('[data-copy="windows-command"]').click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), await page.locator('#windows-command').textContent());
    await page.locator('#invite-url').fill('https://name:private@example.invalid');
    assert(await page.locator('[data-copy="join-command"]').isDisabled());
    assert(await page.locator('[data-copy="client-config"]').isDisabled());
    assert(await page.locator('[data-copy="windows-command"]').isDisabled());
    const panel = page.locator('#admin-invites-panel');
    await panel.waitFor();
    assert.equal(await panel.locator('#create-uses').inputValue(), '20');
    assert.deepEqual(await panel.locator('#create-role option').evaluateAll(opts => opts.map(o => o.value)), ['prover', 'planner']);
    await panel.locator('#create-role').selectOption('planner');
    assert.equal(await panel.locator('#create-uses').inputValue(), '1');
    await panel.locator('#create-role').selectOption('prover');
    assert.equal(await panel.locator('#create-uses').inputValue(), '20');
    await panel.locator('#create-note').fill('<b id="invite-injection">invite</b>');
    await panel.getByRole('button', {name:'生成邀请码（免重启生效）'}).click();
    await panel.locator('#created-result').waitFor();
    await panel.locator('[data-copy="created-url"]').click();
    const link = await page.evaluate(() => navigator.clipboard.readText());
    const guest = await context.newPage();
    guest.on('pageerror', error => errors.push(error.message));
    await guest.goto(link);
    assert.equal(new URL(guest.url()).hash, '#invite');
    assert(await guest.locator('#admin-invites-panel').isHidden());
    assert(await guest.locator('#redeem-role-planner-wrap').isHidden());
    assert((await guest.locator('#redeem-code').inputValue()).startsWith('pmi_'));
    await guest.locator('#redeem-member').fill('browser-member');
    await guest.locator('#redeem-role-verifier').check();
    await guest.locator('#redeem-submit').click();
    await guest.locator('#redeem-result').waitFor();
    const bearer = await guest.locator('#redeem-token').textContent();
    assert(bearer.startsWith('pm_'));
    assert.equal(await guest.locator('#invite-role').inputValue(), 'prover+verifier');
    assert(await guest.locator('#invite-own').isChecked());
    assert.equal(await guest.locator('#invite-member').inputValue(), 'browser-member');
    assert((await guest.locator('#agent-prompt').textContent()).includes('browser-member'));
    assert((await guest.locator('#redeem-powershell').textContent()).includes(bearer));
    const health = () => guest.evaluate(async secret => (await fetch('/api/health',
      {headers:{Authorization:'Bearer ' + secret}})).status, bearer);
    assert.equal(await health(), 200);
    guest.once('dialog', dialog => dialog.accept()); // The member has saved the one-time token.
    await guest.getByRole('link', {name:'任务工作台'}).click();
    await guest.locator('#token').fill(bearer);
    await guest.locator('#auth button').click();
    await guest.locator('#workspace').waitFor();
    assert.equal(await guest.locator('#note-kind').inputValue(), 'mathlib_tip');
    assert.equal(await guest.locator('#note-kind option[value="planner_broadcast"]').count(), 0);
    await page.getByRole('link', {name:'快速拉人加入'}).click();
    const row = panel.locator('#admin-tokens tr').filter({hasText:'browser-member'});
    await row.getByRole('button', {name:'设为可信算力'}).click();
    await row.getByText('trusted_verifier').waitFor();
    await row.getByRole('button', {name:'取消可信'}).click();
    await row.getByText('draft_verifier').waitFor();
    await row.getByRole('button', {name:'吊销'}).click();
    await row.getByText('已吊销').waitFor();
    assert.equal(await health(), 401);
    assert.equal(await panel.locator('#invite-injection').count(), 0);
    await guest.reload();
    assert.equal(await guest.locator('#redeem-token').textContent(), '');
    assert.equal(await guest.locator('#redeem-code').inputValue(), '');
    await page.locator('#token').fill('');
    await page.locator('#auth button').click();
    assert.equal(await page.locator('#created-code').textContent(), '');
    assert(await panel.isHidden());
    assert.equal(await page.locator('#nodes').textContent(), '');
    assert.equal(await page.locator('#proof').textContent(), '');
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}
check().catch(error => { console.error(error.stack); process.exitCode = 1; });
