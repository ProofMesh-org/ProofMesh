"""Task-scoped dispatch captures share eligibility with claims and preserve host state."""

import json
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict

import pytest

from proofmesh import cli
from proofmesh.db import ProofMeshDB
from proofmesh.dispatch_pilot import capture, replay
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import RemoteVerifier
from suite_helpers import mock_service
from test_exploration import claim, orders, setup_task
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


def agent(name, model='gpt-5.4'):
    return dict(agent_id=name, model_id=model)


def test_task_capture_and_fixed_budget_cli(tmp_path, capsys, monkeypatch):
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    keys, tokens = roster(admin='admin', alpha='prover', beta='prover')
    with mock_service(tmp_path / 'board') as service, team_server(service, tokens) as base:
        service.create_task(**task('pilot'))
        service.create_task(**task('other'))
        payload = dict(task_id='pilot', role='prover', sessions=[agent('alpha:a', 'gpt-6-astra'), agent('beta:b')])
        url = '/api/admin/dispatch/capture'
        assert request(base, url, payload, keys['alpha'])[0] == 403
        malformed = dict(payload, sessions=[agent('alpha:invalid suffix')])
        assert request(base, url, malformed, keys['admin'])[0] == 400
        before = service.db.conn.total_changes
        paths = []
        for i in range(3):
            sessions = tmp_path / 'sessions.json'
            sessions.write_text(json.dumps(payload['sessions']))
            assert cli.main(['dispatch-capture', '--task-id', 'pilot', '--role', 'prover', '--sessions', str(sessions),
                             '--url', base, '--token', keys['admin']]) == 0
            path = tmp_path / f'{i}.json'
            path.write_text(capsys.readouterr().out)
            paths.append(path)
        assert service.db.conn.total_changes == before
        args = [arg for path in paths for arg in ('--capture', str(path))]
        assert cli.main(['dispatch-replay', '--task-id', 'pilot', '--budget', '2', *args]) == 0
        result = json.loads(capsys.readouterr().out)
        assert result['decisions_used'] == 2 and result['captures_after_budget'] == 1
        first, second = result['decisions']
        assert first['baseline']['session'] == 'alpha:a' and first['recommended']['session'] == 'beta:b'
        assert first['recommended']['work_id'] == 'pilotRoot' and second['recommended']['repeated_work']
        assert first['baseline']['tier'] == 'S' and first['recommended']['tier'] == 'B'
        assert result['sessions'][0]['repeatedly_skipped'] and result['sessions'][0]['recommended_skips'] == 2
        payload['sessions'][0] = agent('alpha:a', 'gpt-5.2')
        status, switched = request(base, url, payload, keys['admin'])
        assert status == 200 and not switched['sessions'][0]['candidates']
        first_capture = json.loads(paths[0].read_text())
        stats = replay([first_capture, switched], 'pilot', 2)['sessions']
        assert {s['tier'] for s in stats} == {'S', 'B', 'C'}
        assert {(s['model_id'], s['eligible']) for s in stats if s['session'] == 'alpha:a'} == {('gpt-6-astra', 1), ('gpt-5.2', 0)}
        with pytest.raises(ValueError, match='same task'):
            replay([dict(first_capture, task_id='other')], 'pilot', 2)
        with pytest.raises(ValueError, match='timestamp'):
            replay([switched, dict(first_capture, captured_at=switched['captured_at'] - 1)], 'pilot', 2)
        with pytest.raises(ValueError, match='duplicate capture'):
            replay([switched, switched], 'pilot', 2)


