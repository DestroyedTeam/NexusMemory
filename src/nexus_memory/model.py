"""Loss-aware, vendor-neutral Canonical Domain Model (v2, backwards-compatible with v1).

Separates distinct concepts instead of conflating them:
- Account / Workspace / Host / AppMode (standard vs Claude-3p vs CLI)
- Sidebar Section Groups (source-qualified membership, distinct from Project containment)
- Projects / Workspaces / Repositories
- Sessions / Conversations / Threads with UsageSummary, Links, Archive state, and Fork/Subtask edges
- MessageNodes / Events (including tool_use, tool_result, thinking, compaction, interruption, subagent parent_tool_use_id)
- Content-addressed AssetRecords (SHA-256, MIME, size, availability disposition)
- ResourceBundle (Skills, secret-redacted MCP configs, Plugins, Instructions, Memory, Permission hints, Schedules)
- Multi-dimensional FidelityReport & LossItems (never collapsing loss into one opaque score)
"""

from __future__ import annotations

import json
import re
from dataclasses import asdict, dataclass, field
from typing import Any

URL_RE = re.compile(r"https?://[^\s<>\"'`\])\}]+", re.IGNORECASE)


@dataclass(frozen=True, slots=True)
class UsageSummary:
    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int = 0
    cache_creation_tokens: int = 0
    reasoning_tokens: int = 0
    total_cost_usd: float | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def is_empty(self) -> bool:
        return (
            self.input_tokens == 0
            and self.output_tokens == 0
            and self.cache_read_tokens == 0
            and self.cache_creation_tokens == 0
            and self.reasoning_tokens == 0
            and (self.total_cost_usd is None or self.total_cost_usd == 0)
        )


@dataclass(frozen=True, slots=True)
class AssetRecord:
    asset_id: str
    source_ref: str
    filename: str
    mime_type: str
    sha256: str | None = None
    size_bytes: int | None = None
    disposition: str = "external_reference"  # embedded_copied | external_reference | missing_in_export | skipped_oversize
    relative_bundle_path: str | None = None
    source_node_id: str | None = None
    notes: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class MessageNode:
    """One node in a conversation DAG.

    First 8 fields preserve positional compatibility with v0.1 prototype callers.
    """

    node_id: str
    parent_id: str | None
    child_ids: tuple[str, ...]
    role: str | None
    text: str
    timestamp: Any
    content: Any
    raw_record: dict[str, Any]
    event_type: str = "message"  # message | user_followup | interruption | tool_use | tool_result | thinking | compaction | system | error | result
    parent_tool_use_id: str | None = None
    attachments: tuple[dict[str, Any], ...] = ()
    links: tuple[str, ...] = ()
    usage: dict[str, Any] | None = None
    interrupted: bool = False
    is_sidechain: bool = False

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class ConversationGraph:
    """Lossless canonical session graph with full provenance.

    First 9 fields preserve positional compatibility with v0.1 prototype callers.
    """

    source_format: str
    source_id: str
    title: str | None
    workspace: str | None
    nodes: tuple[MessageNode, ...]
    root_ids: tuple[str, ...]
    active_node_id: str | None
    metadata: dict[str, Any]
    raw_source: dict[str, Any]
    assets: tuple[AssetRecord, ...] = ()
    usage: UsageSummary | None = None
    links: tuple[str, ...] = ()
    app_mode: str | None = None  # e.g. cli | claude-3p-chat | claude-3p-cowork | claude-3p-code | web-export

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def fork_points(self) -> list[str]:
        """Return node IDs that have more than one valid child (branch/regeneration points)."""
        by_id = {node.node_id for node in self.nodes}
        return [
            node.node_id
            for node in self.nodes
            if sum(1 for cid in node.child_ids if cid in by_id) > 1
        ]

    def branch_paths(self, *, max_paths: int = 256) -> list[list[MessageNode]]:
        """Return root-to-leaf paths iteratively without flattening source branches.

        Uses an explicit stack with O(N) path/ancestor tracking so deep conversations
        with thousands of turns/tool events never trigger Python's recursion limit.
        """
        by_id = {node.node_id: node for node in self.nodes}
        if len(by_id) != len(self.nodes):
            raise ValueError("conversation contains duplicate node IDs")
        roots = [node_id for node_id in self.root_ids if node_id in by_id]
        if not roots and self.nodes:
            roots = [node.node_id for node in self.nodes if node.parent_id not in by_id]

        paths: list[list[MessageNode]] = []
        reached: set[str] = set()

        for root_id in roots:
            root_node = by_id[root_id]
            reached.add(root_id)
            path: list[MessageNode] = [root_node]
            ancestors: set[str] = {root_id}
            root_children = [c for c in root_node.child_ids if c in by_id]
            stack: list[tuple[str, list[str], int]] = [(root_id, root_children, 0)]

            while stack:
                node_id, children, idx = stack[-1]
                if not children:
                    paths.append(list(path))
                    if len(paths) > max_paths:
                        raise ValueError(f"conversation has more than {max_paths} leaf paths")
                    stack.pop()
                    path.pop()
                    ancestors.remove(node_id)
                    continue

                if idx >= len(children):
                    stack.pop()
                    path.pop()
                    ancestors.remove(node_id)
                    continue

                child_id = children[idx]
                stack[-1] = (node_id, children, idx + 1)
                if child_id in ancestors:
                    raise ValueError(f"conversation graph contains a cycle at {child_id}")
                child_node = by_id[child_id]
                reached.add(child_id)
                path.append(child_node)
                ancestors.add(child_id)
                child_children = [c for c in child_node.child_ids if c in by_id]
                stack.append((child_id, child_children, 0))

        if len(reached) != len(self.nodes):
            missing = sorted(set(by_id) - reached)
            raise ValueError(f"conversation has unreachable or cyclic nodes: {missing[:5]}")
        return paths


