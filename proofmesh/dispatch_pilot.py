"""Read-only capture and offline comparison of single-task dispatch opportunities."""

import json
import math
import time
import uuid

from . import exploration
from .attribution import canonical_member, infer_model_family, normalize_model_id
from .certificates import ELIGIBLE_CERTIFICATES
from .instances import check_instance_lease, recent_handoffs
from .invites import VERIFIER_ROLES, string
from .model_tiers import SKELETON_ONLY_TIERS, TIER_RANKS, canonical_model_name, classify_model
from .service import agent_identifier, authenticated_as, can_manage_task, replan_target_available, required, task_identifier
from .verifier_pool import BASE_KINDS, WORKER_LEASE_COUNT, claim_filters, eligible_jobs

ROLES = ("planner", "researcher", "prover", "verifier", "certificate")
FORMAT = "proofmesh-dispatch-capture-v1"


def _membership(conn, static, member):
    # If a member has multiple identities, use only permissions common to all.
    from . import github_auth
    binding = conn.execute("SELECT roles FROM github_members WHERE LOWER(member_id)=LOWER(?)", (member,)).fetchone()
    if not github_auth.legacy_allowed(conn, member):
        return set(json.loads(binding[0])) if binding else set()
    roles = [set(grants) for _, grants, name in static if name == member]
    for row in conn.execute("SELECT roles FROM member_tokens WHERE member_id=? AND revoked_at IS NULL", (member,)):
        grants = set(json.loads(row[0]))
        if "verifier" in grants:  # Legacy dynamic verifier tokens authorize personal drafts only.
            grants = grants - {"verifier"} | {"draft_verifier"}
        roles.append(grants)
    if binding:
        roles.append(set(json.loads(binding[0])))
    return set.intersection(*roles) if roles else set()


def _research(service, conn, member, task_id, now):
    candidates = []
    for (work_id,) in service._open_orders(conn, member, task_id):
        try:
            row, _, _ = service._order_terms(conn, work_id, member)
        except exploration.OperatorResearchLimit:
            return []
        except exploration.UnavailableOrder:
            continue
        active = conn.execute("SELECT COUNT(*)" + exploration.ACTIVE_LEASES + " AND w.node_id=:node",
                              dict(node=row["node_id"], now=now)).fetchone()[0]
        candidates.append(dict(work_id=str(work_id), active_on_node=active, token_budget=None))
    return candidates


def _prover(service, conn, member, agent_id, model_id, task_id, now, instance):
    active = conn.execute("""SELECT COUNT(*) FROM nodes WHERE status='LEASED' AND lease_expires_at>?
        AND (claimed_by=? OR strpos(claimed_by,?)=1)""", (now, member, member + ":")).fetchone()[0]
    if active >= service.max_active_leases_per_member:
        return []
    skipped = set()
    if instance is not None:
        if not service._active_parent_credential(conn, member, instance['issuer_hash']):
            return []
        try:
            check_instance_lease(conn, agent_id, instance['session_hash'], claim=True)
        except (ValueError, PermissionError):
            return []
        skipped = recent_handoffs(conn, agent_id)
    family = infer_model_family(canonical_model_name(model_id))
    _, queue, *_ = service._dispatch_candidates(conn, family, set(), 2**63 - 1, included={task_id}, model_id=model_id, skipped=skipped)
    return [dict(work_id=n["node_id"], deps_ready=n["deps_ready"], deps_assemblable=n["deps_assemblable"],
                 unblock_count=n["unblock_count"],
                 tier_distance=n["tier_distance"], diversity_rank=n["diversity_rank"],
                 has_checkpoint=n["has_checkpoint"]) for n in queue]