def test_research_and_planner_capture_respects_scope_and_quota(tmp_path):
    keys, tokens = roster(admin='admin', lead='planner', other='planner', a='prover', b='prover')
    with mock_service(tmp_path / 'board') as service, team_server(service, tokens) as base:
        setup_task(service, exploration_active_limit=2)
        reserved, = orders(service, ['Restricted'], assigned_to='a')
        free, = orders(service, ['General'])
        sessions = [agent('b'), agent('a')]
        def preview(role, sessions):
            status, result = request(base, '/api/admin/dispatch/capture', dict(task_id='toy', role=role, sessions=sessions), keys['admin'])
            assert status == 200, result
            return [[c['work_id'] for c in item['candidates']] for item in result['sessions']]
        assert preview('researcher', sessions) == [[str(free)], [str(reserved), str(free)]]
        assert preview('researcher', [agent('b', 'deepseek-flash'), agent('a', 'unknown')]) == [[], []]
        with authenticated_as('prover', 'a'):
            assert service.claim_next_exploration('a', 'toy', model_id="gpt-5.4")['work_id'] == reserved
        claim(service, 'b', free)
        orders(service, ['Spare'])
        assert preview('researcher', sessions) == [[], []]
        with service.db.transaction() as conn:
            conn.execute("UPDATE nodes SET status='NEEDS_REPLAN' WHERE node_id='toyRoot'")
        planners = [agent('lead'), agent('other'), agent('a', 'gpt-6-astra')]
        assert preview('planner', planners) == [['toyRoot'], [], []]
        with service.db.transaction() as conn:
            conn.execute("UPDATE tasks SET status='GOLDBACH_STANDBY', backend='lean' WHERE task_id='toy'")
        assert preview('planner', planners) == [[], [], []]
        with service.db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='mock' WHERE task_id='toy'")
        assert preview('planner', planners) == [['toyRoot'], [], []]
        with authenticated_as('planner', 'lead'):
            service.replan_node('toyRoot', proof_body='by trivial')


def test_worker_capture_matches_real_queued_task_and_live_capacity(tmp_path):
    with closing(ProofMeshDB(tmp_path / 'board')) as db:
        ProofMeshService(db, Verifier('mock')).create_task(**task('toy'))
        pool = RemoteVerifier(db, 'mock', l1_timeout=10)
        service = ProofMeshService(db, pool)
        static = [(role, {role}, name) for name, role in [('small', 'verifier'), ('large', 'verifier'), ('private', 'draft_verifier')]]
        for i, (_, _, member) in enumerate(static, 1):
            pool.record_heartbeat(member, member_id=member, trusted=member != 'private', backend='mock', max_concurrency=i)
        sessions = [dict(worker_id=s[-1]) for s in static]
        # A real template verification on the first claim is attributed to the frozen task.
        with ThreadPoolExecutor(1) as executor:
            pending = executor.submit(service.claim_node, 'toyRoot', 'peer', model_id='gpt-5.4')
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                with db.transaction(write=False) as conn:
                    if conn.execute("SELECT 1 FROM verification_jobs WHERE task_id='toy' AND status='QUEUED'").fetchone():
                        break
                time.sleep(.01)
            before = db.conn.total_changes
            snapshot = capture(service, static, 'toy', 'verifier', sessions)
            assert db.conn.total_changes == before
            assert not snapshot['sessions'][2]['candidates']
            decision, = replay([snapshot], 'toy', 1)['decisions']
            assert decision['baseline']['session'] == 'small' and decision['recommended']['session'] == 'large'
            job = pool.claim_job('small', member_id='small', trusted=True, backend='mock')['job']
            assert decision['baseline']['work_id'] == job['job_id'] and 'source' not in json.dumps(snapshot)
            result = Verifier('mock').verify(job['source'], job['expected_signature'], allow_sorry=True)
            pool.complete_job(job['job_id'], 'small', job['lease_epoch'], asdict(result), member_id='small', trusted=True)
            assert pending.result()['node_id'] == 'toyRoot'


