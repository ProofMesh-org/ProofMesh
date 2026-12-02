"""Canonical participant attribution recorded at claim time."""

import re

HARNESS_NAMES = frozenset("""
    codex deepseek-harness claude-code cursor gemini-cli opencode kimi-code minimax-code zcode qwen-code
    qoder qoder-cn lingma trae codebuddy step-code comate codegeex iflycode github-copilot
    github-copilot-cli windsurf cline roo-code kilo-code continue aider goose openhands
    kiro amazon-q augment-code auggie devin devin-desktop jetbrains-ai jetbrains-air
    junie zed warp tabnine replit-agent factory-droid mistral-vibe pi antigravity
    claude-desktop visual-studio crush amp workbuddy
    hermes-agent swe-agent mini-swe-agent open-interpreter other unknown
""".split())
MODEL_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9 ._:/+\-]{0,95}")
UUID_PREFIX = re.compile(r"^(?:[0-9a-f]{32}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})")
GATEWAYS = ("openrouter/", "aws/", "bedrock/", "vertex/", "oneapi/", "litellm/")


def canonical_member(agent_id: str) -> str:
    return agent_id.split(":", 1)[0].strip()


def normalize_harness(value):
    name = "-".join(value.lower().split()) if isinstance(value, str) else ""
    if name not in HARNESS_NAMES:
        raise ValueError("unrecognized harness")
    return name


def normalize_model_id(value):
    if not isinstance(value, str) or not MODEL_ID.fullmatch(value):
        raise ValueError("invalid model_id")
    value = value.strip()
    lower = value.lower()
    if lower == "unknown":
        return "unknown"
    leaf = lower.rsplit("/", 1)[-1]
    if (lower.startswith(GATEWAYS) or UUID_PREFIX.match(lower)
            or lower.endswith((":free", ":thinking", ":beta", ":online"))
            or "-".join(leaf.split()) in HARNESS_NAMES):
        raise ValueError("model_id must be a canonical model identifier")
    return value


def infer_model_family(model_id, explicit_family="unknown"):
    if explicit_family != "unknown":
        # A self-reported family reaches the blackboard, credits and leaderboards,
        # so it gets the same character set and length check as a model_id.
        if not isinstance(explicit_family, str) or not MODEL_ID.fullmatch(explicit_family):
            raise ValueError("invalid model_family")
        return explicit_family
    name = model_id.lower().rsplit("/", 1)[-1]
    if re.match(r"o[134](?:$|[-. ])", name):
        return "gpt"
    match = re.match(r"(gpt|claude|gemini|deepseek|qwen|llama|kimi|minimax|glm|mistral|grok|gemma)(?=$|[-. 0-9])", name)
    return match[1] if match else "unknown"


def normalize_harness_version(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9 ._+()/-]{0,95}", value):
        raise ValueError("invalid harness_version")
    return value.strip()