def _worker(service, conn, task_id, role, worker, grants, now, claim_mode, filters):
    pool = service.verifier
    if (pool.mode != 'remote' or worker is None or worker['backend'] != pool.backend
            or worker['last_heartbeat_at'] < now - pool.worker_stale_seconds):
        return []
    member, worker_id = worker['member_id'], worker['worker_id']
    trusted = bool(grants & {'trusted_verifier', 'verifier', 'admin'}) and worker['trusted']
    if not trusted and grants.isdisjoint(VERIFIER_ROLES):
        return []
    free = worker['max_concurrency'] - max(worker['reserved'], worker['active_jobs'])
    if free <= 0:
        return []
    policy = pool.policy() if pool.admission_policy else None
    capabilities = json.loads(worker['capabilities'])
    own = capabilities.get('only_own') is True
    long_free = free - int(capabilities.get('reserve_short_slot') is True)
    cached = set(capabilities.get('cached_overlays', ()))
    if role == 'certificate':
        # Coverage comes from the heavy admission grant below, not from the
        # removed advanced_workers override list (DEL-16/REF-9).
        if (own or not policy or grants.isdisjoint(VERIFIER_ROLES)
                or not pool._can_take_long(conn, worker_id, now)):
            return []
        row = conn.execute(f"""SELECT c.merge_version,c.overlay_modules {ELIGIBLE_CERTIFICATES} AND c.task_id=:task_id
            AND EXISTS (SELECT 1 FROM verifier_admissions WHERE member_id=:member AND worker_id=:worker AND tier='heavy'
                AND baseline_id=c.baseline_id AND expires_at>:now)""",
            dict(task_id=task_id, baseline=policy.baseline_id, worker=worker_id, member=member, now=now)).fetchone()
        return [dict(work_id=task_id, merge_version=row['merge_version'], free_slots=long_free,
                     uncached_overlays=len(set(json.loads(row['overlay_modules'])) - cached))] if row else []
    requested_kinds, requested_classes = filters
    try:
        kinds, _, _ = pool._claim_capabilities(conn, worker_id, pool.backend, requested_kinds)
    except ValueError:
        return []
    classes = sorted(pool._declared_classes(conn, worker_id).intersection(requested_classes))
    if not classes or (worker['cooldown_until'] or 0) > now:
        return []
    admitted = claim_mode == 'admitted'
    if admitted and (pool.backend != 'lean' or not policy or not policy.has_current_grant(conn, member, worker_id, now)):
        return []
    personal = own or claim_mode == 'personal' or (not trusted and not admitted)
    query, params = eligible_jobs(worker_id, member, pool.backend, kinds, classes, now, personal,
                                  policy.baseline_id if admitted else None, policy, task_id=task_id)
    ordered = conn.execute('SELECT job_id,kind,job_class,trust_tier,preferred_member_id,overlay_modules ' + query, params)
    return [dict(work_id=j['job_id'], kind=j['kind'], trust_tier=j['trust_tier'],
                 free_slots=long_free if j['job_class'] == 'LONG' else free,
                 preferred=j['preferred_member_id'] == member, uncached_overlays=len(set(json.loads(j['overlay_modules'])) - cached)) for j in ordered]