def test_shared_drafts_and_certificates_require_current_admission(tmp_path):
    from test_verifier_admission import POLICY_PROBES, SOURCE, _admit, _policy

    policy = tmp_path / 'policy.json'
    _policy(policy)
    with closing(ProofMeshDB(tmp_path / 'board')) as db:
        seed = ProofMeshService(db, Verifier('mock'))
        seed.create_task(**task('toy'))
        seed.create_task(**task('other'))
        pool = RemoteVerifier(db, 'lean', admission_policy=policy)
        service = ProofMeshService(db, pool)
        static = [('draft_verifier', {'draft_verifier'}, 'exporter')]
        worker_capabilities = {'toolchain': 'leanprover/lean4:v4.36.0', 'modules': ['Extension.Real']}
        pool.record_heartbeat('advance', member_id='exporter', backend='lean', worker_version='2.12.0',
                              trusted=False, capabilities=worker_capabilities)
        baseline = pool.policy().baseline_id
        with db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean',merged_source=?,merge_version=1", (SOURCE,))
            pool.certificates.schedule(conn, 'toy', 1, SOURCE)
            for task_id, job_id, trust, modules, affinity in [
                ('toy', 'admitted', 'DRAFT', ['Extension.Real'], 0),
                ('toy', 'grace', 'DRAFT', [], time.time() + 100),
                ('toy', 'formal', 'AUTHORITATIVE', [], 0),
                ('toy', 'missing', 'DRAFT', ['Extension.Missing'], 0),
                ('other', 'outside', 'DRAFT', [], 0), (None, 'legacy', 'DRAFT', [], 0),
            ]:
                conn.execute("""INSERT INTO verification_jobs(task_id,job_id,kind,backend,source,created_at,
                    preferred_member_id,affinity_until,trust_tier,baseline_id,required_imports)
                    VALUES(?,?,'L1','lean',?,0,'peer',?,?,?,?)""",
                    (task_id, job_id, SOURCE, affinity, trust, baseline, json.dumps(modules)))

        def preview(role, **mode):
            snap = capture(service, static, 'toy', role, [dict(worker_id='advance', **mode)])
            return [c['work_id'] for c in snap['sessions'][0]['candidates']]

        assert preview('verifier') == preview('certificate') == []
        shared = _admit(pool, 'exporter', 'advance', tier='shared', baseline_id=baseline,
                        probes=dict.fromkeys(POLICY_PROBES, True))
        assert preview('verifier') == preview('verifier', claim_mode='personal') == preview('certificate') == []
        assert pool.claim_job('advance', member_id='exporter', backend='lean', trusted=False)['job'] is None
        assert preview('verifier', claim_mode='admitted') == ['admitted']
        job = pool.claim_job('advance', member_id='exporter', backend='lean', trusted=False, session=shared['session'])['job']
        assert job['job_id'] == 'admitted'
        pool.complete_job('admitted', 'advance', job['lease_epoch'],
                          asdict(VerifyResult.failure('lean', 'test draft diagnostic')),
                          member_id='exporter', trusted=False, session=shared['session'])
        grant = _admit(pool, 'exporter', 'advance', tier='advanced', baseline_id=baseline,
                       probes=dict(dict.fromkeys(POLICY_PROBES, True), L2=True, CERTIFICATE=True))
        assert preview('certificate') == ['toy']
        pool.record_heartbeat('advance', member_id='exporter', backend='lean', worker_version='2.12.0', trusted=False,
                              max_concurrency=2, active_jobs=1,
                              capabilities={**worker_capabilities, 'reserve_short_slot': True})
        assert preview('certificate') == []
        assert pool.certificates.claim('advance', member_id='exporter', session=grant['session'])['job'] is None
        pool.record_heartbeat('advance', member_id='exporter', backend='lean', worker_version='2.12.0', trusted=False,
                              max_concurrency=2, active_jobs=0,
                              capabilities={**worker_capabilities, 'reserve_short_slot': True})
        worker = [dict(worker_id='advance')]
        observed = [capture(service, static, 'toy', 'certificate', worker) for _ in range(2)]
        assert observed[0]['sessions'][0]['candidates'][0]['free_slots'] == 1
        with db.transaction() as conn:
            conn.execute("UPDATE tasks SET merge_version=2 WHERE task_id='toy'")
            conn.execute("UPDATE certificate_jobs SET merge_version=2 WHERE task_id='toy'")
        observed.append(capture(service, static, 'toy', 'certificate', worker))
        decisions = replay(observed, 'toy', 3)['decisions']
        assert [d['recommended']['repeated_work'] for d in decisions] == [False, True, False]
        # The same advanced worker must also support this revision's certificate overlays and imports.
        from proofmesh.overlays import overlay_profile
        profile = overlay_profile('leanprover/lean4:v4.24.0', None)
        with db.transaction() as conn:
            conn.execute("UPDATE certificate_jobs SET overlay_profile=?,required_imports=? WHERE task_id='toy'",
                         (profile, json.dumps(['Extension.Real'])))
        for supported, certificate_modules, available in [(False, ['Extension.Real'], False), (True, [], False), (True, ['Extension.Real'], True)]:
            pool.record_heartbeat('advance', member_id='exporter', backend='lean', worker_version='2.12.0', trusted=False,
                                  capabilities={'overlay_profiles': {'L1': profile}, 'certificate_overlays': supported,
                                                'modules': ['Extension.Real'], 'certificate_modules': certificate_modules})
            assert bool(preview('certificate')) == available
            if not available:
                assert pool.certificates.claim('advance', member_id='exporter', session=grant['session'])['job'] is None
        assert pool.certificates.claim('advance', member_id='exporter', session=grant['session'])['job']['task_id'] == 'toy'
        assert preview('verifier') == preview('certificate') == []


