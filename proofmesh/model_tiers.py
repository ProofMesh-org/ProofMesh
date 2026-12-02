"""ProofMesh's versioned math-capability rubric and Host routing overrides."""

import fnmatch
import json
import re
from pathlib import Path

NODE_DIFFICULTIES = ("hard", "normal", "chore")
MODEL_TIERS = ("S", "A", "B", "C")
ALL_TIERS = (*MODEL_TIERS, "U")
TIER_RANKS = {"S": 4, "A": 3, "B": 2, "C": 1, "U": 0}
DIFFICULTY_TARGET_RANK = {"hard": 4, "normal": 2, "chore": 1}
SOURCES = ("FrontierMath v2 Tiers 1-3 (Epoch AI, 2026-11-27)",
           "MathArena expected performance (ETH Zurich, 2026-12-01)",
           "Artificial Analysis HLE-Diamond (2026-12-02)")
LABELS = dict(zip(ALL_TIERS, ("frontier", "strong", "standard", "workhorse", "unknown")))
RUBRIC = {
    "S": "FrontierMath v2 T1-3 ≥ 91% / MathArena ≥ 85% / AA HLE-Diamond ≥ 70% — apex research & olympiad math leaders",
    "A": "FrontierMath v2 T1-3 85–91% / MathArena 70–85% / AA HLE-Diamond 60–70% — high-tier theorem provers",
    "B": "FrontierMath v2 T1-3 70–85% / MathArena 50–70% / AA HLE-Diamond 45–60% — mid-tier provers",
    "C": "Baseline floor (DeepSeek V4.1 Flash class: FrontierMath v2 T1-3 ~60–70% / MathArena ~40–50%) for routine chores",
    "U": "Unknown or below the DeepSeek V4.1 Flash math floor",
}

# Snapshot 2026-12-02.  Each row is the tier that model reaches on at least one
# source; see docs/MODEL_TIERS.md for the per-model evidence table (scores and
# dates).  Models absent here (and matching no rule) classify as U, so a new
# release never inherits a tier it was not measured for.
_GROUPS = {
    "S": """gpt-6.2-astra gpt-6-astra gpt-6.1-sol gpt-6.2-sol claude-fable-5-2 claude-mythos-5-2
            claude-opus-5-5 gemini-4-neon gemini-4-carbon""",
    "A": """gpt-6.1-terra claude-fable-5-1 gpt-6-sol gpt-5.6-sol claude-sonnet-5-5 gemini-4-hydrogen
            gpt-5.5-pro claude-fable-5 gemini-4-argon claude-opus-5 gpt-5.5""",
    "B": """gpt-5.4-pro gpt-5.6-terra claude-opus-4-8 gpt-6-luna gpt-5.4 qwen4-max claude-haiku-5-5
            qwen3.8-max muse-spark-1-3 gemini-3.7-flash claude-opus-4-7 kimi-k3.1-pro muse-wonder""",
    "C": """glm-5.3 gemini-3.8-flash deepseek-v4.1-flash gpt-5.2 claude-opus-4-6 grok-4.6 claude-sonnet-5
            deepseek-v4-pro qwen3.7-max gemini-3.5-flash kimi-k3 hy4""",
}
_CATALOG = {name: tier for tier, names in _GROUPS.items() for name in names.split()}
_ALIASES = {"gemini-neon": "gemini-4-neon", "big-fat-fish-v4.1-flash": "deepseek-v4.1-flash",
            "k3.1-pro": "kimi-k3.1-pro", "tencent-hunyuan-hy": "hy4", "hy4-preview": "hy4",
            "deepseek-flash": "deepseek-v4.1-flash"}
# These IDs appear in the wild (container model lists, historical invites) but
# have no result on any of the three boards.  Family-prefix rules must not hand
# them a tier; only an explicit Host override may.
_UNMEASURED_IDS = frozenset({"gpt-6-astra-pro", "deepseek-v4.1-flash-free"})
# Every rule is anchored: a name that is neither in the catalog nor an explicitly
# allowed variant falls back to U instead of inheriting a stronger model's tier.
_RULES = (
    ("S", re.compile(r"^(?:gpt-6\.2-astra|gpt-6-astra|gpt-6\.1-sol|gpt-6\.2-sol|gemini-4-(?:neon|carbon)|"
                     r"claude-(?:fable-5-2|mythos-5-2|opus-5-5))$")),
    ("A", re.compile(r"^(?:gpt-6\.1-terra|gpt-6-sol|gpt-5\.6-sol|gpt-5\.5-pro|gemini-4-(?:hydrogen|argon)|"
                     r"claude-(?:fable-5(?:-1)?|opus-5|sonnet-5-5))$")),
    ("B", re.compile(r"^(?:gpt-5\.4(?:-pro)?|gpt-6-luna|gpt-5\.6-terra|"
                     r"claude-(?:opus-4-[78]|haiku-5-5)|gemini-3\.7-flash|qwen(?:4|3\.8)-max|"
                     r"muse-(?:spark-1[.-]3|wonder)|kimi-k3\.1-pro(?:-preview)?)$")),
    ("C", re.compile(r"^(?:glm-5\.3|gemini-3\.(?:5|8)-flash|deepseek-(?:v4\.1-flash|v4-pro|flash(?:-preview)?)|"
                     r"gpt-5\.2|claude-(?:opus-4-6|sonnet-5)|grok-4[.-]6|qwen3\.7-max|kimi-k3|hy4(?:-preview)?)$")),
)