def capture(service, static_identities, task_id, role, sessions):
    """Capture one pull opportunity for an operator-supplied list of available sessions."""
    task_identifier(task_id)
    if role not in ROLES or not isinstance(sessions, list) or not 1 <= len(sessions) <= 64:
        raise ValueError('expected a pilot role and 1 to 64 sessions in pull order')
    workers = role in ('verifier', 'certificate')
    result = []
    seen = set()
    with service.db.transaction(write=False) as conn:
        required(conn, 'SELECT task_id FROM tasks WHERE task_id=?', task_id)
        now = time.time()
        for entry in sessions:
            fields = {'worker_id'} if workers else {'agent_id', 'model_id'}
            claim_mode = 'default'
            filters = None
            if role == 'verifier' and isinstance(entry, dict):
                fields.update(entry.keys() & {'claim_mode', 'kinds', 'classes'})
                filters = claim_filters(entry.get('kinds', BASE_KINDS), entry.get('classes'))
                claim_mode = entry.get('claim_mode', 'default')
                if claim_mode not in ('default', 'personal', 'admitted'):
                    raise ValueError('expected default, personal or admitted verifier claim_mode')
            if not isinstance(entry, dict) or set(entry) != fields:
                raise ValueError('expected session fields ' + ', '.join(sorted(fields)))
            session = string(entry['worker_id' if workers else 'agent_id'], 'session', 128)
            if session in seen:
                raise ValueError('duplicate session in capture')
            seen.add(session)
            item = dict(session=session, candidates=[])
            if role == 'verifier':
                item.update(claim_mode=claim_mode, kinds=list(filters[0]), classes=list(filters[1]))
            if workers:
                reserved = WORKER_LEASE_COUNT.format(now=':now')
                worker = conn.execute(f'''SELECT worker.*, {reserved} AS reserved FROM verifier_workers worker
                    WHERE worker_id=:worker''', dict(now=now, worker=session)).fetchone()
                if worker and worker['member_id']:
                    grants = _membership(conn, static_identities, worker['member_id'])
                    item['candidates'] = _worker(service, conn, task_id, role, worker, grants, now, claim_mode, filters)
            else:
                member = canonical_member(agent_identifier(session))
                model = normalize_model_id(entry['model_id'])
                tier = classify_model(model, service.tier_overrides)['tier']
                item.update(model_id=model, tier=tier)
                instance = conn.execute('SELECT session_hash,issuer_hash FROM prover_instances WHERE agent_id=?',
                                        (session,)).fetchone()
                # An attached credential can only exercise Prover tools, even if its issuer is a planner.
                grants = _membership(conn, static_identities, member) if instance is None else ({'prover'} if role == 'prover' else set())
                if grants.intersection(exploration.PARTICIPANT_ROLES):
                    if role == 'researcher':
                        if tier not in SKELETON_ONLY_TIERS:
                            item['candidates'] = _research(service, conn, member, task_id, now)
                    elif role == 'prover':
                        item['candidates'] = _prover(service, conn, member, session, model, task_id, now, instance)
                    elif grants & {'planner', 'admin'}:
                        with authenticated_as('admin' if 'admin' in grants else 'planner', member):
                            if can_manage_task(conn, task_id):
                                nodes = conn.execute("""SELECT n.node_id,n.status,n.parent_node_id,t.backend,t.status AS task_status
                                    FROM nodes n JOIN tasks t USING(task_id) WHERE task_id=? AND n.status='NEEDS_REPLAN'
                                    AND replan_count<5 AND COALESCE(lease_expires_at,0)<=? ORDER BY n.seq""", (task_id, now))
                                item['candidates'] = [dict(work_id=n['node_id'], tier_rank=TIER_RANKS[tier]) for n in nodes
                                                      if replan_target_available(n, service.verifier.backend)]
            result.append(item)
    return dict(format=FORMAT, capture_id=uuid.uuid4().hex, captured_at=now, task_id=task_id, role=role, sessions=result)


# Lower keys win. Within a single task, load and task priority are constant.
SIGNALS = {'prover': (('deps_ready', -1), ('unblock_count', -1), ('tier_distance', 1),
                      ('diversity_rank', -1), ('has_checkpoint', -1)),
           'researcher': (('active_on_node', 1),), 'planner': (('tier_rank', -1),),
           'verifier': (('preferred', -1), ('uncached_overlays', 1), ('free_slots', -1)),
           'certificate': (('uncached_overlays', 1), ('free_slots', -1))}