def test_lower_tier_skip_requires_a_real_eligible_hole(tmp_path):
    with mock_service(tmp_path / 'board') as service:
        service.create_task(**task('toy'))
        static = [('prover', {'prover'}, name) for name in ('small', 'regular')]
        sessions = [agent('small:desk', 'gpt-5.2'), agent('regular:desk')]

        def snapshot():
            return capture(service, static, 'toy', 'prover', sessions)

        initial = snapshot()
        root = service.claim_node('toyRoot', 'author', model_id='gpt-6-astra')
        receipt = service.submit_skeleton('toyRoot', 'author', 'by have h : 0 = 0 := by sorry; trivial',
                                          default_difficulty='normal', lease_epoch=root['lease_epoch'], submission_id='split')
        hole = receipt['holes'][0]['node_id']
        first, second = snapshot(), snapshot()
        second['captured_at'] = first['captured_at']  # Coarse clocks can timestamp two distinct observations alike.
        service.tier_overrides['gpt-5.2'] = 'B'
        rerouted = snapshot()
        result = replay([initial, first, second, rerouted], 'toy', 4)
        decisions = result['decisions']
        assert decisions[0]['baseline']['session'] == 'regular:desk'
        assert decisions[1]['baseline']['work_id'] == decisions[1]['recommended']['work_id'] == hole
        by_tier = {s['tier']: s for s in result['sessions'] if s['session'] == 'small:desk'}
        assert (by_tier['C']['observed'], by_tier['C']['eligible'], by_tier['C']['recommended_skips']) == (3, 2, 2)
        assert by_tier['C']['repeatedly_skipped'] and by_tier['B']['recommended_skips'] == 0
        assert service.claim_next_node('small:desk', model_id='gpt-5.2')['node_id'] == hole


def _agents_post(base, token, tail, payload):
    status, data = request(base, "/api/me/agents" + tail, payload, token)
    assert status in (200, 201), (status, data)
    return data