@dataclass(frozen=True, slots=True)
class SkillRecord:
    name: str
    source_harness: str
    scope: str  # user | project
    source_path: str
    description: str = ""
    files: tuple[dict[str, Any], ...] = ()  # [{"rel_path": str, "sha256": str, "size_bytes": int}]
    frontmatter: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class McpServerRecord:
    name: str
    source_harness: str
    scope: str  # user | project
    transport: str  # stdio | http | sse | unknown
    command: str | None = None
    args: tuple[str, ...] = ()
    url: str | None = None
    env_keys: tuple[str, ...] = ()  # key names ONLY or non-secret literals; secrets stripped to ${VAR}
    env_template: dict[str, str] = field(default_factory=dict)
    headers_template: dict[str, str] = field(default_factory=dict)
    stripped_secret_keys: tuple[str, ...] = ()
    source_path: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class PluginRecord:
    name: str
    source_harness: str
    scope: str
    enabled: bool | None = None
    version: str | None = None
    source_path: str = ""
    metadata: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class InstructionRecord:
    name: str
    source_harness: str
    scope: str
    source_path: str
    sha256: str
    size_bytes: int
    content_redacted: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class MemoryRecord:
    name: str
    source_harness: str
    scope: str
    source_path: str
    sha256: str
    size_bytes: int
    preview_redacted: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class PermissionHint:
    source_harness: str
    scope: str
    rule: str
    mode: str = "advisory_only_never_auto_granted"
    source_path: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class ScheduleRecord:
    name: str
    source_harness: str
    schedule_expr: str
    prompt_redacted: str = ""
    enabled: bool = False  # Migrated disabled by default until user confirms
    source_path: str = ""
    metadata: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class ResourceBundle:
    skills: tuple[SkillRecord, ...] = ()
    mcp_servers: tuple[McpServerRecord, ...] = ()
    plugins: tuple[PluginRecord, ...] = ()
    instructions: tuple[InstructionRecord, ...] = ()
    memories: tuple[MemoryRecord, ...] = ()
    permission_hints: tuple[PermissionHint, ...] = ()
    schedules: tuple[ScheduleRecord, ...] = ()
    redacted_secret_counts: dict[str, int] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def summary_counts(self) -> dict[str, int]:
        return {
            "skills": len(self.skills),
            "mcp_servers": len(self.mcp_servers),
            "plugins": len(self.plugins),
            "instructions": len(self.instructions),
            "memories": len(self.memories),
            "permission_hints": len(self.permission_hints),
            "schedules": len(self.schedules),
        }