def replay(captures, task_id, budget):
    """Each capture supplies one observed opportunity. Cover at most budget opportunities with candidates."""
    task_identifier(task_id)
    if type(budget) is not int or budget < 1 or not captures:
        raise ValueError('expected a positive decision budget and at least one capture')
    reports, counts = [], {}
    used = 0
    prior_picks = {"baseline": set(), "recommended": set()}
    previous = -math.inf
    capture_ids = set()
    for capture_data in captures:
        if not isinstance(capture_data, dict) or capture_data.get('format') != FORMAT or capture_data.get('task_id') != task_id:
            raise ValueError('expected dispatch captures of the same task')
        capture_id = capture_data.get('capture_id')
        if not isinstance(capture_id, str) or not capture_id or capture_id in capture_ids:
            raise ValueError('missing or duplicate capture ID')
        capture_ids.add(capture_id)
        role = capture_data.get('role')
        when = capture_data.get('captured_at')
        sessions = capture_data.get('sessions')
        if (role not in ROLES or type(when) not in (int, float) or (type(when) is float and not math.isfinite(when)) or when < previous
                or not isinstance(sessions, list) or not sessions):
            raise ValueError('invalid role, sessions or capture timestamp order')
        previous = when
        choices = []
        seen = set()
        eligible = set()
        for item in sessions:
            if not isinstance(item, dict) or not isinstance(item.get('session'), str) or not isinstance(item.get('candidates'), list):
                raise ValueError('invalid captured session')
            name = item['session']
            if name in seen:
                raise ValueError('duplicate captured session')
            seen.add(name)
            model = None if role in ('verifier', 'certificate') else normalize_model_id(item.get('model_id'))
            tier = item.get('tier')
            if model is not None and (not isinstance(tier, str) or tier not in TIER_RANKS):
                raise ValueError('invalid captured model tier')
            identity = (role, name, model, tier if model is not None else None)
            if used < budget:
                counter = counts.setdefault(identity, dict(observed=0, eligible=0, baseline_skips=0, recommended_skips=0))
                counter['observed'] += 1
            work_ids = set()
            for candidate in item['candidates']:
                if not isinstance(candidate, dict) or not isinstance(candidate.get('work_id'), str):
                    raise ValueError('invalid captured candidate')
                work_id = candidate['work_id']
                if not work_id or work_id in work_ids or candidate.keys() & {'session', 'model_id', 'tier', 'repeated_work'}:
                    raise ValueError('invalid or duplicate captured work')
                if role == 'certificate' and (type(candidate.get('merge_version')) is not int or candidate['merge_version'] < 0):
                    raise ValueError('invalid captured certificate merge version')
                work_ids.add(work_id)
                rank = []
                for field, direction in SIGNALS[role]:
                    value = candidate.get(field, 0) if field == 'uncached_overlays' else candidate.get(field)
                    expected = bool if field in ('deps_ready', 'has_checkpoint', 'preferred') else int
                    if type(value) is not expected or value < 0:
                        raise ValueError(f'invalid captured {field}')
                    rank.append(direction * value)
                eligible.add(identity)
                choices.append((rank, identity, candidate))
        if used >= budget:
            continue
        report = dict(capture_id=capture_id, captured_at=when, role=role, baseline=None, recommended=None, changed=False)
        reports.append(report)
        if not choices:
            continue
        used += 1
        for key in eligible:
            counts[key]['eligible'] += 1
        first, proposed = choices[0], min(choices, key=lambda c: c[0])
        report['changed'] = first[1:] != proposed[1:]
        for strategy, choice in [('baseline', first), ('recommended', proposed)]:
            _, winner, candidate = choice
            work = (role, candidate['work_id'], candidate.get('merge_version') if role == 'certificate' else None)
            report[strategy] = dict(session=winner[1], model_id=winner[2], tier=winner[3],
                                    repeated_work=work in prior_picks[strategy], **candidate)
            prior_picks[strategy].add(work)
            for key in eligible - {winner}:
                counts[key][strategy + '_skips'] += 1
    return dict(task_id=task_id, budget=budget, decisions_used=used, captures_compared=len(reports),
                captures_after_budget=len(captures) - len(reports), decisions=reports,
                sessions=[dict(role=role, session=name, model_id=model, tier=tier, **counter,
                               repeatedly_skipped=counter['eligible'] >= 2 and counter['recommended_skips'] == counter['eligible'])
                          for (role, name, model, tier), counter in sorted(counts.items())],
                unavailable_metrics=['counterfactual_completion_time', 'accepted_nodes_per_token_or_compute',
                                     'counterfactual_verifier_queue_wait_p95', 'actual_duplicate_attempts'])