def _normalize_name(value):
    if not isinstance(value, str):
        raise ValueError("expected a model name")
    name = re.sub(r"[\s_]+", "-", value.strip().lower())
    name = re.sub(r"^(?:(?:openai|codex|anthropic|google|deepseek|moonshot|minimax)/)+", "", name)
    return re.sub(r"^(claude-[a-z]+-\d+)\.(\d+)", r"\1-\2", name)


def canonical_model_name(value):
    name = _normalize_name(value)
    # Preserve catalog names such as qwen3-max when removing effort suffixes.
    while name not in _CATALOG and name != "qwen3-max" and name.endswith(("-low", "-medium", "-high", "-xhigh", "-max")):
        name = name.rsplit("-", 1)[0]
    return _ALIASES.get(name, name)


def override_pattern(value):
    """Normalize a tier override key without stripping effort suffixes.

    An override may raise a tier, so a key such as ``deepseek-*-max`` has to keep
    matching that variant only instead of widening to the whole ``deepseek-*``
    family.  Keys are matched against canonical model names, so an operator
    writes the canonical name (or a glob over canonical names).
    """
    name = _normalize_name(value)
    return _ALIASES.get(name, name)


def validate_tier_overrides(overrides):
    if not isinstance(overrides, dict):
        raise ValueError("model tier overrides must be a JSON object")
    result = {}
    for key, tier in overrides.items():
        pattern = override_pattern(key)
        if (not re.fullmatch(r"[a-z0-9*?][a-z0-9.*?+:/-]{0,95}", pattern)
                or tier not in MODEL_TIERS or pattern in result):
            raise ValueError("invalid or duplicate model tier override")
        # Keys match canonical model names, and canonicalization strips effort suffixes, so an exact
        # key that still carries one could never match. Reject it instead of silently doing nothing
        # while tier_catalog_payload would list it under its catalog tier.
        if "*" not in pattern and "?" not in pattern and canonical_model_name(pattern) != pattern:
            raise ValueError(f"override key {key!r} is not a canonical model name and would never match; "
                             "drop the effort suffix")
        result[pattern] = tier
    return result


def load_tier_overrides(path):
    if path is None:
        return {}

    def unique_object(pairs):
        data = dict(pairs)
        if len(data) != len(pairs):
            raise ValueError("duplicate model tier override")
        return data

    return validate_tier_overrides(json.loads(Path(path).read_text(encoding="utf-8"), object_pairs_hook=unique_object))


def classify_model(model_id, overrides=None):
    name = canonical_model_name(model_id)
    tier = (overrides or {}).get(name)
    matched_by = "override"
    if tier is None and overrides:
        tier = next((value for pattern, value in overrides.items() if fnmatch.fnmatchcase(name, pattern)), None)
    if tier is None and name in _UNMEASURED_IDS:
        tier, matched_by = "U", "unknown"
    if tier is None:
        tier = _CATALOG.get(name)
        matched_by = "catalog"
    if tier is None:
        tier = next((value for value, pattern in _RULES if pattern.fullmatch(name)), "U")
        matched_by = "unknown" if tier == "U" else "pattern"
    return dict(model_id=model_id, canonical_model=name, tier=tier, rank=TIER_RANKS[tier],
                label=LABELS[tier], matched_by=matched_by, benchmark_sources=list(SOURCES))


def tier_catalog_payload(overrides=None):
    tiers = {tier: dict(rank=TIER_RANKS[tier], label=LABELS[tier], description=RUBRIC[tier], models=[])
             for tier in ALL_TIERS}
    exact_overrides = [name for name in overrides or {} if "*" not in name and "?" not in name]
    for name in dict.fromkeys([*_CATALOG, *exact_overrides]):
        tier = classify_model(name, overrides)["tier"]
        tiers[tier]["models"].append(name)
    return dict(sources=list(SOURCES), tiers=tiers, difficulty_target_rank=dict(DIFFICULTY_TARGET_RANK))


def tier_distance(caller_tier, difficulty="normal", preferred_tier=None):
    target = TIER_RANKS[preferred_tier] if preferred_tier else DIFFICULTY_TARGET_RANK[difficulty]
    if caller_tier == "U":
        return 2 if difficulty == "hard" or preferred_tier in ("S", "A") else 0
    return abs(TIER_RANKS[caller_tier] - target)