@dataclass(frozen=True, slots=True)
class LossItem:
    feature: str
    disposition: str  # preserved_natively | projected_degraded | archived_sidecar_only | dropped_security_policy | unsupported_unknown
    source_id: str | None = None
    source_node_id: str | None = None
    target_capability: str | None = None
    reason: str | None = None
    confidence: str = "verified_schema"

    def to_dict(self) -> dict[str, Any]:
        return {k: v for k, v in asdict(self).items() if v is not None}


@dataclass(frozen=True, slots=True)
class FidelityReport:
    """Multi-dimensional fidelity coverage — never hides losses behind one fake score."""

    target: str
    structural_fidelity: dict[str, Any]
    message_event_fidelity: dict[str, Any]
    branch_subtask_fidelity: dict[str, Any]
    asset_fidelity: dict[str, Any]
    resource_plane_fidelity: dict[str, Any]
    native_resume_readiness: dict[str, Any]

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class HarnessDescriptor:
    """Explicit capability descriptor per Harness/lane (adapted from SourceDescriptor pattern)."""

    id: str
    display_name: str
    family: str
    surface: str  # cli | desktop-3p | desktop-standard | ide-extension | web-export | canonical
    evidence_level: str  # E0..E6
    read_supported: bool
    write_supported: bool
    native_branch_dag: bool
    native_projects: bool
    native_sections: bool
    native_tool_events: bool
    native_attachments: bool
    native_skills: bool
    native_mcp: bool
    skill_deploy_mode: str = "copy"  # copy | symlink_or_copy
    api_key_gateway_compatible: bool = True
    notes: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def content_text(value: Any) -> str:
    """Extract readable text iteratively while the original typed content remains in `content`."""
    if isinstance(value, str):
        return value
    chunks: list[str] = []
    stack: list[Any] = [value]
    while stack:
        cur = stack.pop()
        if isinstance(cur, str):
            if cur:
                chunks.append(cur)
        elif isinstance(cur, list):
            for part in reversed(cur):
                stack.append(part)
        elif isinstance(cur, dict):
            direct = cur.get("text")
            if isinstance(direct, str):
                if direct:
                    chunks.append(direct)
                continue
            parts = cur.get("parts")
            if isinstance(parts, list):
                for part in reversed(parts):
                    stack.append(part)
                continue
            thinking = cur.get("thinking")
            if isinstance(thinking, str) and cur.get("type") == "thinking":
                if thinking:
                    chunks.append(thinking)
                continue
            content = cur.get("content")
            if isinstance(content, (str, list)):
                stack.append(content)
    return "\n".join(chunks)


def extract_links(value: Any) -> tuple[str, ...]:
    """Deterministically extract unique http(s) URLs from text or structured content."""
    text = value if isinstance(value, str) else content_text(value)
    if not text:
        return ()
    seen: list[str] = []
    seen_set: set[str] = set()
    for match in URL_RE.findall(text):
        cleaned = match.rstrip(".,;:!?)")
        if cleaned and cleaned not in seen_set:
            seen_set.add(cleaned)
            seen.append(cleaned)
    return tuple(seen)


def _first_present(mapping: dict[str, Any], *keys: str) -> Any:
    """Return the first key whose value is not None (and non-empty if str), avoiding `.get(k, fb)` None traps."""
    for k in keys:
        v = mapping.get(k)
        if v is None:
            continue
        if isinstance(v, str) and not v.strip():
            continue
        return v
    return None