def test_registered_slot_capture_matches_claims_and_checkpoint_cooldown(tmp_path):
    from test_v03_planner_and_flex import success

    keys, tokens = roster(admin='admin', lead='planner')
    with mock_service(tmp_path / 'board') as service, team_server(service, tokens) as base:
        setup_task(service)
        work, = orders(service, ['General'])
        service.create_task(**task('Other'))
        _agents_post(base, keys['lead'], '', {'count': 2})
        first, peer = (_agents_post(base, keys['lead'], '/attach', {'slot': n}) for n in (1, 2))
        sessions = [agent(s) for s in (first['agent_id'], peer['agent_id'], 'lead:desk')]

        def preview(role='prover', task_id='toy'):
            before = service.db.conn.total_changes
            status, snap = request(base, '/api/admin/dispatch/capture',
                                   dict(task_id=task_id, role=role, sessions=sessions), keys['admin'])
            assert status == 200 and service.db.conn.total_changes == before
            assert all(s['token'] not in json.dumps(snap) for s in (first, peer))
            return [[c['work_id'] for c in s['candidates']] for s in snap['sessions']]

        assert preview('researcher') == [[], [], [str(work)]]
        assert preview() == [['toyRoot']] * 3
        receipt = success(base, first['token'], 'claim_next_node', task_ids=['toy'], model_id='gpt-5.4')
        assert receipt['node_id'] == 'toyRoot'
        assert preview(task_id='Other') == [[], ['OtherRoot'], ['OtherRoot']]
        success(base, first['token'], 'save_checkpoint', node_id='toyRoot', note='handoff', release=True)
        assert preview() == [[], ['toyRoot'], ['toyRoot']]
        assert preview(task_id='Other') == [['OtherRoot']] * 3
        assert not success(base, first['token'], 'claim_next_node', task_ids=['toy'], model_id='gpt-5.4')['dispatched']
        assert success(base, peer['token'], 'claim_next_node', task_ids=['toy'], model_id='gpt-5.4')['node_id'] == 'toyRoot'
        _agents_post(base, keys['lead'], '', {'stop': [1]})
        assert preview(task_id='Other') == [[], [], ['OtherRoot']]
        _agents_post(base, keys['lead'], '', {'count': 2})
        _agents_post(base, first['token'], '/disconnect', {})
        assert preview(task_id='Other') == [[], [], ['OtherRoot']]


def test_stale_or_revoked_issuer_excludes_only_affected_slot(tmp_path):
    from proofmesh.instances import HEARTBEAT_TTL

    keys, tokens = roster(admin='admin')
    with mock_service(tmp_path / 'board') as service, team_server(service, tokens) as base:
        service.create_task(**task('toy'))
        invite = service.create_invite(role='prover')
        _, member = request(base, '/api/invites/redeem', {'code': invite['code'], 'member_id': 'ada'})
        first = _agents_post(base, member['token'], '/attach', {'slot': 1})
        sessions = [agent(first['agent_id']), agent('admin')]

        def eligible():
            status, snap = request(base, '/api/admin/dispatch/capture',
                                   dict(task_id='toy', role='prover', sessions=sessions), keys['admin'])
            assert status == 200
            return [bool(s['candidates']) for s in snap['sessions']]

        assert eligible() == [True, True]
        with service.db.transaction() as conn:
            conn.execute('UPDATE prover_instances SET last_seen_at=?', (time.time() - HEARTBEAT_TTL - 1,))
        assert eligible() == [False, True]
        _agents_post(base, member['token'], '/attach', {'slot': 1})
        assert eligible() == [True, True]
        service.revoke_member_token(member['token_id'])
        assert eligible() == [False, True]


def test_worker_replay_tracks_cost_lanes_dependencies_and_replica_members(tmp_path):
    from test_v30_job_classes import insert_job

    with closing(ProofMeshDB(tmp_path / 'board')) as db:
        ProofMeshService(db, Verifier('mock')).create_task(**task('toy'))
        pool = RemoteVerifier(db, 'mock')
        service = ProofMeshService(db, pool)
        static = [('verifier', {'verifier'}, 'peer')]
        pool.record_heartbeat('box', member_id='peer', trusted=True, backend='mock',
                              capabilities={'classes': ['SHORT']})
        for job in ('long', 'already-voted', 'blocked', 'first', 'urgent'):
            insert_job(db, job, job_class='LONG' if job == 'long' else 'SHORT')
        with db.transaction() as conn:
            conn.execute("UPDATE verification_jobs SET task_id='toy'")
            conn.execute("UPDATE verification_jobs SET priority=10 WHERE job_id='urgent'")
            conn.execute("UPDATE verification_jobs SET required_replicas=2,replica_members=? WHERE job_id='already-voted'",
                         (json.dumps(['peer']),))
            conn.execute("INSERT INTO module_build_jobs(build_key,module,backend,created_at,updated_at) VALUES('dep','Fixture','mock',0,0)")
            conn.execute("UPDATE verification_jobs SET blocked_on=? WHERE job_id='blocked'", (json.dumps(['dep']),))
            conn.execute("UPDATE verifier_workers SET cooldown_until=? WHERE worker_id='box'", (time.time()+60,))

        def candidates(**filters):
            snap = capture(service, static, 'toy', 'verifier', [dict(worker_id='box', **filters)])
            return [item['work_id'] for item in snap['sessions'][0]['candidates']]

        assert candidates() == []
        with db.transaction() as conn:
            conn.execute("UPDATE verifier_workers SET cooldown_until=NULL WHERE worker_id='box'")
        assert candidates() == ['urgent', 'first']
        pool.record_heartbeat('box', member_id='peer', trusted=True, backend='mock',
                              capabilities={'kinds': ['L1', 'L2'], 'classes': ['SHORT', 'LONG']})
        assert candidates(classes=['SHORT']) == ['urgent', 'first']
        assert candidates(kinds=['L1'], classes=['LONG']) == ['long']
        assert candidates(kinds=['L2'], classes=['LONG']) == []
        assert pool.claim_job('box', member_id='peer', trusted=True, backend='mock', kinds=['L2'], classes=['LONG'])['job'] is None
        assert pool.claim_job('box', member_id='peer', trusted=True, backend='mock')['job']['job_id'] == 'urgent'


def test_overlay_profile_filters_both_worker_and_prover_captures(tmp_path):
    from proofmesh.overlays import overlay_profile, sha256
    from test_verifier_overlays import TOOLCHAIN, UPSTREAM

    with closing(ProofMeshDB(tmp_path / 'board')) as db:
        ProofMeshService(db, Verifier('mock')).create_task(**task('toy'))
        pool = RemoteVerifier(db, 'lean')
        service = ProofMeshService(db, pool)
        static = [('verifier', {'verifier'}, name) for name in ('matched', 'wrong', 'warm')]
        static.append(('prover', {'prover'}, 'peer'))
        profile = overlay_profile(TOOLCHAIN, None)
        pinned = sha256(b'fixture')
        with db.transaction() as conn:
            conn.execute('INSERT INTO verifier_modules VALUES(?,?,?,?,?,?,?)',
                         (UPSTREAM, pinned, 'fixture', TOOLCHAIN, None, '[]', '[]'))
            conn.execute("UPDATE tasks SET backend='lean',overlay_pins=?", (json.dumps({UPSTREAM: pinned}),))
            conn.execute('UPDATE nodes SET imports=?', (json.dumps([UPSTREAM]),))
            conn.execute("""INSERT INTO verification_jobs(task_id,job_id,kind,backend,source,created_at,overlay_profile,overlay_modules)
                VALUES('toy','compile','L1','lean','fixture',0,?,?)""", (profile, json.dumps([f'{UPSTREAM}@{pinned}'])))

        def heartbeat(name, worker_profile, cached=()):
            pool.record_heartbeat(name, member_id=name, trusted=True, backend='lean', worker_version='2.12.0',
                                  capabilities={'kinds': ['L1'], 'toolchain': TOOLCHAIN, 'modules': [UPSTREAM],
                                                'overlay_profiles': {'L1': worker_profile}, 'cached_overlays': list(cached)})

        def prover_nodes():
            snap = capture(service, static, 'toy', 'prover', [agent('peer')])
            return [c['work_id'] for c in snap['sessions'][0]['candidates']]

        heartbeat('wrong', overlay_profile(TOOLCHAIN, 'a' * 40))
        assert prover_nodes() == []
        heartbeat('matched', profile)
        assert prover_nodes() == ['toyRoot']
        snap = capture(service, static, 'toy', 'verifier', [dict(worker_id=w) for w in ('wrong', 'matched')])
        assert [len(s['candidates']) for s in snap['sessions']] == [0, 1]
        heartbeat('warm', profile, [f'{UPSTREAM}@{pinned}'])
        cached = capture(service, static, 'toy', 'verifier', [dict(worker_id=w) for w in ('matched', 'warm')])
        decision, = replay([cached], 'toy', 1)['decisions']
        assert decision['baseline']['session'] == 'matched' and decision['baseline']['uncached_overlays'] == 1
        assert decision['recommended']['session'] == 'warm' and decision['recommended']['uncached_overlays'] == 0
        assert pool.claim_job('wrong', member_id='wrong', trusted=True, backend='lean')['job'] is None
        job = pool.claim_job('matched', member_id='matched', trusted=True, backend='lean')['job']
        assert snap['sessions'][1]['candidates'][0]['work_id'] == job['job_id']