def _coerce_tool_input_dict(raw: Any) -> dict[str, Any]:
    if isinstance(raw, dict):
        return dict(raw)
    if isinstance(raw, str):
        s = raw.strip()
        if not s:
            return {}
        try:
            parsed = json.loads(s)
            if isinstance(parsed, dict):
                return parsed
            return {"raw": parsed}
        except json.JSONDecodeError:
            return {"raw": raw}
    if raw is None:
        return {}
    return {"raw": raw}


def _coerce_tool_output_text(raw: Any) -> str:
    if raw is None:
        return ""
    if isinstance(raw, str):
        return raw
    if isinstance(raw, list):
        txt = content_text(raw)
        if txt:
            return txt
        return json.dumps(raw, ensure_ascii=False)
    if isinstance(raw, dict):
        txt = content_text(raw)
        if txt:
            return txt
        return json.dumps(raw, ensure_ascii=False)
    return str(raw)


def expand_message_node_blocks(node: MessageNode) -> list[dict[str, Any]]:
    """Expand any canonical `MessageNode` (including Claude list-content blocks) into typed ordered blocks.

    Returned block dicts use one of 4 canonical shapes:
      - `{"kind": "text", "role": "user"|"assistant"|"system"|"developer", "text": str}`
      - `{"kind": "thinking", "text": str, "signature": str | None, "redacted": bool}`
      - `{"kind": "tool_use", "call_id": str, "name": str, "input": dict, "command": str | None, "cwd": str | None}`
      - `{"kind": "tool_result", "call_id": str, "name": str | None, "output": str, "is_error": bool, "exit_code": int | None}`
    """
    blocks: list[dict[str, Any]] = []
    norm_role = (node.role or "user").lower()

    if isinstance(node.content, list):
        for item in node.content:
            if isinstance(item, str):
                if item.strip():
                    blocks.append(
                        {
                            "kind": "text",
                            "role": "assistant" if norm_role == "assistant" else "user",
                            "text": item,
                        }
                    )
                continue
            if not isinstance(item, dict):
                continue
            btype = str(item.get("type") or "").strip()
            if btype in {"text", "input_text", "output_text"}:
                txt = str(item.get("text") or "")
                if txt.strip():
                    blocks.append(
                        {
                            "kind": "text",
                            "role": "assistant" if norm_role == "assistant" else "user",
                            "text": txt,
                        }
                    )
            elif btype == "thinking":
                t_txt = str(_first_present(item, "thinking", "summary", "text") or "")
                if t_txt.strip():
                    sig = _first_present(item, "signature")
                    blocks.append(
                        {
                            "kind": "thinking",
                            "text": t_txt,
                            "signature": str(sig) if isinstance(sig, str) else None,
                            "redacted": False,
                        }
                    )
            elif btype == "redacted_thinking":
                data_s = str(item.get("data") or "")
                blocks.append(
                    {
                        "kind": "thinking",
                        "text": data_s or "[redacted_thinking]",
                        "signature": None,
                        "redacted": True,
                    }
                )
            elif btype in {"tool_use", "toolCall", "tool_call", "function_call"}:
                call_id = str(_first_present(item, "id", "call_id", "callId", "tool_use_id") or "")
                name = str(_first_present(item, "name", "tool_name", "toolName", "tool") or "")
                raw_in = None
                for k in ("input", "arguments", "arguments_json"):
                    if k in item and item[k] is not None:
                        raw_in = item[k]
                        break
                inp = _coerce_tool_input_dict(raw_in)
                cmd = _first_present(item, "command")
                if cmd is None and isinstance(inp.get("command"), str) and inp["command"].strip():
                    cmd = inp["command"]
                cwd = _first_present(item, "cwd")
                if cwd is None and isinstance(inp.get("cwd"), str) and inp["cwd"].strip():
                    cwd = inp["cwd"]
                blocks.append(
                    {
                        "kind": "tool_use",
                        "call_id": call_id,
                        "name": name,
                        "input": inp,
                        "command": str(cmd) if cmd is not None else None,
                        "cwd": str(cwd) if cwd is not None else None,
                    }
                )
            elif btype in {"tool_result", "toolResult", "function_call_output"}:
                call_id = str(
                    _first_present(item, "tool_use_id", "toolCallId", "call_id", "callId", "id")
                    or node.parent_tool_use_id
                    or ""
                )
                name = _first_present(item, "tool_name", "toolName", "name")
                raw_out = None
                for k in ("content", "output", "text"):
                    if k in item and item[k] is not None:
                        raw_out = item[k]
                        break
                out_txt = _coerce_tool_output_text(raw_out)
                exit_code = item.get("exit_code") if item.get("exit_code") is not None else item.get("exitCode")
                blocks.append(
                    {
                        "kind": "tool_result",
                        "call_id": call_id,
                        "name": str(name) if name is not None else None,
                        "output": out_txt,
                        "is_error": bool(item.get("is_error") or item.get("isError")),
                        "exit_code": exit_code,
                    }
                )
            elif item.get("text"):
                txt = str(item.get("text") or "")
                if txt.strip():
                    blocks.append(
                        {
                            "kind": "text",
                            "role": "assistant" if norm_role == "assistant" else "user",
                            "text": txt,
                        }
                    )
        if blocks:
            return blocks

    data = node.content if isinstance(node.content, dict) else {}
    if norm_role == "thinking" or node.event_type in {"thinking", "reasoning"}:
        t_txt = str(_first_present(data, "thinking", "summary", "text") or node.text or "")
        if t_txt.strip():
            sig = _first_present(data, "signature")
            return [
                {
                    "kind": "thinking",
                    "text": t_txt,
                    "signature": str(sig) if isinstance(sig, str) else None,
                    "redacted": bool(data.get("type") == "redacted_thinking"),
                }
            ]
        return []

    if norm_role == "tool_call" or node.event_type in {"tool_use", "tool_call", "function_call"}:
        call_id = str(_first_present(data, "id", "call_id", "callId", "tool_use_id") or "")
        name = str(_first_present(data, "name", "tool_name", "toolName", "tool") or "")
        raw_in = None
        for k in ("input", "arguments", "arguments_json"):
            if k in data and data[k] is not None:
                raw_in = data[k]
                break
        inp = _coerce_tool_input_dict(raw_in)
        cmd = _first_present(data, "command")
        if cmd is None and isinstance(inp.get("command"), str) and inp["command"].strip():
            cmd = inp["command"]
        if cmd is None and not inp and node.text.strip():
            cmd = node.text.strip()
        cwd = _first_present(data, "cwd")
        if cwd is None and isinstance(inp.get("cwd"), str) and inp["cwd"].strip():
            cwd = inp["cwd"]
        if call_id or name or inp or cmd:
            return [
                {
                    "kind": "tool_use",
                    "call_id": call_id,
                    "name": name,
                    "input": inp,
                    "command": str(cmd) if cmd is not None else None,
                    "cwd": str(cwd) if cwd is not None else None,
                }
            ]
        return []

    if norm_role in {"tool_result", "tool"} or node.event_type in {"tool_result", "function_call_output"}:
        call_id = str(
            _first_present(data, "tool_use_id", "toolCallId", "call_id", "callId", "id")
            or node.parent_tool_use_id
            or ""
        )
        name = _first_present(data, "tool_name", "toolName", "name")
        raw_out = None
        for k in ("content", "output", "text"):
            if k in data and data[k] is not None:
                raw_out = data[k]
                break
        if raw_out is None:
            raw_out = node.text
        out_txt = _coerce_tool_output_text(raw_out)
        exit_code = data.get("exit_code") if data.get("exit_code") is not None else data.get("exitCode")
        if call_id or name or out_txt or exit_code is not None:
            return [
                {
                    "kind": "tool_result",
                    "call_id": call_id,
                    "name": str(name) if name is not None else None,
                    "output": out_txt,
                    "is_error": bool(data.get("is_error") or data.get("isError")),
                    "exit_code": exit_code,
                }
            ]
        return []

    txt = node.text if isinstance(node.text, str) and node.text.strip() else content_text(node.content)
    if txt and txt.strip():
        return [{"kind": "text", "role": norm_role, "text": txt}]
    return []