def test_requeued_quorum_replica_remains_eligible_after_two_expiries(tmp_path):
    from test_v30_job_classes import insert_job
    from test_v30_quorum import verdict

    with closing(ProofMeshDB(tmp_path / 'board')) as db:
        ProofMeshService(db, Verifier('mock')).create_task(**task('toy'))
        pool = RemoteVerifier(db, 'mock')
        service = ProofMeshService(db, pool)
        insert_job(db, 'quorum')
        with db.transaction() as conn:
            conn.execute("UPDATE verification_jobs SET task_id='toy',required_replicas=2 WHERE job_id='quorum'")
        for name in ('timeout-a', 'timeout-b', 'first', 'second'):
            pool.record_heartbeat(name, member_id=name, backend='mock', trusted=True)

        def take(name):
            return pool.claim_job(name, member_id=name, backend='mock', trusted=True)['job']

        for name in ('timeout-a', 'timeout-b'):
            assert take(name)['job_id'] == 'quorum'
            with db.transaction() as conn:
                conn.execute("UPDATE verification_jobs SET lease_expires_at=0 WHERE job_id='quorum'")
            db.reclaim_expired_verification_jobs()
        first = take('first')
        pool.complete_job('quorum', 'first', first['lease_epoch'], verdict(), member_id='first', trusted=True)
        static = [('verifier', {'verifier'}, name) for name in ('first', 'second')]
        workers = [dict(worker_id=name) for _, _, name in static]
        with db.transaction(write=False) as conn:
            row = conn.execute("SELECT status,attempts,max_attempts FROM verification_jobs WHERE job_id='quorum'").fetchone()
            assert tuple(row) == ('QUEUED', 3, 3)
        snap = capture(service, static, 'toy', 'verifier', workers)
        assert [len(s['candidates']) for s in snap['sessions']] == [0, 1]
        decision, = replay([snap], 'toy', 1)['decisions']
        second = take('second')
        assert second['job_id'] == decision['recommended']['work_id'] == 'quorum'
        pool.complete_job('quorum', 'second', second['lease_epoch'], verdict(), member_id='second', trusted=True)
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM verification_jobs WHERE job_id='quorum'").fetchone()[0] == 'DONE'


def test_dependency_assembly_readiness_is_recorded_for_eligible_work(tmp_path):
    from test_dag_deps_and_mathlib import child, make_dag, prove

    with mock_service(tmp_path / 'board') as service:
        make_dag(service)
        service.replan_node('sub_1', child_specs=[child('branch')], glue_proof='by exact branch')

        def readiness():
            snap = capture(service, [('prover', {'prover'}, 'peer')], 'dag', 'prover', [agent('peer')])
            candidate = next(c for c in snap['sessions'][0]['candidates'] if c['work_id'] == 'sub_2')
            return candidate['deps_ready'], candidate['deps_assemblable']

        assert readiness() == (True, False)
        prove(service, 'branch', 'by trivial')
        assert readiness() == (True, True)
